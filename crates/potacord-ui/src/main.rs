#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod theme;

use eframe::egui::{
    self, Align, Color32, ColorImage, CornerRadius, Frame, Layout, Margin, RichText, ScrollArea,
    Stroke, TextureHandle, TextureOptions, Vec2,
};
use lru::LruCache;
use potacord_core::gateway::spawn_gateway;
use potacord_core::{
    AppConfig, Channel, ChannelKind, ConnectionStatus, DirectLoginResult, DiscordRest,
    GatewayCommand, GatewayEvent, GatewayHandle, GoLivePreset, Guild, Language, LiveStreamInfo,
    Message, MetricsSampler, RuntimeMetrics, UiTheme, UserSelf, VoicePeer, VoiceStatus,
};
use potacord_video::{
    EncoderBackend, StreamConnectParams, StreamEvent, StreamHandle, spawn_stream_engine,
};
use potacord_voice::audio::{list_input_devices, list_output_devices};
use potacord_voice::engine::VoiceConnectParams;
use potacord_voice::{VoiceCommand, VoiceEvent, VoiceHandle, spawn_voice_engine};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::Arc;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedView {
    Dms,
    Guild(usize),
}

enum UiAsyncEvent {
    LoginResult(DirectLoginResult),
    MessagesLoaded {
        channel_id: String,
        messages: Vec<Message>,
    },
    GuildChannelsLoaded {
        guild_id: String,
        channels: Vec<Channel>,
    },
    DmsLoaded(Vec<Channel>),
    ImageLoaded {
        url: String,
        width: usize,
        height: usize,
        rgba: Vec<u8>,
    },
    StatusNotice {
        text: String,
        is_error: bool,
    },
}

struct PendingVoiceServer {
    guild_id: String,
    channel_id: String,
    token: String,
    endpoint: String,
}

struct PendingStreamAuth {
    stream_key: String,
    rtc_server_id: String,
    token: String,
    endpoint: String,
    is_broadcast: bool,
}

struct PotacordApp {
    rt: Arc<Runtime>,
    rest: DiscordRest,
    cfg: AppConfig,

    // Event buses
    gw_tx: mpsc::Sender<GatewayEvent>,
    gw_rx: mpsc::Receiver<GatewayEvent>,
    gw: Option<GatewayHandle>,
    voice_tx: mpsc::Sender<VoiceEvent>,
    voice_rx: mpsc::Receiver<VoiceEvent>,
    voice: Option<VoiceHandle>,
    stream_tx: mpsc::Sender<StreamEvent>,
    stream_rx: mpsc::Receiver<StreamEvent>,
    stream: Option<StreamHandle>,
    ui_tx: mpsc::Sender<UiAsyncEvent>,
    ui_rx: mpsc::Receiver<UiAsyncEvent>,

    // Core Discord state
    gw_status: ConnectionStatus,
    voice_status: VoiceStatus,
    dave_enabled: bool,
    dave_active: bool,
    self_user: UserSelf,
    self_voice_session_id: String,
    guilds: Vec<Guild>,
    dms: Vec<Channel>,
    messages: HashMap<String, Vec<Message>>,
    voice_peers: HashMap<String, VoicePeer>,
    streams: Vec<LiveStreamInfo>,

    // Navigation & selection
    selected_view: SelectedView,
    active_channel_id: String,
    active_channel_name: String,
    active_guild_id: String,
    active_is_dm: bool,
    active_voice_channel_id: String,
    active_voice_guild_id: String,
    voice_stage_open: bool,

    // Audio / Stream UI controls
    mic_muted: bool,
    deafened: bool,
    self_speaking: bool,
    self_rms: f32,
    input_devices: Vec<String>,
    output_devices: Vec<String>,
    active_stream_key: String,
    watching_stream: bool,
    broadcasting_stream: bool,
    stream_status_text: String,
    encoder_backend: Option<EncoderBackend>,
    video_tex: Option<TextureHandle>,
    pending_voice_server: Option<PendingVoiceServer>,
    pending_stream: HashMap<String, PendingStreamAuth>,

    // Modals & forms
    show_login_modal: bool,
    show_settings_modal: bool,
    login_tab_token: bool,
    login_email: String,
    login_password: String,
    login_mfa_ticket: String,
    login_mfa_code: String,
    login_token_input: String,
    login_status: String,
    login_is_error: bool,
    login_busy: bool,
    composer_text: String,
    banner_text: String,
    banner_is_error: bool,

    // Bounded LRU texture cache (low RAM!)
    tex_cache: LruCache<String, TextureHandle>,
    tex_inflight: HashSet<String>,

    // Live RAM & CPU metrics
    metrics_sampler: MetricsSampler,
    metrics: RuntimeMetrics,
}

impl PotacordApp {
    fn new(rt: Arc<Runtime>) -> Self {
        let cfg = AppConfig::load();
        let rest = DiscordRest::new(cfg.desktop_user_agent.clone());
        let (gw_tx, gw_rx) = mpsc::channel(256);
        let (voice_tx, voice_rx) = mpsc::channel(128);
        let (stream_tx, stream_rx) = mpsc::channel(32);
        let (ui_tx, ui_rx) = mpsc::channel(128);

        let show_login_modal = cfg.token.trim().is_empty();
        let mic_muted = cfg.start_muted;

        let mut app = Self {
            rt,
            rest,
            cfg,
            gw_tx,
            gw_rx,
            gw: None,
            voice_tx,
            voice_rx,
            voice: None,
            stream_tx,
            stream_rx,
            stream: None,
            ui_tx,
            ui_rx,
            gw_status: ConnectionStatus::Disconnected,
            voice_status: VoiceStatus::Disconnected,
            dave_enabled: false,
            dave_active: false,
            self_user: UserSelf::default(),
            self_voice_session_id: String::new(),
            guilds: Vec::new(),
            dms: Vec::new(),
            messages: HashMap::new(),
            voice_peers: HashMap::new(),
            streams: Vec::new(),
            selected_view: SelectedView::Dms,
            active_channel_id: String::new(),
            active_channel_name: String::new(),
            active_guild_id: String::new(),
            active_is_dm: true,
            active_voice_channel_id: String::new(),
            active_voice_guild_id: String::new(),
            voice_stage_open: false,
            mic_muted,
            deafened: false,
            self_speaking: false,
            self_rms: 0.0,
            input_devices: list_input_devices(),
            output_devices: list_output_devices(),
            active_stream_key: String::new(),
            watching_stream: false,
            broadcasting_stream: false,
            stream_status_text: String::new(),
            encoder_backend: None,
            video_tex: None,
            pending_voice_server: None,
            pending_stream: HashMap::new(),
            show_login_modal,
            show_settings_modal: false,
            login_tab_token: false,
            login_email: String::new(),
            login_password: String::new(),
            login_mfa_ticket: String::new(),
            login_mfa_code: String::new(),
            login_token_input: String::new(),
            login_status: String::new(),
            login_is_error: false,
            login_busy: false,
            composer_text: String::new(),
            banner_text: String::new(),
            banner_is_error: false,
            tex_cache: LruCache::new(NonZeroUsize::new(96).unwrap()),
            tex_inflight: HashSet::new(),
            metrics_sampler: MetricsSampler::new(),
            metrics: RuntimeMetrics::default(),
        };

        if !app.cfg.token.trim().is_empty() {
            app.connect_gateway();
        }
        app
    }

