use crate::audio::{CapturePacket, FRAME_SIZE, OPUS_SILENCE, WasapiAudio};
use crate::dave::DaveController;
use crate::rtp::{AeadMode, build_rtp_header, decrypt_rtp_packet, encrypt_rtp_packet};
use futures_util::{SinkExt, StreamExt};
use potacord_core::{VoiceProcessingSettings, VoiceStatus};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub struct VoiceConnectParams {
    pub server_id: String,
    pub channel_id: String,
    pub user_id: String,
    pub session_id: String,
    pub token: String,
    pub endpoint: String,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub mic_gain: f32,
    pub vad_threshold: f32,
    pub voice_processing: VoiceProcessingSettings,
    pub start_muted: bool,
}

#[derive(Debug, Clone)]
pub enum VoiceCommand {
    SetMuted(bool),
    SetDeafen(bool),
    SetMicGain(f32),
    SetVadThreshold(f32),
    SetProcessing(VoiceProcessingSettings),
    SetPeerVolume {
        user_id: String,
        volume: f32,
        muted: bool,
    },
    Disconnect,
}

#[derive(Debug, Clone)]
pub enum VoiceEvent {
    Status(VoiceStatus),
    DaveState { enabled: bool, active: bool },
    SelfMeter { rms: f32, speaking: bool },
    PeerSpeaking {
        user_id: String,
        ssrc: u32,
        speaking: bool,
        rms: f32,
    },
    Error(String),
}

#[derive(Clone)]
pub struct VoiceHandle {
    tx: mpsc::Sender<VoiceCommand>,
}

impl VoiceHandle {
    pub fn try_send(&self, cmd: VoiceCommand) {
        let _ = self.tx.try_send(cmd);
    }

    pub async fn send(&self, cmd: VoiceCommand) {
        let _ = self.tx.send(cmd).await;
    }
}

pub fn spawn_voice_engine(
    params: VoiceConnectParams,
    event_tx: mpsc::Sender<VoiceEvent>,
) -> VoiceHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    tokio::spawn(async move {
        if let Err(e) = run_voice_session(params, cmd_rx, event_tx.clone()).await {
            warn!("Voice session ended: {e}");
            let _ = event_tx.send(VoiceEvent::Error(e)).await;
        }
        let _ = event_tx
            .send(VoiceEvent::Status(VoiceStatus::Disconnected))
            .await;
    });
    VoiceHandle { tx: cmd_tx }
}

pub async fn udp_ip_discovery(
    sock: &UdpSocket,
    remote: SocketAddr,
    ssrc: u32,
) -> Result<(String, u16), String> {
    let mut req = [0u8; 74];
    req[0..2].copy_from_slice(&1u16.to_be_bytes());
    req[2..4].copy_from_slice(&70u16.to_be_bytes());
    req[4..8].copy_from_slice(&ssrc.to_be_bytes());
    sock.send_to(&req, remote)
        .await
        .map_err(|e| format!("UDP discovery send failed: {e}"))?;

    let mut resp = [0u8; 74];
    let n = tokio::time::timeout(Duration::from_secs(4), sock.recv(&mut resp))
        .await
        .map_err(|_| "UDP discovery timed out".to_string())?
        .map_err(|e| format!("UDP discovery recv failed: {e}"))?;
    if n < 74 {
        return Err("UDP discovery reply too short".to_string());
    }
    let ip_bytes = &resp[8..72];
    let nul = ip_bytes.iter().position(|&b| b == 0).unwrap_or(ip_bytes.len());
    let ip = String::from_utf8_lossy(&ip_bytes[..nul]).to_string();
    let port = u16::from_be_bytes([resp[72], resp[73]]);
    if ip.is_empty() || port == 0 {
        return Err("UDP discovery returned empty ip/port".to_string());
    }
    Ok((ip, port))
}

