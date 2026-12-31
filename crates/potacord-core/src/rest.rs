use crate::models::{
    Attachment, Channel, ChannelKind, GifItem, Message, MessageEmbed, UserSelf,
    sort_dm_channels_desc,
};
use base64::Engine;
use reqwest::header::{
    ACCEPT, ACCEPT_LANGUAGE, AUTHORIZATION, CONTENT_TYPE, COOKIE, HeaderMap, HeaderValue, ORIGIN,
    REFERER, SET_COOKIE, USER_AGENT,
};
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
            .timeout(std::time::Duration::from_secs(20))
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
        h.insert(ACCEPT, HeaderValue::from_static("*/*"));
        h.insert(
            ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en;q=0.9,es;q=0.8"),
        );
        h.insert("x-discord-locale", HeaderValue::from_static("en-US"));
        h.insert("x-discord-timezone", HeaderValue::from_static("UTC"));
        h.insert(ORIGIN, HeaderValue::from_static("https://discord.com"));
        h.insert(REFERER, HeaderValue::from_static("https://discord.com/app"));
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

    /// Pre-flight `GET /api/v9/experiments` matching PSCordia's `remote_auth.cpp` to obtain
    /// `X-Fingerprint` and `__dcfduid` / `__sdcfduid` cookies before `/auth/login`.
    async fn fetch_login_fingerprint_and_cookies(&self) -> (String, String) {
        let url = format!("{DISCORD_API_BASE}/experiments");
        let mut hdr = self.base_headers(None);
        hdr.insert(REFERER, HeaderValue::from_static("https://discord.com/login"));
        let Ok(resp) = self.client.get(url).headers(hdr).send().await else {
            return (String::new(), String::new());
        };
        let mut cookies = Vec::new();
        for val in resp.headers().get_all(SET_COOKIE).iter() {
            if let Ok(s) = val.to_str() {
                if let Some(pair) = s.split(';').next() {
                    let trimmed = pair.trim();
                    if !trimmed.is_empty() {
                        cookies.push(trimmed.to_string());
                    }
                }
            }
        }
        let cookie_hdr = cookies.join("; ");
        let fp = if resp.status().is_success() {
            resp.json::<Value>()
                .await
                .ok()
                .and_then(|v| v.get("fingerprint").and_then(Value::as_str).map(|s| s.to_string()))
                .unwrap_or_default()
        } else {
            String::new()
        };
        (fp, cookie_hdr)
    }

    async fn post_auth_json(&self, path: &str, payload: Value) -> DirectLoginResult {
        let (fingerprint, cookies) = self.fetch_login_fingerprint_and_cookies().await;
        let url = format!("{DISCORD_API_BASE}{path}");
        let mut hdr = self.base_headers(None);
        hdr.insert(REFERER, HeaderValue::from_static("https://discord.com/login"));
        hdr.insert("sec-fetch-dest", HeaderValue::from_static("empty"));
        hdr.insert("sec-fetch-mode", HeaderValue::from_static("cors"));
        hdr.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        if !fingerprint.is_empty() {
            if let Ok(v) = HeaderValue::from_str(&fingerprint) {
                hdr.insert("x-fingerprint", v);
            }
        }
        if !cookies.is_empty() {
            if let Ok(v) = HeaderValue::from_str(&cookies) {
                hdr.insert(COOKIE, v);
            }
        }

        let resp = match self.client.post(url).headers(hdr).json(&payload).send().await {
            Ok(r) => r,
            Err(e) => {
                return DirectLoginResult::Failed {
                    error: format!("Network error: {e}"),
                }
            }
        };
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        let body: Value = match serde_json::from_str(&body_text) {
            Ok(v) => v,
            Err(_) => {
                return DirectLoginResult::Failed {
                    error: format!("Invalid login response ({status})"),
                }
            }
        };
        if status.is_success() {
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
        }

        if body.get("captcha_key").is_some() || body.get("captcha_service").is_some() {
            return DirectLoginResult::Failed {
                error: "Discord pidió CAPTCHA. Usa la pestaña QR Discord (más rápido y sin CAPTCHA)."
                    .to_string(),
            };
        }
        if let Some(errors) = body.get("errors").and_then(Value::as_object) {
            for (_field, val) in errors {
                if let Some(first_msg) = val
                    .get("_errors")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                {
                    return DirectLoginResult::Failed {
                        error: format!("{status}: {first_msg}"),
                    };
                }
            }
        }
        let msg = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Login rejected (use QR Discord tab instead)");
        DirectLoginResult::Failed {
            error: format!("{status}: {msg}"),
        }
    }

    pub async fn login_email_password(&self, email: &str, password: &str) -> DirectLoginResult {
        let payload = json!({
            "login": email,
            "password": password,
            "undelete": false,
            "login_source": Value::Null,
            "gift_code_sku_id": Value::Null
        });
        self.post_auth_json("/auth/login", payload).await
    }

    pub async fn submit_mfa_totp(&self, ticket: &str, code: &str) -> DirectLoginResult {
        let payload = json!({
            "code": code.trim(),
            "ticket": ticket,
            "login_source": Value::Null,
            "gift_code_sku_id": Value::Null
        });
        self.post_auth_json("/auth/mfa/totp", payload).await
    }

    pub async fn exchange_remote_auth_ticket(&self, ticket: &str) -> Result<String, RestError> {
        let url = format!("{DISCORD_API_BASE}/users/@me/remote-auth/login");
        let resp = self
            .client
            .post(url)
            .headers(self.base_headers(None))
            .json(&json!({ "ticket": ticket }))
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
        let enc = str_field(&v, "encrypted_token");
        if enc.is_empty() {
            return Err(RestError::Api {
                status: 500,
                message: "Missing encrypted_token".to_string(),
            });
        }
        Ok(enc)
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

    /// Sends a Discord message with one or more file/image attachments via RFC 7578 multipart/form-data.
    pub async fn send_message_with_attachments(
        &self,
        token: &str,
        channel_id: &str,
        content: &str,
        files: Vec<(String, Vec<u8>)>,
    ) -> Result<Message, RestError> {
        if files.is_empty() {
            return self.send_message(token, channel_id, content).await;
        }
        let boundary = format!(
            "----PotacordBoundary{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(1)
        );
        let attachments_meta: Vec<Value> = files
            .iter()
            .enumerate()
            .map(|(i, (name, _))| json!({ "id": i, "filename": name }))
            .collect();
        let payload_json = json!({
            "content": content,
            "attachments": attachments_meta
        })
        .to_string();

        let mut body = Vec::with_capacity(
            payload_json.len() + files.iter().map(|(_, b)| b.len() + 256).sum::<usize>() + 128,
        );
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n",
        );
        body.extend_from_slice(payload_json.as_bytes());
        body.extend_from_slice(b"\r\n");

        for (idx, (filename, data)) in files.into_iter().enumerate() {
            let safe_name = filename.replace('"', "_").replace('\r', "").replace('\n', "");
            let mime = guess_mime_type(&safe_name);
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"files[{idx}]\"; filename=\"{safe_name}\"\r\nContent-Type: {mime}\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(&data);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let url = format!("{DISCORD_API_BASE}/channels/{channel_id}/messages");
        let mut hdr = self.base_headers(Some(token));
        let ct = format!("multipart/form-data; boundary={boundary}");
        if let Ok(v) = HeaderValue::from_str(&ct) {
            hdr.insert(CONTENT_TYPE, v);
        }

        let resp = self.client.post(url).headers(hdr).body(body).send().await?;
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

    pub async fn fetch_trending_gifs(
        &self,
        token: &str,
        locale: &str,
    ) -> Result<Vec<GifItem>, RestError> {
        let loc = if locale.is_empty() { "es" } else { locale };
        let path = format!("/gifs/trending?media_format=gif&provider=tenor&locale={loc}&limit=24");
        let v = self.get_json(token, &path).await?;
        Ok(parse_gif_list(&v))
    }

    pub async fn search_gifs(
        &self,
        token: &str,
        query: &str,
        locale: &str,
    ) -> Result<Vec<GifItem>, RestError> {
        let loc = if locale.is_empty() { "es" } else { locale };
        let q = url_encode(query.trim());
        let path =
            format!("/gifs/search?q={q}&media_format=gif&provider=tenor&locale={loc}&limit=24");
        let v = self.get_json(token, &path).await?;
        Ok(parse_gif_list(&v))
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

pub fn guess_mime_type(filename: &str) -> &'static str {
    let low = filename.to_ascii_lowercase();
    if low.ends_with(".png") {
        "image/png"
    } else if low.ends_with(".jpg") || low.ends_with(".jpeg") {
        "image/jpeg"
    } else if low.ends_with(".gif") {
        "image/gif"
    } else if low.ends_with(".webp") {
        "image/webp"
    } else if low.ends_with(".mp4") {
        "video/mp4"
    } else if low.ends_with(".txt") || low.ends_with(".log") {
        "text/plain"
    } else {
        "application/octet-stream"
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn parse_gif_list(v: &Value) -> Vec<GifItem> {
    let arr = v
        .as_array()
        .or_else(|| v.get("gifs").and_then(Value::as_array));
    let Some(items) = arr else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        let url = str_field(it, "url");
        let src = str_field(it, "src");
        let gif_src = str_field(it, "gif_src");
        let send_url = if !url.is_empty() {
            url
        } else if !gif_src.is_empty() {
            gif_src.clone()
        } else {
            src.clone()
        };
        let preview_url = if !gif_src.is_empty() {
            gif_src
        } else if !src.is_empty() {
            src
        } else {
            send_url.clone()
        };
        if send_url.is_empty() {
            continue;
        }
        out.push(GifItem {
            id: str_field(it, "id"),
            title: str_field(it, "title"),
            url: send_url,
            preview_url,
            width: it.get("width").and_then(Value::as_u64).unwrap_or(200) as u32,
            height: it.get("height").and_then(Value::as_u64).unwrap_or(150) as u32,
        });
    }
    out
}

pub fn is_direct_media_url(url: &str) -> bool {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return false;
    }
    if trimmed.contains(char::is_whitespace) {
        return false;
    }
    let path = trimmed
        .split(['?', '#'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    path.ends_with(".gif")
        || path.ends_with(".png")
        || path.ends_with(".jpg")
        || path.ends_with(".jpeg")
        || path.ends_with(".webp")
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
    let mut embeds = Vec::new();
    if let Some(arr) = item.get("embeds").and_then(Value::as_array) {
        for emb in arr {
            let img = emb.get("image").unwrap_or(&Value::Null);
            let th = emb.get("thumbnail").unwrap_or(&Value::Null);
            let raw_img_url = str_field(img, "url");
            let raw_img_proxy = str_field(img, "proxy_url");
            let raw_th_url = str_field(th, "url");
            let raw_th_proxy = str_field(th, "proxy_url");

            let img_url = if !raw_img_url.is_empty() {
                raw_img_url
            } else {
                raw_img_proxy
            };
            let th_url = if !raw_th_url.is_empty() {
                raw_th_url
            } else {
                raw_th_proxy
            };

            let w = img
                .get("width")
                .or_else(|| th.get("width"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let h = img
                .get("height")
                .or_else(|| th.get("height"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            if !img_url.is_empty() || !th_url.is_empty() {
                embeds.push(MessageEmbed {
                    kind: str_field(emb, "type"),
                    title: str_field(emb, "title"),
                    url: str_field(emb, "url"),
                    image_url: img_url,
                    thumbnail_url: th_url,
                    width: w,
                    height: h,
                });
            }
        }
    }
    let (reply_author, reply_author_id, reply_preview) =
        if let Some(ref_msg) = item.get("referenced_message") {
            let ra = ref_msg.get("author").unwrap_or(&Value::Null);
            let rname = {
                let rgn = str_field(ra, "global_name");
                if !rgn.is_empty() {
                    rgn
                } else {
                    str_field(ra, "username")
                }
            };
            let rid = str_field(ra, "id");
            let rcontent = str_field(ref_msg, "content");
            if !rname.is_empty() {
                (
                    Some(rname),
                    if rid.is_empty() { None } else { Some(rid) },
                    Some(rcontent.chars().take(60).collect()),
                )
            } else {
                (None, None, None)
            }
        } else {
            (None, None, None)
        };
    let mention_everyone = item
        .get("mention_everyone")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut mention_user_ids = Vec::new();
    if let Some(arr) = item.get("mentions").and_then(Value::as_array) {
        for u in arr {
            let uid = str_field(u, "id");
            if !uid.is_empty() {
                mention_user_ids.push(uid);
            }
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
        embeds,
        reply_author,
        reply_author_id,
        reply_preview,
        mention_everyone,
        mention_user_ids,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_embeds_and_reply_and_gifs() {
        let msg_json = json!({
            "id": "1",
            "channel_id": "2",
            "author": { "id": "3", "username": "alice", "global_name": "Alice" },
            "content": "look",
            "timestamp": "2026-12-31T01:02:03Z",
            "embeds": [
                {
                    "type": "gifv",
                    "url": "https://tenor.com/view/test-123",
                    "thumbnail": { "url": "https://media.tenor.com/test.gif", "width": 320, "height": 180 }
                }
            ],
            "referenced_message": {
                "author": { "username": "bob" },
                "content": "send a gif"
            }
        });
        let m = parse_message_value(&msg_json, "");
        assert_eq!(m.embeds.len(), 1);
        assert_eq!(
            m.embeds[0].best_image_url(),
            Some("https://media.tenor.com/test.gif")
        );
        assert_eq!(m.reply_author.as_deref(), Some("bob"));
        assert_eq!(m.reply_preview.as_deref(), Some("send a gif"));

        let gifs_json = json!([
            { "id": "g1", "title": "cat", "url": "https://tenor.com/cat", "gif_src": "https://media.tenor.com/cat.gif", "width": 220, "height": 180 }
        ]);
        let gifs = parse_gif_list(&gifs_json);
        assert_eq!(gifs.len(), 1);
        assert_eq!(gifs[0].preview_url, "https://media.tenor.com/cat.gif");

        assert!(is_direct_media_url(
            "https://cdn.discordapp.com/attachments/1485322649109270581/1550511731678388234/rdr1-john-marston.gif?ex=123&is=456"
        ));
        assert!(!is_direct_media_url("https://klipy.com/gifs/fuegos-artificiales-feliz-ano-nuevo"));
        assert!(!is_direct_media_url("look at https://example.com/a.gif"));
    }

    #[test]
    fn parses_mentions_and_everyone_and_reply_author_id() {
        let msg_json = json!({
            "id": "10",
            "channel_id": "20",
            "guild_id": "30",
            "author": { "id": "99", "username": "friend" },
            "content": "hey <@42> check this",
            "timestamp": "2026-12-31T01:02:03Z",
            "mention_everyone": false,
            "mentions": [{ "id": "42", "username": "me" }],
            "referenced_message": {
                "author": { "id": "77", "username": "orig" },
                "content": "previous"
            }
        });
        let m = parse_message_value(&msg_json, "");
        assert!(!m.mention_everyone);
        assert_eq!(m.mention_user_ids, vec!["42".to_string()]);
        assert_eq!(m.reply_author_id.as_deref(), Some("77"));
        assert!(m.mentions_user("42"));
        assert!(m.mentions_user("77"));
        assert!(!m.mentions_user("88"));

        let everyone_json = json!({
            "id": "11",
            "channel_id": "20",
            "guild_id": "30",
            "author": { "id": "99", "username": "friend" },
            "content": "@everyone hi",
            "mention_everyone": true
        });
        let e = parse_message_value(&everyone_json, "");
        assert!(e.mention_everyone);
        assert!(e.mentions_user("88"));
        assert!(!e.mentions_user(""));
    }
}
