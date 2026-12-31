use crate::models::{
    Channel, ChannelKind, ConnectionStatus, CustomEmoji, Guild, LiveStreamInfo, Message,
    ReadySnapshot, UserProfile, UserSelf, VoicePeer, sort_dm_channels_desc,
};
use crate::rest::{parse_channel_value, parse_message_value, str_field};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tracing::{info, warn};

const GATEWAY_URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";

#[derive(Debug, Clone)]
pub enum GatewayCommand {
    UpdateVoiceState {
        guild_id: Option<String>,
        channel_id: Option<String>,
        self_mute: bool,
        self_deaf: bool,
    },
    StreamCreate {
        guild_id: Option<String>,
        channel_id: String,
    },
    StreamDelete {
        stream_key: String,
    },
    StreamWatch {
        stream_key: String,
    },
    StreamSetPaused {
        stream_key: String,
        paused: bool,
    },
    SubscribeGuild {
        guild_id: String,
    },
    CallConnect {
        channel_id: String,
    },
    RequestGuildMembers {
        guild_id: String,
        user_ids: Vec<String>,
    },
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum GatewayEvent {
    Status(ConnectionStatus),
    Ready(ReadySnapshot),
    VoiceStatesBulk {
        peers: Vec<VoicePeer>,
        streams: Vec<LiveStreamInfo>,
    },
    CallStateUpdate {
        channel_id: String,
        peers: Vec<VoicePeer>,
    },
    CallDelete {
        channel_id: String,
    },
    ProfilesResolved(Vec<UserProfile>),
    MessageCreate(Message),
    MessageUpdate(Message),
    MessageDelete {
        channel_id: String,
        message_id: String,
    },
    VoiceStateUpdate {
        peer: VoicePeer,
        session_id: String,
        is_self: bool,
    },
    VoiceServerUpdate {
        guild_id: String,
        channel_id: String,
        token: String,
        endpoint: String,
    },
    StreamCreate {
        stream_key: String,
        rtc_server_id: String,
        region: String,
    },
    StreamServerUpdate {
        stream_key: String,
        token: String,
        endpoint: String,
    },
    StreamDelete {
        stream_key: String,
    },
    Error(String),
}

#[derive(Clone)]
pub struct GatewayHandle {
    tx: mpsc::Sender<GatewayCommand>,
}

impl GatewayHandle {
    pub async fn send(&self, cmd: GatewayCommand) {
        let _ = self.tx.send(cmd).await;
    }

    pub fn try_send(&self, cmd: GatewayCommand) {
        let _ = self.tx.try_send(cmd);
    }
}

pub fn spawn_gateway(
    token: String,
    user_agent: String,
    event_tx: mpsc::Sender<GatewayEvent>,
) -> GatewayHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel(64);
    tokio::spawn(async move {
        run_gateway_loop(token, user_agent, cmd_rx, event_tx).await;
    });
    GatewayHandle { tx: cmd_tx }
}