async fn run_voice_session(
    params: VoiceConnectParams,
    mut cmd_rx: mpsc::Receiver<VoiceCommand>,
    event_tx: mpsc::Sender<VoiceEvent>,
) -> Result<(), String> {
    let _ = event_tx
        .send(VoiceEvent::Status(VoiceStatus::Connecting))
        .await;

    let endpoint = params.endpoint.trim_end_matches('/');
    let ws_url = format!("wss://{endpoint}/?v=8");
    info!(
        "Connecting Voice Gateway v8: url={ws_url} server_id={} channel_id={}",
        params.server_id, params.channel_id
    );
    let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .map_err(|e| format!("Voice WS connect failed: {e}"))?;
    let (mut sink, mut stream) = ws.split();

    let ident = json!({
        "op": 0,
        "d": {
            "server_id": params.server_id,
            "user_id": params.user_id,
            "session_id": params.session_id,
            "token": params.token,
            "max_dave_protocol_version": 1
        }
    });
    sink.send(WsMsg::Text(ident.to_string().into()))
        .await
        .map_err(|e| format!("Voice OP 0 send failed: {e}"))?;

    let user_id_u64 = params.user_id.parse::<u64>().unwrap_or(0);
    let channel_id_u64 = params.channel_id.parse::<u64>().unwrap_or(0);
    let mut dave = DaveController::new(user_id_u64, channel_id_u64);
    let mut my_ssrc = 0u32;
    let mut remote_addr: Option<SocketAddr> = None;
    let mut udp_sock: Option<Arc<UdpSocket>> = None;
    let mut aead_mode: Option<AeadMode> = None;
    let mut secret_key: Option<[u8; 32]> = None;
    let mut ssrc_to_user: HashMap<u32, String> = HashMap::new();
    let mut peer_prefs: HashMap<String, (f32, bool)> = HashMap::new();

    let mic_gain = Arc::new(Mutex::new(params.mic_gain));
    let vad_threshold = Arc::new(Mutex::new(params.vad_threshold));
    let voice_processing = Arc::new(Mutex::new(params.voice_processing.clone()));
    let mic_muted = Arc::new(AtomicBool::new(params.start_muted));
    let (cap_tx, mut cap_rx) = mpsc::channel::<CapturePacket>(24);

    // cpal::Stream is !Send on Windows WASAPI; keep it alive on a dedicated owner thread.
    let (audio_stop_tx, audio_stop_rx) = std::sync::mpsc::channel::<()>();
    let (mixer_tx, mixer_rx) = tokio::sync::oneshot::channel();
    let in_dev_opt = params.input_device.clone();
    let out_dev_opt = params.output_device.clone();
    let gain_clone = Arc::clone(&mic_gain);
    let vad_clone = Arc::clone(&vad_threshold);
    let vp_clone = Arc::clone(&voice_processing);
    let mute_clone = Arc::clone(&mic_muted);
    std::thread::Builder::new()
        .name("potacord-wasapi".to_string())
        .spawn(move || {
            let audio = WasapiAudio::start(
                in_dev_opt.as_deref(),
                out_dev_opt.as_deref(),
                gain_clone,
                vad_clone,
                vp_clone,
                mute_clone,
                cap_tx,
            );
            let _ = mixer_tx.send(Arc::clone(&audio.mixer));
            let _ = audio_stop_rx.recv();
            drop(audio);
        })
        .map_err(|e| format!("Failed to spawn WASAPI thread: {e}"))?;
    let mixer = mixer_rx
        .await
        .map_err(|_| "WASAPI audio thread failed to start".to_string())?;

    let mut hb_interval = tokio::time::interval(Duration::from_secs(13));
    hb_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut hb_ready = false;
    let mut last_seq: i64 = -1;
    let mut rtp_seq = 0u16;
    let mut rtp_ts = 0u32;
    let mut nonce_counter = 1u32;
    let mut was_speaking = false;
    let mut rx_buf = [0u8; 2048];
    let mut tx_packets = 0u64;
    let mut rx_packets = 0u64;
    let mut last_meter_emit = Instant::now();

    loop {
        tokio::select! {
            _ = hb_interval.tick(), if hb_ready => {
                let nonce = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let hb = json!({ "op": 3, "d": { "t": nonce, "seq_ack": last_seq } });
                if sink.send(WsMsg::Text(hb.to_string().into())).await.is_err() {
                    break;
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(VoiceCommand::Disconnect) | None => break,
                    Some(VoiceCommand::SetMuted(m)) => {
                        mic_muted.store(m, Ordering::Relaxed);
                        if m && was_speaking {
                            was_speaking = false;
                            let sp = json!({ "op": 5, "d": { "speaking": 0, "delay": 0, "ssrc": my_ssrc } });
                            let _ = sink.send(WsMsg::Text(sp.to_string().into())).await;
                        }
                    }
                    Some(VoiceCommand::SetDeafen(d)) => {
                        if let Ok(mut mx) = mixer.lock() {
                            mx.set_deafen(d);
                        }
                    }
                    Some(VoiceCommand::SetMicGain(g)) => {
                        if let Ok(mut v) = mic_gain.lock() { *v = g.clamp(0.0, 4.0); }
                    }
                    Some(VoiceCommand::SetVadThreshold(th)) => {
                        if let Ok(mut v) = vad_threshold.lock() { *v = th.clamp(0.002, 0.25); }
                    }
                    Some(VoiceCommand::SetProcessing(vp)) => {
                        if let Ok(mut v) = voice_processing.lock() { *v = vp; }
                    }
                    Some(VoiceCommand::SetPeerVolume { user_id, volume, muted }) => {
                        peer_prefs.insert(user_id.clone(), (volume, muted));
                        if let Some((&ssrc, _)) = ssrc_to_user.iter().find(|(_, uid)| *uid == &user_id) {
                            if let Ok(mut mx) = mixer.lock() {
                                mx.set_peer_volume(ssrc, volume, muted);
                            }
                        }
                    }
                }
            }
            cap = cap_rx.recv() => {
                let Some(pkt) = cap else { continue; };
                let speaking_flipped = pkt.speaking != was_speaking;
                if speaking_flipped || last_meter_emit.elapsed() >= Duration::from_millis(100) {
                    last_meter_emit = Instant::now();
                    let _ = event_tx.try_send(VoiceEvent::SelfMeter {
                        rms: pkt.rms,
                        speaking: pkt.speaking,
                    });
                }
                if speaking_flipped && my_ssrc != 0 {
                    was_speaking = pkt.speaking;
                    let sp = json!({
                        "op": 5,
                        "d": {
                            "speaking": if pkt.speaking { 1 } else { 0 },
                            "delay": 0,
                            "ssrc": my_ssrc
                        }
                    });
                    let _ = sink.send(WsMsg::Text(sp.to_string().into())).await;
                }
                if pkt.send_udp && !pkt.opus.is_empty() {
                    if let (Some(sock), Some(addr), Some(mode), Some(key)) =
                        (&udp_sock, remote_addr, aead_mode, &secret_key)
                    {
                        if let Some(dave_payload) = dave.encrypt_audio_opus(&pkt.opus) {
                            rtp_seq = rtp_seq.wrapping_add(1);
                            rtp_ts = rtp_ts.wrapping_add(FRAME_SIZE as u32);
                            let hdr = build_rtp_header(120, false, rtp_seq, rtp_ts, my_ssrc);
                            nonce_counter = nonce_counter.wrapping_add(1);
                            if let Ok(encrypted) = encrypt_rtp_packet(mode, key, &hdr, &dave_payload, nonce_counter) {
                                if sock.send_to(&encrypted, addr).await.is_ok() {
                                    tx_packets += 1;
                                    if tx_packets == 1 {
                                        info!("Voice first audio UDP packet sent (dave_active={})", dave.is_active());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            udp_res = async {
                if let Some(sock) = &udp_sock {
                    sock.recv(&mut rx_buf).await
                } else {
                    std::future::pending().await
                }
            } => {
                if let Ok(n) = udp_res {
                    if let (Some(mode), Some(key)) = (aead_mode, &secret_key) {
                        if n >= 12 && (rx_buf[1] & 0x7F) == 120 {
                            if let Ok((hdr, transport_plain)) = decrypt_rtp_packet(mode, key, &rx_buf[..n]) {
                                let uid_str = ssrc_to_user.get(&hdr.ssrc).cloned().unwrap_or_default();
                                let sender_u64 = uid_str.parse::<u64>().unwrap_or(0);
                                if let Some(opus) = dave.decrypt_audio_opus(sender_u64, &transport_plain) {
                                    rx_packets += 1;
                                    if rx_packets == 1 {
                                        info!("Voice first audio UDP packet received (ssrc={}, uid={})", hdr.ssrc, uid_str);
                                    }
                                    let (vol, muted) = peer_prefs.get(&uid_str).copied().unwrap_or((1.0, false));
                                    let rms = mixer.lock()
                                        .map(|mut mx| mx.push_opus(hdr.ssrc, hdr.sequence, &opus, vol, muted))
                                        .unwrap_or(0.0);
                                    if !uid_str.is_empty() && rms > 0.005 {
                                        let _ = event_tx.try_send(VoiceEvent::PeerSpeaking {
                                            user_id: uid_str,
                                            ssrc: hdr.ssrc,
                                            speaking: true,
                                            rms,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            ws_msg = stream.next() => {
                let Some(frame) = ws_msg else { break; };
                match frame {
                    Ok(WsMsg::Binary(bin)) => {
                        if bin.len() < 3 { continue; }
                        last_seq = u16::from_be_bytes([bin[0], bin[1]]) as i64;
                        let op = bin[2];
                        let payload = &bin[3..];
                        match op {
                            25 => dave.handle_external_sender(payload),
                            27 => {
                                if let Some(cw) = dave.handle_proposals(payload) {
                                    let mut out = Vec::with_capacity(1 + cw.len());
                                    out.push(28u8);
                                    out.extend_from_slice(&cw);
                                    let _ = sink.send(WsMsg::Binary(out.into())).await;
                                }
                            }
                            29 => match dave.handle_announce_commit(payload) {
                                Ok(Some(tid)) => {
                                    let ready = json!({ "op": 23, "d": { "transition_id": tid } });
                                    let _ = sink.send(WsMsg::Text(ready.to_string().into())).await;
                                }
                                Ok(None) => {
                                    let _ = event_tx.send(VoiceEvent::DaveState { enabled: dave.is_required(), active: dave.is_active() }).await;
                                }
                                Err((tid, e)) => {
                                    warn!("DAVE OP 29 error (tid={tid}): {e}");
                                    let inv = json!({ "op": 31, "d": { "transition_id": tid } });
                                    let _ = sink.send(WsMsg::Text(inv.to_string().into())).await;
                                    if let Some(kp) = dave.reset_and_rekey() {
                                        let mut out = Vec::with_capacity(1 + kp.len());
                                        out.push(26u8);
                                        out.extend_from_slice(&kp);
                                        let _ = sink.send(WsMsg::Binary(out.into())).await;
                                    }
                                }
                            },
                            30 => match dave.handle_welcome(payload) {
                                Ok(Some(tid)) => {
                                    let ready = json!({ "op": 23, "d": { "transition_id": tid } });
                                    let _ = sink.send(WsMsg::Text(ready.to_string().into())).await;
                                }
                                Ok(None) => {
                                    let _ = event_tx.send(VoiceEvent::DaveState { enabled: dave.is_required(), active: dave.is_active() }).await;
                                }
                                Err((tid, e)) => {
                                    warn!("DAVE OP 30 error (tid={tid}): {e}");
                                    let inv = json!({ "op": 31, "d": { "transition_id": tid } });
                                    let _ = sink.send(WsMsg::Text(inv.to_string().into())).await;
                                    if let Some(kp) = dave.reset_and_rekey() {
                                        let mut out = Vec::with_capacity(1 + kp.len());
                                        out.push(26u8);
                                        out.extend_from_slice(&kp);
                                        let _ = sink.send(WsMsg::Binary(out.into())).await;
                                    }
                                }
                            },
                            _ => {}
                        }
                    }
                    Ok(WsMsg::Text(text)) => {
                        let Ok(v) = serde_json::from_str::<Value>(&text) else { continue; };
                        if let Some(seq) = v.get("seq").and_then(Value::as_i64) {
                            last_seq = seq;
                        }
                        let op = v.get("op").and_then(Value::as_u64).unwrap_or(99);
                        let d = v.get("d").unwrap_or(&Value::Null);
                        match op {
                            8 => {
                                let iv = d.get("heartbeat_interval").and_then(Value::as_u64).unwrap_or(13750);
                                hb_interval = tokio::time::interval(Duration::from_millis(iv));
                                hb_interval.reset();
                                hb_ready = true;
                            }
                            2 => {
                                let Some(ssrc) = d.get("ssrc").and_then(Value::as_u64) else { continue; };
                                let Some(ip) = d.get("ip").and_then(Value::as_str) else { continue; };
                                let Some(port) = d.get("port").and_then(Value::as_u64) else { continue; };
                                let modes: Vec<&str> = d.get("modes")
                                    .and_then(Value::as_array)
                                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                                    .unwrap_or_default();
                                let chosen = if modes.contains(&"aead_aes256_gcm_rtpsize") {
                                    "aead_aes256_gcm_rtpsize"
                                } else if modes.contains(&"aead_xchacha20_poly1305_rtpsize") {
                                    "aead_xchacha20_poly1305_rtpsize"
                                } else {
                                    return Err("No supported AEAD _rtpsize mode offered by Discord".to_string());
                                };
                                my_ssrc = ssrc as u32;
                                let raddr: SocketAddr = format!("{ip}:{port}")
                                    .parse()
                                    .map_err(|e| format!("Bad voice UDP addr: {e}"))?;
                                let sock = Arc::new(UdpSocket::bind("0.0.0.0:0").await
                                    .map_err(|e| format!("UDP bind failed: {e}"))?);
                                let (ext_ip, ext_port) = udp_ip_discovery(&sock, raddr, my_ssrc).await?;
                                info!("Voice UDP discovery OK: ext={ext_ip}:{ext_port} ssrc={my_ssrc} mode={chosen}");
                                remote_addr = Some(raddr);
                                udp_sock = Some(sock);
                                let sel = json!({
                                    "op": 1,
                                    "d": {
                                        "protocol": "udp",
                                        "data": {
                                            "address": ext_ip,
                                            "port": ext_port,
                                            "mode": chosen
                                        }
                                    }
                                });
                                sink.send(WsMsg::Text(sel.to_string().into()))
                                    .await
                                    .map_err(|e| format!("Voice OP 1 send failed: {e}"))?;
                            }
                            4 => {
                                let mode_str = d.get("mode").and_then(Value::as_str).unwrap_or("");
                                let mode = AeadMode::from_name(mode_str)
                                    .ok_or_else(|| format!("Unsupported voice mode: {mode_str}"))?;
                                let key_arr = d.get("secret_key")
                                    .and_then(Value::as_array)
                                    .ok_or_else(|| "Missing secret_key in OP 4".to_string())?;
                                if key_arr.len() != 32 {
                                    return Err(format!("Invalid secret_key len: {}", key_arr.len()));
                                }
                                let mut key = [0u8; 32];
                                for (i, kv) in key_arr.iter().enumerate() {
                                    key[i] = kv.as_u64().unwrap_or(0) as u8;
                                }
                                aead_mode = Some(mode);
                                secret_key = Some(key);
                                let dave_ver = d.get("dave_protocol_version").and_then(Value::as_u64).unwrap_or(0) as u16;
                                if let Some(kp) = dave.init_version(dave_ver) {
                                    let mut out = Vec::with_capacity(1 + kp.len());
                                    out.push(26u8);
                                    out.extend_from_slice(&kp);
                                    let _ = sink.send(WsMsg::Binary(out.into())).await;
                                }

                                // Punch NAT / SFU route immediately with initial OP 5 + 5 Opus silence frames.
                                if let (Some(sock), Some(addr)) = (&udp_sock, remote_addr) {
                                    let sp_on = json!({ "op": 5, "d": { "speaking": 1, "delay": 0, "ssrc": my_ssrc } });
                                    let _ = sink.send(WsMsg::Text(sp_on.to_string().into())).await;
                                    for _ in 0..5 {
                                        rtp_seq = rtp_seq.wrapping_add(1);
                                        rtp_ts = rtp_ts.wrapping_add(FRAME_SIZE as u32);
                                        let hdr = build_rtp_header(120, false, rtp_seq, rtp_ts, my_ssrc);
                                        nonce_counter = nonce_counter.wrapping_add(1);
                                        if let Ok(enc) = encrypt_rtp_packet(mode, &key, &hdr, &OPUS_SILENCE, nonce_counter) {
                                            let _ = sock.send_to(&enc, addr).await;
                                        }
                                    }
                                    let sp_off = json!({ "op": 5, "d": { "speaking": 0, "delay": 0, "ssrc": my_ssrc } });
                                    let _ = sink.send(WsMsg::Text(sp_off.to_string().into())).await;
                                }

                                info!("Voice connected! mode={} dave_v={}", mode.as_str(), dave_ver);
                                let _ = event_tx.send(VoiceEvent::DaveState { enabled: dave.is_required(), active: dave.is_active() }).await;
                                let _ = event_tx.send(VoiceEvent::Status(VoiceStatus::Connected)).await;
                            }
                            5 => {
                                let uid = d.get("user_id").and_then(Value::as_str).unwrap_or("").to_string();
                                let ssrc = d.get("ssrc").and_then(Value::as_u64).unwrap_or(0) as u32;
                                let speaking = d.get("speaking").and_then(Value::as_u64).unwrap_or(0) != 0;
                                if ssrc != 0 && !uid.is_empty() {
                                    ssrc_to_user.insert(ssrc, uid.clone());
                                    if let Ok(u64_id) = uid.parse::<u64>() {
                                        dave.add_users(&[u64_id]);
                                    }
                                    let _ = event_tx.try_send(VoiceEvent::PeerSpeaking {
                                        user_id: uid,
                                        ssrc,
                                        speaking,
                                        rms: 0.0,
                                    });
                                }
                            }
                            11 => {
                                // CLIENTS_CONNECT
                                if let Some(arr) = d.get("user_ids").and_then(Value::as_array) {
                                    let ids: Vec<u64> = arr.iter()
                                        .filter_map(Value::as_str)
                                        .filter_map(|s| s.parse().ok())
                                        .collect();
                                    dave.add_users(&ids);
                                }
                            }
                            12 => {
                                // VIDEO / SSRC mapping
                                let uid = d.get("user_id").and_then(Value::as_str).unwrap_or("").to_string();
                                let audio_ssrc = d.get("audio_ssrc").and_then(Value::as_u64).unwrap_or(0) as u32;
                                if audio_ssrc != 0 && !uid.is_empty() {
                                    ssrc_to_user.insert(audio_ssrc, uid.clone());
                                    if let Ok(u64_id) = uid.parse::<u64>() {
                                        dave.add_users(&[u64_id]);
                                    }
                                }
                            }
                            13 => {
                                // CLIENT_DISCONNECT
                                let uid = d.get("user_id").and_then(Value::as_str).unwrap_or("").to_string();
                                if !uid.is_empty() {
                                    if let Ok(u64_id) = uid.parse::<u64>() {
                                        dave.remove_user(u64_id);
                                    }
                                    let dead_ssrcs: Vec<u32> = ssrc_to_user
                                        .iter()
                                        .filter(|(_, u)| *u == &uid)
                                        .map(|(&s, _)| s)
                                        .collect();
                                    for s in dead_ssrcs {
                                        ssrc_to_user.remove(&s);
                                        if let Ok(mut mx) = mixer.lock() {
                                            mx.remove_peer(s);
                                        }
                                    }
                                }
                            }
                            21 => {
                                let tid = d.get("transition_id").and_then(Value::as_u64).unwrap_or(0) as u16;
                                let ver = d.get("protocol_version").and_then(Value::as_u64).unwrap_or(0) as u16;
                                if dave.handle_prepare_transition(tid, ver) {
                                    let ready = json!({ "op": 23, "d": { "transition_id": tid } });
                                    let _ = sink.send(WsMsg::Text(ready.to_string().into())).await;
                                } else {
                                    let _ = event_tx.send(VoiceEvent::DaveState { enabled: dave.is_required(), active: dave.is_active() }).await;
                                }
                            }
                            22 => {
                                let tid = d.get("transition_id").and_then(Value::as_u64).unwrap_or(0) as u16;
                                let active = dave.handle_execute_transition(tid);
                                let _ = event_tx.send(VoiceEvent::DaveState { enabled: dave.is_required(), active }).await;
                            }
                            24 => {
                                let epoch = d.get("epoch").and_then(Value::as_u64).unwrap_or(0);
                                let ver = d.get("protocol_version").and_then(Value::as_u64).unwrap_or(0) as u16;
                                if let Some(kp) = dave.handle_prepare_epoch(epoch, ver) {
                                    let mut out = Vec::with_capacity(1 + kp.len());
                                    out.push(26u8);
                                    out.extend_from_slice(&kp);
                                    let _ = sink.send(WsMsg::Binary(out.into())).await;
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(WsMsg::Close(cf)) => {
                        warn!("Voice WS closed: {cf:?}");
                        break;
                    }
                    Err(e) => {
                        warn!("Voice WS error: {e}");
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    let _ = sink.close().await;
    let _ = audio_stop_tx.send(());
    Ok(())
}
