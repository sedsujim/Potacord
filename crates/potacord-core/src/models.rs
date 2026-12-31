use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
}

impl Default for ConnectionStatus {
    fn default() -> Self {
        Self::Disconnected
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoiceStatus {
    Disconnected,
    Signaling,
    Connecting,
    Connected,
}

impl Default for VoiceStatus {
    fn default() -> Self {
        Self::Disconnected
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelKind {
    Text,
    Voice,
    Category,
    Dm,
    GroupDm,
    Other,
}

impl ChannelKind {
    pub fn from_discord_type(t: u64) -> Self {
        match t {
            0 | 5 => Self::Text,
            1 => Self::Dm,
            2 | 13 => Self::Voice,
            3 => Self::GroupDm,
            4 => Self::Category,
            _ => Self::Other,
        }
    }

    pub fn is_voice(self) -> bool {
        matches!(self, Self::Voice)
    }

    pub fn is_dm(self) -> bool {
        matches!(self, Self::Dm | Self::GroupDm)
    }
}

#[derive(Debug, Clone, Default)]
pub struct UserSelf {
    pub id: String,
    pub username: String,
    pub global_name: String,
    pub avatar: String,
}

impl UserSelf {
    pub fn display_name(&self) -> &str {
        if !self.global_name.is_empty() {
            &self.global_name
        } else if !self.username.is_empty() {
            &self.username
        } else {
            "User"
        }
    }

    pub fn avatar_url(&self, size: u32) -> Option<String> {
        if self.id.is_empty() || self.avatar.is_empty() {
            return None;
        }
        Some(format!(
            "https://cdn.discordapp.com/avatars/{}/{}.png?size={size}",
            self.id, self.avatar
        ))
    }
}

#[derive(Debug, Clone, Default)]
pub struct UserProfile {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub avatar: String,
}

impl UserProfile {
    pub fn best_name(&self) -> &str {
        if !self.display_name.is_empty() {
            &self.display_name
        } else if !self.username.is_empty() {
            &self.username
        } else {
            &self.id
        }
    }

    pub fn avatar_url(&self, size: u32) -> Option<String> {
        if self.id.is_empty() || self.avatar.is_empty() {
            return None;
        }
        Some(format!(
            "https://cdn.discordapp.com/avatars/{}/{}.png?size={size}",
            self.id, self.avatar
        ))
    }
}

#[derive(Debug, Clone)]
pub struct CustomEmoji {
    pub id: String,
    pub name: String,
    pub animated: bool,
}

impl CustomEmoji {
    pub fn url(&self, size: u32) -> String {
        let ext = if self.animated { "gif" } else { "png" };
        format!("https://cdn.discordapp.com/emojis/{}.{ext}?size={size}", self.id)
    }

    pub fn token(&self) -> String {
        if self.animated {
            format!("<a:{}:{}>", self.name, self.id)
        } else {
            format!("<:{}:{}>", self.name, self.id)
        }
    }
}

#[derive(Debug, Clone)]
pub struct GifItem {
    pub id: String,
    pub title: String,
    pub url: String,
    pub preview_url: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub struct MessageEmbed {
    pub kind: String,
    pub title: String,
    pub url: String,
    pub image_url: String,
    pub thumbnail_url: String,
    pub width: u32,
    pub height: u32,
}

impl MessageEmbed {
    pub fn best_image_url(&self) -> Option<&str> {
        let img_is_gif = crate::rest::is_direct_media_url(&self.image_url)
            && self
                .image_url
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .ends_with(".gif");
        let th_is_gif = crate::rest::is_direct_media_url(&self.thumbnail_url)
            && self
                .thumbnail_url
                .split(['?', '#'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .ends_with(".gif");
        if img_is_gif {
            Some(&self.image_url)
        } else if th_is_gif {
            Some(&self.thumbnail_url)
        } else if !self.image_url.is_empty() {
            Some(&self.image_url)
        } else if !self.thumbnail_url.is_empty() {
            Some(&self.thumbnail_url)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct Guild {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub channels: Vec<Channel>,
    pub emojis: Vec<CustomEmoji>,
}

impl Guild {
    pub fn icon_url(&self, size: u32) -> Option<String> {
        if self.id.is_empty() || self.icon.is_empty() {
            return None;
        }
        Some(format!(
            "https://cdn.discordapp.com/icons/{}/{}.png?size={size}",
            self.id, self.icon
        ))
    }
}

#[derive(Debug, Clone)]
pub struct Channel {
    pub id: String,
    pub guild_id: String,
    pub parent_id: String,
    pub name: String,
    pub kind: ChannelKind,
    pub position: i64,
    pub last_message_id: String,
    pub recipient_avatar_url: String,
    pub recipient_count: usize,
}

#[derive(Debug, Clone)]
pub struct Attachment {
    pub id: String,
    pub filename: String,
    pub url: String,
    pub content_type: String,
    pub width: u32,
    pub height: u32,
}

impl Attachment {
    pub fn is_image(&self) -> bool {
        if self.content_type.starts_with("image/") {
            return true;
        }
        let low = self.filename.to_ascii_lowercase();
        low.ends_with(".png")
            || low.ends_with(".jpg")
            || low.ends_with(".jpeg")
            || low.ends_with(".webp")
    }
}

#[derive(Debug, Clone)]
pub struct Message {
    pub id: String,
    pub channel_id: String,
    pub guild_id: String,
    pub author_id: String,
    pub author_name: String,
    pub author_avatar: String,
    pub content: String,
    pub timestamp: String,
    pub attachments: Vec<Attachment>,
    pub embeds: Vec<MessageEmbed>,
    pub reply_author: Option<String>,
    pub reply_author_id: Option<String>,
    pub reply_preview: Option<String>,
    pub mention_everyone: bool,
    pub mention_user_ids: Vec<String>,
}

impl Message {
    pub fn author_avatar_url(&self, size: u32) -> Option<String> {
        if self.author_id.is_empty() || self.author_avatar.is_empty() {
            return None;
        }
        Some(format!(
            "https://cdn.discordapp.com/avatars/{}/{}.png?size={size}",
            self.author_id, self.author_avatar
        ))
    }

    pub fn mentions_user(&self, user_id: &str) -> bool {
        if user_id.is_empty() {
            return false;
        }
        if self.mention_everyone {
            return true;
        }
        if self.reply_author_id.as_deref() == Some(user_id) {
            return true;
        }
        if self.mention_user_ids.iter().any(|id| id == user_id) {
            return true;
        }
        let plain = format!("<@{user_id}>");
        let nick = format!("<@!{user_id}>");
        self.content.contains(&plain) || self.content.contains(&nick)
    }
}

#[derive(Debug, Clone)]
pub struct VoicePeer {
    pub user_id: String,
    pub display_name: String,
    pub avatar_url: String,
    pub channel_id: String,
    pub guild_id: String,
    pub self_mute: bool,
    pub self_deaf: bool,
    pub self_stream: bool,
    pub speaking: bool,
    pub ssrc: u32,
    pub volume: f32,
    pub local_mute: bool,
    pub last_speaking_ms: u64,
}

impl Default for VoicePeer {
    fn default() -> Self {
        Self {
            user_id: String::new(),
            display_name: String::new(),
            avatar_url: String::new(),
            channel_id: String::new(),
            guild_id: String::new(),
            self_mute: false,
            self_deaf: false,
            self_stream: false,
            speaking: false,
            ssrc: 0,
            volume: 1.0,
            local_mute: false,
            last_speaking_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LiveStreamInfo {
    pub stream_key: String,
    pub guild_id: String,
    pub channel_id: String,
    pub owner_user_id: String,
    pub owner_name: String,
    pub viewer_count: usize,
    pub is_self: bool,
}

impl LiveStreamInfo {
    pub fn build_stream_key(guild_id: &str, channel_id: &str, user_id: &str) -> String {
        if guild_id.is_empty() {
            format!("call:{channel_id}:{user_id}")
        } else {
            format!("guild:{guild_id}:{channel_id}:{user_id}")
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RuntimeMetrics {
    pub ram_mb: f32,
    pub cpu_percent: f32,
}

#[derive(Debug, Clone, Default)]
pub struct ReadySnapshot {
    pub user: UserSelf,
    pub session_id: String,
    pub resume_gateway_url: String,
    pub guilds: Vec<Guild>,
    pub dms: Vec<Channel>,
    pub profiles: HashMap<String, UserProfile>,
    pub voice_states: HashMap<String, VoicePeer>,
    pub streams: Vec<LiveStreamInfo>,
}

pub fn sort_dm_channels_desc(dms: &mut [Channel]) {
    dms.sort_by(|a, b| {
        let aid = a.last_message_id.parse::<u64>().unwrap_or(0);
        let bid = b.last_message_id.parse::<u64>().unwrap_or(0);
        bid.cmp(&aid).then_with(|| a.name.cmp(&b.name))
    });
}