    fn es(&self) -> bool {
        self.cfg.language == Language::Es
    }

    fn connect_gateway(&mut self) {
        if let Some(old) = self.gw.take() {
            old.try_send(GatewayCommand::Shutdown);
        }
        let token = self.cfg.token.trim().to_string();
        if token.is_empty() {
            return;
        }
        let _guard = self.rt.enter();
        self.gw = Some(spawn_gateway(
            token,
            self.cfg.desktop_user_agent.clone(),
            self.gw_tx.clone(),
        ));
    }

    fn apply_new_token(&mut self, token: String) {
        self.cfg.token = token.trim().to_string();
        let _ = self.cfg.save();
        self.show_login_modal = false;
        self.login_password.clear();
        self.login_mfa_ticket.clear();
        self.login_mfa_code.clear();
        self.login_status.clear();
        self.connect_gateway();
    }

    fn request_texture(&mut self, url: &str) {
        if url.is_empty() || self.tex_cache.contains(url) || self.tex_inflight.contains(url) {
            return;
        }
        self.tex_inflight.insert(url.to_string());
        let url_owned = url.to_string();
        let rest = self.rest.clone();
        let tx = self.ui_tx.clone();
        self.rt.spawn(async move {
            if let Ok(bytes) = rest.fetch_bytes(&url_owned, 2 * 1024 * 1024).await {
                if let Ok(img) = image::load_from_memory(&bytes) {
                    let thumb = if img.width() > 512 || img.height() > 512 {
                        img.thumbnail(512, 512)
                    } else {
                        img
                    };
                    let rgba = thumb.to_rgba8();
                    let (w, h) = rgba.dimensions();
                    let _ = tx
                        .send(UiAsyncEvent::ImageLoaded {
                            url: url_owned,
                            width: w as usize,
                            height: h as usize,
                            rgba: rgba.into_raw(),
                        })
                        .await;
                }
            }
        });
    }

    fn select_channel(&mut self, ch: &Channel) {
        if ch.kind.is_voice() {
            self.join_voice(&ch.guild_id, &ch.id, &ch.name);
            return;
        }
        self.active_channel_id = ch.id.clone();
        self.active_channel_name = ch.name.clone();
        self.active_guild_id = ch.guild_id.clone();
        self.active_is_dm = ch.kind.is_dm();
        self.voice_stage_open = false;

        let token = self.cfg.token.clone();
        let cid = ch.id.clone();
        let gid = ch.guild_id.clone();
        let rest = self.rest.clone();
        let tx = self.ui_tx.clone();
        self.rt.spawn(async move {
            if let Ok(msgs) = rest.fetch_messages(&token, &cid, &gid, 50).await {
                let _ = tx
                    .send(UiAsyncEvent::MessagesLoaded {
                        channel_id: cid,
                        messages: msgs,
                    })
                    .await;
            }
        });
    }

    fn send_current_message(&mut self) {
        let content = self.composer_text.trim().to_string();
        if content.is_empty() || self.active_channel_id.is_empty() {
            return;
        }
        self.composer_text.clear();
        let token = self.cfg.token.clone();
        let cid = self.active_channel_id.clone();
        let rest = self.rest.clone();
        let tx = self.ui_tx.clone();
        let es = self.es();
        self.rt.spawn(async move {
            if let Err(e) = rest.send_message(&token, &cid, &content).await {
                let _ = tx
                    .send(UiAsyncEvent::StatusNotice {
                        text: if es {
                            format!("Error enviando mensaje: {e}")
                        } else {
                            format!("Failed to send message: {e}")
                        },
                        is_error: true,
                    })
                    .await;
            }
        });
    }

    fn join_voice(&mut self, guild_id: &str, channel_id: &str, name: &str) {
        self.leave_voice();
        self.active_voice_guild_id = guild_id.to_string();
        self.active_voice_channel_id = channel_id.to_string();
        self.active_channel_name = name.to_string();
        self.voice_stage_open = true;
        self.voice_status = VoiceStatus::Signaling;
        self.pending_voice_server = None;

        if let Some(gw) = &self.gw {
            gw.try_send(GatewayCommand::UpdateVoiceState {
                guild_id: if guild_id.is_empty() {
                    None
                } else {
                    Some(guild_id.to_string())
                },
                channel_id: Some(channel_id.to_string()),
                self_mute: self.mic_muted,
                self_deaf: self.deafened,
            });
        }
        if guild_id.is_empty() {
            let token = self.cfg.token.clone();
            let cid = channel_id.to_string();
            let rest = self.rest.clone();
            self.rt.spawn(async move {
                let _ = rest.ring_dm_call(&token, &cid).await;
            });
        }
    }

    fn leave_voice(&mut self) {
        self.stop_stream();
        if let Some(v) = self.voice.take() {
            v.try_send(VoiceCommand::Disconnect);
        }
        if !self.active_voice_channel_id.is_empty() {
            if let Some(gw) = &self.gw {
                gw.try_send(GatewayCommand::UpdateVoiceState {
                    guild_id: if self.active_voice_guild_id.is_empty() {
                        None
                    } else {
                        Some(self.active_voice_guild_id.clone())
                    },
                    channel_id: None,
                    self_mute: false,
                    self_deaf: false,
                });
            }
        }
        self.active_voice_channel_id.clear();
        self.active_voice_guild_id.clear();
        self.voice_status = VoiceStatus::Disconnected;
        self.dave_enabled = false;
        self.dave_active = false;
        self.self_speaking = false;
        self.self_rms = 0.0;
        self.pending_voice_server = None;
    }

