use crate::models::{Attachment, Channel, ChannelKind, Message, UserSelf, sort_dm_channels_desc};
use base64::Engine;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT};
use serde_json::{Value, json};
use thiserror::Error;

const DISCORD_API_BASE: &str = "https://discord.com/api/v9";

#[derive(Debug, Error)]
pub enum RestError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("Discord API error {status}: {message}")]
    Api { status: u16, message: String },
    #[error("Response exceeded max size ({0} bytes)")]
    TooLarge(usize),
    #[error("Invalid JSON: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone)]
pub enum DirectLoginResult {
    Success { token: String },
    NeedsMfa { ticket: String },
    Failed { error: String },
}

#[derive(Clone)]
pub struct DiscordRest {
    client: reqwest::Client,
    user_agent: String,
    super_properties: String,
}

impl DiscordRest {
    pub fn new(user_agent: String) -> Self {
        let props = json!({
            "os": "Windows",
            "browser": "Chrome",
            "device": "",
            "system_locale": "en-US",
            "browser_user_agent": user_agent,
            "browser_version": "134.0.0.0",
            "os_version": "10",
            "referrer": "",
            "referring_domain": "",
            "release_channel": "stable",
            "client_build_number": 355624
        });
        let super_properties =
            base64::engine::general_purpose::STANDARD.encode(props.to_string().as_bytes());
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("failed to build reqwest client");
        Self {
            client,
            user_agent,
            super_properties,
        }
    }

    pub fn super_properties(&self) -> &str {
        &self.super_properties
    }

    fn base_headers(&self, token: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Ok(ua) = HeaderValue::from_str(&self.user_agent) {
            h.insert(USER_AGENT, ua);
        }
        if let Ok(sp) = HeaderValue::from_str(&self.super_properties) {
            h.insert("x-super-properties", sp);
        }
        h.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(tok) = token {
            if !tok.is_empty() {
                if let Ok(av) = HeaderValue::from_str(tok) {
                    h.insert(AUTHORIZATION, av);
                }
            }
        }
        h
    }

