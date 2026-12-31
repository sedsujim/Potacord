#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod theme;
mod tray;
mod win_dialog;

use eframe::egui::{
    self, Align, Color32, ColorImage, CornerRadius, FontData, FontDefinitions, FontFamily, Frame,
    Layout, Margin, RichText, ScrollArea, Stroke, TextureHandle, TextureOptions, Vec2,
    ViewportCommand,
};
use lru::LruCache;
use potacord_core::gateway::spawn_gateway;
use potacord_core::{
    AppConfig, Channel, ChannelKind, ConnectionStatus, CustomEmoji, DirectLoginResult, DiscordRest,
    GatewayCommand, GatewayEvent, GatewayHandle, GifItem, GoLivePreset, Guild, Language,
    LiveStreamInfo, Message, MetricsSampler, NotificationMode, NotificationSettings, QrAuthEvent,
    QrAuthHandle, RuntimeMetrics, UiTheme, UserSelf, VoicePeer, VoiceProfile, VoiceStatus,
    is_direct_media_url, sort_dm_channels_desc, spawn_discord_qr_auth, spawn_wifi_qr_auth,
};
use potacord_video::{
    EncoderBackend, StreamConnectParams, StreamEvent, StreamHandle, spawn_stream_engine,
};
use potacord_voice::audio::{list_input_devices, list_output_devices};
use potacord_voice::engine::VoiceConnectParams;
use potacord_voice::{VoiceCommand, VoiceEvent, VoiceHandle, spawn_voice_engine};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::runtime::Runtime;
use tokio::sync::{Semaphore, mpsc};
use tray::{TrayEvent, TrayHandle, TrayNotifier};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedView {
    Dms,
    Guild(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginTab {
    QrDiscord,
    QrWifi,
    Password,
    Token,
}

#[derive(Debug, Clone)]
struct PendingAttachment {
    filename: String,
    bytes: Vec<u8>,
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
    GifAnimLoaded {
        url: String,
        frames: Vec<(usize, usize, Vec<u8>, u64)>,
    },
    ImageFailed {
        url: String,
    },
    FilesPicked(Vec<PendingAttachment>),
    GifsLoaded(Vec<GifItem>),
    MessageSent(Message),
    StatusNotice {
        text: String,
        is_error: bool,
    },
}

struct AnimatedGif {
    frames: Vec<(TextureHandle, u64)>,
    total_ms: u64,
}

impl AnimatedGif {
    fn current_texture(&self, now_ms: u64) -> &TextureHandle {
        if self.frames.len() <= 1 || self.total_ms == 0 {
            return &self.frames[0].0;
        }
        let mut t = now_ms % self.total_ms;
        for (tex, delay) in &self.frames {
            if t < *delay {
                return tex;
            }
            t -= *delay;
        }
        &self.frames[0].0
    }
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

struct LogWriter(Arc<Mutex<std::fs::File>>);

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut f) = self.0.lock() {
            let _ = f.write(buf);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if let Ok(mut f) = self.0.lock() {
            let _ = f.flush();
        }
        Ok(())
    }
}

const UNICODE_EMOJI_GROUPS: &[(&str, &[&str])] = &[
    (
        "Caras",
        &[
            "😀", "😃", "😄", "😁", "😆", "😅", "😂", "🤣", "😊", "😇", "🙂", "😉", "😍", "🥰",
            "😘", "😎", "🤩", "🥳", "😏", "😒", "😞", "😢", "😭", "😤", "😠", "🤯", "😳", "🥺",
            "🤔", "🤫", "🤭", "😴", "🤮", "🤡", "💀", "👻", "👽", "🤖",
        ],
    ),
    (
        "Reacciones",
        &[
            "👍", "👎", "👏", "🙌", "🙏", "🤝", "💪", "👌", "✌️", "🤞", "🤟", "👋", "🔥", "💯",
            "⭐", "✨", "💥", "❤️", "🧡", "💛", "💚", "💙", "💜", "🖤", "💔", "🎉", "🎊", "🏆",
            "🎮", "🎧", "🎙️", "📺", "🥔", "⚡", "🚀", "👀", "👑", "💎",
        ],
    ),
];

struct NotifyShared {
    self_user_id: String,
    active_channel_id: String,
    voice_stage_open: bool,
    hidden_in_tray: bool,
    window_focused: bool,
    es: bool,
    settings: NotificationSettings,
    dm_names: HashMap<String, String>,
    dm_is_group: HashMap<String, bool>,
    guild_channel_info: HashMap<String, (String, String)>, // channel_id -> (guild_name, channel_name)
    last_notify_ms: u64,
}

impl NotifyShared {
    fn from_config(cfg: &AppConfig) -> Self {
        Self {
            self_user_id: String::new(),
            active_channel_id: String::new(),
            voice_stage_open: false,
            hidden_in_tray: false,
            window_focused: true,
            es: cfg.language == Language::Es,
            settings: cfg.notifications.clone(),
            dm_names: HashMap::new(),
            dm_is_group: HashMap::new(),
            guild_channel_info: HashMap::new(),
            last_notify_ms: 0,
        }
    }
}

fn format_notification_body(msg: &Message, es: bool) -> String {
    let trimmed = msg.content.trim();
    if !trimmed.is_empty() {
        let mut s: String = trimmed.replace(['\r', '\n'], " ").chars().take(160).collect();
        if trimmed.chars().count() > 160 {
            s.push('…');
        }
        return s;
    }
    if !msg.attachments.is_empty() {
        if msg.attachments.len() == 1 {
            return if es {
                format!("📎 Adjunto: {}", msg.attachments[0].filename)
            } else {
                format!("📎 Attachment: {}", msg.attachments[0].filename)
            };
        }
        return if es {
            format!("📎 {} archivos adjuntos", msg.attachments.len())
        } else {
            format!("📎 {} attachments", msg.attachments.len())
        };
    }
    if !msg.embeds.is_empty() {
        if msg.embeds.iter().any(|e| e.kind == "gifv") {
            return "GIF".to_string();
        }
        return if es {
            "🖼 Imagen / enlace".to_string()
        } else {
            "🖼 Image / embed".to_string()
        };
    }
    if es {
        "Nuevo mensaje".to_string()
    } else {
        "New message".to_string()
    }
}

fn maybe_dispatch_notification(
    shared: &Arc<Mutex<NotifyShared>>,
    notifier: &TrayNotifier,
    msg: &Message,
) {
    let (title, body, channel_id, show_popup, play_sound) = {
        let Ok(mut st) = shared.lock() else {
            return;
        };
        if st.settings.mode == NotificationMode::Off {
            return;
        }
        if !st.settings.desktop_popups && !st.settings.play_sound {
            return;
        }
        if st.self_user_id.is_empty() || msg.author_id == st.self_user_id {
            return;
        }
        let is_dm = msg.guild_id.is_empty() || st.dm_names.contains_key(&msg.channel_id);
        let is_mention = msg.mentions_user(&st.self_user_id);
        let should_notify = match st.settings.mode {
            NotificationMode::Off => false,
            NotificationMode::AllMessages => true,
            NotificationMode::DmsAndMentions => is_dm || is_mention,
        };
        if !should_notify {
            return;
        }
        let viewing_channel = !st.hidden_in_tray
            && st.window_focused
            && !st.voice_stage_open
            && st.active_channel_id == msg.channel_id;
        if viewing_channel && !st.settings.notify_when_focused {
            return;
        }
        let now = now_ms();
        if now.saturating_sub(st.last_notify_ms) < 1200 {
            return;
        }
        st.last_notify_ms = now;

        let title = if is_dm {
            let is_group = st
                .dm_is_group
                .get(&msg.channel_id)
                .copied()
                .unwrap_or(false);
            if is_group {
                let gname = st
                    .dm_names
                    .get(&msg.channel_id)
                    .map(|s| s.as_str())
                    .unwrap_or("Group DM");
                format!("{} • {gname}", msg.author_name)
            } else {
                msg.author_name.clone()
            }
        } else if let Some((gname, cname)) = st.guild_channel_info.get(&msg.channel_id) {
            format!("{} (#{cname} • {gname})", msg.author_name)
        } else {
            msg.author_name.clone()
        };
        let body = format_notification_body(msg, st.es);
        (
            title,
            body,
            msg.channel_id.clone(),
            st.settings.desktop_popups,
            st.settings.play_sound,
        )
    };
    notifier.show_notification(&title, &body, &channel_id, show_popup, play_sound);
}

struct PotacordApp {
    rt: Arc<Runtime>,
    rest: DiscordRest,
    cfg: AppConfig,
    img_sem: Arc<Semaphore>,
    egui_ctx: egui::Context,

    // System tray & notifications
    tray: Option<TrayHandle>,
    tray_notifier: TrayNotifier,
    tray_rx: Option<std::sync::mpsc::Receiver<TrayEvent>>,
    notify_shared: Arc<Mutex<NotifyShared>>,
    hidden_in_tray: bool,
    window_focused: bool,
    force_quit: bool,
    unread_channels: HashMap<String, u32>,
    mention_channels: HashMap<String, u32>,
    subscribed_guilds: HashSet<String>,
    checked_call_dms: HashSet<String>,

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
    qr_tx: mpsc::Sender<QrAuthEvent>,
    qr_rx: mpsc::Receiver<QrAuthEvent>,
    qr_handle: Option<QrAuthHandle>,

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

    // Modals, pickers & forms
    show_login_modal: bool,
    show_settings_modal: bool,
    show_emoji_picker: bool,
    show_gif_picker: bool,
    login_tab: LoginTab,
    qr_tex: Option<TextureHandle>,
    qr_url: String,
    qr_status: String,
    qr_is_error: bool,
    login_email: String,
    login_password: String,
    login_mfa_ticket: String,
    login_mfa_code: String,
    login_token_input: String,
    login_status: String,
    login_is_error: bool,
    login_busy: bool,
    composer_text: String,
    pending_attachments: Vec<PendingAttachment>,
    gif_query: String,
    gif_results: Vec<GifItem>,
    gif_loading: bool,
    emoji_filter: String,
    banner_text: String,
    banner_is_error: bool,

    // Bounded LRU texture cache (low RAM!)
    tex_cache: LruCache<String, TextureHandle>,
    gif_cache: LruCache<String, AnimatedGif>,
    tex_inflight: HashSet<String>,
    logo_tex: Option<TextureHandle>,
    has_visible_anim_gif: bool,
    tz_offset_minutes: i32,

    // Live RAM & CPU metrics
    metrics_sampler: MetricsSampler,
    metrics: RuntimeMetrics,
}

impl PotacordApp {
    fn new(rt: Arc<Runtime>, ctx: egui::Context) -> Self {
        let cfg = AppConfig::load();
        let rest = DiscordRest::new(cfg.desktop_user_agent.clone());
        let (gw_tx, gw_rx) = mpsc::channel(256);
        let (voice_tx, voice_rx) = mpsc::channel(128);
        let (stream_tx, stream_rx) = mpsc::channel(32);
        let (ui_tx, ui_rx) = mpsc::channel(128);
        let (qr_tx, qr_rx) = mpsc::channel(32);

        let show_login_modal = cfg.token.trim().is_empty();
        let mic_muted = cfg.start_muted;

        let (tray, tray_rx) = match TrayHandle::spawn(ctx.clone()) {
            Some((h, r)) => (Some(h), Some(r)),
            None => (None, None),
        };
        let tray_notifier = tray
            .as_ref()
            .map(|t| t.notifier())
            .unwrap_or_default();
        let notify_shared = Arc::new(Mutex::new(NotifyShared::from_config(&cfg)));

        let logo_tex = image::load_from_memory(include_bytes!("../../../assets/potacord_icon_64.png"))
            .ok()
            .map(|img| {
                let rgba = img.to_rgba8();
                let (w, h) = rgba.dimensions();
                let ci = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba.into_raw());
                ctx.load_texture("potacord_logo", ci, TextureOptions::LINEAR)
            });

        let mut app = Self {
            rt,
            rest,
            cfg,
            img_sem: Arc::new(Semaphore::new(2)),
            egui_ctx: ctx,
            tray,
            tray_notifier,
            tray_rx,
            notify_shared,
            hidden_in_tray: false,
            window_focused: true,
            force_quit: false,
            unread_channels: HashMap::new(),
            mention_channels: HashMap::new(),
            subscribed_guilds: HashSet::new(),
            checked_call_dms: HashSet::new(),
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
            qr_tx,
            qr_rx,
            qr_handle: None,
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
            show_emoji_picker: false,
            show_gif_picker: false,
            login_tab: LoginTab::QrDiscord,
            qr_tex: None,
            qr_url: String::new(),
            qr_status: String::new(),
            qr_is_error: false,
            login_email: String::new(),
            login_password: String::new(),
            login_mfa_ticket: String::new(),
            login_mfa_code: String::new(),
            login_token_input: String::new(),
            login_status: String::new(),
            login_is_error: false,
            login_busy: false,
            composer_text: String::new(),
            pending_attachments: Vec::new(),
            gif_query: String::new(),
            gif_results: Vec::new(),
            gif_loading: false,
            emoji_filter: String::new(),
            banner_text: String::new(),
            banner_is_error: false,
            tex_cache: LruCache::new(NonZeroUsize::new(128).unwrap()),
            gif_cache: LruCache::new(NonZeroUsize::new(24).unwrap()),
            tex_inflight: HashSet::new(),
            logo_tex,
            has_visible_anim_gif: false,
            tz_offset_minutes: local_tz_offset_minutes(),
            metrics_sampler: MetricsSampler::new(),
            metrics: RuntimeMetrics::default(),
        };

        if show_login_modal {
            app.start_qr_flow(LoginTab::QrDiscord);
        } else {
            app.connect_gateway();
        }
        app
    }

    fn es(&self) -> bool {
        self.cfg.language == Language::Es
    }

    fn start_qr_flow(&mut self, tab: LoginTab) {
        self.stop_qr_flow();
        self.login_tab = tab;
        self.qr_tex = None;
        self.qr_url.clear();
        self.qr_is_error = false;
        self.qr_status = if self.es() {
            "Conectando...".to_string()
        } else {
            "Connecting...".to_string()
        };
        let _guard = self.rt.enter();
        match tab {
            LoginTab::QrDiscord => {
                self.qr_handle = Some(spawn_discord_qr_auth(
                    self.rest.clone(),
                    self.cfg.desktop_user_agent.clone(),
                    self.qr_tx.clone(),
                ));
            }
            LoginTab::QrWifi => {
                self.qr_handle = Some(spawn_wifi_qr_auth(self.qr_tx.clone()));
            }
            _ => {}
        }
    }

    fn stop_qr_flow(&mut self) {
        if let Some(mut h) = self.qr_handle.take() {
            h.cancel();
        }
    }

    fn sync_notify_shared(&self) {
        if let Ok(mut st) = self.notify_shared.lock() {
            st.self_user_id = self.self_user.id.clone();
            st.active_channel_id = self.active_channel_id.clone();
            st.voice_stage_open = self.voice_stage_open;
            st.hidden_in_tray = self.hidden_in_tray;
            st.window_focused = self.window_focused;
            st.es = self.es();
            st.settings = self.cfg.notifications.clone();
            st.dm_names.clear();
            st.dm_is_group.clear();
            for dm in &self.dms {
                st.dm_names.insert(dm.id.clone(), dm.name.clone());
                st.dm_is_group
                    .insert(dm.id.clone(), dm.kind == ChannelKind::GroupDm);
            }
            st.guild_channel_info.clear();
            for g in &self.guilds {
                for ch in &g.channels {
                    st.guild_channel_info
                        .insert(ch.id.clone(), (g.name.clone(), ch.name.clone()));
                }
            }
        }
    }

    fn open_channel_by_id(&mut self, channel_id: &str) {
        if let Some(dm) = self.dms.iter().find(|d| d.id == channel_id).cloned() {
            self.selected_view = SelectedView::Dms;
            self.select_channel(&dm);
            return;
        }
        for (idx, g) in self.guilds.iter().enumerate() {
            if let Some(ch) = g.channels.iter().find(|c| c.id == channel_id).cloned() {
                self.selected_view = SelectedView::Guild(idx);
                self.select_channel(&ch);
                return;
            }
        }
    }

    fn connect_gateway(&mut self) {
        if let Some(old) = self.gw.take() {
            old.try_send(GatewayCommand::Shutdown);
        }
        let token = self.cfg.token.trim().to_string();
        if token.is_empty() {
            return;
        }
        let (raw_tx, mut raw_rx) = mpsc::channel::<GatewayEvent>(256);
        let ui_gw_tx = self.gw_tx.clone();
        let notify_shared = Arc::clone(&self.notify_shared);
        let notifier = self.tray_notifier.clone();
        let ctx_wake = self.egui_ctx.clone();
        self.rt.spawn(async move {
            while let Some(ev) = raw_rx.recv().await {
                if let GatewayEvent::MessageCreate(ref msg) = ev {
                    maybe_dispatch_notification(&notify_shared, &notifier, msg);
                }
                if ui_gw_tx.send(ev).await.is_err() {
                    break;
                }
                ctx_wake.request_repaint();
            }
        });
        let _guard = self.rt.enter();
        self.gw = Some(spawn_gateway(
            token,
            self.cfg.desktop_user_agent.clone(),
            raw_tx,
        ));
    }

    fn apply_new_token(&mut self, token: String) {
        self.stop_qr_flow();
        self.cfg.token = token.trim().to_string();
        let _ = self.cfg.save();
        self.show_login_modal = false;
        self.login_password.clear();
        self.login_mfa_ticket.clear();
        self.login_mfa_code.clear();
        self.login_status.clear();
        self.qr_tex = None;
        self.qr_status.clear();
        self.connect_gateway();
    }

    fn request_texture(&mut self, url: &str) {
        if url.is_empty()
            || self.tex_cache.contains(url)
            || self.gif_cache.contains(url)
            || self.tex_inflight.contains(url)
        {
            return;
        }
        self.tex_inflight.insert(url.to_string());
        let url_owned = url.to_string();
        let rest = self.rest.clone();
        let tx = self.ui_tx.clone();
        let sem = Arc::clone(&self.img_sem);
        let ctx = self.egui_ctx.clone();
        self.rt.spawn(async move {
            let Ok(_permit) = sem.acquire().await else {
                let _ = tx.send(UiAsyncEvent::ImageFailed { url: url_owned }).await;
                return;
            };
            let ok = if let Ok(bytes) = rest.fetch_bytes(&url_owned, 6 * 1024 * 1024).await {
                if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
                    if let Some(frames) = decode_gif_frames(&bytes, 36, 320) {
                        if frames.len() > 1 {
                            let _ = tx
                                .send(UiAsyncEvent::GifAnimLoaded {
                                    url: url_owned.clone(),
                                    frames,
                                })
                                .await;
                            true
                        } else if let Some((w, h, rgba, _)) = frames.into_iter().next() {
                            let _ = tx
                                .send(UiAsyncEvent::ImageLoaded {
                                    url: url_owned.clone(),
                                    width: w,
                                    height: h,
                                    rgba,
                                })
                                .await;
                            true
                        } else {
                            false
                        }
                    } else if let Ok(img) = image::load_from_memory(&bytes) {
                        let thumb = if img.width() > 512 || img.height() > 512 {
                            img.thumbnail(512, 512)
                        } else {
                            img
                        };
                        let rgba = thumb.to_rgba8();
                        let (w, h) = rgba.dimensions();
                        let _ = tx
                            .send(UiAsyncEvent::ImageLoaded {
                                url: url_owned.clone(),
                                width: w as usize,
                                height: h as usize,
                                rgba: rgba.into_raw(),
                            })
                            .await;
                        true
                    } else {
                        false
                    }
                } else if let Ok(img) = image::load_from_memory(&bytes) {
                    let thumb = if img.width() > 512 || img.height() > 512 {
                        img.thumbnail(512, 512)
                    } else {
                        img
                    };
                    let rgba = thumb.to_rgba8();
                    let (w, h) = rgba.dimensions();
                    let _ = tx
                        .send(UiAsyncEvent::ImageLoaded {
                            url: url_owned.clone(),
                            width: w as usize,
                            height: h as usize,
                            rgba: rgba.into_raw(),
                        })
                        .await;
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !ok {
                let _ = tx.send(UiAsyncEvent::ImageFailed { url: url_owned }).await;
            }
            ctx.request_repaint();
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
        self.unread_channels.remove(&ch.id);
        self.mention_channels.remove(&ch.id);
        if ch.kind.is_dm() && self.checked_call_dms.insert(ch.id.clone()) {
            if let Some(gw) = &self.gw {
                gw.try_send(GatewayCommand::CallConnect {
                    channel_id: ch.id.clone(),
                });
            }
        }
        self.sync_notify_shared();

        let token = self.cfg.token.clone();
        let cid = ch.id.clone();
        let gid = ch.guild_id.clone();
        let rest = self.rest.clone();
        let tx = self.ui_tx.clone();
        let ctx = self.egui_ctx.clone();
        self.rt.spawn(async move {
            if let Ok(msgs) = rest.fetch_messages(&token, &cid, &gid, 50).await {
                let _ = tx
                    .send(UiAsyncEvent::MessagesLoaded {
                        channel_id: cid,
                        messages: msgs,
                    })
                    .await;
                ctx.request_repaint();
            }
        });
    }

    fn send_text_content(&mut self, content: String) {
        if content.trim().is_empty() || self.active_channel_id.is_empty() {
            return;
        }
        let token = self.cfg.token.clone();
        let cid = self.active_channel_id.clone();
        let rest = self.rest.clone();
        let tx = self.ui_tx.clone();
        let ctx = self.egui_ctx.clone();
        let es = self.es();
        self.rt.spawn(async move {
            match rest.send_message(&token, &cid, &content).await {
                Ok(msg) => {
                    let _ = tx.send(UiAsyncEvent::MessageSent(msg)).await;
                }
                Err(e) => {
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
            }
            ctx.request_repaint();
        });
    }

    fn send_current_message(&mut self) {
        let content = self.composer_text.trim().to_string();
        let files: Vec<(String, Vec<u8>)> = self
            .pending_attachments
            .drain(..)
            .map(|a| (a.filename, a.bytes))
            .collect();
        if (content.is_empty() && files.is_empty()) || self.active_channel_id.is_empty() {
            return;
        }
        self.composer_text.clear();
        let token = self.cfg.token.clone();
        let cid = self.active_channel_id.clone();
        let rest = self.rest.clone();
        let tx = self.ui_tx.clone();
        let ctx = self.egui_ctx.clone();
        let es = self.es();
        self.rt.spawn(async move {
            let res = if files.is_empty() {
                rest.send_message(&token, &cid, &content).await
            } else {
                rest.send_message_with_attachments(&token, &cid, &content, files)
                    .await
            };
            match res {
                Ok(msg) => {
                    let _ = tx.send(UiAsyncEvent::MessageSent(msg)).await;
                }
                Err(e) => {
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
            }
            ctx.request_repaint();
        });
    }

    fn open_file_picker(&mut self) {
        let tx = self.ui_tx.clone();
        let ctx = self.egui_ctx.clone();
        std::thread::spawn(move || {
            let paths = win_dialog::pick_files_to_upload();
            if paths.is_empty() {
                return;
            }
            let picked = read_paths_to_attachments(paths);
            if !picked.is_empty() {
                let _ = tx.blocking_send(UiAsyncEvent::FilesPicked(picked));
                ctx.request_repaint();
            }
        });
    }

    fn try_paste_clipboard_image(&mut self) {
        let tx = self.ui_tx.clone();
        let ctx = self.egui_ctx.clone();
        std::thread::spawn(move || {
            let Ok(mut cb) = arboard::Clipboard::new() else {
                return;
            };
            let Ok(img) = cb.get_image() else {
                return;
            };
            let Some(rgba) =
                image::RgbaImage::from_raw(img.width as u32, img.height as u32, img.bytes.into_owned())
            else {
                return;
            };
            let mut png = Vec::new();
            if image::DynamicImage::ImageRgba8(rgba)
                .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .is_ok()
            {
                let name = format!("paste_{}.png", now_ms());
                let _ = tx.blocking_send(UiAsyncEvent::FilesPicked(vec![PendingAttachment {
                    filename: name,
                    bytes: png,
                }]));
                ctx.request_repaint();
            }
        });
    }

    fn load_gifs(&mut self, query: String) {
        if self.gif_loading || self.cfg.token.trim().is_empty() {
            return;
        }
        self.gif_loading = true;
        let rest = self.rest.clone();
        let token = self.cfg.token.clone();
        let locale = if self.es() { "es" } else { "en" };
        let tx = self.ui_tx.clone();
        let ctx = self.egui_ctx.clone();
        self.rt.spawn(async move {
            let res = if query.trim().is_empty() {
                rest.fetch_trending_gifs(&token, locale).await
            } else {
                rest.search_gifs(&token, &query, locale).await
            };
            match res {
                Ok(list) => {
                    let _ = tx.send(UiAsyncEvent::GifsLoaded(list)).await;
                }
                Err(e) => {
                    let _ = tx.send(UiAsyncEvent::GifsLoaded(Vec::new())).await;
                    let _ = tx
                        .send(UiAsyncEvent::StatusNotice {
                            text: format!("GIF error: {e}"),
                            is_error: true,
                        })
                        .await;
                }
            }
            ctx.request_repaint();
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
            voice_processing: self.cfg.voice_processing.clone(),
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

    fn all_custom_emojis(&self) -> Vec<CustomEmoji> {
        let mut out = Vec::new();
        for g in &self.guilds {
            for e in &g.emojis {
                out.push(e.clone());
                if out.len() >= 120 {
                    return out;
                }
            }
        }
        out
    }

    fn drain_events(&mut self, ctx: &egui::Context) -> bool {
        let mut dirty = false;

        // Tray events
        let mut tray_actions = Vec::new();
        if let Some(rx) = &self.tray_rx {
            while let Ok(ev) = rx.try_recv() {
                tray_actions.push(ev);
            }
        }
        for ev in tray_actions {
            dirty = true;
            match ev {
                TrayEvent::Restore => {
                    self.hidden_in_tray = false;
                    self.window_focused = true;
                    if !self.voice_stage_open && !self.active_channel_id.is_empty() {
                        self.unread_channels.remove(&self.active_channel_id);
                        self.mention_channels.remove(&self.active_channel_id);
                    }
                    self.sync_notify_shared();
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
                TrayEvent::OpenChannel(cid) => {
                    self.hidden_in_tray = false;
                    self.window_focused = true;
                    self.open_channel_by_id(&cid);
                    self.sync_notify_shared();
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
                TrayEvent::ToggleMute => {
                    self.mic_muted = !self.mic_muted;
                    if let Some(v) = &self.voice {
                        v.try_send(VoiceCommand::SetMuted(self.mic_muted));
                    }
                }
                TrayEvent::ToggleDeafen => {
                    self.deafened = !self.deafened;
                    if let Some(v) = &self.voice {
                        v.try_send(VoiceCommand::SetDeafen(self.deafened));
                    }
                }
                TrayEvent::LeaveVoice => {
                    self.leave_voice();
                }
                TrayEvent::Quit => {
                    self.force_quit = true;
                    self.leave_voice();
                    if let Some(gw) = self.gw.take() {
                        gw.try_send(GatewayCommand::Shutdown);
                    }
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }

        // QR auth events
        while let Ok(ev) = self.qr_rx.try_recv() {
            dirty = true;
            match ev {
                QrAuthEvent::QrReady {
                    url,
                    size,
                    modules,
                    status,
                } => {
                    self.qr_url = url;
                    self.qr_status = status;
                    self.qr_is_error = false;
                    let tex = build_qr_texture(ctx, size, &modules);
                    self.qr_tex = Some(tex);
                }
                QrAuthEvent::Scanned { username } => {
                    self.qr_status = if self.es() {
                        format!("Escaneado por @{username} — confirma en tu teléfono!")
                    } else {
                        format!("Scanned by @{username} — confirm on your phone!")
                    };
                    self.qr_is_error = false;
                }
                QrAuthEvent::Status(s) => {
                    self.qr_status = s;
                    self.qr_is_error = false;
                }
                QrAuthEvent::Success { token } => {
                    self.apply_new_token(token);
                }
                QrAuthEvent::Error(e) => {
                    self.qr_status = e;
                    self.qr_is_error = true;
                }
            }
        }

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
                    self.subscribed_guilds.clear();
                    self.checked_call_dms.clear();
                    if let Some(gw) = &self.gw {
                        for dm in self.dms.iter().take(10) {
                            if self.checked_call_dms.insert(dm.id.clone()) {
                                gw.try_send(GatewayCommand::CallConnect {
                                    channel_id: dm.id.clone(),
                                });
                            }
                        }
                        for g in self.guilds.iter().take(10) {
                            if self.subscribed_guilds.insert(g.id.clone()) {
                                gw.try_send(GatewayCommand::SubscribeGuild {
                                    guild_id: g.id.clone(),
                                });
                            }
                        }
                    }
                    if let Some(first_dm) = self.dms.first().cloned() {
                        if self.active_channel_id.is_empty() {
                            self.select_channel(&first_dm);
                        }
                    }
                    self.sync_notify_shared();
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
                    let from_other =
                        !self.self_user.id.is_empty() && msg.author_id != self.self_user.id;
                    let is_dm = msg.guild_id.is_empty()
                        || self.dms.iter().any(|d| d.id == msg.channel_id);
                    if from_other {
                        let viewing_focused = !self.hidden_in_tray
                            && self.window_focused
                            && !self.voice_stage_open
                            && self.active_channel_id == msg.channel_id;
                        if !viewing_focused {
                            *self
                                .unread_channels
                                .entry(msg.channel_id.clone())
                                .or_insert(0) += 1;
                            if is_dm || msg.mentions_user(&self.self_user.id) {
                                *self
                                    .mention_channels
                                    .entry(msg.channel_id.clone())
                                    .or_insert(0) += 1;
                            }
                        }
                        if let Some(dm) = self.dms.iter_mut().find(|d| d.id == msg.channel_id) {
                            dm.last_message_id = msg.id.clone();
                            sort_dm_channels_desc(&mut self.dms);
                        }
                    }
                    let entry = self.messages.entry(msg.channel_id.clone()).or_default();
                    if !entry.iter().any(|m| m.id == msg.id) {
                        entry.push(msg);
                        if entry.len() > 150 {
                            let drop_n = entry.len() - 150;
                            entry.drain(..drop_n);
                        }
                    }
                }
                GatewayEvent::MessageUpdate(upd) => {
                    if let Some(entry) = self.messages.get_mut(&upd.channel_id) {
                        if let Some(existing) = entry.iter_mut().find(|m| m.id == upd.id) {
                            // Discord often sends partial MESSAGE_UPDATE packets containing only embeds/attachments.
                            if !upd.content.is_empty() {
                                existing.content = upd.content;
                            }
                            if !upd.embeds.is_empty() {
                                existing.embeds = upd.embeds;
                            }
                            if !upd.attachments.is_empty() {
                                existing.attachments = upd.attachments;
                            }
                        }
                    }
                }
                GatewayEvent::MessageDelete {
                    channel_id,
                    message_id,
                } => {
                    if let Some(entry) = self.messages.get_mut(&channel_id) {
                        entry.retain(|m| m.id != message_id);
                    }
                }
                GatewayEvent::VoiceStatesBulk { peers, streams } => {
                    for peer in peers {
                        self.voice_peers.insert(peer.user_id.clone(), peer);
                    }
                    for st in streams {
                        if !self.streams.iter().any(|s| s.stream_key == st.stream_key) {
                            self.streams.push(st);
                        }
                    }
                }
                GatewayEvent::CallStateUpdate { channel_id, peers } => {
                    self.voice_peers.retain(|_, p| p.channel_id != channel_id);
                    self.streams
                        .retain(|s| s.channel_id != channel_id || s.is_self);
                    for peer in peers {
                        if peer.self_stream {
                            let sk = LiveStreamInfo::build_stream_key(
                                "",
                                &peer.channel_id,
                                &peer.user_id,
                            );
                            if !self.streams.iter().any(|s| s.stream_key == sk) {
                                self.streams.push(LiveStreamInfo {
                                    stream_key: sk,
                                    guild_id: String::new(),
                                    channel_id: peer.channel_id.clone(),
                                    owner_user_id: peer.user_id.clone(),
                                    owner_name: peer.display_name.clone(),
                                    viewer_count: 0,
                                    is_self: peer.user_id == self.self_user.id,
                                });
                            }
                        }
                        self.voice_peers.insert(peer.user_id.clone(), peer);
                    }
                }
                GatewayEvent::CallDelete { channel_id } => {
                    self.voice_peers.retain(|_, p| p.channel_id != channel_id);
                    self.streams.retain(|s| s.channel_id != channel_id);
                }
                GatewayEvent::ProfilesResolved(profs) => {
                    for p in profs {
                        let name = p.best_name().to_string();
                        let av = p.avatar_url(128).unwrap_or_default();
                        if let Some(vp) = self.voice_peers.get_mut(&p.id) {
                            vp.display_name = name.clone();
                            if !av.is_empty() {
                                vp.avatar_url = av;
                            }
                        }
                        for st in &mut self.streams {
                            if st.owner_user_id == p.id {
                                st.owner_name = name.clone();
                            }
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
                        self.streams
                            .retain(|s| !(s.owner_user_id == peer.user_id && !s.is_self));
                    } else {
                        if peer.self_stream {
                            let sk = LiveStreamInfo::build_stream_key(
                                &peer.guild_id,
                                &peer.channel_id,
                                &peer.user_id,
                            );
                            if !self.streams.iter().any(|s| s.stream_key == sk) {
                                self.streams.push(LiveStreamInfo {
                                    stream_key: sk,
                                    guild_id: peer.guild_id.clone(),
                                    channel_id: peer.channel_id.clone(),
                                    owner_user_id: peer.user_id.clone(),
                                    owner_name: peer.display_name.clone(),
                                    viewer_count: 0,
                                    is_self: peer.user_id == self.self_user.id,
                                });
                            }
                        } else if !is_self {
                            self.streams.retain(|s| {
                                !(s.owner_user_id == peer.user_id
                                    && s.channel_id == peer.channel_id
                                    && !s.is_self)
                            });
                        }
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
                    self.sync_notify_shared();
                }
                UiAsyncEvent::DmsLoaded(dms) => {
                    self.dms = dms;
                    if let Some(gw) = &self.gw {
                        for dm in self.dms.iter().take(10) {
                            if self.checked_call_dms.insert(dm.id.clone()) {
                                gw.try_send(GatewayCommand::CallConnect {
                                    channel_id: dm.id.clone(),
                                });
                            }
                        }
                    }
                    self.sync_notify_shared();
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
                UiAsyncEvent::GifAnimLoaded { url, frames } => {
                    self.tex_inflight.remove(&url);
                    let mut tex_frames = Vec::with_capacity(frames.len());
                    let mut total_ms = 0u64;
                    for (idx, (w, h, rgba, delay)) in frames.into_iter().enumerate() {
                        let img = ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                        let key = format!("{url}#{idx}");
                        let tex = ctx.load_texture(&key, img, TextureOptions::LINEAR);
                        tex_frames.push((tex, delay));
                        total_ms += delay;
                    }
                    if !tex_frames.is_empty() {
                        self.gif_cache.put(
                            url,
                            AnimatedGif {
                                frames: tex_frames,
                                total_ms,
                            },
                        );
                    }
                }
                UiAsyncEvent::ImageFailed { url } => {
                    self.tex_inflight.remove(&url);
                }
                UiAsyncEvent::FilesPicked(mut files) => {
                    for f in files.drain(..) {
                        if self.pending_attachments.len() < 10 {
                            self.pending_attachments.push(f);
                        }
                    }
                }
                UiAsyncEvent::GifsLoaded(list) => {
                    self.gif_loading = false;
                    self.gif_results = list;
                }
                UiAsyncEvent::MessageSent(msg) => {
                    let entry = self.messages.entry(msg.channel_id.clone()).or_default();
                    if !entry.iter().any(|m| m.id == msg.id) {
                        entry.push(msg);
                    }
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

        if let Some(t) = &self.tray {
            t.sync_state(
                self.mic_muted,
                self.deafened,
                !self.active_voice_channel_id.is_empty(),
            );
        }

        dirty
    }
}

fn read_paths_to_attachments(paths: Vec<PathBuf>) -> Vec<PendingAttachment> {
    let mut out = Vec::new();
    for p in paths.into_iter().take(10) {
        if let Ok(meta) = std::fs::metadata(&p) {
            if meta.len() > 25 * 1024 * 1024 {
                continue;
            }
        }
        if let Ok(bytes) = std::fs::read(&p) {
            let filename = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file.bin")
                .to_string();
            out.push(PendingAttachment { filename, bytes });
        }
    }
    out
}

fn build_qr_texture(ctx: &egui::Context, size: usize, modules: &[bool]) -> TextureHandle {
    let quiet = 4usize;
    let total = size + quiet * 2;
    let mut rgba = vec![255u8; total * total * 4];
    for y in 0..size {
        for x in 0..size {
            if modules.get(y * size + x).copied().unwrap_or(false) {
                let idx = ((y + quiet) * total + (x + quiet)) * 4;
                rgba[idx] = 17;
                rgba[idx + 1] = 19;
                rgba[idx + 2] = 26;
                rgba[idx + 3] = 255;
            }
        }
    }
    let img = ColorImage::from_rgba_unmultiplied([total, total], &rgba);
    ctx.load_texture("potacord_qr", img, TextureOptions::NEAREST)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn decode_gif_frames(
    bytes: &[u8],
    max_frames: usize,
    max_dim: u32,
) -> Option<Vec<(usize, usize, Vec<u8>, u64)>> {
    use image::AnimationDecoder;
    use image::codecs::gif::GifDecoder;
    let decoder = GifDecoder::new(std::io::Cursor::new(bytes)).ok()?;
    let raw_frames = decoder.into_frames().collect_frames().ok()?;
    if raw_frames.is_empty() {
        return None;
    }
    let total = raw_frames.len();
    let step = if total > max_frames {
        (total as f32 / max_frames as f32).ceil() as usize
    } else {
        1
    };
    let mut out = Vec::with_capacity(total.min(max_frames));
    for frame in raw_frames.into_iter().step_by(step).take(max_frames) {
        let (num, den) = frame.delay().numer_denom_ms();
        let delay = if den == 0 {
            100u64
        } else {
            ((num as u64) / (den as u64)).clamp(50, 1000)
        } * (step as u64);
        let buf = frame.into_buffer();
        let (w, h) = buf.dimensions();
        let (tw, th, rgba) = if w > max_dim || h > max_dim {
            let scaled = image::DynamicImage::ImageRgba8(buf).thumbnail(max_dim, max_dim).to_rgba8();
            let (nw, nh) = scaled.dimensions();
            (nw as usize, nh as usize, scaled.into_raw())
        } else {
            (w as usize, h as usize, buf.into_raw())
        };
        out.push((tw, th, rgba, delay.clamp(50, 1500)));
    }
    Some(out)
}

#[cfg(windows)]
fn local_tz_offset_minutes() -> i32 {
    #[repr(C)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        ms: u16,
    }
    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: SystemTime,
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: SystemTime,
        daylight_bias: i32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetTimeZoneInformation(lp_tzi: *mut TimeZoneInformation) -> u32;
    }
    unsafe {
        let mut tzi = std::mem::zeroed::<TimeZoneInformation>();
        let id = GetTimeZoneInformation(&mut tzi);
        let extra = if id == 2 {
            tzi.daylight_bias
        } else {
            tzi.standard_bias
        };
        // Windows bias is UTC - local in minutes, so local = UTC - (bias + extra).
        -(tzi.bias + extra)
    }
}

#[cfg(not(windows))]
fn local_tz_offset_minutes() -> i32 {
    0
}

fn format_local_hhmm(iso_ts: &str, tz_offset_min: i32) -> String {
    if iso_ts.len() < 16 {
        return String::new();
    }
    let Ok(hh) = iso_ts[11..13].parse::<i32>() else {
        return iso_ts[11..16].to_string();
    };
    let Ok(mm) = iso_ts[14..16].parse::<i32>() else {
        return iso_ts[11..16].to_string();
    };
    let total = (hh * 60 + mm + tz_offset_min).rem_euclid(24 * 60);
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// Parses inline custom Discord emojis `<:name:id>` and `<a:name:id>`.
enum TextSpan {
    Text(String),
    Emoji { id: String, animated: bool },
}

fn parse_inline_emojis(input: &str) -> Vec<TextSpan> {
    let mut out = Vec::new();
    let mut rest = input;
    while let Some(start) = rest.find('<') {
        if start > 0 {
            out.push(TextSpan::Text(rest[..start].to_string()));
        }
        let after = &rest[start..];
        if let Some(end) = after.find('>') {
            let inner = &after[1..end];
            let (animated, body) = if let Some(b) = inner.strip_prefix("a:") {
                (true, b)
            } else if let Some(b) = inner.strip_prefix(':') {
                (false, b)
            } else {
                (false, "")
            };
            if let Some((_name, id)) = body.split_once(':') {
                if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                    out.push(TextSpan::Emoji {
                        id: id.to_string(),
                        animated,
                    });
                    rest = &after[end + 1..];
                    continue;
                }
            }
            out.push(TextSpan::Text(after[..=end].to_string()));
            rest = &after[end + 1..];
        } else {
            out.push(TextSpan::Text(after.to_string()));
            rest = "";
        }
    }
    if !rest.is_empty() {
        out.push(TextSpan::Text(rest.to_string()));
    }
    out
}

impl eframe::App for PotacordApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Minimize to system tray on [X] close so calls stay alive in the background!
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.cfg.minimize_to_tray && !self.force_quit && self.tray.is_some() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                self.hidden_in_tray = true;
                self.window_focused = false;
                self.sync_notify_shared();
            }
        }

        let focused_now = ctx.input(|i| i.focused);
        if focused_now != self.window_focused {
            self.window_focused = focused_now;
            if focused_now && !self.hidden_in_tray && !self.voice_stage_open && !self.active_channel_id.is_empty() {
                self.unread_channels.remove(&self.active_channel_id);
                self.mention_channels.remove(&self.active_channel_id);
            }
            self.sync_notify_shared();
        }

        // Handle dropped files anywhere on the window.
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if !dropped.is_empty() && !self.active_channel_id.is_empty() {
            let tx = self.ui_tx.clone();
            let ctx_c = ctx.clone();
            std::thread::spawn(move || {
                let picked = read_paths_to_attachments(dropped);
                if !picked.is_empty() {
                    let _ = tx.blocking_send(UiAsyncEvent::FilesPicked(picked));
                    ctx_c.request_repaint();
                }
            });
        }

        // Handle Ctrl+V paste of clipboard image (only when not in login modal).
        if !self.show_login_modal && !self.active_channel_id.is_empty() {
            let ctrl_v = ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::V));
            if ctrl_v {
                self.try_paste_clipboard_image();
            }
        }

        let dirty = self.drain_events(ctx);

        // When hidden in tray: do NOT schedule periodic repaints -> ~0% UI/GPU CPU!
        if self.hidden_in_tray {
            return;
        }

        self.metrics = self.metrics_sampler.poll();
        let prev_anim = self.has_visible_anim_gif;
        self.has_visible_anim_gif = false;

        if self.watching_stream {
            ctx.request_repaint_after(std::time::Duration::from_millis(33));
        } else if prev_anim {
            ctx.request_repaint_after(std::time::Duration::from_millis(66));
        } else if self.show_login_modal {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        } else if self.voice_status == VoiceStatus::Connected || dirty {
            ctx.request_repaint_after(std::time::Duration::from_millis(180));
        } else {
            ctx.request_repaint_after(std::time::Duration::from_secs(2));
        }

        let pal = theme::palette_for(self.cfg.theme);
        let es = self.es();

        // Top bar
        egui::TopBottomPanel::top("top_bar")
            .exact_height(46.0)
            .frame(Frame::new().fill(pal.rail).inner_margin(Margin::symmetric(12, 6)))
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    if let Some(logo) = &self.logo_tex {
                        ui.image((logo.id(), Vec2::new(26.0, 26.0)));
                    }
                    ui.label(
                        RichText::new("Potacord")
                            .strong()
                            .size(16.0)
                            .color(pal.accent),
                    );
                    ui.separator();
                    let header_title =
                        if self.voice_stage_open && !self.active_voice_channel_id.is_empty() {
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
                        if ui
                            .button(RichText::new(if es { "Cuenta" } else { "Login" }).color(pal.muted))
                            .clicked()
                        {
                            self.show_login_modal = true;
                            if matches!(self.login_tab, LoginTab::QrDiscord | LoginTab::QrWifi) {
                                self.start_qr_flow(self.login_tab);
                            }
                        }
                        ui.separator();
                        pill(
                            ui,
                            &format!("CPU {:.1}%", self.metrics.cpu_percent),
                            if self.metrics.cpu_percent < 2.0 {
                                pal.green
                            } else {
                                pal.yellow
                            },
                            if self.metrics.cpu_percent < 2.0 {
                                pal.green_soft
                            } else {
                                pal.card
                            },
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
                        let dm_mentions: u32 = self
                            .dms
                            .iter()
                            .filter_map(|d| self.mention_channels.get(&d.id))
                            .sum();
                        let dm_has_unread = self
                            .dms
                            .iter()
                            .any(|d| self.unread_channels.get(&d.id).copied().unwrap_or(0) > 0);
                        let dm_voice_count: usize = self
                            .voice_peers
                            .values()
                            .filter(|p| {
                                p.guild_id.is_empty()
                                    && self.dms.iter().any(|d| d.id == p.channel_id)
                            })
                            .count();
                        let dm_sel = self.selected_view == SelectedView::Dms;
                        let dm_btn =
                            egui::Button::new(RichText::new("DM").strong().color(pal.text))
                                .min_size(Vec2::new(48.0, 48.0))
                                .corner_radius(CornerRadius::same(if dm_sel { 12 } else { 24 }))
                                .fill(if dm_sel { pal.accent } else { pal.card });
                        let dm_tip = if dm_voice_count > 0 {
                            if es {
                                format!("Mensajes Directos\n🔊 {dm_voice_count} en llamada")
                            } else {
                                format!("Direct Messages\n🔊 {dm_voice_count} in call")
                            }
                        } else if es {
                            "Mensajes Directos".to_string()
                        } else {
                            "Direct Messages".to_string()
                        };
                        let dm_resp = ui.add(dm_btn).on_hover_text(dm_tip);
                        draw_rail_badge(ui, dm_resp.rect, dm_mentions, dm_has_unread, &pal);
                        draw_rail_voice_badge(ui, dm_resp.rect, dm_voice_count, &pal);
                        if dm_resp.clicked() {
                            self.selected_view = SelectedView::Dms;
                        }
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(6.0);

                        for idx in 0..self.guilds.len() {
                            let is_sel = self.selected_view == SelectedView::Guild(idx);
                            let gid_for_vc = self.guilds[idx].id.as_str();
                            let g_voice_count = self
                                .voice_peers
                                .values()
                                .filter(|p| p.guild_id == gid_for_vc)
                                .count();
                            let g_mentions: u32 = self.guilds[idx]
                                .channels
                                .iter()
                                .filter_map(|c| self.mention_channels.get(&c.id))
                                .sum();
                            let g_has_unread = self.guilds[idx].channels.iter().any(|c| {
                                self.unread_channels.get(&c.id).copied().unwrap_or(0) > 0
                            });
                            let initials: String = self.guilds[idx]
                                .name
                                .split_whitespace()
                                .filter_map(|w| w.chars().next())
                                .take(2)
                                .collect();
                            let lbl = if initials.is_empty() {
                                "G".to_string()
                            } else {
                                initials
                            };
                            let btn =
                                egui::Button::new(RichText::new(lbl).strong().color(pal.text))
                                    .min_size(Vec2::new(48.0, 48.0))
                                    .corner_radius(CornerRadius::same(if is_sel { 12 } else { 24 }))
                                    .fill(if is_sel { pal.accent } else { pal.card });
                            let hover_txt = if g_voice_count > 0 {
                                if es {
                                    format!("{}\n🔊 {g_voice_count} en voz", self.guilds[idx].name)
                                } else {
                                    format!("{}\n🔊 {g_voice_count} in voice", self.guilds[idx].name)
                                }
                            } else {
                                self.guilds[idx].name.clone()
                            };
                            let resp = ui.add(btn).on_hover_text(hover_txt);
                            draw_rail_badge(ui, resp.rect, g_mentions, g_has_unread, &pal);
                            draw_rail_voice_badge(ui, resp.rect, g_voice_count, &pal);
                            if resp.clicked() {
                                self.selected_view = SelectedView::Guild(idx);
                                let gid = self.guilds[idx].id.clone();
                                if self.subscribed_guilds.insert(gid.clone()) {
                                    if let Some(gw) = &self.gw {
                                        gw.try_send(GatewayCommand::SubscribeGuild {
                                            guild_id: gid.clone(),
                                        });
                                    }
                                }
                                if self.guilds[idx].channels.is_empty() {
                                    let gid = self.guilds[idx].id.clone();
                                    let token = self.cfg.token.clone();
                                    let rest = self.rest.clone();
                                    let tx = self.ui_tx.clone();
                                    self.rt.spawn(async move {
                                        if let Ok(chs) =
                                            rest.fetch_guild_channels(&token, &gid).await
                                        {
                                            let _ = tx
                                                .send(UiAsyncEvent::GuildChannelsLoaded {
                                                    guild_id: gid,
                                                    channels: chs,
                                                })
                                                .await;
                                        }
                                    });
                                }
                            }
                            ui.add_space(6.0);
                        }
                    });
                });
            });

        // Second column: Channels / DMs + voice peer presence + bottom voice dock
        egui::SidePanel::left("channel_list")
            .exact_width(248.0)
            .resizable(false)
            .frame(Frame::new().fill(pal.sidebar).inner_margin(Margin::symmetric(8, 8)))
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    let title = match self.selected_view {
                        SelectedView::Dms => if es {
                            "Mensajes Directos"
                        } else {
                            "Direct Messages"
                        }
                        .to_string(),
                        SelectedView::Guild(i) => {
                            self.guilds.get(i).map(|g| g.name.clone()).unwrap_or_default()
                        }
                    };
                    ui.label(RichText::new(title).strong().size(15.0).color(pal.text));
                    ui.separator();

                    let avail_h = (ui.available_height() - 108.0).max(80.0);
                    let mut sidebar_urls_to_fetch: Vec<String> = Vec::new();
                    ScrollArea::vertical().max_height(avail_h).show(ui, |ui| {
                        let mut clicked_ch: Option<Channel> = None;
                        match self.selected_view {
                            SelectedView::Dms => {
                                for dm in &self.dms {
                                    let sel =
                                        dm.id == self.active_channel_id && !self.voice_stage_open;
                                    let unread =
                                        self.unread_channels.get(&dm.id).copied().unwrap_or(0);
                                    let mentions =
                                        self.mention_channels.get(&dm.id).copied().unwrap_or(0);
                                    let mut dm_peers: Vec<&VoicePeer> = self
                                        .voice_peers
                                        .values()
                                        .filter(|p| p.channel_id == dm.id)
                                        .collect();
                                    dm_peers.sort_by(|a, b| {
                                        b.speaking
                                            .cmp(&a.speaking)
                                            .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
                                    });
                                    let badge = if dm.kind == ChannelKind::GroupDm {
                                        "👥 "
                                    } else {
                                        "@ "
                                    };
                                    let mut rt = RichText::new(format!("{badge}{}", dm.name))
                                        .color(if sel || unread > 0 || !dm_peers.is_empty() {
                                            pal.text
                                        } else {
                                            pal.muted
                                        });
                                    if unread > 0 {
                                        rt = rt.strong();
                                    }
                                    ui.horizontal(|ui| {
                                        if ui.selectable_label(sel, rt).clicked() {
                                            clicked_ch = Some(dm.clone());
                                        }
                                        if mentions > 0 || !dm_peers.is_empty() {
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if mentions > 0 {
                                                        pill(
                                                            ui,
                                                            &mentions.min(99).to_string(),
                                                            Color32::WHITE,
                                                            pal.red,
                                                        );
                                                    }
                                                    if !dm_peers.is_empty() {
                                                        pill(
                                                            ui,
                                                            &format!("📞 {}", dm_peers.len()),
                                                            pal.green,
                                                            pal.green_soft,
                                                        );
                                                    }
                                                },
                                            );
                                        }
                                    });
                                    for peer in dm_peers {
                                        render_sidebar_voice_peer(
                                            ui,
                                            peer,
                                            &dm.id,
                                            &self.streams,
                                            &mut self.tex_cache,
                                            &mut sidebar_urls_to_fetch,
                                            &pal,
                                        );
                                    }
                                }
                            }
                            SelectedView::Guild(i) => {
                                if let Some(g) = self.guilds.get(i) {
                                    for ch in &g.channels {
                                        match ch.kind {
                                            ChannelKind::Category => {
                                                ui.add_space(6.0);
                                                ui.label(
                                                    RichText::new(ch.name.to_uppercase())
                                                        .small()
                                                        .color(pal.muted),
                                                );
                                            }
                                            ChannelKind::Text => {
                                                let sel = ch.id == self.active_channel_id
                                                    && !self.voice_stage_open;
                                                let unread = self
                                                    .unread_channels
                                                    .get(&ch.id)
                                                    .copied()
                                                    .unwrap_or(0);
                                                let mentions = self
                                                    .mention_channels
                                                    .get(&ch.id)
                                                    .copied()
                                                    .unwrap_or(0);
                                                let mut rt = RichText::new(format!("# {}", ch.name))
                                                    .color(if sel || unread > 0 {
                                                        pal.text
                                                    } else {
                                                        pal.muted
                                                    });
                                                if unread > 0 {
                                                    rt = rt.strong();
                                                }
                                                ui.horizontal(|ui| {
                                                    if ui.selectable_label(sel, rt).clicked() {
                                                        clicked_ch = Some(ch.clone());
                                                    }
                                                    if mentions > 0 {
                                                        ui.with_layout(
                                                            Layout::right_to_left(Align::Center),
                                                            |ui| {
                                                                pill(
                                                                    ui,
                                                                    &mentions.min(99).to_string(),
                                                                    Color32::WHITE,
                                                                    pal.red,
                                                                );
                                                            },
                                                        );
                                                    }
                                                });
                                            }
                                            ChannelKind::Voice => {
                                                let in_vc = ch.id == self.active_voice_channel_id;
                                                let mut vc_peers: Vec<&VoicePeer> = self
                                                    .voice_peers
                                                    .values()
                                                    .filter(|p| p.channel_id == ch.id)
                                                    .collect();
                                                vc_peers.sort_by(|a, b| {
                                                    b.speaking
                                                        .cmp(&a.speaking)
                                                        .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
                                                });
                                                ui.horizontal(|ui| {
                                                    if ui
                                                        .selectable_label(
                                                            in_vc,
                                                            RichText::new(format!("🔊 {}", ch.name))
                                                                .color(if in_vc {
                                                                    pal.green
                                                                } else if !vc_peers.is_empty() {
                                                                    pal.text
                                                                } else {
                                                                    pal.muted
                                                                }),
                                                        )
                                                        .clicked()
                                                    {
                                                        clicked_ch = Some(ch.clone());
                                                    }
                                                    if !vc_peers.is_empty() {
                                                        ui.with_layout(
                                                            Layout::right_to_left(Align::Center),
                                                            |ui| {
                                                                pill(
                                                                    ui,
                                                                    &vc_peers.len().to_string(),
                                                                    if in_vc {
                                                                        pal.green
                                                                    } else {
                                                                        pal.text
                                                                    },
                                                                    if in_vc {
                                                                        pal.green_soft
                                                                    } else {
                                                                        pal.card
                                                                    },
                                                                );
                                                            },
                                                        );
                                                    }
                                                });
                                                for peer in vc_peers {
                                                    render_sidebar_voice_peer(
                                                        ui,
                                                        peer,
                                                        &ch.id,
                                                        &self.streams,
                                                        &mut self.tex_cache,
                                                        &mut sidebar_urls_to_fetch,
                                                        &pal,
                                                    );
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
                    for u in sidebar_urls_to_fetch {
                        self.request_texture(&u);
                    }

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
                            if ui.small_button("Stage").clicked() {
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
                    let meter = (self.self_rms * 8.0).clamp(0.0, 1.0);
                    let bar = egui::ProgressBar::new(meter)
                        .desired_height(5.0)
                        .fill(if self.self_speaking {
                            pal.green
                        } else {
                            pal.accent
                        });
                    ui.add(bar);
                });
            });

        // Main panel
        egui::CentralPanel::default()
            .frame(Frame::new().fill(pal.bg).inner_margin(Margin::symmetric(14, 10)))
            .show(ctx, |ui| {
                if !self.banner_text.is_empty() {
                    let bfg = if self.banner_is_error {
                        pal.red
                    } else {
                        pal.green
                    };
                    let bbg = if self.banner_is_error {
                        pal.red_soft
                    } else {
                        pal.green_soft
                    };
                    Frame::new()
                        .fill(bbg)
                        .stroke(Stroke::new(1.0_f32, bfg))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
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

        if self.show_emoji_picker {
            self.render_emoji_picker(ctx, &pal, es);
        }
        if self.show_gif_picker {
            self.render_gif_picker(ctx, &pal, es);
        }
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

        if self.active_is_dm {
            let mut dm_peers: Vec<VoicePeer> = self
                .voice_peers
                .values()
                .filter(|p| p.channel_id == cid)
                .cloned()
                .collect();
            dm_peers.sort_by(|a, b| {
                b.speaking
                    .cmp(&a.speaking)
                    .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
            });
            let mut banner_urls: Vec<String> = Vec::new();
            if self.active_voice_channel_id == cid {
                ui.horizontal(|ui| {
                    if ui
                        .button(
                            RichText::new(if es {
                                "🔊 En llamada — Abrir Stage"
                            } else {
                                "🔊 In call — Open Stage"
                            })
                            .color(pal.green)
                            .strong(),
                        )
                        .clicked()
                    {
                        self.voice_stage_open = true;
                    }
                });
            } else if !dm_peers.is_empty() {
                Frame::new()
                    .fill(pal.green_soft)
                    .stroke(Stroke::new(1.0_f32, pal.green))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(if es {
                                    format!("📞 Llamada activa ({})", dm_peers.len())
                                } else {
                                    format!("📞 Active call ({})", dm_peers.len())
                                })
                                .strong()
                                .color(pal.green),
                            );
                            for peer in &dm_peers {
                                if !peer.avatar_url.is_empty() {
                                    if let Some(tex) = self.tex_cache.get(&peer.avatar_url) {
                                        ui.image((tex.id(), Vec2::new(22.0, 22.0)));
                                    } else {
                                        banner_urls.push(peer.avatar_url.clone());
                                    }
                                }
                                let is_live = peer.self_stream
                                    || self.streams.iter().any(|s| {
                                        s.channel_id == cid && s.owner_user_id == peer.user_id
                                    });
                                let suffix = if peer.self_deaf {
                                    " 🔕"
                                } else if peer.self_mute {
                                    " 🔇"
                                } else {
                                    ""
                                };
                                ui.label(
                                    RichText::new(format!("{}{suffix}", peer.display_name))
                                        .small()
                                        .color(pal.text),
                                );
                                if is_live {
                                    pill(ui, "LIVE", pal.red, pal.red_soft);
                                }
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .button(
                                        RichText::new(if es {
                                            "📞 Unirse a la llamada"
                                        } else {
                                            "📞 Join Call"
                                        })
                                        .strong()
                                        .color(pal.green),
                                    )
                                    .clicked()
                                {
                                    let name = self.active_channel_name.clone();
                                    self.join_voice("", &cid, &name);
                                }
                            });
                        });
                    });
            } else {
                ui.horizontal(|ui| {
                    if ui
                        .button(
                            RichText::new(if es { "📞 Llamar DM" } else { "📞 Call DM" })
                                .color(pal.green),
                        )
                        .clicked()
                    {
                        let name = self.active_channel_name.clone();
                        self.join_voice("", &cid, &name);
                    }
                });
            }
            for u in banner_urls {
                self.request_texture(&u);
            }
            ui.add_space(4.0);
        }

        let msgs = self.messages.get(&cid).cloned().unwrap_or_default();
        let mut urls_to_fetch = Vec::new();
        let now_t = now_ms();
        let tz_min = self.tz_offset_minutes;
        let mut drew_anim = false;
        let attach_bar_h = if self.pending_attachments.is_empty() {
            0.0
        } else {
            34.0
        };
        let scroll_h = (ui.available_height() - 50.0 - attach_bar_h).max(80.0);
        ScrollArea::vertical()
            .stick_to_bottom(true)
            .max_height(scroll_h)
            .show(ui, |ui| {
                for m in &msgs {
                    if let (Some(ra), Some(rp)) = (&m.reply_author, &m.reply_preview) {
                        ui.horizontal(|ui| {
                            ui.add_space(42.0);
                            ui.label(
                                RichText::new(format!("↳ @{ra}: {rp}"))
                                    .small()
                                    .color(pal.muted),
                            );
                        });
                    }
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
                                let hhmm = format_local_hhmm(&m.timestamp, tz_min);
                                if !hhmm.is_empty() {
                                    ui.label(RichText::new(hhmm).small().color(pal.muted));
                                }
                            });

                            let trimmed = m.content.trim();
                            let direct_url = if is_direct_media_url(trimmed) {
                                Some(trimmed)
                            } else {
                                None
                            };
                            let matches_embed_url = !trimmed.is_empty()
                                && m.embeds.iter().any(|e| {
                                    e.url == trimmed
                                        || e.image_url == trimmed
                                        || e.thumbnail_url == trimmed
                                });
                            let direct_already_in_media = direct_url.is_some_and(|u| {
                                m.attachments.iter().any(|a| a.url == u)
                                    || m.embeds.iter().any(|e| e.best_image_url() == Some(u))
                            });
                            let hide_raw_url = matches_embed_url
                                || direct_url.is_some_and(|u| {
                                    self.gif_cache.contains(u) || self.tex_cache.contains(u)
                                });

                            if !m.content.is_empty() && !hide_raw_url {
                                let spans = parse_inline_emojis(&m.content);
                                let has_custom =
                                    spans.iter().any(|s| matches!(s, TextSpan::Emoji { .. }));
                                if !has_custom {
                                    ui.label(RichText::new(&m.content).color(pal.text));
                                } else {
                                    ui.horizontal_wrapped(|ui| {
                                        for sp in spans {
                                            match sp {
                                                TextSpan::Text(t) => {
                                                    ui.label(RichText::new(t).color(pal.text));
                                                }
                                                TextSpan::Emoji { id, animated } => {
                                                    let ext = if animated { "gif" } else { "png" };
                                                    let url = format!(
                                                        "https://cdn.discordapp.com/emojis/{id}.{ext}?size=48"
                                                    );
                                                    if let Some(gif) = self.gif_cache.get(&url) {
                                                        let tex = gif.current_texture(now_t);
                                                        ui.image((tex.id(), Vec2::new(22.0, 22.0)));
                                                        drew_anim = true;
                                                    } else if let Some(tex) = self.tex_cache.get(&url) {
                                                        ui.image((tex.id(), Vec2::new(22.0, 22.0)));
                                                    } else {
                                                        urls_to_fetch.push(url);
                                                        ui.label(
                                                            RichText::new("🙂")
                                                                .small()
                                                                .color(pal.muted),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    });
                                }
                            }

                            if let Some(u) = direct_url {
                                if !direct_already_in_media {
                                    if let Some(gif) = self.gif_cache.get(u) {
                                        let tex = gif.current_texture(now_t);
                                        let sz = tex.size_vec2();
                                        let scale = (360.0 / sz.x.max(1.0))
                                            .min(240.0 / sz.y.max(1.0))
                                            .min(1.0);
                                        ui.image((tex.id(), sz * scale));
                                        drew_anim = true;
                                    } else if let Some(tex) = self.tex_cache.get(u) {
                                        let sz = tex.size_vec2();
                                        let scale = (360.0 / sz.x.max(1.0))
                                            .min(240.0 / sz.y.max(1.0))
                                            .min(1.0);
                                        ui.image((tex.id(), sz * scale));
                                    } else {
                                        urls_to_fetch.push(u.to_string());
                                    }
                                }
                            }

                            for att in &m.attachments {
                                if att.is_image() {
                                    if let Some(gif) = self.gif_cache.get(&att.url) {
                                        let tex = gif.current_texture(now_t);
                                        let sz = tex.size_vec2();
                                        let scale = (360.0 / sz.x.max(1.0))
                                            .min(240.0 / sz.y.max(1.0))
                                            .min(1.0);
                                        ui.image((tex.id(), sz * scale));
                                        drew_anim = true;
                                    } else if let Some(tex) = self.tex_cache.get(&att.url) {
                                        let sz = tex.size_vec2();
                                        let scale = (360.0 / sz.x.max(1.0))
                                            .min(240.0 / sz.y.max(1.0))
                                            .min(1.0);
                                        ui.image((tex.id(), sz * scale));
                                    } else {
                                        urls_to_fetch.push(att.url.clone());
                                        ui.label(
                                            RichText::new(format!("🖼 {}", att.filename))
                                                .small()
                                                .color(pal.muted),
                                        );
                                    }
                                } else {
                                    ui.label(
                                        RichText::new(format!("📎 {}", att.filename))
                                            .small()
                                            .color(pal.accent),
                                    );
                                }
                            }
                            for emb in &m.embeds {
                                if let Some(img_url) = emb.best_image_url() {
                                    if let Some(gif) = self.gif_cache.get(img_url) {
                                        let tex = gif.current_texture(now_t);
                                        let sz = tex.size_vec2();
                                        let scale = (320.0 / sz.x.max(1.0))
                                            .min(220.0 / sz.y.max(1.0))
                                            .min(1.0);
                                        ui.image((tex.id(), sz * scale));
                                        drew_anim = true;
                                    } else if let Some(tex) = self.tex_cache.get(img_url) {
                                        let sz = tex.size_vec2();
                                        let scale = (320.0 / sz.x.max(1.0))
                                            .min(220.0 / sz.y.max(1.0))
                                            .min(1.0);
                                        ui.image((tex.id(), sz * scale));
                                    } else {
                                        urls_to_fetch.push(img_url.to_string());
                                        if !emb.title.is_empty() {
                                            ui.label(
                                                RichText::new(&emb.title).small().color(pal.accent),
                                            );
                                        }
                                    }
                                }
                            }
                        });
                    });
                    ui.add_space(6.0);
                }
            });
        if drew_anim {
            self.has_visible_anim_gif = true;
        }
        for u in urls_to_fetch {
            self.request_texture(&u);
        }

        // Pending attachments preview strip
        if !self.pending_attachments.is_empty() {
            ui.horizontal_wrapped(|ui| {
                let mut remove_idx = None;
                for (idx, att) in self.pending_attachments.iter().enumerate() {
                    Frame::new()
                        .fill(pal.card)
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(8, 3))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let kb = att.bytes.len() / 1024;
                                ui.label(
                                    RichText::new(format!("📎 {} ({kb} KB)", att.filename))
                                        .small()
                                        .color(pal.text),
                                );
                                if ui.small_button("×").clicked() {
                                    remove_idx = Some(idx);
                                }
                            });
                        });
                }
                if let Some(i) = remove_idx {
                    self.pending_attachments.remove(i);
                }
            });
        }

        ui.separator();
        ui.horizontal(|ui| {
            if ui
                .button("📎")
                .on_hover_text(if es {
                    "Adjuntar foto o archivo (también Ctrl+V o arrastrar)"
                } else {
                    "Attach photo/file (also Ctrl+V or drag & drop)"
                })
                .clicked()
            {
                self.open_file_picker();
            }
            if ui
                .button("😀")
                .on_hover_text(if es { "Emojis" } else { "Emojis" })
                .clicked()
            {
                self.show_emoji_picker = !self.show_emoji_picker;
                if self.show_emoji_picker {
                    self.show_gif_picker = false;
                }
            }
            if ui.button("GIF").clicked() {
                self.show_gif_picker = !self.show_gif_picker;
                if self.show_gif_picker {
                    self.show_emoji_picker = false;
                    if self.gif_results.is_empty() {
                        self.load_gifs(String::new());
                    }
                }
            }
            let hint = if es {
                format!("Mensaje a {}...", self.active_channel_name)
            } else {
                format!("Message {}...", self.active_channel_name)
            };
            let edit = egui::TextEdit::singleline(&mut self.composer_text)
                .hint_text(hint)
                .desired_width((ui.available_width() - 78.0).max(120.0));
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
        let active_vc = self.active_voice_channel_id.clone();

        // Build participant list (always includes self!)
        let mut peer_list: Vec<VoicePeer> = self
            .voice_peers
            .values()
            .filter(|p| p.channel_id == active_vc)
            .cloned()
            .collect();
        if !self.self_user.id.is_empty() && !peer_list.iter().any(|p| p.user_id == self.self_user.id)
        {
            peer_list.insert(
                0,
                VoicePeer {
                    user_id: self.self_user.id.clone(),
                    display_name: self.self_user.display_name().to_string(),
                    avatar_url: self.self_user.avatar_url(128).unwrap_or_default(),
                    channel_id: active_vc.clone(),
                    guild_id: self.active_voice_guild_id.clone(),
                    self_mute: self.mic_muted,
                    self_deaf: self.deafened,
                    speaking: self.self_speaking,
                    ..Default::default()
                },
            );
        }
        // Keep self speaking/mute flags live
        for p in &mut peer_list {
            if p.user_id == self.self_user.id {
                p.speaking = self.self_speaking;
                p.self_mute = self.mic_muted;
                p.self_deaf = self.deafened;
            }
        }

        // Stage top bar
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("🔊 {}", self.active_channel_name))
                    .strong()
                    .size(16.0)
                    .color(pal.text),
            );
            pill(
                ui,
                &format!("{} {}", peer_list.len(), if es { "en sala" } else { "in call" }),
                pal.muted,
                pal.card,
            );
            if !self.stream_status_text.is_empty() {
                pill(ui, &self.stream_status_text, pal.accent, pal.accent_soft);
            }
            ui.separator();
            let mut mode_changed = false;
            for prof in VoiceProfile::ALL {
                if ui
                    .selectable_value(
                        &mut self.cfg.voice_processing.profile,
                        prof,
                        prof.short_label(es),
                    )
                    .clicked()
                {
                    mode_changed = true;
                }
            }
            if mode_changed {
                if let Some(v) = &self.voice {
                    v.try_send(VoiceCommand::SetProcessing(self.cfg.voice_processing.clone()));
                }
                let _ = self.cfg.save();
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button(if es { "Ir al Chat" } else { "Back to Chat" }).clicked() {
                    self.voice_stage_open = false;
                }
            });
        });
        ui.add_space(8.0);

        let dock_h = 56.0;
        let body_h = (ui.available_height() - dock_h).max(160.0);
        let mut urls_to_fetch = Vec::new();
        let mut watch_target: Option<String> = None;

        ScrollArea::vertical().max_height(body_h).show(ui, |ui| {
            // Cinema 16:9 Watch Stream canvas
            if let Some(tex) = &self.video_tex {
                let max_w = ui.available_width().max(320.0);
                let max_h = (body_h * 0.64).max(200.0);
                let sz = tex.size_vec2();
                let scale = (max_w / sz.x.max(1.0)).min(max_h / sz.y.max(1.0));
                Frame::new()
                    .fill(Color32::BLACK)
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(4))
                    .show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.image((tex.id(), sz * scale));
                            if ui
                                .small_button(if es { "Dejar de ver" } else { "Stop watching" })
                                .clicked()
                            {
                                watch_target = Some(String::new());
                            }
                        });
                    });
                ui.add_space(10.0);
            }

            // Responsive Discord-style uniform tile grid
            let avail_w = ui.available_width().max(320.0);
            let cols = if peer_list.len() <= 1 {
                1
            } else if peer_list.len() <= 4 {
                2
            } else if peer_list.len() <= 9 {
                3
            } else {
                4
            };
            let spacing = 12.0;
            let tile_w = ((avail_w - spacing * ((cols - 1) as f32)) / (cols as f32)).clamp(160.0, 480.0);
            let tile_h = if self.video_tex.is_some() {
                118.0
            } else {
                (tile_w * 0.5625).clamp(150.0, 260.0)
            };

            let accent_palette = [
                Color32::from_rgb(88, 101, 242),
                Color32::from_rgb(235, 69, 158),
                Color32::from_rgb(59, 165, 93),
                Color32::from_rgb(237, 137, 54),
                Color32::from_rgb(67, 181, 189),
            ];

            egui::Grid::new("stage_tile_grid")
                .spacing([spacing, spacing])
                .show(ui, |ui| {
                    for (idx, peer) in peer_list.iter().enumerate() {
                        let is_self = peer.user_id == self.self_user.id;
                        let live_stream = self
                            .streams
                            .iter()
                            .find(|s| s.channel_id == active_vc && s.owner_user_id == peer.user_id)
                            .cloned();
                        let ring = if peer.speaking {
                            pal.green
                        } else {
                            Color32::from_rgb(45, 49, 60)
                        };
                        let tile_bg = accent_palette[idx % accent_palette.len()].gamma_multiply(0.18);

                        Frame::new()
                            .fill(tile_bg.blend(pal.card))
                            .stroke(Stroke::new(if peer.speaking { 3.0_f32 } else { 1.5_f32 }, ring))
                            .corner_radius(CornerRadius::same(14))
                            .inner_margin(Margin::same(10))
                            .show(ui, |ui| {
                                ui.set_min_size(Vec2::new(tile_w - 20.0, tile_h - 20.0));
                                ui.set_max_size(Vec2::new(tile_w - 20.0, tile_h - 20.0));

                                // Top-right badges (LIVE + settings popup for remote peers)
                                ui.horizontal(|ui| {
                                    if let Some(st) = &live_stream {
                                        let lbl = if st.is_self {
                                            "LIVE".to_string()
                                        } else {
                                            "🔴 WATCH LIVE".to_string()
                                        };
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new(lbl).small().strong().color(Color32::WHITE),
                                                )
                                                .fill(pal.red)
                                                .corner_radius(CornerRadius::same(8)),
                                            )
                                            .clicked()
                                            && !st.is_self
                                        {
                                            watch_target = Some(st.stream_key.clone());
                                        }
                                    }
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if !is_self {
                                            ui.menu_button("⚙", |ui| {
                                                if let Some(mp) = self.voice_peers.get_mut(&peer.user_id) {
                                                    let mut vol = mp.volume;
                                                    let mut muted = mp.local_mute;
                                                    ui.label(RichText::new(&mp.display_name).strong());
                                                    let cv = ui
                                                        .add(egui::Slider::new(&mut vol, 0.0..=2.0).text("Vol"))
                                                        .changed();
                                                    let cm = ui
                                                        .checkbox(&mut muted, if es { "Silenciar local" } else { "Local mute" })
                                                        .changed();
                                                    if cv || cm {
                                                        mp.volume = vol;
                                                        mp.local_mute = muted;
                                                        if let Some(vh) = &self.voice {
                                                            vh.try_send(VoiceCommand::SetPeerVolume {
                                                                user_id: peer.user_id.clone(),
                                                                volume: vol,
                                                                muted,
                                                            });
                                                        }
                                                    }
                                                }
                                            });
                                        }
                                        if peer.self_deaf {
                                            ui.label("🔕");
                                        } else if peer.self_mute {
                                            ui.label("🔇");
                                        }
                                    });
                                });

                                // Centered avatar
                                let av_sz = if self.video_tex.is_some() { 48.0 } else { 78.0 };
                                ui.with_layout(Layout::top_down(Align::Center), |ui| {
                                    if !peer.avatar_url.is_empty() {
                                        if let Some(tex) = self.tex_cache.get(&peer.avatar_url) {
                                            ui.image((tex.id(), Vec2::new(av_sz, av_sz)));
                                        } else {
                                            urls_to_fetch.push(peer.avatar_url.clone());
                                            let init = peer.display_name.chars().next().unwrap_or('?').to_string();
                                            ui.add_sized(
                                                [av_sz, av_sz],
                                                egui::Button::new(RichText::new(init).size(av_sz * 0.42).strong().color(Color32::WHITE))
                                                    .fill(accent_palette[idx % accent_palette.len()])
                                                    .corner_radius(CornerRadius::same((av_sz / 2.0) as u8)),
                                            );
                                        }
                                    } else {
                                        let init = peer.display_name.chars().next().unwrap_or('?').to_string();
                                        ui.add_sized(
                                            [av_sz, av_sz],
                                            egui::Button::new(RichText::new(init).size(av_sz * 0.42).strong().color(Color32::WHITE))
                                                .fill(accent_palette[idx % accent_palette.len()])
                                                .corner_radius(CornerRadius::same((av_sz / 2.0) as u8)),
                                        );
                                    }
                                });

                                // Bottom name pill
                                ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                                    Frame::new()
                                        .fill(Color32::from_black_alpha(150))
                                        .corner_radius(CornerRadius::same(8))
                                        .inner_margin(Margin::symmetric(8, 3))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(&peer.display_name)
                                                    .small()
                                                    .strong()
                                                    .color(Color32::WHITE),
                                            );
                                        });
                                });
                            });

                        if (idx + 1) % cols == 0 {
                            ui.end_row();
                        }
                    }
                });
        });

        for u in urls_to_fetch {
            self.request_texture(&u);
        }
        if let Some(target) = watch_target {
            if target.is_empty() {
                self.stop_stream();
            } else {
                self.watch_stream(&target);
            }
        }

        // Bottom centered Discord-style control dock
        ui.separator();
        ui.horizontal_centered(|ui| {
            let mute_lbl = if self.mic_muted {
                if es { "🔇 Micro OFF" } else { "🔇 Unmute" }
            } else if es {
                "🎙 Micro ON"
            } else {
                "🎙 Mute"
            };
            if ui
                .add(
                    egui::Button::new(RichText::new(mute_lbl).strong().color(Color32::WHITE))
                        .fill(if self.mic_muted { pal.red } else { pal.card })
                        .corner_radius(CornerRadius::same(20))
                        .min_size(Vec2::new(112.0, 36.0)),
                )
                .clicked()
            {
                self.mic_muted = !self.mic_muted;
                if let Some(v) = &self.voice {
                    v.try_send(VoiceCommand::SetMuted(self.mic_muted));
                }
            }

            let deaf_lbl = if self.deafened { "🔕 Audio OFF" } else { "🎧 Audio ON" };
            if ui
                .add(
                    egui::Button::new(RichText::new(deaf_lbl).strong().color(Color32::WHITE))
                        .fill(if self.deafened { pal.red } else { pal.card })
                        .corner_radius(CornerRadius::same(20))
                        .min_size(Vec2::new(112.0, 36.0)),
                )
                .clicked()
            {
                self.deafened = !self.deafened;
                if let Some(v) = &self.voice {
                    v.try_send(VoiceCommand::SetDeafen(self.deafened));
                }
            }

            let live_lbl = if self.broadcasting_stream {
                if es { "⏹ Parar LIVE" } else { "⏹ Stop LIVE" }
            } else {
                "🖥 Go Live"
            };
            if ui
                .add(
                    egui::Button::new(RichText::new(live_lbl).strong().color(Color32::WHITE))
                        .fill(if self.broadcasting_stream {
                            pal.red
                        } else {
                            pal.accent
                        })
                        .corner_radius(CornerRadius::same(20))
                        .min_size(Vec2::new(118.0, 36.0)),
                )
                .clicked()
            {
                self.toggle_go_live();
            }

            if ui
                .add(
                    egui::Button::new(RichText::new(if es { "📞 Colgar" } else { "📞 Leave" }).strong().color(Color32::WHITE))
                        .fill(pal.red)
                        .corner_radius(CornerRadius::same(20))
                        .min_size(Vec2::new(104.0, 36.0)),
                )
                .clicked()
            {
                self.leave_voice();
            }
        });
    }

    fn render_emoji_picker(&mut self, ctx: &egui::Context, pal: &theme::Palette, es: bool) {
        let mut open = self.show_emoji_picker;
        let mut inserted: Option<String> = None;
        let mut urls_to_fetch = Vec::new();
        let custom = self.all_custom_emojis();

        egui::Window::new(if es { "Emojis" } else { "Emojis" })
            .open(&mut open)
            .resizable(false)
            .default_width(360.0)
            .show(ctx, |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.emoji_filter)
                        .hint_text(if es { "Buscar emoji..." } else { "Search emoji..." }),
                );
                let q = self.emoji_filter.to_ascii_lowercase();
                ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                    for (cat, list) in UNICODE_EMOJI_GROUPS {
                        ui.label(RichText::new(*cat).small().strong().color(pal.muted));
                        ui.horizontal_wrapped(|ui| {
                            for em in *list {
                                if ui
                                    .add(
                                        egui::Button::new(RichText::new(*em).size(20.0))
                                            .frame(false),
                                    )
                                    .clicked()
                                {
                                    inserted = Some((*em).to_string());
                                }
                            }
                        });
                        ui.add_space(6.0);
                    }
                    if !custom.is_empty() {
                        ui.separator();
                        ui.label(
                            RichText::new(if es {
                                "Emojis de tus servidores"
                            } else {
                                "Server Custom Emojis"
                            })
                            .small()
                            .strong()
                            .color(pal.muted),
                        );
                        ui.horizontal_wrapped(|ui| {
                            for em in &custom {
                                if !q.is_empty() && !em.name.to_ascii_lowercase().contains(&q) {
                                    continue;
                                }
                                let url = em.url(48);
                                if let Some(tex) = self.tex_cache.get(&url) {
                                    if ui
                                        .add(egui::ImageButton::new((tex.id(), Vec2::new(28.0, 28.0))))
                                        .on_hover_text(format!(":{}:", em.name))
                                        .clicked()
                                    {
                                        inserted = Some(em.token());
                                    }
                                } else {
                                    urls_to_fetch.push(url);
                                    if ui.small_button(format!(":{}:", em.name)).clicked() {
                                        inserted = Some(em.token());
                                    }
                                }
                            }
                        });
                    }
                });
            });

        for u in urls_to_fetch {
            self.request_texture(&u);
        }
        if let Some(tok) = inserted {
            if !self.composer_text.is_empty() && !self.composer_text.ends_with(' ') {
                self.composer_text.push(' ');
            }
            self.composer_text.push_str(&tok);
            self.composer_text.push(' ');
        }
        self.show_emoji_picker = open;
    }

    fn render_gif_picker(&mut self, ctx: &egui::Context, pal: &theme::Palette, es: bool) {
        let mut open = self.show_gif_picker;
        let mut send_url: Option<String> = None;
        let mut trigger_search = false;
        let mut urls_to_fetch = Vec::new();

        egui::Window::new("Discord GIFs")
            .open(&mut open)
            .resizable(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.gif_query)
                            .hint_text(if es { "Buscar GIF..." } else { "Search GIF..." })
                            .desired_width(300.0),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        trigger_search = true;
                    }
                    if ui.button(if es { "Buscar" } else { "Search" }).clicked() {
                        trigger_search = true;
                    }
                });
                ui.separator();
                if self.gif_loading {
                    ui.label(RichText::new(if es { "Cargando GIFs..." } else { "Loading GIFs..." }).color(pal.muted));
                } else {
                    let now_t = now_ms();
                    let mut drew_anim = false;
                    ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            for g in &self.gif_results {
                                let tex_opt = if let Some(gif) = self.gif_cache.get(&g.preview_url) {
                                    drew_anim = true;
                                    Some(gif.current_texture(now_t))
                                } else {
                                    self.tex_cache.get(&g.preview_url)
                                };
                                if let Some(tex) = tex_opt {
                                    let sz = tex.size_vec2();
                                    let scale = (180.0 / sz.x.max(1.0)).min(110.0 / sz.y.max(1.0));
                                    if ui
                                        .add(egui::ImageButton::new((tex.id(), sz * scale)))
                                        .on_hover_text(&g.title)
                                        .clicked()
                                    {
                                        send_url = Some(g.url.clone());
                                    }
                                } else {
                                    urls_to_fetch.push(g.preview_url.clone());
                                    if ui
                                        .add_sized(
                                            [120.0, 72.0],
                                            egui::Button::new(
                                                RichText::new(
                                                    if g.title.is_empty() { "GIF" } else { &g.title },
                                                )
                                                .small(),
                                            ),
                                        )
                                        .clicked()
                                    {
                                        send_url = Some(g.url.clone());
                                    }
                                }
                            }
                        });
                    });
                    if drew_anim {
                        self.has_visible_anim_gif = true;
                    }
                }
            });

        for u in urls_to_fetch {
            self.request_texture(&u);
        }
        if trigger_search {
            let q = self.gif_query.clone();
            self.load_gifs(q);
        }
        if let Some(url) = send_url {
            self.send_text_content(url);
            open = false;
        }
        self.show_gif_picker = open;
    }

    fn render_settings_modal(&mut self, ctx: &egui::Context, pal: &theme::Palette, es: bool) {
        let mut open = self.show_settings_modal;
        egui::Window::new(if es {
            "Ajustes de Potacord"
        } else {
            "Potacord Settings"
        })
        .open(&mut open)
        .resizable(false)
        .default_width(500.0)
        .show(ctx, |ui| {
          ScrollArea::vertical().max_height(520.0).show(ui, |ui| {
            let mut notif_changed = false;
            ui.horizontal(|ui| {
                ui.label(if es { "Idioma:" } else { "Language:" });
                notif_changed |= ui
                    .selectable_value(&mut self.cfg.language, Language::Es, "Español")
                    .clicked();
                notif_changed |= ui
                    .selectable_value(&mut self.cfg.language, Language::En, "English")
                    .clicked();
            });
            ui.horizontal(|ui| {
                ui.label(if es { "Tema:" } else { "Theme:" });
                for t in UiTheme::ALL {
                    ui.selectable_value(&mut self.cfg.theme, t, t.label());
                }
            });
            ui.checkbox(
                &mut self.cfg.minimize_to_tray,
                if es {
                    "Minimizar a la bandeja al cerrar (llamadas en segundo plano)"
                } else {
                    "Minimize to tray on close (keep calls in background)"
                },
            );
            ui.separator();

            ui.label(
                RichText::new(if es {
                    "Notificaciones"
                } else {
                    "Notifications"
                })
                .strong()
                .color(pal.text),
            );
            ui.horizontal_wrapped(|ui| {
                ui.label(if es { "Avisar en:" } else { "Notify for:" });
                for mode in NotificationMode::ALL {
                    if ui
                        .selectable_value(
                            &mut self.cfg.notifications.mode,
                            mode,
                            mode.label(es),
                        )
                        .clicked()
                    {
                        notif_changed = true;
                    }
                }
            });
            notif_changed |= ui
                .checkbox(
                    &mut self.cfg.notifications.desktop_popups,
                    if es {
                        "Notificaciones de Windows (globo / toast con ícono)"
                    } else {
                        "Windows desktop notifications (toast with icon)"
                    },
                )
                .changed();
            notif_changed |= ui
                .checkbox(
                    &mut self.cfg.notifications.play_sound,
                    if es {
                        "Sonido de notificación"
                    } else {
                        "Notification sound"
                    },
                )
                .changed();
            notif_changed |= ui
                .checkbox(
                    &mut self.cfg.notifications.notify_when_focused,
                    if es {
                        "Notificar aunque la ventana y el canal estén activos"
                    } else {
                        "Notify even when the active channel is focused"
                    },
                )
                .changed();
            if ui
                .button(if es {
                    "Probar notificación"
                } else {
                    "Test notification"
                })
                .clicked()
            {
                let (t, b) = if es {
                    (
                        "Potacord — Prueba",
                        "Las notificaciones y el sonido funcionan correctamente.",
                    )
                } else {
                    (
                        "Potacord — Test",
                        "Desktop notifications and sound are working.",
                    )
                };
                self.tray_notifier.show_notification(
                    t,
                    b,
                    &self.active_channel_id,
                    true,
                    self.cfg.notifications.play_sound,
                );
            }
            if notif_changed {
                self.sync_notify_shared();
            }
            ui.separator();

            egui::ComboBox::from_label(if es {
                "Micrófono (WASAPI)"
            } else {
                "Microphone (WASAPI)"
            })
            .selected_text(self.cfg.input_device.as_deref().unwrap_or("Default"))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.cfg.input_device, None, "Default");
                for d in &self.input_devices {
                    ui.selectable_value(&mut self.cfg.input_device, Some(d.clone()), d);
                }
            });
            egui::ComboBox::from_label(if es {
                "Salida (WASAPI)"
            } else {
                "Output (WASAPI)"
            })
            .selected_text(self.cfg.output_device.as_deref().unwrap_or("Default"))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.cfg.output_device, None, "Default");
                for d in &self.output_devices {
                    ui.selectable_value(&mut self.cfg.output_device, Some(d.clone()), d);
                }
            });

            if ui
                .add(
                    egui::Slider::new(&mut self.cfg.mic_gain, 0.2..=3.0).text(if es {
                        "Ganancia Micro"
                    } else {
                        "Mic Gain"
                    }),
                )
                .changed()
            {
                if let Some(v) = &self.voice {
                    v.try_send(VoiceCommand::SetMicGain(self.cfg.mic_gain));
                }
            }
            if ui
                .add(egui::Slider::new(&mut self.cfg.vad_threshold, 0.002..=0.12).text("VAD"))
                .changed()
            {
                if let Some(v) = &self.voice {
                    v.try_send(VoiceCommand::SetVadThreshold(self.cfg.vad_threshold));
                }
            }
            ui.add_space(4.0);
            let mut vp_changed = false;
            ui.horizontal_wrapped(|ui| {
                ui.label(if es { "Modo de Voz:" } else { "Voice Mode:" });
                for prof in VoiceProfile::ALL {
                    if ui
                        .selectable_value(
                            &mut self.cfg.voice_processing.profile,
                            prof,
                            prof.label(es),
                        )
                        .clicked()
                    {
                        vp_changed = true;
                    }
                }
            });
            let mode_desc = match self.cfg.voice_processing.profile {
                VoiceProfile::NoiseSuppression => if es {
                    "Quita ventiladores, golpes y ruido de fondo (64 kbps VoIP + AGC + 100 Hz HPF)."
                } else {
                    "Strips fan hum, bumps & background noise (64 kbps VoIP + AGC + 100 Hz HPF)."
                },
                VoiceProfile::Studio => if es {
                    "Audio puro sin filtros ni puerta VAD: se escucha hasta la Coca-Cola (128 kbps Fullband)."
                } else {
                    "Raw unfiltered audio, no VAD gate: captures every tiny sound (128 kbps Fullband)."
                },
                VoiceProfile::Custom => if es {
                    "Ajusta cada filtro de voz a tu gusto (se aplica en vivo durante la llamada)."
                } else {
                    "Tune every voice filter manually (applies live mid-call)."
                },
            };
            ui.label(RichText::new(mode_desc).small().color(pal.muted));
            if self.cfg.voice_processing.profile == VoiceProfile::Custom {
                Frame::new()
                    .fill(pal.card)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        let vp = &mut self.cfg.voice_processing;
                        vp_changed |= ui
                            .add(
                                egui::Slider::new(&mut vp.noise_suppression_strength, 0.0..=1.0)
                                    .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                                    .text(if es {
                                        "Supresión de ruido"
                                    } else {
                                        "Noise Suppression"
                                    }),
                            )
                            .changed();
                        vp_changed |= ui
                            .checkbox(
                                &mut vp.high_pass_filter,
                                if es {
                                    "Filtro pasa-altos 100 Hz (quita ventiladores/zumbido)"
                                } else {
                                    "100 Hz high-pass filter (fan/rumble cut)"
                                },
                            )
                            .changed();
                        vp_changed |= ui
                            .checkbox(
                                &mut vp.auto_gain_control,
                                if es {
                                    "Control automático de ganancia (AGC)"
                                } else {
                                    "Auto Gain Control (AGC)"
                                },
                            )
                            .changed();
                        vp_changed |= ui
                            .checkbox(
                                &mut vp.open_mic,
                                if es {
                                    "Micrófono abierto (sin puerta VAD)"
                                } else {
                                    "Open mic (bypass VAD gate)"
                                },
                            )
                            .changed();
                        vp_changed |= ui
                            .checkbox(
                                &mut vp.studio_music_mode,
                                if es {
                                    "Modo Opus Estudio/Música (fullband)"
                                } else {
                                    "Opus Studio/Music mode (fullband)"
                                },
                            )
                            .changed();
                        vp_changed |= ui
                            .add(
                                egui::Slider::new(&mut vp.opus_bitrate_kbps, 24..=128)
                                    .text("Bitrate Opus (kbps)"),
                            )
                            .changed();
                    });
            }
            if vp_changed {
                if let Some(v) = &self.voice {
                    v.try_send(VoiceCommand::SetProcessing(self.cfg.voice_processing.clone()));
                }
            }
            ui.separator();

            ui.horizontal(|ui| {
                ui.label("Go Live:");
                for p in GoLivePreset::ALL {
                    ui.selectable_value(&mut self.cfg.go_live_preset, p, p.label());
                }
            });
            ui.add(
                egui::Slider::new(&mut self.cfg.go_live_bitrate_kbps, 800..=12000)
                    .text("Bitrate (kbps)"),
            );

            ui.add_space(8.0);
            if ui
                .button(
                    RichText::new(if es {
                        "Guardar Ajustes"
                    } else {
                        "Save Settings"
                    })
                    .strong()
                    .color(pal.green),
                )
                .clicked()
            {
                let _ = self.cfg.save();
                self.banner_text = if es {
                    "Ajustes guardados."
                } else {
                    "Settings saved."
                }
                .to_string();
                self.banner_is_error = false;
            }
          });
        });
        self.show_settings_modal = open;
    }

    fn render_login_modal(&mut self, ctx: &egui::Context, pal: &theme::Palette, es: bool) {
        let mut open = self.show_login_modal;
        let prev_tab = self.login_tab;
        let mut restart_qr: Option<LoginTab> = None;

        egui::Window::new(if es {
            "Iniciar Sesión — Potacord"
        } else {
            "Sign In — Potacord"
        })
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .default_width(450.0)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some(logo) = &self.logo_tex {
                    ui.image((logo.id(), Vec2::new(34.0, 34.0)));
                }
                ui.vertical(|ui| {
                    ui.label(RichText::new("Potacord").strong().size(15.0).color(pal.accent));
                    ui.label(
                        RichText::new(if es {
                            "Discord ultraligero para PCs reales"
                        } else {
                            "Ultra-lightweight Discord for real PCs"
                        })
                        .small()
                        .color(pal.muted),
                    );
                });
            });
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut self.login_tab, LoginTab::QrDiscord, "QR Discord");
                ui.selectable_value(&mut self.login_tab, LoginTab::QrWifi, "QR Wi-Fi");
                ui.selectable_value(
                    &mut self.login_tab,
                    LoginTab::Password,
                    if es { "Correo" } else { "Email" },
                );
                ui.selectable_value(&mut self.login_tab, LoginTab::Token, "Token");
            });
            ui.separator();

            match self.login_tab {
                LoginTab::QrDiscord | LoginTab::QrWifi => {
                    ui.vertical_centered(|ui| {
                        if let Some(tex) = &self.qr_tex {
                            ui.image((tex.id(), Vec2::new(220.0, 220.0)));
                        } else {
                            ui.add_space(60.0);
                            ui.spinner();
                            ui.add_space(60.0);
                        }
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(&self.qr_status).color(if self.qr_is_error {
                                pal.red
                            } else {
                                pal.text
                            }),
                        );
                        if self.login_tab == LoginTab::QrWifi && !self.qr_url.is_empty() {
                            ui.label(RichText::new(&self.qr_url).small().color(pal.accent));
                        }
                        ui.add_space(6.0);
                        if ui
                            .button(if es {
                                "Generar nuevo QR"
                            } else {
                                "Refresh QR"
                            })
                            .clicked()
                        {
                            restart_qr = Some(self.login_tab);
                        }
                    });
                }
                LoginTab::Token => {
                    ui.label(if es {
                        "Pega tu token de Discord:"
                    } else {
                        "Paste your Discord token:"
                    });
                    ui.add(
                        egui::TextEdit::singleline(&mut self.login_token_input)
                            .password(true)
                            .desired_width(400.0),
                    );
                    ui.add_space(6.0);
                    if ui.button(if es { "Conectar" } else { "Connect" }).clicked()
                        && !self.login_token_input.trim().is_empty()
                    {
                        let t = self.login_token_input.trim().to_string();
                        self.login_token_input.clear();
                        self.apply_new_token(t);
                    }
                }
                LoginTab::Password => {
                    if !self.login_mfa_ticket.is_empty() {
                        ui.label(if es {
                            "Código 2FA (6 dígitos):"
                        } else {
                            "2FA Code (6 digits):"
                        });
                        ui.text_edit_singleline(&mut self.login_mfa_code);
                        if ui.button(if es { "Verificar" } else { "Verify" }).clicked()
                            && !self.login_busy
                        {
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
                        ui.label(if es {
                            "Correo o teléfono:"
                        } else {
                            "Email or phone:"
                        });
                        ui.add(
                            egui::TextEdit::singleline(&mut self.login_email).desired_width(400.0),
                        );
                        ui.label(if es { "Contraseña:" } else { "Password:" });
                        ui.add(
                            egui::TextEdit::singleline(&mut self.login_password)
                                .password(true)
                                .desired_width(400.0),
                        );
                        ui.add_space(6.0);
                        if ui
                            .button(if es {
                                "Iniciar Sesión"
                            } else {
                                "Sign In"
                            })
                            .clicked()
                            && !self.login_busy
                        {
                            self.login_busy = true;
                            self.login_status = if es {
                                "Conectando..."
                            } else {
                                "Signing in..."
                            }
                            .to_string();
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
                        ui.label(RichText::new(&self.login_status).color(if self.login_is_error {
                            pal.red
                        } else {
                            pal.green
                        }));
                    }
                }
            }
        });

        if self.login_tab != prev_tab {
            if matches!(self.login_tab, LoginTab::QrDiscord | LoginTab::QrWifi) {
                self.start_qr_flow(self.login_tab);
            } else {
                self.stop_qr_flow();
            }
        }
        if let Some(tab) = restart_qr {
            self.start_qr_flow(tab);
        }
        if !open && self.show_login_modal {
            self.stop_qr_flow();
        }
        self.show_login_modal = open;
    }
}