    fn try_start_voice_if_ready(&mut self) {
        if self.voice.is_some() || self.self_voice_session_id.is_empty() {
            return;
        }
        let Some(pvs) = self.pending_voice_server.take() else {
            return;
        };
        let server_id = if !pvs.guild_id.is_empty() {
            pvs.guild_id
        } else {
            pvs.channel_id
        };
        let params = VoiceConnectParams {
            server_id,
            channel_id: self.active_voice_channel_id.clone(),
            user_id: self.self_user.id.clone(),
            session_id: self.self_voice_session_id.clone(),
            token: pvs.token,
            endpoint: pvs.endpoint,
            input_device: self.cfg.input_device.clone(),
            output_device: self.cfg.output_device.clone(),
            mic_gain: self.cfg.mic_gain,
            vad_threshold: self.cfg.vad_threshold,
            start_muted: self.mic_muted,
        };
        let _guard = self.rt.enter();
        self.voice = Some(spawn_voice_engine(params, self.voice_tx.clone()));
    }

    fn toggle_go_live(&mut self) {
        if self.broadcasting_stream {
            self.stop_stream();
            return;
        }
        if self.active_voice_channel_id.is_empty() {
            return;
        }
        self.stop_stream();
        let key = LiveStreamInfo::build_stream_key(
            &self.active_voice_guild_id,
            &self.active_voice_channel_id,
            &self.self_user.id,
        );
        self.active_stream_key = key.clone();
        self.broadcasting_stream = true;
        self.stream_status_text = if self.es() {
            "Iniciando Go Live GPU...".to_string()
        } else {
            "Starting GPU Go Live...".to_string()
        };
        self.pending_stream.insert(
            key,
            PendingStreamAuth {
                stream_key: self.active_stream_key.clone(),
                rtc_server_id: String::new(),
                token: String::new(),
                endpoint: String::new(),
                is_broadcast: true,
            },
        );
        if let Some(gw) = &self.gw {
            gw.try_send(GatewayCommand::StreamCreate {
                guild_id: if self.active_voice_guild_id.is_empty() {
                    None
                } else {
                    Some(self.active_voice_guild_id.clone())
                },
                channel_id: self.active_voice_channel_id.clone(),
            });
        }
    }

    fn watch_stream(&mut self, stream_key: &str) {
        self.stop_stream();
        self.active_stream_key = stream_key.to_string();
        self.watching_stream = true;
        self.voice_stage_open = true;
        self.stream_status_text = if self.es() {
            "Conectando al stream...".to_string()
        } else {
            "Connecting to stream...".to_string()
        };
        self.pending_stream.insert(
            stream_key.to_string(),
            PendingStreamAuth {
                stream_key: stream_key.to_string(),
                rtc_server_id: String::new(),
                token: String::new(),
                endpoint: String::new(),
                is_broadcast: false,
            },
        );
        if let Some(gw) = &self.gw {
            gw.try_send(GatewayCommand::StreamWatch {
                stream_key: stream_key.to_string(),
            });
        }
    }

    fn stop_stream(&mut self) {
        if let Some(sh) = self.stream.take() {
            sh.try_stop();
        }
        if self.broadcasting_stream && !self.active_stream_key.is_empty() {
            if let Some(gw) = &self.gw {
                gw.try_send(GatewayCommand::StreamDelete {
                    stream_key: self.active_stream_key.clone(),
                });
            }
        }
        self.broadcasting_stream = false;
        self.watching_stream = false;
        self.active_stream_key.clear();
        self.stream_status_text.clear();
        self.video_tex = None;
    }

    fn try_start_stream_if_ready(&mut self, stream_key: &str) {
        let ready = self
            .pending_stream
            .get(stream_key)
            .map(|p| !p.rtc_server_id.is_empty() && !p.token.is_empty() && !p.endpoint.is_empty())
            .unwrap_or(false);
        if !ready || self.self_voice_session_id.is_empty() {
            return;
        }
        let Some(p) = self.pending_stream.remove(stream_key) else {
            return;
        };
        let (w, h, fps, _def_br) = self.cfg.go_live_preset.dimensions();
        let params = StreamConnectParams {
            stream_key: p.stream_key,
            server_id: p.rtc_server_id,
            channel_id: self.active_voice_channel_id.clone(),
            user_id: self.self_user.id.clone(),
            session_id: self.self_voice_session_id.clone(),
            token: p.token,
            endpoint: p.endpoint,
            is_broadcast: p.is_broadcast,
            target_width: w,
            target_height: h,
            target_fps: fps,
            bitrate_kbps: self.cfg.effective_bitrate_kbps(),
        };
        let _guard = self.rt.enter();
        self.stream = Some(spawn_stream_engine(params, self.stream_tx.clone()));
    }

