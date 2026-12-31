use crate::capture_win::bgra_to_nv12_scaled;
use crate::codec_win::EncoderBackend;
use crate::h264_rtp::{
    H264_PT, H264_RTX_PT, H264Depacketizer, MAX_RTP_PAYLOAD, RtcpFeedback, RtxCache,
    build_rtcp_pli, build_rtcp_sr, has_idr_nal, packetize_h264_annex_b, parse_rtcp_feedback,
    unwrap_rtx_payload,
};
use futures_util::{SinkExt, StreamExt};
use potacord_voice::dave::DaveController;
use potacord_voice::engine::udp_ip_discovery;
use potacord_voice::rtp::{
    AeadMode, build_rtp_header, decrypt_rtcp_packet, decrypt_rtp_packet, encrypt_rtp_packet,
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub struct StreamConnectParams {
    pub stream_key: String,
    pub server_id: String,
    pub channel_id: String,
    pub user_id: String,
    pub session_id: String,
    pub token: String,
    pub endpoint: String,
    pub is_broadcast: bool,
    pub target_width: u32,
    pub target_height: u32,
    pub target_fps: u32,
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone)]
pub struct DecodedVideoFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone)]
pub enum StreamCommand {
    Stop,
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Status { text: String, active: bool },
    Backend(EncoderBackend),
    Frame(DecodedVideoFrame),
    Error(String),
}

#[derive(Clone)]
pub struct StreamHandle {
    tx: mpsc::Sender<StreamCommand>,
}

impl StreamHandle {
    pub fn try_stop(&self) {
        let _ = self.tx.try_send(StreamCommand::Stop);
    }
}

pub fn spawn_stream_engine(
    params: StreamConnectParams,
    event_tx: mpsc::Sender<StreamEvent>,
) -> StreamHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    tokio::spawn(async move {
        if let Err(e) = run_stream_session(params, cmd_rx, event_tx.clone()).await {
            warn!("Stream session ended: {e}");
            let _ = event_tx.send(StreamEvent::Error(e)).await;
        }
        let _ = event_tx
            .send(StreamEvent::Status {
                text: "Stopped".to_string(),
                active: false,
            })
            .await;
    });
    StreamHandle { tx: cmd_tx }
}

/// Matches PSCordia's proven formula: Discord Go Live MLS/DAVE group ID is `rtc_server_id - 1`.
fn compute_stream_dave_group_id(rtc_server_id: &str, channel_id: &str) -> u64 {
    if let Ok(rtc_num) = rtc_server_id.parse::<u64>() {
        if rtc_num > 0 {
            return rtc_num - 1;
        }
    }
    channel_id.parse::<u64>().unwrap_or(0)
}