    pub async fn login_email_password(&self, email: &str, password: &str) -> DirectLoginResult {
        let url = format!("{DISCORD_API_BASE}/auth/login");
        let payload = json!({
            "login": email,
            "password": password,
            "undelete": false,
            "login_source": Value::Null,
            "gift_code_sku_id": Value::Null
        });
        let resp = match self
            .client
            .post(url)
            .headers(self.base_headers(None))
            .json(&payload)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return DirectLoginResult::Failed {
                    error: format!("Network error: {e}"),
                }
            }
        };
        let status = resp.status();
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                return DirectLoginResult::Failed {
                    error: format!("Invalid login response ({status}): {e}"),
                }
            }
        };
        if let Some(tok) = body.get("token").and_then(Value::as_str) {
            if !tok.is_empty() {
                return DirectLoginResult::Success {
                    token: tok.to_string(),
                };
            }
        }
        if body.get("mfa").and_then(Value::as_bool).unwrap_or(false) {
            if let Some(ticket) = body.get("ticket").and_then(Value::as_str) {
                return DirectLoginResult::NeedsMfa {
                    ticket: ticket.to_string(),
                };
            }
        }
        let msg = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Login rejected (check credentials or CAPTCHA)");
        DirectLoginResult::Failed {
            error: format!("{status}: {msg}"),
        }
    }

    pub async fn submit_mfa_totp(&self, ticket: &str, code: &str) -> DirectLoginResult {
        let url = format!("{DISCORD_API_BASE}/auth/mfa/totp");
        let payload = json!({
            "code": code.trim(),
            "ticket": ticket,
            "login_source": Value::Null,
            "gift_code_sku_id": Value::Null
        });
        let resp = match self
            .client
            .post(url)
            .headers(self.base_headers(None))
            .json(&payload)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return DirectLoginResult::Failed {
                    error: format!("Network error: {e}"),
                }
            }
        };
        let status = resp.status();
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                return DirectLoginResult::Failed {
                    error: format!("Invalid 2FA response ({status}): {e}"),
                }
            }
        };
        if let Some(tok) = body.get("token").and_then(Value::as_str) {
            if !tok.is_empty() {
                return DirectLoginResult::Success {
                    token: tok.to_string(),
                };
            }
        }
        let msg = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Invalid 2FA code");
        DirectLoginResult::Failed {
            error: format!("{status}: {msg}"),
        }
    }

    pub async fn fetch_me(&self, token: &str) -> Result<UserSelf, RestError> {
        let v = self.get_json(token, "/users/@me").await?;
        Ok(UserSelf {
            id: str_field(&v, "id"),
            username: str_field(&v, "username"),
            global_name: str_field(&v, "global_name"),
            avatar: str_field(&v, "avatar"),
        })
    }

    pub async fn fetch_dm_channels(&self, token: &str) -> Result<Vec<Channel>, RestError> {
        let v = self.get_json(token, "/users/@me/channels").await?;
        let mut out = Vec::new();
        if let Some(arr) = v.as_array() {
            for item in arr {
                let kind = ChannelKind::from_discord_type(
                    item.get("type").and_then(Value::as_u64).unwrap_or(1),
                );
                let recipients = item.get("recipients").and_then(Value::as_array);
                let mut name = str_field(item, "name");
                let mut avatar_url = String::new();
                let mut rcount = 0usize;
                if let Some(recs) = recipients {
                    rcount = recs.len();
                    if name.is_empty() {
                        let names: Vec<String> = recs
                            .iter()
                            .filter_map(|r| {
                                let gn = str_field(r, "global_name");
                                let un = str_field(r, "username");
                                if !gn.is_empty() {
                                    Some(gn)
                                } else if !un.is_empty() {
                                    Some(un)
                                } else {
                                    None
                                }
                            })
                            .collect();
                        name = if names.is_empty() {
                            "DM".to_string()
                        } else {
                            names.join(", ")
                        };
                    }
                    if let Some(first) = recs.first() {
                        let uid = str_field(first, "id");
                        let av = str_field(first, "avatar");
                        if !uid.is_empty() && !av.is_empty() {
                            avatar_url = format!(
                                "https://cdn.discordapp.com/avatars/{uid}/{av}.png?size=64"
                            );
                        }
                    }
                }
                if name.is_empty() {
                    name = "Group DM".to_string();
                }
                out.push(Channel {
                    id: str_field(item, "id"),
                    guild_id: String::new(),
                    parent_id: String::new(),
                    name,
                    kind,
                    position: 0,
                    last_message_id: str_field(item, "last_message_id"),
                    recipient_avatar_url: avatar_url,
                    recipient_count: rcount,
                });
            }
        }
        sort_dm_channels_desc(&mut out);
        Ok(out)
    }

    pub async fn fetch_guild_channels(
        &self,
        token: &str,
        guild_id: &str,
    ) -> Result<Vec<Channel>, RestError> {
        let path = format!("/guilds/{guild_id}/channels");
        let v = self.get_json(token, &path).await?;
        let mut out = Vec::new();
        if let Some(arr) = v.as_array() {
            for item in arr {
                out.push(parse_channel_value(item, guild_id));
            }
        }
        out.sort_by_key(|c| c.position);
        Ok(out)
    }

    pub async fn fetch_messages(
        &self,
        token: &str,
        channel_id: &str,
        guild_id: &str,
        limit: usize,
    ) -> Result<Vec<Message>, RestError> {
        let lim = limit.clamp(1, 100);
        let path = format!("/channels/{channel_id}/messages?limit={lim}");
        let v = self.get_json(token, &path).await?;
        let mut out = Vec::new();
        if let Some(arr) = v.as_array() {
            for item in arr.iter().rev() {
                out.push(parse_message_value(item, guild_id));
            }
        }
        Ok(out)
    }

    pub async fn send_message(
        &self,
        token: &str,
        channel_id: &str,
        content: &str,
    ) -> Result<Message, RestError> {
        let url = format!("{DISCORD_API_BASE}/channels/{channel_id}/messages");
        let payload = json!({ "content": content });
        let resp = self
            .client
            .post(url)
            .headers(self.base_headers(Some(token)))
            .json(&payload)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let txt = resp.text().await.unwrap_or_default();
            return Err(RestError::Api {
                status: status.as_u16(),
                message: txt,
            });
        }
        let v: Value = resp.json().await?;
        Ok(parse_message_value(&v, ""))
    }

    pub async fn ring_dm_call(&self, token: &str, channel_id: &str) -> Result<(), RestError> {
        let url = format!("{DISCORD_API_BASE}/channels/{channel_id}/call/ring");
        let payload = json!({ "recipients": Value::Null });
        let resp = self
            .client
            .post(url)
            .headers(self.base_headers(Some(token)))
            .json(&payload)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let txt = resp.text().await.unwrap_or_default();
            return Err(RestError::Api {
                status,
                message: txt,
            });
        }
        Ok(())
    }

    pub async fn fetch_bytes(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, RestError> {
        let resp = self
            .client
            .get(url)
            .header(USER_AGENT, &self.user_agent)
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(RestError::Api {
                status: resp.status().as_u16(),
                message: "asset fetch failed".to_string(),
            });
        }
        if let Some(len) = resp.content_length() {
            if len as usize > max_bytes {
                return Err(RestError::TooLarge(max_bytes));
            }
        }
        let bytes = resp.bytes().await?;
        if bytes.len() > max_bytes {
            return Err(RestError::TooLarge(max_bytes));
        }
        Ok(bytes.to_vec())
    }

    async fn get_json(&self, token: &str, path: &str) -> Result<Value, RestError> {
        let url = format!("{DISCORD_API_BASE}{path}");
        let resp = self
            .client
            .get(url)
            .headers(self.base_headers(Some(token)))
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let txt = resp.text().await.unwrap_or_default();
            return Err(RestError::Api {
                status: status.as_u16(),
                message: txt,
            });
        }
        Ok(resp.json().await?)
    }
}

