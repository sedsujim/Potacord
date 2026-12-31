use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    En,
    Es,
}

impl Default for Language {
    fn default() -> Self {
        Self::Es
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiTheme {
    Blurple,
    Midnight,
    Emerald,
    Crimson,
    Potato,
}

impl Default for UiTheme {
    fn default() -> Self {
        Self::Blurple
    }
}

impl UiTheme {
    pub const ALL: [UiTheme; 5] = [
        Self::Blurple,
        Self::Midnight,
        Self::Emerald,
        Self::Crimson,
        Self::Potato,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Blurple => "Blurple",
            Self::Midnight => "Midnight",
            Self::Emerald => "Emerald",
            Self::Crimson => "Crimson",
            Self::Potato => "Potato",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoLivePreset {
    P720Fps30,
    P720Fps60,
    P1080Fps60,
}

impl Default for GoLivePreset {
    fn default() -> Self {
        Self::P720Fps60
    }
}

impl GoLivePreset {
    pub const ALL: [GoLivePreset; 3] = [Self::P720Fps30, Self::P720Fps60, Self::P1080Fps60];

    pub fn label(self) -> &'static str {
        match self {
            Self::P720Fps30 => "720p 30 FPS",
            Self::P720Fps60 => "720p 60 FPS",
            Self::P1080Fps60 => "1080p 60 FPS",
        }
    }

    pub fn dimensions(self) -> (u32, u32, u32, u32) {
        match self {
            Self::P720Fps30 => (1280, 720, 30, 3000),
            Self::P720Fps60 => (1280, 720, 60, 4500),
            Self::P1080Fps60 => (1920, 1080, 60, 6000),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceProfile {
    NoiseSuppression,
    Studio,
    Custom,
}

impl Default for VoiceProfile {
    fn default() -> Self {
        Self::NoiseSuppression
    }
}

impl VoiceProfile {
    pub const ALL: [VoiceProfile; 3] = [Self::NoiseSuppression, Self::Studio, Self::Custom];

    pub fn label(self, es: bool) -> &'static str {
        match (self, es) {
            (Self::NoiseSuppression, true) => "Supresión de ruido",
            (Self::NoiseSuppression, false) => "Noise Suppression",
            (Self::Studio, true) => "Estudio",
            (Self::Studio, false) => "Studio",
            (Self::Custom, true) => "Personalizado",
            (Self::Custom, false) => "Custom",
        }
    }

    pub fn short_label(self, es: bool) -> &'static str {
        match (self, es) {
            (Self::NoiseSuppression, true) => "Supresión",
            (Self::NoiseSuppression, false) => "NS",
            (Self::Studio, true) => "Estudio",
            (Self::Studio, false) => "Studio",
            (Self::Custom, true) => "Custom",
            (Self::Custom, false) => "Custom",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectiveVoiceDsp {
    pub noise_suppression_strength: f32,
    pub high_pass_filter: bool,
    pub auto_gain_control: bool,
    pub open_mic: bool,
    pub opus_bitrate_kbps: u32,
    pub studio_music_mode: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceProcessingSettings {
    pub profile: VoiceProfile,
    pub noise_suppression_strength: f32,
    pub high_pass_filter: bool,
    pub auto_gain_control: bool,
    pub open_mic: bool,
    pub opus_bitrate_kbps: u32,
    pub studio_music_mode: bool,
}

impl Default for VoiceProcessingSettings {
    fn default() -> Self {
        Self {
            profile: VoiceProfile::NoiseSuppression,
            noise_suppression_strength: 0.75,
            high_pass_filter: true,
            auto_gain_control: true,
            open_mic: false,
            opus_bitrate_kbps: 64,
            studio_music_mode: false,
        }
    }
}

impl VoiceProcessingSettings {
    pub fn effective(&self) -> EffectiveVoiceDsp {
        match self.profile {
            VoiceProfile::NoiseSuppression => EffectiveVoiceDsp {
                noise_suppression_strength: 0.80,
                high_pass_filter: true,
                auto_gain_control: true,
                open_mic: false,
                opus_bitrate_kbps: 64,
                studio_music_mode: false,
            },
            VoiceProfile::Studio => EffectiveVoiceDsp {
                noise_suppression_strength: 0.0,
                high_pass_filter: false,
                auto_gain_control: false,
                open_mic: true,
                opus_bitrate_kbps: 128,
                studio_music_mode: true,
            },
            VoiceProfile::Custom => EffectiveVoiceDsp {
                noise_suppression_strength: self.noise_suppression_strength.clamp(0.0, 1.0),
                high_pass_filter: self.high_pass_filter,
                auto_gain_control: self.auto_gain_control,
                open_mic: self.open_mic,
                opus_bitrate_kbps: self.opus_bitrate_kbps.clamp(24, 128),
                studio_music_mode: self.studio_music_mode,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationMode {
    DmsAndMentions,
    AllMessages,
    Off,
}

impl Default for NotificationMode {
    fn default() -> Self {
        Self::DmsAndMentions
    }
}

impl NotificationMode {
    pub const ALL: [NotificationMode; 3] = [
        Self::DmsAndMentions,
        Self::AllMessages,
        Self::Off,
    ];

    pub fn label(self, es: bool) -> &'static str {
        match (self, es) {
            (Self::DmsAndMentions, true) => "DMs y menciones",
            (Self::DmsAndMentions, false) => "DMs & mentions",
            (Self::AllMessages, true) => "Todos",
            (Self::AllMessages, false) => "All messages",
            (Self::Off, true) => "Desactivadas",
            (Self::Off, false) => "Off",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationSettings {
    pub mode: NotificationMode,
    pub desktop_popups: bool,
    pub play_sound: bool,
    pub notify_when_focused: bool,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            mode: NotificationMode::DmsAndMentions,
            desktop_popups: true,
            play_sound: true,
            notify_when_focused: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub token: String,
    pub theme: UiTheme,
    pub language: Language,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub mic_gain: f32,
    pub vad_threshold: f32,
    pub voice_processing: VoiceProcessingSettings,
    pub notifications: NotificationSettings,
    pub start_muted: bool,
    pub go_live_preset: GoLivePreset,
    pub go_live_bitrate_kbps: u32,
    pub minimize_to_tray: bool,
    pub desktop_user_agent: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            token: String::new(),
            theme: UiTheme::Blurple,
            language: Language::Es,
            input_device: None,
            output_device: None,
            mic_gain: 1.0,
            vad_threshold: 0.018,
            voice_processing: VoiceProcessingSettings::default(),
            notifications: NotificationSettings::default(),
            start_muted: false,
            go_live_preset: GoLivePreset::P720Fps60,
            go_live_bitrate_kbps: 4500,
            minimize_to_tray: true,
            desktop_user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36".to_string(),
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        if let Ok(appdata) = std::env::var("APPDATA") {
            PathBuf::from(appdata).join("Potacord").join("config.json")
        } else {
            PathBuf::from("config.json")
        }
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(cfg) = serde_json::from_str::<AppConfig>(&raw) {
                return cfg;
            }
        }
        Self::default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        fs::write(&path, body)
    }

    pub fn effective_bitrate_kbps(&self) -> u32 {
        self.go_live_bitrate_kbps.clamp(800, 12000)
    }
}