async fn run_stream_session(
    params: StreamConnectParams,
    mut cmd_rx: mpsc::Receiver<StreamCommand>,
    event_tx: mpsc::Sender<StreamEvent>,
) -> Result<(), String> {
    let _ = event_tx
        .send(StreamEvent::Status {
            text: "Connecting stream...".to_string(),
            active: false,
        })
        .await;

    let endpoint = params.endpoint.trim_end_matches('/');
    let ws_url = format!("wss://{endpoint}/?v=8");
    info!(
        "Connecting Stream Gateway v8: url={ws_url} key={} server_id={} broadcast={}",
        params.stream_key, params.server_id, params.is_broadcast
    );
    let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
        .await
        .map_err(|e| format!("Stream WS connect failed: {e}"))?;
    let (mut sink, mut stream) = ws.split();

    let ident = json!({
        "op": 0,
        "d": {
            "server_id": params.server_id,
            "user_id": params.user_id,
            "session_id": params.session_id,
            "token": params.token,
            "video": true,
            "max_dave_protocol_version": 1,
            "streams": [
                {
                    "type": "screen",
                    "rid": "100",
                    "quality": 100
                }
            ]
        }
    });
    sink.send(WsMsg::Text(ident.to_string().into()))
        .await
        .map_err(|e| format!("Stream OP 0 failed: {e}"))?;

    let uid_u64 = params.user_id.parse::<u64>().unwrap_or(0);
    let group_id = compute_stream_dave_group_id(&params.server_id, &params.channel_id);
    let mut dave = DaveController::new(uid_u64, group_id);
    let mut audio_ssrc = 0u32;
    let mut video_ssrc = 0u32;
    let mut rtx_ssrc = 0u32;
    let mut remote_video_ssrc = 0u32;
    let mut remote_addr: Option<SocketAddr> = None;
    let mut udp_sock: Option<Arc<UdpSocket>> = None;
    let mut aead_mode: Option<AeadMode> = None;
    let mut secret_key: Option<[u8; 32]> = None;

    let mut hb_interval = tokio::time::interval(Duration::from_secs(13));
    hb_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sr_interval = tokio::time::interval(Duration::from_secs(2));
    let mut pli_interval = tokio::time::interval(Duration::from_millis(2500));
    let mut hb_ready = false;
    let mut last_seq: i64 = -1;

    let stop_capture = Arc::new(AtomicBool::new(false));
    let force_keyframe = Arc::new(AtomicBool::new(true));
    let (enc_tx, mut enc_rx) = mpsc::channel::<Vec<u8>>(8);
    let mut capture_started = false;
    let mut sent_op12_active = false;

    let mut rtp_seq = 0u16;
    let mut rtx_seq = 0u16;
    let mut rtp_ts = 0u32;
    let mut nonce_counter = 1u32;
    let mut pkt_count = 0u32;
    let mut octet_count = 0u32;
    let mut rtx_cache = RtxCache::new(512);
    let mut depkt = H264Depacketizer::default();
    let mut rx_buf = [0u8; 2048];
    let mut stream_owner_u64: u64 = params
        .stream_key
        .rsplit(':')
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut got_first_rx_frame = false;
    let mut tx_frames = 0u64;
    let mut last_idr_refresh = Instant::now();

    // Dedicated COM/Media Foundation decode thread so MfH264Decoder (!Send) never blocks UDP/RTCP.
    let dec_tx: Option<std::sync::mpsc::SyncSender<Vec<u8>>> = if !params.is_broadcast {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
        let ev_tx = event_tx.clone();
        let _ = std::thread::Builder::new()
            .name("potacord-h264-dec".to_string())
            .spawn(move || {
                #[cfg(windows)]
                {
                    let Ok(mut decoder) = crate::codec_win::MfH264Decoder::new() else {
                        warn!("Media Foundation H.264 decoder unavailable");
                        return;
                    };
                    while let Ok(au) = rx.recv() {
                        if let Ok(Some((w, h, rgba))) = decoder.decode_annex_b(&au) {
                            let _ = ev_tx.try_send(StreamEvent::Frame(DecodedVideoFrame {
                                width: w,
                                height: h,
                                rgba,
                            }));
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = (rx, ev_tx);
                }
            });
        Some(tx)
    } else {
        None
    };

    loop {
        tokio::select! {
            _ = hb_interval.tick(), if hb_ready => {
                let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
                let hb = json!({ "op": 3, "d": { "t": nonce, "seq_ack": last_seq } });
                if sink.send(WsMsg::Text(hb.to_string().into())).await.is_err() {
                    break;
                }
            }
            _ = sr_interval.tick(), if params.is_broadcast && sent_op12_active => {
                if let (Some(sock), Some(addr), Some(mode), Some(key)) = (&udp_sock, remote_addr, aead_mode, &secret_key) {
                    let dur = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
                    let ntp_sec = dur.as_secs().wrapping_add(2_208_988_800) as u32;
                    let ntp_frac = (((dur.subsec_nanos() as u64) << 32) / 1_000_000_000u64) as u32;
                    let sr = build_rtcp_sr(video_ssrc, ntp_sec, ntp_frac, rtp_ts, pkt_count, octet_count);
                    nonce_counter = nonce_counter.wrapping_add(1);
                    if let Ok(enc) = encrypt_rtp_packet(mode, key, &sr[..8], &sr[8..], nonce_counter) {
                        let _ = sock.send_to(&enc, addr).await;
                    }
                }
                if last_idr_refresh.elapsed() >= Duration::from_secs(3) {
                    last_idr_refresh = Instant::now();
                    force_keyframe.store(true, Ordering::Release);
                }
            }
            _ = pli_interval.tick(), if !params.is_broadcast && !got_first_rx_frame && remote_video_ssrc != 0 => {
                if let (Some(sock), Some(addr), Some(mode), Some(key)) = (&udp_sock, remote_addr, aead_mode, &secret_key) {
                    let pli = build_rtcp_pli(audio_ssrc, remote_video_ssrc);
                    nonce_counter = nonce_counter.wrapping_add(1);
                    if let Ok(enc) = encrypt_rtp_packet(mode, key, &pli[..8], &pli[8..], nonce_counter) {
                        let _ = sock.send_to(&enc, addr).await;
                    }
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(StreamCommand::Stop) | None => break,
                }
            }
            encoded = enc_rx.recv() => {
                let Some(annex_b) = encoded else { continue; };
                if !sent_op12_active && has_idr_nal(&annex_b) {
                    let op12 = json!({
                        "op": 12,
                        "d": {
                            "audio_ssrc": audio_ssrc,
                            "video_ssrc": video_ssrc,
                            "rtx_ssrc": rtx_ssrc,
                            "streams": [
                                {
                                    "type": "video",
                                    "rid": "100",
                                    "ssrc": video_ssrc,
                                    "active": true,
                                    "quality": 100,
                                    "rtx_ssrc": rtx_ssrc,
                                    "max_bitrate": params.bitrate_kbps * 1000,
                                    "max_framerate": params.target_fps,
                                    "max_resolution": {
                                        "type": "fixed",
                                        "width": params.target_width,
                                        "height": params.target_height
                                    }
                                }
                            ]
                        }
                    });
                    let _ = sink.send(WsMsg::Text(op12.to_string().into())).await;
                    sent_op12_active = true;
                    info!("Stream OP 12 active=true sent (video_ssrc={video_ssrc}, rtx_ssrc={rtx_ssrc}, dave_active={})", dave.is_active());
                    let _ = event_tx.send(StreamEvent::Status {
                        text: format!(
                            "LIVE {}x{}@{} {}",
                            params.target_width,
                            params.target_height,
                            params.target_fps,
                            if dave.is_active() { "DAVE" } else { "AEAD" }
                        ),
                        active: true,
                    }).await;
                }

                if let (Some(sock), Some(addr), Some(mode), Some(key)) =
                    (&udp_sock, remote_addr, aead_mode, &secret_key)
                {
                    if let Some(dave_frame) = dave.encrypt_video_h264(&annex_b) {
                        rtp_ts = rtp_ts.wrapping_add(90_000 / params.target_fps.max(1));
                        let mut sent_any = false;
                        for (marker, pl) in packetize_h264_annex_b(&dave_frame, MAX_RTP_PAYLOAD) {
                            rtp_seq = rtp_seq.wrapping_add(1);
                            rtx_cache.insert(rtp_seq, pl.clone());
                            let hdr = build_rtp_header(H264_PT, marker, rtp_seq, rtp_ts, video_ssrc);
                            nonce_counter = nonce_counter.wrapping_add(1);
                            if let Ok(enc) = encrypt_rtp_packet(mode, key, &hdr, &pl, nonce_counter) {
                                if sock.send_to(&enc, addr).await.is_ok() {
                                    pkt_count = pkt_count.wrapping_add(1);
                                    octet_count = octet_count.wrapping_add(pl.len() as u32);
                                    sent_any = true;
                                }
                            }
                        }
                        if sent_any {
                            tx_frames += 1;
                            if tx_frames == 1 {
                                info!("Stream first encoded H.264 frame transmitted ({} bytes, dave={})", dave_frame.len(), dave.is_active());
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
                        if n < 12 { continue; }
                        let pt = rx_buf[1] & 0x7F;
                        // RTCP feedback (PLI/FIR/NACK) — uses 8-byte AAD!
                        if (200..=206).contains(&pt) {
                            if let Ok(full_rtcp) = decrypt_rtcp_packet(mode, key, &rx_buf[..n]) {
                                for fb in parse_rtcp_feedback(&full_rtcp) {
                                    match fb {
                                        RtcpFeedback::Pli { .. } | RtcpFeedback::Fir { .. } => {
                                            if params.is_broadcast {
                                                force_keyframe.store(true, Ordering::Release);
                                            }
                                        }
                                        RtcpFeedback::Nack { seqs, .. } => {
                                            if let (Some(sock), Some(addr)) = (&udp_sock, remote_addr) {
                                                for seq in seqs {
                                                    if let Some(rtx_pl) = rtx_cache.build_rtx_payload(seq) {
                                                        rtx_seq = rtx_seq.wrapping_add(1);
                                                        let hdr = build_rtp_header(H264_RTX_PT, false, rtx_seq, rtp_ts, rtx_ssrc);
                                                        nonce_counter = nonce_counter.wrapping_add(1);
                                                        if let Ok(enc) = encrypt_rtp_packet(mode, key, &hdr, &rtx_pl, nonce_counter) {
                                                            let _ = sock.send_to(&enc, addr).await;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            continue;
                        }

                        // Incoming Watch Stream video (single NAL/FU-A or RFC 4588 RTX)
                        if !params.is_broadcast && (pt == H264_PT || pt == H264_RTX_PT) {
                            if let Ok((hdr, plain)) = decrypt_rtp_packet(mode, key, &rx_buf[..n]) {
                                let (seq, payload_slice): (u16, &[u8]) = if pt == H264_RTX_PT {
                                    let Some((osn, inner)) = unwrap_rtx_payload(&plain) else { continue; };
                                    (osn, inner)
                                } else {
                                    (hdr.sequence, &plain)
                                };
                                if let Some(au) = depkt.push_rtp(seq, hdr.timestamp, hdr.marker, payload_slice) {
                                    if let Some(dec_au) = dave.decrypt_video_h264(stream_owner_u64, &au) {
                                        if !got_first_rx_frame {
                                            got_first_rx_frame = true;
                                            info!("Watch stream decoded first H.264 AU ({} bytes)", dec_au.len());
                                        }
                                        if let Some(tx) = &dec_tx {
                                            let _ = tx.try_send(dec_au);
                                        }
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
                                    let r = json!({ "op": 23, "d": { "transition_id": tid } });
                                    let _ = sink.send(WsMsg::Text(r.to_string().into())).await;
                                }
                                Ok(None) => {
                                    if dave.is_active() {
                                        force_keyframe.store(true, Ordering::Release);
                                    }
                                }
                                Err((tid, e)) => {
                                    warn!("Stream DAVE OP 29 error (tid={tid}): {e}");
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
                                    let r = json!({ "op": 23, "d": { "transition_id": tid } });
                                    let _ = sink.send(WsMsg::Text(r.to_string().into())).await;
                                }
                                Ok(None) => {
                                    if dave.is_active() {
                                        force_keyframe.store(true, Ordering::Release);
                                    }
                                }
                                Err((tid, e)) => {
                                    warn!("Stream DAVE OP 30 error (tid={tid}): {e}");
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
                                audio_ssrc = ssrc as u32;
                                video_ssrc = audio_ssrc.wrapping_add(1);
                                rtx_ssrc = audio_ssrc.wrapping_add(2);
                                if let Some(streams) = d.get("streams").and_then(Value::as_array) {
                                    if let Some(first) = streams.first() {
                                        if let Some(vs) = first.get("ssrc").and_then(Value::as_u64) {
                                            video_ssrc = vs as u32;
                                        }
                                        if let Some(rs) = first.get("rtx_ssrc").and_then(Value::as_u64) {
                                            rtx_ssrc = rs as u32;
                                        }
                                    }
                                }
                                let modes: Vec<&str> = d.get("modes")
                                    .and_then(Value::as_array)
                                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                                    .unwrap_or_default();
                                let chosen = if modes.contains(&"aead_aes256_gcm_rtpsize") {
                                    "aead_aes256_gcm_rtpsize"
                                } else if modes.contains(&"aead_xchacha20_poly1305_rtpsize") {
                                    "aead_xchacha20_poly1305_rtpsize"
                                } else {
                                    return Err("No supported AEAD mode for stream".to_string());
                                };
                                let raddr: SocketAddr = format!("{ip}:{port}").parse()
                                    .map_err(|e| format!("Bad stream addr: {e}"))?;
                                let sock = Arc::new(UdpSocket::bind("0.0.0.0:0").await
                                    .map_err(|e| format!("Stream UDP bind failed: {e}"))?);
                                let (ext_ip, ext_port) = udp_ip_discovery(&sock, raddr, audio_ssrc).await?;
                                info!("Stream UDP discovery OK: ext={ext_ip}:{ext_port} a={audio_ssrc} v={video_ssrc} rtx={rtx_ssrc}");
                                remote_addr = Some(raddr);
                                udp_sock = Some(sock);
                                let sel = json!({
                                    "op": 1,
                                    "d": {
                                        "protocol": "udp",
                                        "codecs": [
                                            {
                                                "name": "opus",
                                                "type": "audio",
                                                "priority": 1000,
                                                "payload_type": 120
                                            },
                                            {
                                                "name": "H264",
                                                "type": "video",
                                                "priority": 1000,
                                                "payload_type": H264_PT,
                                                "rtx_payload_type": H264_RTX_PT
                                            }
                                        ],
                                        "data": {
                                            "address": ext_ip,
                                            "port": ext_port,
                                            "mode": chosen
                                        }
                                    }
                                });
                                let _ = sink.send(WsMsg::Text(sel.to_string().into())).await;
                            }
                            4 => {
                                let mode_str = d.get("mode").and_then(Value::as_str).unwrap_or("");
                                let mode = AeadMode::from_name(mode_str)
                                    .ok_or_else(|| format!("Unsupported stream mode: {mode_str}"))?;
                                let key_arr = d.get("secret_key").and_then(Value::as_array)
                                    .ok_or_else(|| "Missing stream secret_key".to_string())?;
                                if key_arr.len() != 32 {
                                    return Err("Invalid stream secret_key len".to_string());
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
                                info!("Stream OP 4 ready: mode={} dave_v={dave_ver} group={group_id}", mode.as_str());

                                if params.is_broadcast && !capture_started {
                                    capture_started = true;
                                    spawn_capture_thread(
                                        params.target_width,
                                        params.target_height,
                                        params.target_fps,
                                        params.bitrate_kbps,
                                        Arc::clone(&stop_capture),
                                        Arc::clone(&force_keyframe),
                                        enc_tx.clone(),
                                        event_tx.clone(),
                                    );
                                } else if !params.is_broadcast {
                                    let _ = event_tx.send(StreamEvent::Status {
                                        text: "Watching stream...".to_string(),
                                        active: true,
                                    }).await;
                                }
                            }
                            11 => {
                                if let Some(arr) = d.get("user_ids").and_then(Value::as_array) {
                                    let ids: Vec<u64> = arr.iter()
                                        .filter_map(Value::as_str)
                                        .filter_map(|s| s.parse().ok())
                                        .collect();
                                    dave.add_users(&ids);
                                }
                            }
                            12 => {
                                if !params.is_broadcast {
                                    if let Some(uid) = d.get("user_id").and_then(Value::as_str).and_then(|s| s.parse::<u64>().ok()) {
                                        if uid != 0 {
                                            stream_owner_u64 = uid;
                                        }
                                    }
                                    if let Some(streams) = d.get("streams").and_then(Value::as_array) {
                                        if let Some(vs) = streams.first().and_then(|s| s.get("ssrc")).and_then(Value::as_u64) {
                                            remote_video_ssrc = vs as u32;
                                            if let (Some(sock), Some(addr), Some(mode), Some(key)) = (&udp_sock, remote_addr, aead_mode, &secret_key) {
                                                let pli = build_rtcp_pli(audio_ssrc, remote_video_ssrc);
                                                nonce_counter = nonce_counter.wrapping_add(1);
                                                if let Ok(enc) = encrypt_rtp_packet(mode, key, &pli[..8], &pli[8..], nonce_counter) {
                                                    let _ = sock.send_to(&enc, addr).await;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            13 => {
                                if let Some(uid) = d.get("user_id").and_then(Value::as_str).and_then(|s| s.parse::<u64>().ok()) {
                                    dave.remove_user(uid);
                                }
                            }
                            21 => {
                                let tid = d.get("transition_id").and_then(Value::as_u64).unwrap_or(0) as u16;
                                let ver = d.get("protocol_version").and_then(Value::as_u64).unwrap_or(0) as u16;
                                if dave.handle_prepare_transition(tid, ver) {
                                    let r = json!({ "op": 23, "d": { "transition_id": tid } });
                                    let _ = sink.send(WsMsg::Text(r.to_string().into())).await;
                                }
                            }
                            22 => {
                                let tid = d.get("transition_id").and_then(Value::as_u64).unwrap_or(0) as u16;
                                if dave.handle_execute_transition(tid) {
                                    force_keyframe.store(true, Ordering::Release);
                                }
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
                        warn!("Stream WS closed: {cf:?}");
                        break;
                    }
                    Err(e) => {
                        warn!("Stream WS error: {e}");
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    stop_capture.store(true, Ordering::Release);
    let _ = sink.close().await;
    Ok(())
}

fn spawn_capture_thread(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    stop: Arc<AtomicBool>,
    force_keyframe: Arc<AtomicBool>,
    enc_tx: mpsc::Sender<Vec<u8>>,
    event_tx: mpsc::Sender<StreamEvent>,
) {
    std::thread::spawn(move || {
        #[cfg(windows)]
        {
            let mut cap = match crate::capture_win::DxgiCapture::open_primary() {
                Ok(c) => c,
                Err(e) => {
                    let _ = event_tx.try_send(StreamEvent::Error(e));
                    return;
                }
            };
            let mut encoder = match crate::codec_win::MfH264Encoder::new(width, height, fps, bitrate_kbps) {
                Ok(enc) => enc,
                Err(e) => {
                    let _ = event_tx.try_send(StreamEvent::Backend(EncoderBackend::Unavailable(e.clone())));
                    let _ = event_tx.try_send(StreamEvent::Error(e));
                    return;
                }
            };
            info!("Capture loop started: {}", encoder.backend().badge());
            let _ = event_tx.try_send(StreamEvent::Backend(encoder.backend().clone()));

            let frame_period = Duration::from_millis((1000 / fps.max(1)) as u64);
            let mut last_nv12: Option<Vec<u8>> = None;
            let mut last_emit = Instant::now();
            let mut hw_failed_fallback = false;

            while !stop.load(Ordering::Acquire) {
                let t0 = Instant::now();
                let need_kf = force_keyframe.swap(false, Ordering::AcqRel);
                if need_kf {
                    encoder.request_keyframe();
                }

                let new_nv12 = match cap.acquire_frame(frame_period.as_millis() as u32) {
                    Ok(Some(bgra)) => {
                        let nv12 = bgra_to_nv12_scaled(&bgra.bgra, bgra.width, bgra.height, width, height);
                        last_nv12 = Some(nv12.clone());
                        Some(nv12)
                    }
                    Ok(None) => {
                        // Static desktop: re-encode cached frame on keyframe request or every 500 ms.
                        if need_kf || last_emit.elapsed() >= Duration::from_millis(500) {
                            last_nv12.clone()
                        } else {
                            None
                        }
                    }
                    Err(e) => {
                        warn!("DXGI capture stopped: {e}");
                        let _ = event_tx.try_send(StreamEvent::Error(e));
                        break;
                    }
                };

                if let Some(nv12) = new_nv12 {
                    match encoder.encode_nv12(&nv12) {
                        Ok(Some(au)) => {
                            last_emit = Instant::now();
                            let _ = enc_tx.try_send(au);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            if encoder.is_hardware() && !hw_failed_fallback {
                                warn!("HW encoder error ({e}); falling back to SW H.264 MFT");
                                hw_failed_fallback = true;
                                match crate::codec_win::MfH264Encoder::new_software_fallback(
                                    width,
                                    height,
                                    fps,
                                    bitrate_kbps,
                                ) {
                                    Ok(sw) => {
                                        encoder = sw;
                                        let _ = event_tx.try_send(StreamEvent::Backend(
                                            encoder.backend().clone(),
                                        ));
                                        continue;
                                    }
                                    Err(e2) => {
                                        let _ = event_tx.try_send(StreamEvent::Error(e2));
                                        break;
                                    }
                                }
                            } else {
                                warn!("Encoder stopped: {e}");
                                let _ = event_tx.try_send(StreamEvent::Error(e));
                                break;
                            }
                        }
                    }
                }

                let elapsed = t0.elapsed();
                if elapsed < frame_period {
                    std::thread::sleep(frame_period - elapsed);
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (width, height, fps, bitrate_kbps, stop, force_keyframe, enc_tx, event_tx);
        }
    });
}