pub fn str_field(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

pub fn parse_channel_value(item: &Value, guild_id: &str) -> Channel {
    Channel {
        id: str_field(item, "id"),
        guild_id: guild_id.to_string(),
        parent_id: str_field(item, "parent_id"),
        name: str_field(item, "name"),
        kind: ChannelKind::from_discord_type(item.get("type").and_then(Value::as_u64).unwrap_or(0)),
        position: item.get("position").and_then(Value::as_i64).unwrap_or(0),
        last_message_id: str_field(item, "last_message_id"),
        recipient_avatar_url: String::new(),
        recipient_count: 0,
    }
}

pub fn parse_message_value(item: &Value, default_guild_id: &str) -> Message {
    let author = item.get("author").unwrap_or(&Value::Null);
    let gn = str_field(author, "global_name");
    let un = str_field(author, "username");
    let author_name = if !gn.is_empty() {
        gn
    } else if !un.is_empty() {
        un
    } else {
        "Unknown".to_string()
    };
    let mut attachments = Vec::new();
    if let Some(arr) = item.get("attachments").and_then(Value::as_array) {
        for att in arr {
            attachments.push(Attachment {
                id: str_field(att, "id"),
                filename: str_field(att, "filename"),
                url: str_field(att, "url"),
                content_type: str_field(att, "content_type"),
                width: att.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
                height: att.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
            });
        }
    }
    let gid = {
        let g = str_field(item, "guild_id");
        if g.is_empty() {
            default_guild_id.to_string()
        } else {
            g
        }
    };
    Message {
        id: str_field(item, "id"),
        channel_id: str_field(item, "channel_id"),
        guild_id: gid,
        author_id: str_field(author, "id"),
        author_name,
        author_avatar: str_field(author, "avatar"),
        content: str_field(item, "content"),
        timestamp: str_field(item, "timestamp"),
        attachments,
    }
}