    fn drain_events(&mut self, ctx: &egui::Context) -> bool {
        let mut dirty = false;

        while let Ok(ev) = self.gw_rx.try_recv() {
            dirty = true;
            match ev {
                GatewayEvent::Status(s) => self.gw_status = s,
                GatewayEvent::Ready(snap) => {
                    self.self_user = snap.user;
                    self.self_voice_session_id = snap.session_id;
                    self.guilds = snap.guilds;
                    self.dms = snap.dms;
                    self.voice_peers = snap.voice_states;
                    self.streams = snap.streams;
                    if let Some(first_dm) = self.dms.first().cloned() {
                        if self.active_channel_id.is_empty() {
                            self.select_channel(&first_dm);
                        }
                    }
                    // Refresh DM & Group DM list freshly via REST just like PSCordia v1.6.x.
                    let token = self.cfg.token.clone();
                    let rest = self.rest.clone();
                    let tx = self.ui_tx.clone();
                    self.rt.spawn(async move {
                        if let Ok(dms) = rest.fetch_dm_channels(&token).await {
                            let _ = tx.send(UiAsyncEvent::DmsLoaded(dms)).await;
                        }
                    });
                }
                GatewayEvent::MessageCreate(msg) => {
                    let entry = self.messages.entry(msg.channel_id.clone()).or_default();
                    if !entry.iter().any(|m| m.id == msg.id) {
                        entry.push(msg);
                        if entry.len() > 150 {
                            let drop_n = entry.len() - 150;
                            entry.drain(..drop_n);
                        }
                    }
                }
                GatewayEvent::VoiceStateUpdate {
                    peer,
                    session_id,
                    is_self,
                } => {
                    if is_self && !session_id.is_empty() {
                        self.self_voice_session_id = session_id;
                        self.try_start_voice_if_ready();
                    }
                    if peer.channel_id.is_empty() {
                        self.voice_peers.remove(&peer.user_id);
                    } else {
                        self.voice_peers.insert(peer.user_id.clone(), peer);
                    }
                }
                GatewayEvent::VoiceServerUpdate {
                    guild_id,
                    channel_id,
                    token,
                    endpoint,
                } => {
                    self.pending_voice_server = Some(PendingVoiceServer {
                        guild_id,
                        channel_id,
                        token,
                        endpoint,
                    });
                    self.try_start_voice_if_ready();
                }
                GatewayEvent::StreamCreate {
                    stream_key,
                    rtc_server_id,
                    ..
                } => {
                    if let Some(p) = self.pending_stream.get_mut(&stream_key) {
                        p.rtc_server_id = rtc_server_id;
                        self.try_start_stream_if_ready(&stream_key);
                    }
                    if !self.streams.iter().any(|s| s.stream_key == stream_key) {
                        let parts: Vec<&str> = stream_key.split(':').collect();
                        let (gid, cid, uid) = if parts.first() == Some(&"guild") && parts.len() >= 4
                        {
                            (parts[1], parts[2], parts[3])
                        } else if parts.first() == Some(&"call") && parts.len() >= 3 {
                            ("", parts[1], parts[2])
                        } else {
                            ("", "", "")
                        };
                        let name = self
                            .voice_peers
                            .get(uid)
                            .map(|p| p.display_name.clone())
                            .unwrap_or_else(|| uid.to_string());
                        self.streams.push(LiveStreamInfo {
                            stream_key: stream_key.clone(),
                            guild_id: gid.to_string(),
                            channel_id: cid.to_string(),
                            owner_user_id: uid.to_string(),
                            owner_name: name,
                            viewer_count: 0,
                            is_self: uid == self.self_user.id,
                        });
                    }
                }
                GatewayEvent::StreamServerUpdate {
                    stream_key,
                    token,
                    endpoint,
                } => {
                    if let Some(p) = self.pending_stream.get_mut(&stream_key) {
                        p.token = token;
                        p.endpoint = endpoint;
                        self.try_start_stream_if_ready(&stream_key);
                    }
                }
                GatewayEvent::StreamDelete { stream_key } => {
                    self.streams.retain(|s| s.stream_key != stream_key);
                    self.pending_stream.remove(&stream_key);
                    if self.active_stream_key == stream_key {
                        self.broadcasting_stream = false;
                        self.watching_stream = false;
                        self.active_stream_key.clear();
                        self.video_tex = None;
                    }
                }
                GatewayEvent::Error(err) => {
                    self.banner_text = err;
                    self.banner_is_error = true;
                }
            }
        }

        while let Ok(ev) = self.voice_rx.try_recv() {
            dirty = true;
            match ev {
                VoiceEvent::Status(s) => self.voice_status = s,
                VoiceEvent::DaveState { enabled, active } => {
                    self.dave_enabled = enabled;
                    self.dave_active = active;
                }
                VoiceEvent::SelfMeter { rms, speaking } => {
                    self.self_rms = rms;
                    self.self_speaking = speaking;
                }
                VoiceEvent::PeerSpeaking {
                    user_id,
                    ssrc,
                    speaking,
                    ..
                } => {
                    if let Some(p) = self.voice_peers.get_mut(&user_id) {
                        p.ssrc = ssrc;
                        p.speaking = speaking;
                        if speaking {
                            p.last_speaking_ms = now_ms();
                        }
                    }
                }
                VoiceEvent::Error(err) => {
                    self.banner_text = err;
                    self.banner_is_error = true;
                }
            }
        }

        while let Ok(ev) = self.stream_rx.try_recv() {
            dirty = true;
            match ev {
                StreamEvent::Status { text, .. } => self.stream_status_text = text,
                StreamEvent::Backend(b) => self.encoder_backend = Some(b),
                StreamEvent::Frame(f) => {
                    let img = ColorImage::from_rgba_unmultiplied(
                        [f.width as usize, f.height as usize],
                        &f.rgba,
                    );
                    if let Some(tex) = &mut self.video_tex {
                        tex.set(img, TextureOptions::LINEAR);
                    } else {
                        self.video_tex =
                            Some(ctx.load_texture("watch_stream", img, TextureOptions::LINEAR));
                    }
                }
                StreamEvent::Error(err) => {
                    self.stream_status_text = err.clone();
                    self.banner_text = err;
                    self.banner_is_error = true;
                    self.broadcasting_stream = false;
                }
            }
        }

        while let Ok(ev) = self.ui_rx.try_recv() {
            dirty = true;
            match ev {
                UiAsyncEvent::LoginResult(res) => {
                    self.login_busy = false;
                    match res {
                        DirectLoginResult::Success { token } => self.apply_new_token(token),
                        DirectLoginResult::NeedsMfa { ticket } => {
                            self.login_mfa_ticket = ticket;
                            self.login_status = if self.es() {
                                "Ingresa tu código 2FA de 6 dígitos".to_string()
                            } else {
                                "Enter your 6-digit 2FA code".to_string()
                            };
                            self.login_is_error = false;
                        }
                        DirectLoginResult::Failed { error } => {
                            self.login_status = error;
                            self.login_is_error = true;
                        }
                    }
                }
                UiAsyncEvent::MessagesLoaded {
                    channel_id,
                    messages,
                } => {
                    self.messages.insert(channel_id, messages);
                }
                UiAsyncEvent::GuildChannelsLoaded { guild_id, channels } => {
                    if let Some(g) = self.guilds.iter_mut().find(|g| g.id == guild_id) {
                        g.channels = channels;
                    }
                }
                UiAsyncEvent::DmsLoaded(dms) => {
                    self.dms = dms;
                }
                UiAsyncEvent::ImageLoaded {
                    url,
                    width,
                    height,
                    rgba,
                } => {
                    self.tex_inflight.remove(&url);
                    let img = ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                    let tex = ctx.load_texture(&url, img, TextureOptions::LINEAR);
                    self.tex_cache.put(url, tex);
                }
                UiAsyncEvent::StatusNotice { text, is_error } => {
                    self.banner_text = text;
                    self.banner_is_error = is_error;
                }
            }
        }

        // Clear stale remote speaking rings (> 550 ms, matching PSCordia).
        let now = now_ms();
        for p in self.voice_peers.values_mut() {
            if p.speaking && p.last_speaking_ms > 0 && now.saturating_sub(p.last_speaking_ms) > 550
            {
                p.speaking = false;
                dirty = true;
            }
        }

        dirty
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl eframe::App for PotacordApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let dirty = self.drain_events(ctx);
        let prev_ram = self.metrics.ram_mb;
        let prev_cpu = self.metrics.cpu_percent;
        self.metrics = self.metrics_sampler.poll();

        // Event-driven repaint: sleep 1s when idle, wake fast only during calls/streams.
        if self.watching_stream {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        } else if self.voice_status == VoiceStatus::Connected || dirty {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        } else if (self.metrics.ram_mb - prev_ram).abs() > 0.1
            || (self.metrics.cpu_percent - prev_cpu).abs() > 0.1
        {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        } else {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }

        let pal = theme::palette_for(self.cfg.theme);
        let es = self.es();

        // Top bar with DAVE E2EE status + live RAM/CPU pills + Settings button
        egui::TopBottomPanel::top("top_bar")
            .exact_height(46.0)
            .frame(Frame::new().fill(pal.rail).inner_margin(Margin::symmetric(12, 6)))
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(
                        RichText::new("🥔 Potacord")
                            .strong()
                            .size(16.0)
                            .color(pal.accent),
                    );
                    ui.separator();
                    let header_title = if self.voice_stage_open && !self.active_voice_channel_id.is_empty() {
                        format!("🔊 {}", self.active_channel_name)
                    } else if self.active_is_dm && !self.active_channel_name.is_empty() {
                        format!("@ {}", self.active_channel_name)
                    } else if !self.active_channel_name.is_empty() {
                        format!("# {}", self.active_channel_name)
                    } else {
                        "Discord".to_string()
                    };
                    ui.label(RichText::new(header_title).strong().color(pal.text));

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .button(RichText::new(if es { "Ajustes" } else { "Settings" }).color(pal.text))
                            .clicked()
                        {
                            self.show_settings_modal = !self.show_settings_modal;
                        }
                        if ui.button(RichText::new(if es { "Cuenta" } else { "Login" }).color(pal.muted)).clicked() {
                            self.show_login_modal = true;
                        }
                        ui.separator();
                        pill(
                            ui,
                            &format!("CPU {:.1}%", self.metrics.cpu_percent),
                            if self.metrics.cpu_percent < 2.0 { pal.green } else { pal.yellow },
                            if self.metrics.cpu_percent < 2.0 { pal.green_soft } else { pal.card },
                        );
                        pill(
                            ui,
                            &format!("RAM {:.0} MB", self.metrics.ram_mb),
                            pal.text,
                            pal.card,
                        );
                        let (dave_lbl, dave_fg, dave_bg) = if self.dave_active {
                            ("DAVE E2EE: ON", pal.green, pal.green_soft)
                        } else if self.dave_enabled {
                            ("DAVE: SYNC", pal.yellow, pal.card)
                        } else {
                            ("DAVE: OFF", pal.muted, pal.card)
                        };
                        pill(ui, dave_lbl, dave_fg, dave_bg);
                        if let Some(enc) = &self.encoder_backend {
                            pill(ui, &enc.badge(), pal.accent, pal.accent_soft);
                        }
                        let (gw_lbl, gw_col) = match self.gw_status {
                            ConnectionStatus::Connected => ("ONLINE", pal.green),
                            ConnectionStatus::Connecting | ConnectionStatus::Reconnecting => {
                                ("SYNC...", pal.yellow)
                            }
                            ConnectionStatus::Disconnected => ("OFFLINE", pal.red),
                        };
                        pill(ui, gw_lbl, gw_col, pal.card);
                    });
                });
            });

        // Left server rail
        egui::SidePanel::left("guild_rail")
            .exact_width(68.0)
            .resizable(false)
            .frame(Frame::new().fill(pal.rail).inner_margin(Margin::symmetric(8, 10)))
            .show(ctx, |ui| {
                ScrollArea::vertical().show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        let dm_sel = self.selected_view == SelectedView::Dms;
                        let dm_btn = egui::Button::new(
                            RichText::new("DM").strong().color(pal.text),
                        )
                        .min_size(Vec2::new(48.0, 48.0))
                        .corner_radius(CornerRadius::same(if dm_sel { 12 } else { 24 }))
                        .fill(if dm_sel { pal.accent } else { pal.card });
                        if ui.add(dm_btn).clicked() {
                            self.selected_view = SelectedView::Dms;
                        }
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(6.0);

                        for idx in 0..self.guilds.len() {
                            let is_sel = self.selected_view == SelectedView::Guild(idx);
                            let initials: String = self.guilds[idx]
                                .name
                                .split_whitespace()
                                .filter_map(|w| w.chars().next())
                                .take(2)
                                .collect();
                            let lbl = if initials.is_empty() { "G".to_string() } else { initials };
                            let btn = egui::Button::new(RichText::new(lbl).strong().color(pal.text))
                                .min_size(Vec2::new(48.0, 48.0))
                                .corner_radius(CornerRadius::same(if is_sel { 12 } else { 24 }))
                                .fill(if is_sel { pal.accent } else { pal.card });
                            if ui.add(btn).on_hover_text(&self.guilds[idx].name).clicked() {
                                self.selected_view = SelectedView::Guild(idx);
                                if self.guilds[idx].channels.is_empty() {
                                    let gid = self.guilds[idx].id.clone();
                                    let token = self.cfg.token.clone();
                                    let rest = self.rest.clone();
                                    let tx = self.ui_tx.clone();
                                    self.rt.spawn(async move {
                                        if let Ok(chs) = rest.fetch_guild_channels(&token, &gid).await {
                                            let _ = tx.send(UiAsyncEvent::GuildChannelsLoaded { guild_id: gid, channels: chs }).await;
                                        }
                                    });
                                }
                            }
                            ui.add_space(6.0);
                        }
                    });
                });
            });

        // Second column: Channels / DMs + Group DMs + bottom voice bar
        egui::SidePanel::left("channel_list")
            .exact_width(240.0)
            .resizable(false)
            .frame(Frame::new().fill(pal.sidebar).inner_margin(Margin::symmetric(8, 8)))
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    let title = match self.selected_view {
                        SelectedView::Dms => if es { "Mensajes Directos" } else { "Direct Messages" }.to_string(),
                        SelectedView::Guild(i) => self.guilds.get(i).map(|g| g.name.clone()).unwrap_or_default(),
                    };
                    ui.label(RichText::new(title).strong().size(15.0).color(pal.text));
                    ui.separator();

                    let avail_h = (ui.available_height() - 108.0).max(80.0);
                    ScrollArea::vertical().max_height(avail_h).show(ui, |ui| {
                        let mut clicked_ch: Option<Channel> = None;
                        match self.selected_view {
                            SelectedView::Dms => {
                                for dm in &self.dms {
                                    let sel = dm.id == self.active_channel_id && !self.voice_stage_open;
                                    let badge = if dm.kind == ChannelKind::GroupDm { "[GRP] " } else { "@ " };
                                    let text = format!("{badge}{}", dm.name);
                                    if ui
                                        .selectable_label(sel, RichText::new(text).color(if sel { pal.text } else { pal.muted }))
                                        .clicked()
                                    {
                                        clicked_ch = Some(dm.clone());
                                    }
                                }
                            }
                            SelectedView::Guild(i) => {
                                if let Some(g) = self.guilds.get(i) {
                                    for ch in &g.channels {
                                        match ch.kind {
                                            ChannelKind::Category => {
                                                ui.add_space(6.0);
                                                ui.label(RichText::new(ch.name.to_uppercase()).small().color(pal.muted));
                                            }
                                            ChannelKind::Text => {
                                                let sel = ch.id == self.active_channel_id && !self.voice_stage_open;
                                                if ui
                                                    .selectable_label(sel, RichText::new(format!("# {}", ch.name)).color(if sel { pal.text } else { pal.muted }))
                                                    .clicked()
                                                {
                                                    clicked_ch = Some(ch.clone());
                                                }
                                            }
                                            ChannelKind::Voice => {
                                                let in_vc = ch.id == self.active_voice_channel_id;
                                                if ui
                                                    .selectable_label(in_vc, RichText::new(format!("🔊 {}", ch.name)).color(if in_vc { pal.green } else { pal.muted }))
                                                    .clicked()
                                                {
                                                    clicked_ch = Some(ch.clone());
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(ch) = clicked_ch {
                            self.select_channel(&ch);
                        }
                    });

                    // Bottom user + voice controls dock
                    ui.separator();
                    if !self.active_voice_channel_id.is_empty() {
                        ui.horizontal(|ui| {
                            let vlbl = match self.voice_status {
                                VoiceStatus::Connected => "VC ON",
                                VoiceStatus::Connecting | VoiceStatus::Signaling => "VC...",
                                VoiceStatus::Disconnected => "VC OFF",
                            };
                            ui.label(RichText::new(vlbl).small().strong().color(pal.green));
                            if ui.small_button(if es { "Stage" } else { "Stage" }).clicked() {
                                self.voice_stage_open = true;
                            }
                            if ui.small_button(if es { "Colgar" } else { "Leave" }).clicked() {
                                self.leave_voice();
                            }
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(self.self_user.display_name())
                                .strong()
                                .color(pal.text),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let mute_btn = if self.mic_muted { "🔇" } else { "🎙" };
                            if ui.button(mute_btn).clicked() {
                                self.mic_muted = !self.mic_muted;
                                if let Some(v) = &self.voice {
                                    v.try_send(VoiceCommand::SetMuted(self.mic_muted));
                                }
                            }
                            let deaf_btn = if self.deafened { "🔕" } else { "🎧" };
                            if ui.button(deaf_btn).clicked() {
                                self.deafened = !self.deafened;
                                if let Some(v) = &self.voice {
                                    v.try_send(VoiceCommand::SetDeafen(self.deafened));
                                }
                            }
                        });
                    });
                    // Self TX meter
                    let meter = (self.self_rms * 8.0).clamp(0.0, 1.0);
                    let bar = egui::ProgressBar::new(meter)
                        .desired_height(5.0)
                        .fill(if self.self_speaking { pal.green } else { pal.accent });
                    ui.add(bar);
                });
            });

        // Main panel: Chat OR Voice Stage Grid + Watch Stream / Go Live
        egui::CentralPanel::default()
            .frame(Frame::new().fill(pal.bg).inner_margin(Margin::symmetric(14, 10)))
            .show(ctx, |ui| {
                if !self.banner_text.is_empty() {
                    let bfg = if self.banner_is_error { pal.red } else { pal.green };
                    let bbg = if self.banner_is_error { pal.red_soft } else { pal.green_soft };
                    Frame::new().fill(bbg).stroke(Stroke::new(1.0_f32, bfg)).corner_radius(CornerRadius::same(6)).inner_margin(Margin::symmetric(10, 6)).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&self.banner_text).color(bfg));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.small_button("×").clicked() {
                                    self.banner_text.clear();
                                }
                            });
                        });
                    });
                    ui.add_space(6.0);
                }

                if self.voice_stage_open && !self.active_voice_channel_id.is_empty() {
                    self.render_voice_stage(ui, &pal, es);
                } else {
                    self.render_chat_panel(ui, &pal, es);
                }
            });

        if self.show_settings_modal {
            self.render_settings_modal(ctx, &pal, es);
        }
        if self.show_login_modal {
            self.render_login_modal(ctx, &pal, es);
        }
    }
}