fn draw_rail_voice_badge(ui: &egui::Ui, rect: egui::Rect, voice_count: usize, pal: &theme::Palette) {
    if voice_count == 0 {
        return;
    }
    let painter = ui.painter();
    let center = egui::pos2(rect.right() - 6.0, rect.top() + 6.0);
    let radius = 8.0;
    painter.circle_filled(center, radius + 1.5, pal.rail);
    painter.circle_filled(center, radius, pal.green);
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        if voice_count > 9 {
            "9+".to_string()
        } else {
            voice_count.to_string()
        },
        egui::FontId::proportional(9.5),
        Color32::BLACK,
    );
}

fn render_sidebar_voice_peer(
    ui: &mut egui::Ui,
    peer: &VoicePeer,
    channel_id: &str,
    streams: &[LiveStreamInfo],
    tex_cache: &mut LruCache<String, TextureHandle>,
    urls_to_fetch: &mut Vec<String>,
    pal: &theme::Palette,
) {
    let is_live = peer.self_stream
        || streams
            .iter()
            .any(|s| s.channel_id == channel_id && s.owner_user_id == peer.user_id);
    ui.horizontal(|ui| {
        ui.add_space(18.0);
        if !peer.avatar_url.is_empty() {
            if let Some(tex) = tex_cache.get(&peer.avatar_url) {
                ui.image((tex.id(), Vec2::new(18.0, 18.0)));
            } else {
                urls_to_fetch.push(peer.avatar_url.clone());
                let dot = if peer.speaking { pal.green } else { pal.muted };
                ui.label(RichText::new("●").small().color(dot));
            }
        } else {
            let dot = if peer.speaking { pal.green } else { pal.muted };
            ui.label(RichText::new("●").small().color(dot));
        }
        let name_col = if peer.speaking {
            pal.green
        } else {
            pal.text
        };
        ui.add(
            egui::Label::new(RichText::new(&peer.display_name).small().color(name_col)).truncate(),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if is_live {
                pill(ui, "LIVE", pal.red, pal.red_soft);
            }
            if peer.self_deaf {
                ui.label(RichText::new("🔕").small().color(pal.muted));
            } else if peer.self_mute {
                ui.label(RichText::new("🔇").small().color(pal.muted));
            }
        });
    });
}