async fn run_gateway_loop(
    token: String,
    _user_agent: String,
    mut cmd_rx: mpsc::Receiver<GatewayCommand>,
    event_tx: mpsc::Sender<GatewayEvent>,
) {
    let mut session_id = String::new();
    let mut resume_url = String::new();
    let mut last_seq: Option<u64> = None;
    let mut self_user_id = String::new();
    let mut profiles: HashMap<String, UserProfile> = HashMap::new();
    let mut backoff_s = 2u64;

    loop {
        let url = if !session_id.is_empty() && !resume_url.is_empty() {
            let _ = event_tx
                .send(GatewayEvent::Status(ConnectionStatus::Reconnecting))
                .await;
            format!("{resume_url}/?v=10&encoding=json")
        } else {
            let _ = event_tx
                .send(GatewayEvent::Status(ConnectionStatus::Connecting))
                .await;
            GATEWAY_URL.to_string()
        };

        let conn = tokio_tungstenite::connect_async(&url).await;
        let (ws, _) = match conn {
            Ok(pair) => pair,
            Err(e) => {
                warn!("Gateway connect failed: {e}");
                let _ = event_tx
                    .send(GatewayEvent::Status(ConnectionStatus::Disconnected))
                    .await;
                let _ = event_tx
                    .send(GatewayEvent::Error(format!("Gateway connect failed: {e}")))
                    .await;
                tokio::time::sleep(Duration::from_secs(backoff_s)).await;
                backoff_s = (backoff_s * 2).min(30);
                continue;
            }
        };

        info!("Connected to Discord Gateway v10");
        let _ = event_tx
            .send(GatewayEvent::Status(ConnectionStatus::Connected))
            .await;
        backoff_s = 2;

        let (mut sink, mut stream) = ws.split();
        let mut hb_interval = tokio::time::interval(Duration::from_secs(41));
        hb_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut hb_ready = false;
        let mut should_resume = !session_id.is_empty() && last_seq.is_some();
        let mut shutdown = false;

        loop {
            tokio::select! {
                _ = hb_interval.tick(), if hb_ready => {
                    let hb = json!({ "op": 1, "d": last_seq });
                    if sink.send(WsMsg::Text(hb.to_string().into())).await.is_err() {
                        break;
                    }
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(GatewayCommand::Shutdown) | None => {
                            shutdown = true;
                            break;
                        }
                        Some(other) => {
                            if let Some(payload) = encode_command(other) {
                                if sink.send(WsMsg::Text(payload.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
                incoming = stream.next() => {
                    let Some(frame) = incoming else {
                        break;
                    };
                    let text = match frame {
                        Ok(WsMsg::Text(t)) => t.to_string(),
                        Ok(WsMsg::Ping(p)) => {
                            let _ = sink.send(WsMsg::Pong(p)).await;
                            continue;
                        }
                        Ok(WsMsg::Close(cf)) => {
                            warn!("Gateway closed: {cf:?}");
                            if let Some(f) = cf {
                                let code = u16::from(f.code);
                                if code == 4004 || code == 4010 || code == 4011 || code == 4013 || code == 4014 {
                                    let _ = event_tx.send(GatewayEvent::Error(format!("Gateway fatal close {code}"))).await;
                                    shutdown = true;
                                }
                            }
                            break;
                        }
                        Err(e) => {
                            warn!("Gateway WS error: {e}");
                            break;
                        }
                        _ => continue,
                    };

                    let v: Value = match serde_json::from_str(&text) {
                        Ok(val) => val,
                        Err(_) => continue,
                    };
                    if let Some(s) = v.get("s").and_then(Value::as_u64) {
                        last_seq = Some(s);
                    }
                    let op = v.get("op").and_then(Value::as_u64).unwrap_or(99);
                    let d = v.get("d").unwrap_or(&Value::Null);
                    let t = v.get("t").and_then(Value::as_str).unwrap_or("");

                    match op {
                        10 => {
                            let interval_ms = d.get("heartbeat_interval").and_then(Value::as_u64).unwrap_or(41250);
                            hb_interval = tokio::time::interval(Duration::from_millis(interval_ms));
                            hb_interval.reset();
                            hb_ready = true;
                            if should_resume {
                                should_resume = false;
                                let res = json!({
                                    "op": 6,
                                    "d": {
                                        "token": token,
                                        "session_id": session_id,
                                        "seq": last_seq
                                    }
                                });
                                let _ = sink.send(WsMsg::Text(res.to_string().into())).await;
                            } else {
                                let ident = json!({
                                    "op": 2,
                                    "d": {
                                        "token": token,
                                        "capabilities": 30717,
                                        "properties": {
                                            "os": "Windows",
                                            "browser": "Chrome",
                                            "device": ""
                                        },
                                        "presence": {
                                            "status": "online",
                                            "since": 0,
                                            "activities": [],
                                            "afk": false
                                        },
                                        "compress": false
                                    }
                                });
                                let _ = sink.send(WsMsg::Text(ident.to_string().into())).await;
                            }
                        }
                        1 => {
                            let hb = json!({ "op": 1, "d": last_seq });
                            let _ = sink.send(WsMsg::Text(hb.to_string().into())).await;
                        }
                        7 => {
                            info!("Gateway requested reconnect (OP 7)");
                            break;
                        }
                        9 => {
                            let resumable = d.as_bool().unwrap_or(false);
                            if !resumable {
                                session_id.clear();
                                resume_url.clear();
                                last_seq = None;
                            }
                            break;
                        }
                        0 => {
                            let mut outbox = Vec::new();
                            handle_dispatch(
                                t,
                                d,
                                &mut self_user_id,
                                &mut session_id,
                                &mut resume_url,
                                &mut profiles,
                                &event_tx,
                                &mut outbox,
                            )
                            .await;
                            let mut send_failed = false;
                            for payload in outbox {
                                if sink.send(WsMsg::Text(payload.to_string().into())).await.is_err() {
                                    send_failed = true;
                                    break;
                                }
                            }
                            if send_failed {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        if shutdown {
            let _ = sink.close().await;
            let _ = event_tx
                .send(GatewayEvent::Status(ConnectionStatus::Disconnected))
                .await;
            break;
        }
        let _ = event_tx
            .send(GatewayEvent::Status(ConnectionStatus::Reconnecting))
            .await;
        tokio::time::sleep(Duration::from_secs(backoff_s)).await;
        backoff_s = (backoff_s * 2).min(30);
    }
}

fn encode_command(cmd: GatewayCommand) -> Option<Value> {
    match cmd {
        GatewayCommand::UpdateVoiceState {
            guild_id,
            channel_id,
            self_mute,
            self_deaf,
        } => Some(json!({
            "op": 4,
            "d": {
                "guild_id": guild_id,
                "channel_id": channel_id,
                "self_mute": self_mute,
                "self_deaf": self_deaf
            }
        })),
        GatewayCommand::StreamCreate {
            guild_id,
            channel_id,
        } => {
            let typ = if guild_id.is_some() { "guild" } else { "call" };
            Some(json!({
                "op": 18,
                "d": {
                    "type": typ,
                    "guild_id": guild_id,
                    "channel_id": channel_id,
                    "preferred_region": Value::Null
                }
            }))
        }
        GatewayCommand::StreamDelete { stream_key } => Some(json!({
            "op": 19,
            "d": { "stream_key": stream_key }
        })),
        GatewayCommand::StreamWatch { stream_key } => Some(json!({
            "op": 20,
            "d": { "stream_key": stream_key }
        })),
        GatewayCommand::StreamSetPaused { stream_key, paused } => Some(json!({
            "op": 22,
            "d": { "stream_key": stream_key, "paused": paused }
        })),
        GatewayCommand::SubscribeGuild { guild_id } => Some(json!({
            "op": 14,
            "d": {
                "guild_id": guild_id,
                "typing": true,
                "activities": true,
                "threads": false
            }
        })),
        GatewayCommand::CallConnect { channel_id } => Some(json!({
            "op": 13,
            "d": {
                "channel_id": channel_id
            }
        })),
        GatewayCommand::RequestGuildMembers { guild_id, user_ids } => {
            if guild_id.is_empty() || user_ids.is_empty() {
                None
            } else {
                Some(json!({
                    "op": 8,
                    "d": {
                        "guild_id": guild_id,
                        "user_ids": user_ids,
                        "presences": false
                    }
                }))
            }
        }
        GatewayCommand::Shutdown => None,
    }
}

fn enqueue_missing_member_requests(
    missing_by_guild: HashMap<String, Vec<String>>,
    outbox: &mut Vec<Value>,
) {
    for (gid, mut ids) in missing_by_guild {
        if gid.is_empty() || ids.is_empty() {
            continue;
        }
        ids.sort();
        ids.dedup();
        for chunk in ids.chunks(100) {
            outbox.push(json!({
                "op": 8,
                "d": {
                    "guild_id": gid,
                    "user_ids": chunk,
                    "presences": false
                }
            }));
        }
    }
}

async fn handle_dispatch(
    t: &str,
    d: &Value,
    self_user_id: &mut String,
    session_id: &mut String,
    resume_url: &mut String,
    profiles: &mut HashMap<String, UserProfile>,
    event_tx: &mpsc::Sender<GatewayEvent>,
    outbox: &mut Vec<Value>,
) {
    match t {
        "READY" => {
            // Incremental extraction: copy only the fields Potacord keeps, then drop the giant JSON immediately.
            let snap = extract_ready_snapshot(d);
            *self_user_id = snap.user.id.clone();
            *session_id = snap.session_id.clone();
            *resume_url = snap.resume_gateway_url.clone();
            profiles.clear();
            for (k, v) in &snap.profiles {
                profiles.insert(k.clone(), v.clone());
            }
            let mut missing_by_guild: HashMap<String, Vec<String>> = HashMap::new();
            for peer in snap.voice_states.values() {
                if !peer.guild_id.is_empty() && !profiles.contains_key(&peer.user_id) {
                    missing_by_guild
                        .entry(peer.guild_id.clone())
                        .or_default()
                        .push(peer.user_id.clone());
                }
            }
            enqueue_missing_member_requests(missing_by_guild, outbox);
            info!(
                "READY: user={} guilds={} dms={} profiles={} voice_peers={}",
                snap.user.username,
                snap.guilds.len(),
                snap.dms.len(),
                snap.profiles.len(),
                snap.voice_states.len()
            );
            let _ = event_tx.send(GatewayEvent::Ready(snap)).await;
        }
        "READY_SUPPLEMENTAL" => {
            let (peers, streams, missing_by_guild) =
                extract_ready_supplemental(d, self_user_id, profiles);
            info!(
                "READY_SUPPLEMENTAL: voice_peers={} streams={} missing_guilds={}",
                peers.len(),
                streams.len(),
                missing_by_guild.len()
            );
            enqueue_missing_member_requests(missing_by_guild, outbox);
            if !peers.is_empty() || !streams.is_empty() {
                let _ = event_tx
                    .send(GatewayEvent::VoiceStatesBulk { peers, streams })
                    .await;
            }
        }
        "GUILD_CREATE" => {
            let gid = str_field(d, "id");
            if let Some(members) = d.get("members").and_then(Value::as_array) {
                for m in members {
                    if let Some(p) = parse_member_profile(m) {
                        profiles.insert(p.id.clone(), p);
                    }
                }
            }
            let mut peers = Vec::new();
            let mut streams = Vec::new();
            let mut missing = Vec::new();
            if let Some(vs_arr) = d.get("voice_states").and_then(Value::as_array) {
                for vs in vs_arr {
                    if let Some((peer, stream_opt)) =
                        parse_voice_state_entry(vs, &gid, self_user_id, profiles)
                    {
                        if !profiles.contains_key(&peer.user_id) {
                            missing.push(peer.user_id.clone());
                        }
                        peers.push(peer);
                        if let Some(st) = stream_opt {
                            streams.push(st);
                        }
                    }
                }
            }
            if !missing.is_empty() && !gid.is_empty() {
                let mut map = HashMap::new();
                map.insert(gid, missing);
                enqueue_missing_member_requests(map, outbox);
            }
            if !peers.is_empty() || !streams.is_empty() {
                let _ = event_tx
                    .send(GatewayEvent::VoiceStatesBulk { peers, streams })
                    .await;
            }
        }
        "GUILD_MEMBERS_CHUNK" => {
            let resolved = parse_guild_members_chunk(d);
            for p in &resolved {
                profiles.insert(p.id.clone(), p.clone());
            }
            if !resolved.is_empty() {
                let _ = event_tx
                    .send(GatewayEvent::ProfilesResolved(resolved))
                    .await;
            }
        }
        "MESSAGE_CREATE" => {
            let msg = parse_message_value(d, "");
            let _ = event_tx.send(GatewayEvent::MessageCreate(msg)).await;
        }
        "MESSAGE_UPDATE" => {
            let msg = parse_message_value(d, "");
            if !msg.channel_id.is_empty() && !msg.id.is_empty() {
                let _ = event_tx.send(GatewayEvent::MessageUpdate(msg)).await;
            }
        }
        "MESSAGE_DELETE" => {
            let channel_id = str_field(d, "channel_id");
            let message_id = str_field(d, "id");
            if !channel_id.is_empty() && !message_id.is_empty() {
                let _ = event_tx
                    .send(GatewayEvent::MessageDelete {
                        channel_id,
                        message_id,
                    })
                    .await;
            }
        }
        "VOICE_STATE_UPDATE" => {
            let uid = str_field(d, "user_id");
            let cid = str_field(d, "channel_id");
            let gid = str_field(d, "guild_id");
            let sid = str_field(d, "session_id");
            if let Some(member) = d.get("member") {
                if let Some(p) = parse_member_profile(member) {
                    profiles.insert(p.id.clone(), p);
                }
            }
            let prof = profiles.get(&uid);
            let display_name = prof
                .map(|p| p.best_name().to_string())
                .unwrap_or_else(|| uid.clone());
            let avatar_url = prof.and_then(|p| p.avatar_url(128)).unwrap_or_default();
            if !cid.is_empty() && !gid.is_empty() && !uid.is_empty() && !profiles.contains_key(&uid) {
                let mut map = HashMap::new();
                map.insert(gid.clone(), vec![uid.clone()]);
                enqueue_missing_member_requests(map, outbox);
            }
            let is_self = !self_user_id.is_empty() && uid == *self_user_id;
            let self_mute = d.get("self_mute").and_then(Value::as_bool).unwrap_or(false)
                || d.get("mute").and_then(Value::as_bool).unwrap_or(false);
            let self_deaf = d.get("self_deaf").and_then(Value::as_bool).unwrap_or(false)
                || d.get("deaf").and_then(Value::as_bool).unwrap_or(false);
            let self_stream = d
                .get("self_stream")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let peer = VoicePeer {
                user_id: uid,
                display_name,
                avatar_url,
                channel_id: cid,
                guild_id: gid,
                self_mute,
                self_deaf,
                self_stream,
                ..Default::default()
            };
            let _ = event_tx
                .send(GatewayEvent::VoiceStateUpdate {
                    peer,
                    session_id: sid,
                    is_self,
                })
                .await;
        }
        "VOICE_SERVER_UPDATE" => {
            let gid = str_field(d, "guild_id");
            let cid = str_field(d, "channel_id");
            let token = str_field(d, "token");
            let endpoint = str_field(d, "endpoint");
            if !token.is_empty() && !endpoint.is_empty() {
                let _ = event_tx
                    .send(GatewayEvent::VoiceServerUpdate {
                        guild_id: gid,
                        channel_id: cid,
                        token,
                        endpoint,
                    })
                    .await;
            }
        }
        "STREAM_CREATE" => {
            let stream_key = str_field(d, "stream_key");
            let rtc_server_id = str_field(d, "rtc_server_id");
            let region = str_field(d, "region");
            if !stream_key.is_empty() {
                let _ = event_tx
                    .send(GatewayEvent::StreamCreate {
                        stream_key,
                        rtc_server_id,
                        region,
                    })
                    .await;
            }
        }
        "STREAM_SERVER_UPDATE" => {
            let stream_key = str_field(d, "stream_key");
            let token = str_field(d, "token");
            let endpoint = str_field(d, "endpoint");
            if !stream_key.is_empty() && !token.is_empty() && !endpoint.is_empty() {
                let _ = event_tx
                    .send(GatewayEvent::StreamServerUpdate {
                        stream_key,
                        token,
                        endpoint,
                    })
                    .await;
            }
        }
        "STREAM_DELETE" => {
            let stream_key = str_field(d, "stream_key");
            if !stream_key.is_empty() {
                let _ = event_tx
                    .send(GatewayEvent::StreamDelete { stream_key })
                    .await;
            }
        }
        "CALL_CREATE" | "CALL_UPDATE" => {
            let (cid, peers, self_vs) = parse_call_voice_states(d, self_user_id, profiles);
            if !cid.is_empty() {
                let _ = event_tx
                    .send(GatewayEvent::CallStateUpdate {
                        channel_id: cid,
                        peers,
                    })
                    .await;
            }
            if let Some((peer, sid)) = self_vs {
                let _ = event_tx
                    .send(GatewayEvent::VoiceStateUpdate {
                        peer,
                        session_id: sid,
                        is_self: true,
                    })
                    .await;
            }
        }
        "CALL_DELETE" => {
            let cid = str_field(d, "channel_id");
            if !cid.is_empty() {
                let _ = event_tx
                    .send(GatewayEvent::CallDelete { channel_id: cid })
                    .await;
            }
        }
        _ => {}
    }
}

fn parse_profile(u: &Value) -> UserProfile {
    UserProfile {
        id: str_field(u, "id"),
        username: str_field(u, "username"),
        display_name: str_field(u, "global_name"),
        avatar: str_field(u, "avatar"),
    }
}

fn parse_member_profile(member: &Value) -> Option<UserProfile> {
    let user = member.get("user")?;
    let mut p = parse_profile(user);
    if p.id.is_empty() {
        return None;
    }
    let nick = str_field(member, "nick");
    if !nick.is_empty() {
        p.display_name = nick;
    }
    Some(p)
}

fn parse_voice_state_entry(
    vs: &Value,
    guild_id: &str,
    self_user_id: &str,
    profiles: &HashMap<String, UserProfile>,
) -> Option<(VoicePeer, Option<LiveStreamInfo>)> {
    let uid = str_field(vs, "user_id");
    let cid = str_field(vs, "channel_id");
    if uid.is_empty() || cid.is_empty() {
        return None;
    }
    let prof = profiles.get(&uid);
    let display_name = prof
        .map(|p| p.best_name().to_string())
        .unwrap_or_else(|| uid.clone());
    let avatar_url = prof.and_then(|p| p.avatar_url(128)).unwrap_or_default();
    let self_mute = vs.get("self_mute").and_then(Value::as_bool).unwrap_or(false)
        || vs.get("mute").and_then(Value::as_bool).unwrap_or(false);
    let self_deaf = vs.get("self_deaf").and_then(Value::as_bool).unwrap_or(false)
        || vs.get("deaf").and_then(Value::as_bool).unwrap_or(false);
    let self_stream = vs
        .get("self_stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let peer = VoicePeer {
        user_id: uid.clone(),
        display_name: display_name.clone(),
        avatar_url,
        channel_id: cid.clone(),
        guild_id: guild_id.to_string(),
        self_mute,
        self_deaf,
        self_stream,
        ..Default::default()
    };
    let stream = if self_stream {
        Some(LiveStreamInfo {
            stream_key: LiveStreamInfo::build_stream_key(guild_id, &cid, &uid),
            guild_id: guild_id.to_string(),
            channel_id: cid,
            owner_user_id: uid.clone(),
            owner_name: display_name,
            viewer_count: 0,
            is_self: !self_user_id.is_empty() && uid == self_user_id,
        })
    } else {
        None
    };
    Some((peer, stream))
}

pub fn extract_ready_supplemental(
    d: &Value,
    self_user_id: &str,
    profiles: &mut HashMap<String, UserProfile>,
) -> (Vec<VoicePeer>, Vec<LiveStreamInfo>, HashMap<String, Vec<String>>) {
    let mut peers = Vec::new();
    let mut streams = Vec::new();
    let mut missing_by_guild: HashMap<String, Vec<String>> = HashMap::new();

    if let Some(merged_guilds) = d.get("merged_members").and_then(Value::as_array) {
        for mg in merged_guilds {
            if let Some(arr) = mg.as_array() {
                for m in arr {
                    let uid = str_field(m, "user_id");
                    let nick = str_field(m, "nick");
                    if !uid.is_empty() && !nick.is_empty() {
                        profiles
                            .entry(uid.clone())
                            .and_modify(|p| {
                                if p.display_name.is_empty() {
                                    p.display_name = nick.clone();
                                }
                            })
                            .or_insert_with(|| UserProfile {
                                id: uid,
                                username: String::new(),
                                display_name: nick,
                                avatar: String::new(),
                            });
                    }
                }
            }
        }
    }

    if let Some(guilds) = d.get("guilds").and_then(Value::as_array) {
        for g in guilds {
            let gid = str_field(g, "id");
            if let Some(vs_arr) = g.get("voice_states").and_then(Value::as_array) {
                for vs in vs_arr {
                    if let Some((peer, stream_opt)) =
                        parse_voice_state_entry(vs, &gid, self_user_id, profiles)
                    {
                        if !gid.is_empty() && !profiles.contains_key(&peer.user_id) {
                            missing_by_guild
                                .entry(gid.clone())
                                .or_default()
                                .push(peer.user_id.clone());
                        }
                        peers.push(peer);
                        if let Some(st) = stream_opt {
                            streams.push(st);
                        }
                    }
                }
            }
        }
    }

    (peers, streams, missing_by_guild)
}

pub fn parse_guild_members_chunk(d: &Value) -> Vec<UserProfile> {
    let mut out = Vec::new();
    if let Some(members) = d.get("members").and_then(Value::as_array) {
        for m in members {
            if let Some(p) = parse_member_profile(m) {
                out.push(p);
            }
        }
    }
    out
}

pub fn parse_call_voice_states(
    d: &Value,
    self_user_id: &str,
    profiles: &HashMap<String, UserProfile>,
) -> (String, Vec<VoicePeer>, Option<(VoicePeer, String)>) {
    let cid = str_field(d, "channel_id");
    let mut peers = Vec::new();
    let mut self_vs = None;
    if let Some(vs_arr) = d.get("voice_states").and_then(Value::as_array) {
        for vs in vs_arr {
            let uid = str_field(vs, "user_id");
            let sid = str_field(vs, "session_id");
            if uid.is_empty() {
                continue;
            }
            let prof = profiles.get(&uid);
            let peer = VoicePeer {
                user_id: uid.clone(),
                display_name: prof
                    .map(|p| p.best_name().to_string())
                    .unwrap_or_else(|| uid.clone()),
                avatar_url: prof.and_then(|p| p.avatar_url(128)).unwrap_or_default(),
                channel_id: cid.clone(),
                guild_id: String::new(),
                self_mute: vs.get("self_mute").and_then(Value::as_bool).unwrap_or(false)
                    || vs.get("mute").and_then(Value::as_bool).unwrap_or(false),
                self_deaf: vs.get("self_deaf").and_then(Value::as_bool).unwrap_or(false)
                    || vs.get("deaf").and_then(Value::as_bool).unwrap_or(false),
                self_stream: vs
                    .get("self_stream")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                ..Default::default()
            };
            if !self_user_id.is_empty() && uid == self_user_id && !sid.is_empty() {
                self_vs = Some((peer.clone(), sid));
            }
            peers.push(peer);
        }
    }
    (cid, peers, self_vs)
}

pub fn extract_ready_snapshot(d: &Value) -> ReadySnapshot {
    let mut snap = ReadySnapshot::default();
    if let Some(u) = d.get("user") {
        snap.user = UserSelf {
            id: str_field(u, "id"),
            username: str_field(u, "username"),
            global_name: str_field(u, "global_name"),
            avatar: str_field(u, "avatar"),
        };
    }
    snap.session_id = str_field(d, "session_id");
    snap.resume_gateway_url = str_field(d, "resume_gateway_url");

    if let Some(users) = d.get("users").and_then(Value::as_array) {
        for u in users {
            let p = parse_profile(u);
            if !p.id.is_empty() {
                snap.profiles.insert(p.id.clone(), p);
            }
        }
    }

    if let Some(pcs) = d.get("private_channels").and_then(Value::as_array) {
        for pc in pcs {
            let kind =
                ChannelKind::from_discord_type(pc.get("type").and_then(Value::as_u64).unwrap_or(1));
            let mut name = str_field(pc, "name");
            let mut avatar_url = String::new();
            let mut rcount = 0usize;
            if let Some(rec_ids) = pc.get("recipient_ids").and_then(Value::as_array) {
                rcount = rec_ids.len();
                if name.is_empty() {
                    let names: Vec<String> = rec_ids
                        .iter()
                        .filter_map(Value::as_str)
                        .filter_map(|id| snap.profiles.get(id).map(|p| p.best_name().to_string()))
                        .collect();
                    name = if names.is_empty() {
                        "DM".to_string()
                    } else {
                        names.join(", ")
                    };
                }
                if let Some(first_id) = rec_ids.first().and_then(Value::as_str) {
                    if let Some(p) = snap.profiles.get(first_id) {
                        avatar_url = p.avatar_url(64).unwrap_or_default();
                    }
                }
            }
            if name.is_empty() {
                name = "Group DM".to_string();
            }
            snap.dms.push(Channel {
                id: str_field(pc, "id"),
                guild_id: String::new(),
                parent_id: String::new(),
                name,
                kind,
                position: 0,
                last_message_id: str_field(pc, "last_message_id"),
                recipient_avatar_url: avatar_url,
                recipient_count: rcount,
            });
        }
        sort_dm_channels_desc(&mut snap.dms);
    }

    if let Some(guilds) = d.get("guilds").and_then(Value::as_array) {
        for g in guilds {
            let gid = str_field(g, "id");
            let props = g.get("properties").unwrap_or(g);
            let mut channels = Vec::new();
            if let Some(ch_arr) = g.get("channels").and_then(Value::as_array) {
                for ch in ch_arr {
                    channels.push(parse_channel_value(ch, &gid));
                }
                channels.sort_by_key(|c| c.position);
            }
            if let Some(members) = g.get("members").and_then(Value::as_array) {
                for m in members {
                    if let Some(p) = parse_member_profile(m) {
                        snap.profiles.insert(p.id.clone(), p);
                    }
                }
            }
            if let Some(vs_arr) = g.get("voice_states").and_then(Value::as_array) {
                for vs in vs_arr {
                    if let Some((peer, stream_opt)) =
                        parse_voice_state_entry(vs, &gid, &snap.user.id, &snap.profiles)
                    {
                        snap.voice_states.insert(peer.user_id.clone(), peer);
                        if let Some(st) = stream_opt {
                            snap.streams.push(st);
                        }
                    }
                }
            }
            let mut emojis = Vec::new();
            if let Some(em_arr) = g.get("emojis").and_then(Value::as_array) {
                for em in em_arr.iter().take(200) {
                    let eid = str_field(em, "id");
                    let ename = str_field(em, "name");
                    if !eid.is_empty() && !ename.is_empty() {
                        emojis.push(CustomEmoji {
                            id: eid,
                            name: ename,
                            animated: em.get("animated").and_then(Value::as_bool).unwrap_or(false),
                        });
                    }
                }
            }
            snap.guilds.push(Guild {
                id: gid,
                name: str_field(props, "name"),
                icon: str_field(props, "icon"),
                channels,
                emojis,
            });
        }
    }

    snap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_extraction_keeps_group_dm_and_streams() {
        let raw = json!({
            "user": { "id": "100", "username": "sedsu", "global_name": "Sedsu" },
            "session_id": "abc",
            "resume_gateway_url": "wss://resume.example",
            "users": [
                { "id": "200", "username": "friend", "global_name": "Friend", "avatar": "av2" }
            ],
            "private_channels": [
                { "id": "10", "type": 1, "recipient_ids": ["200"], "last_message_id": null },
                { "id": "20", "type": 3, "name": "Squad", "recipient_ids": ["200"], "last_message_id": "99999" }
            ],
            "guilds": [
                {
                    "id": "500",
                    "properties": { "name": "Test Guild", "icon": "ic" },
                    "channels": [
                        { "id": "501", "type": 2, "name": "Voice", "position": 1 },
                        { "id": "502", "type": 0, "name": "general", "position": 0 }
                    ],
                    "voice_states": [
                        { "user_id": "200", "channel_id": "501", "self_stream": true }
                    ],
                    "emojis": [{ "huge": "ignored" }]
                }
            ]
        });
        let snap = extract_ready_snapshot(&raw);
        assert_eq!(snap.user.id, "100");
        assert_eq!(snap.dms.len(), 2);
        assert_eq!(snap.dms[0].id, "20");
        assert_eq!(snap.dms[0].kind, ChannelKind::GroupDm);
        assert_eq!(snap.dms[1].id, "10");
        assert_eq!(snap.guilds[0].channels[0].name, "general");
        assert_eq!(snap.streams.len(), 1);
        assert_eq!(snap.streams[0].stream_key, "guild:500:501:200");
    }

    #[test]
    fn ready_supplemental_and_member_chunk_and_call_states() {
        let mut profiles = HashMap::new();
        profiles.insert(
            "200".to_string(),
            UserProfile {
                id: "200".to_string(),
                username: "friend".to_string(),
                display_name: "Friend".to_string(),
                avatar: "av2".to_string(),
            },
        );
        let supp = json!({
            "merged_members": [
                [{ "user_id": "300", "nick": "ServerNick" }]
            ],
            "guilds": [
                {
                    "id": "500",
                    "voice_states": [
                        { "user_id": "200", "channel_id": "501", "self_mute": true, "self_stream": true },
                        { "user_id": "300", "channel_id": "501", "deaf": true },
                        { "user_id": "400", "channel_id": "502" }
                    ]
                }
            ]
        });
        let (peers, streams, missing) = extract_ready_supplemental(&supp, "100", &mut profiles);
        assert_eq!(peers.len(), 3);
        assert_eq!(streams.len(), 1);
        assert_eq!(peers[0].display_name, "Friend");
        assert!(peers[0].self_mute);
        assert!(peers[0].self_stream);
        assert_eq!(peers[1].display_name, "ServerNick");
        assert!(peers[1].self_deaf);
        assert_eq!(missing.get("500").cloned(), Some(vec!["400".to_string()]));

        let chunk = json!({
            "guild_id": "500",
            "members": [
                {
                    "nick": "FourHundred",
                    "user": { "id": "400", "username": "u400", "global_name": "Global400", "avatar": "av4" }
                }
            ]
        });
        let resolved = parse_guild_members_chunk(&chunk);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].id, "400");
        assert_eq!(resolved[0].display_name, "FourHundred");
        assert_eq!(resolved[0].avatar, "av4");

        let call = json!({
            "channel_id": "999",
            "voice_states": [
                { "user_id": "200", "session_id": "s2", "self_mute": false },
                { "user_id": "100", "session_id": "s1", "self_deaf": true }
            ]
        });
        let (cid, cpeers, self_vs) = parse_call_voice_states(&call, "100", &profiles);
        assert_eq!(cid, "999");
        assert_eq!(cpeers.len(), 2);
        assert_eq!(cpeers[0].display_name, "Friend");
        assert!(self_vs.is_some());
        assert_eq!(self_vs.unwrap().1, "s1");
    }
}