impl PotacordApp {
    fn render_chat_panel(&mut self, ui: &mut egui::Ui, pal: &theme::Palette, es: bool) {
        let cid = self.active_channel_id.clone();
        if cid.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new(if es {
                        "Selecciona un canal o DM para empezar."
                    } else {
                        "Pick a channel or DM to start chatting."
                    })
                    .color(pal.muted)
                    .size(16.0),
                );
            });
            return;
        }

        // Action row for DM voice call
        if self.active_is_dm {
            ui.horizontal(|ui| {
                if ui
                    .button(RichText::new(if es { "📞 Llamar DM" } else { "📞 Call DM" }).color(pal.green))
                    .clicked()
                {
                    let name = self.active_channel_name.clone();
                    self.join_voice("", &cid, &name);
                }
            });
            ui.add_space(4.0);
        }

        let msgs = self.messages.get(&cid).cloned().unwrap_or_default();
        let mut urls_to_fetch = Vec::new();
        let scroll_h = (ui.available_height() - 46.0).max(80.0);
        ScrollArea::vertical()
            .stick_to_bottom(true)
            .max_height(scroll_h)
            .show(ui, |ui| {
                for m in &msgs {
                    ui.horizontal_top(|ui| {
                        if let Some(av) = m.author_avatar_url(64) {
                            if let Some(tex) = self.tex_cache.get(&av) {
                                ui.image((tex.id(), Vec2::new(34.0, 34.0)));
                            } else {
                                urls_to_fetch.push(av);
                                ui.allocate_space(Vec2::new(34.0, 34.0));
                            }
                        } else {
                            let init = m.author_name.chars().next().unwrap_or('?').to_string();
                            ui.add_sized(
                                [34.0, 34.0],
                                egui::Button::new(RichText::new(init).strong().color(pal.text))
                                    .fill(pal.card)
                                    .corner_radius(CornerRadius::same(17)),
                            );
                        }
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&m.author_name).strong().color(pal.text));
                                if m.timestamp.len() >= 16 {
                                    ui.label(RichText::new(&m.timestamp[11..16]).small().color(pal.muted));
                                }
                            });
                            if !m.content.is_empty() {
                                ui.label(RichText::new(&m.content).color(pal.text));
                            }
                            for att in &m.attachments {
                                if att.is_image() {
                                    if let Some(tex) = self.tex_cache.get(&att.url) {
                                        let sz = tex.size_vec2();
                                        let scale = (360.0 / sz.x.max(1.0)).min(240.0 / sz.y.max(1.0)).min(1.0);
                                        ui.image((tex.id(), sz * scale));
                                    } else {
                                        urls_to_fetch.push(att.url.clone());
                                        ui.label(RichText::new(format!("🖼 {}", att.filename)).small().color(pal.muted));
                                    }
                                } else {
                                    ui.label(RichText::new(format!("📎 {}", att.filename)).small().color(pal.accent));
                                }
                            }
                        });
                    });
                    ui.add_space(6.0);
                }
            });
        for u in urls_to_fetch {
            self.request_texture(&u);
        }

        ui.separator();
        ui.horizontal(|ui| {
            let hint = if es {
                format!("Mensaje a {}...", self.active_channel_name)
            } else {
                format!("Message {}...", self.active_channel_name)
            };
            let edit = egui::TextEdit::singleline(&mut self.composer_text)
                .hint_text(hint)
                .desired_width((ui.available_width() - 84.0).max(120.0));
            let resp = ui.add(edit);
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.send_current_message();
                resp.request_focus();
            }
            if ui.button(if es { "Enviar" } else { "Send" }).clicked() {
                self.send_current_message();
            }
        });
    }

    fn render_voice_stage(&mut self, ui: &mut egui::Ui, pal: &theme::Palette, es: bool) {
        ui.horizontal(|ui| {
            let live_btn_lbl = if self.broadcasting_stream {
                if es { "⏹ Detener Go Live" } else { "⏹ Stop Go Live" }
            } else if es {
                "🖥 Go Live (GPU)"
            } else {
                "🖥 Go Live (GPU)"
            };
            if ui
                .button(RichText::new(live_btn_lbl).strong().color(if self.broadcasting_stream { pal.red } else { pal.text }))
                .clicked()
            {
                self.toggle_go_live();
            }
            if ui.button(if es { "Ir al Chat" } else { "Back to Chat" }).clicked() {
                self.voice_stage_open = false;
            }
            if !self.stream_status_text.is_empty() {
                ui.label(RichText::new(&self.stream_status_text).color(pal.accent));
            }
        });
        ui.add_space(8.0);

        if let Some(tex) = &self.video_tex {
            let max_w = ui.available_width().max(320.0);
            let max_h = (ui.available_height() * 0.56).max(220.0);
            let sz = tex.size_vec2();
            let scale = (max_w / sz.x.max(1.0)).min(max_h / sz.y.max(1.0));
            Frame::new().fill(Color32::BLACK).corner_radius(CornerRadius::same(10)).show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.image((tex.id(), sz * scale));
                });
            });
            ui.add_space(10.0);
        }

        let active_vc = self.active_voice_channel_id.clone();
        let peer_ids: Vec<String> = self
            .voice_peers
            .values()
            .filter(|p| p.channel_id == active_vc)
            .map(|p| p.user_id.clone())
            .collect();

        ui.horizontal_wrapped(|ui| {
            for uid in peer_ids {
                if let Some(peer) = self.voice_peers.get_mut(&uid) {
                    let ring = if peer.speaking { pal.green } else { pal.divider };
                    Frame::new()
                        .fill(pal.card)
                        .stroke(Stroke::new(2.0_f32, ring))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_min_width(180.0);
                            ui.vertical(|ui| {
                                ui.label(RichText::new(&peer.display_name).strong().color(pal.text));
                                let status = if peer.self_mute {
                                    "MUTED"
                                } else if peer.speaking {
                                    "SPEAKING"
                                } else {
                                    "CONNECTED"
                                };
                                ui.label(RichText::new(status).small().color(if peer.speaking { pal.green } else { pal.muted }));
                                if uid != self.self_user.id {
                                    let mut vol = peer.volume;
                                    let mut muted = peer.local_mute;
                                    let changed_v = ui.add(egui::Slider::new(&mut vol, 0.0..=2.0).text("Vol")).changed();
                                    let changed_m = ui.checkbox(&mut muted, if es { "Mutear" } else { "Mute" }).changed();
                                    if changed_v || changed_m {
                                        peer.volume = vol;
                                        peer.local_mute = muted;
                                        if let Some(vh) = &self.voice {
                                            vh.try_send(VoiceCommand::SetPeerVolume {
                                                user_id: uid.clone(),
                                                volume: vol,
                                                muted,
                                            });
                                        }
                                    }
                                }
                            });
                        });
                }
            }
        });

        let vc_streams: Vec<LiveStreamInfo> = self
            .streams
            .iter()
            .filter(|s| s.channel_id == active_vc && !s.is_self)
            .cloned()
            .collect();
        if !vc_streams.is_empty() {
            ui.add_space(10.0);
            ui.label(RichText::new(if es { "Streams EN VIVO" } else { "LIVE Streams" }).strong().color(pal.text));
            ui.horizontal_wrapped(|ui| {
                for st in vc_streams {
                    let is_w = self.watching_stream && self.active_stream_key == st.stream_key;
                    let lbl = if is_w {
                        format!("👁 {} (ON)", st.owner_name)
                    } else {
                        format!("🔴 Watch {}", st.owner_name)
                    };
                    if ui.button(lbl).clicked() {
                        self.watch_stream(&st.stream_key);
                    }
                }
            });
        }
    }

    fn render_settings_modal(&mut self, ctx: &egui::Context, pal: &theme::Palette, es: bool) {
        let mut open = self.show_settings_modal;
        egui::Window::new(if es { "Ajustes de Potacord" } else { "Potacord Settings" })
            .open(&mut open)
            .resizable(false)
            .default_width(480.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(if es { "Idioma:" } else { "Language:" });
                    ui.selectable_value(&mut self.cfg.language, Language::Es, "Español");
                    ui.selectable_value(&mut self.cfg.language, Language::En, "English");
                });
                ui.horizontal(|ui| {
                    ui.label(if es { "Tema:" } else { "Theme:" });
                    for t in UiTheme::ALL {
                        ui.selectable_value(&mut self.cfg.theme, t, t.label());
                    }
                });
                ui.separator();

                egui::ComboBox::from_label(if es { "Micrófono (WASAPI)" } else { "Microphone (WASAPI)" })
                    .selected_text(self.cfg.input_device.as_deref().unwrap_or("Default"))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.cfg.input_device, None, "Default");
                        for d in &self.input_devices {
                            ui.selectable_value(&mut self.cfg.input_device, Some(d.clone()), d);
                        }
                    });
                egui::ComboBox::from_label(if es { "Salida (WASAPI)" } else { "Output (WASAPI)" })
                    .selected_text(self.cfg.output_device.as_deref().unwrap_or("Default"))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.cfg.output_device, None, "Default");
                        for d in &self.output_devices {
                            ui.selectable_value(&mut self.cfg.output_device, Some(d.clone()), d);
                        }
                    });

                if ui.add(egui::Slider::new(&mut self.cfg.mic_gain, 0.2..=3.0).text(if es { "Ganancia Micro" } else { "Mic Gain" })).changed() {
                    if let Some(v) = &self.voice {
                        v.try_send(VoiceCommand::SetMicGain(self.cfg.mic_gain));
                    }
                }
                if ui.add(egui::Slider::new(&mut self.cfg.vad_threshold, 0.002..=0.12).text("VAD")).changed() {
                    if let Some(v) = &self.voice {
                        v.try_send(VoiceCommand::SetVadThreshold(self.cfg.vad_threshold));
                    }
                }
                ui.separator();

                ui.horizontal(|ui| {
                    ui.label("Go Live:");
                    for p in GoLivePreset::ALL {
                        ui.selectable_value(&mut self.cfg.go_live_preset, p, p.label());
                    }
                });
                ui.add(egui::Slider::new(&mut self.cfg.go_live_bitrate_kbps, 800..=12000).text("Bitrate (kbps)"));

                ui.add_space(8.0);
                if ui.button(RichText::new(if es { "Guardar Ajustes" } else { "Save Settings" }).strong().color(pal.green)).clicked() {
                    let _ = self.cfg.save();
                    self.banner_text = if es { "Ajustes guardados." } else { "Settings saved." }.to_string();
                    self.banner_is_error = false;
                }
            });
        self.show_settings_modal = open;
    }

    fn render_login_modal(&mut self, ctx: &egui::Context, pal: &theme::Palette, es: bool) {
        let mut open = self.show_login_modal;
        egui::Window::new(if es { "Iniciar Sesión — Potacord" } else { "Sign In — Potacord" })
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.login_tab_token, false, if es { "Correo + Contraseña" } else { "Email + Password" });
                    ui.selectable_value(&mut self.login_tab_token, true, "Token");
                });
                ui.separator();
                if self.login_tab_token {
                    ui.label(if es { "Pega tu token de Discord:" } else { "Paste your Discord token:" });
                    ui.add(egui::TextEdit::singleline(&mut self.login_token_input).password(true).desired_width(380.0));
                    ui.add_space(6.0);
                    if ui.button(if es { "Conectar" } else { "Connect" }).clicked() && !self.login_token_input.trim().is_empty() {
                        let t = self.login_token_input.trim().to_string();
                        self.login_token_input.clear();
                        self.apply_new_token(t);
                    }
                } else if !self.login_mfa_ticket.is_empty() {
                    ui.label(if es { "Código 2FA (6 dígitos):" } else { "2FA Code (6 digits):" });
                    ui.text_edit_singleline(&mut self.login_mfa_code);
                    if ui.button(if es { "Verificar" } else { "Verify" }).clicked() && !self.login_busy {
                        self.login_busy = true;
                        let rest = self.rest.clone();
                        let ticket = self.login_mfa_ticket.clone();
                        let code = self.login_mfa_code.clone();
                        let tx = self.ui_tx.clone();
                        self.rt.spawn(async move {
                            let res = rest.submit_mfa_totp(&ticket, &code).await;
                            let _ = tx.send(UiAsyncEvent::LoginResult(res)).await;
                        });
                    }
                } else {
                    ui.label(if es { "Correo o teléfono:" } else { "Email or phone:" });
                    ui.add(egui::TextEdit::singleline(&mut self.login_email).desired_width(380.0));
                    ui.label(if es { "Contraseña:" } else { "Password:" });
                    ui.add(egui::TextEdit::singleline(&mut self.login_password).password(true).desired_width(380.0));
                    ui.add_space(6.0);
                    if ui.button(if es { "Iniciar Sesión" } else { "Sign In" }).clicked() && !self.login_busy {
                        self.login_busy = true;
                        self.login_status = if es { "Conectando..." } else { "Signing in..." }.to_string();
                        self.login_is_error = false;
                        let rest = self.rest.clone();
                        let email = self.login_email.clone();
                        let pass = self.login_password.clone();
                        let tx = self.ui_tx.clone();
                        self.rt.spawn(async move {
                            let res = rest.login_email_password(&email, &pass).await;
                            let _ = tx.send(UiAsyncEvent::LoginResult(res)).await;
                        });
                    }
                }
                if !self.login_status.is_empty() {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(&self.login_status)
                            .color(if self.login_is_error { pal.red } else { pal.green }),
                    );
                }
            });
        self.show_login_modal = open;
    }
}

fn pill(ui: &mut egui::Ui, label: &str, fg: Color32, bg: Color32) {
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, fg.gamma_multiply(0.5)))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(label).small().strong().color(fg));
        });
}

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2) // Lean 2-thread runtime for ultra-low CPU/RAM footprint
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 760.0])
            .with_min_inner_size([900.0, 560.0])
            .with_title("Potacord"),
        ..Default::default()
    };

    eframe::run_native(
        "Potacord",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(PotacordApp::new(Arc::clone(&rt))))
        }),
    )
}