fn draw_rail_badge(
    ui: &egui::Ui,
    rect: egui::Rect,
    mentions: u32,
    has_unread: bool,
    pal: &theme::Palette,
) {
    let painter = ui.painter();
    if mentions > 0 {
        let label = if mentions > 99 {
            "99+".to_string()
        } else {
            mentions.to_string()
        };
        let center = egui::pos2(rect.right() - 6.0, rect.bottom() - 6.0);
        let radius = if label.len() > 2 { 10.0 } else { 8.5 };
        painter.circle_filled(center, radius + 1.5, pal.rail);
        painter.circle_filled(center, radius, pal.red);
        painter.text(
            center,
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(10.0),
            Color32::WHITE,
        );
    } else if has_unread {
        let center = egui::pos2(rect.left() - 4.0, rect.center().y);
        painter.circle_filled(center, 3.5, pal.text);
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

fn install_system_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
        fonts
            .font_data
            .insert("segoe_ui".to_string(), Arc::new(FontData::from_owned(bytes)));
        if let Some(fam) = fonts.families.get_mut(&FontFamily::Proportional) {
            fam.insert(0, "segoe_ui".to_string());
        }
    }
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\seguiemj.ttf") {
        fonts.font_data.insert(
            "segoe_emoji".to_string(),
            Arc::new(FontData::from_owned(bytes)),
        );
        if let Some(fam) = fonts.families.get_mut(&FontFamily::Proportional) {
            fam.push("segoe_emoji".to_string());
        }
        if let Some(fam) = fonts.families.get_mut(&FontFamily::Monospace) {
            fam.push("segoe_emoji".to_string());
        }
    }
    ctx.set_fonts(fonts);
}

fn init_logging() {
    let log_path = AppConfig::config_path()
        .parent()
        .map(|p| p.join("potacord.log"))
        .unwrap_or_else(|| PathBuf::from("potacord.log"));
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)
        .ok();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    if let Some(f) = file {
        let shared = Arc::new(Mutex::new(f));
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(move || LogWriter(Arc::clone(&shared)))
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    }
}

fn load_window_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(include_bytes!("../../../assets/potacord_icon_64.png"))
        .ok()?
        .to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

fn main() -> eframe::Result<()> {
    init_logging();

    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1280.0, 760.0])
        .with_min_inner_size([900.0, 560.0])
        .with_title("Potacord");
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Potacord",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            install_system_fonts(&cc.egui_ctx);
            Ok(Box::new(PotacordApp::new(
                Arc::clone(&rt),
                cc.egui_ctx.clone(),
            )))
        }),
    )
}
