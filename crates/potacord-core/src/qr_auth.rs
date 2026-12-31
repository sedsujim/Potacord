use crate::rest::DiscordRest;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use qrcode::{Color as QrColor, QrCode};
use serde_json::{Value, json};
use std::net::UdpSocket;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub enum QrAuthEvent {
    QrReady {
        url: String,
        size: usize,
        modules: Vec<bool>,
        status: String,
    },
    Scanned {
        username: String,
    },
    Status(String),
    Success {
        token: String,
    },
    Error(String),
}

pub struct QrAuthHandle {
    cancel_tx: Option<oneshot::Sender<()>>,
}

impl QrAuthHandle {
    pub fn cancel(&mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for QrAuthHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub fn generate_qr_matrix(data: &str) -> Result<(usize, Vec<bool>), String> {
    let code = QrCode::new(data.as_bytes()).map_err(|e| format!("QR encode failed: {e}"))?;
    let w = code.width();
    let mods: Vec<bool> = code
        .to_colors()
        .into_iter()
        .map(|c| c == QrColor::Dark)
        .collect();
    Ok((w, mods))
}

/// Spawns native Discord Remote Auth v2 QR login (`wss://remote-auth-gateway.discord.gg/?v=2`).
pub fn spawn_discord_qr_auth(
    rest: DiscordRest,
    user_agent: String,
    event_tx: mpsc::Sender<QrAuthEvent>,
) -> QrAuthHandle {
    let (cancel_tx, cancel_rx) = oneshot::channel();
    tokio::spawn(async move {
        tokio::select! {
            _ = cancel_rx => {}
            res = run_discord_qr_auth(rest, user_agent, event_tx.clone()) => {
                if let Err(e) = res {
                    warn!("Discord QR auth failed: {e}");
                    let _ = event_tx.send(QrAuthEvent::Error(e)).await;
                }
            }
        }
    });
    QrAuthHandle {
        cancel_tx: Some(cancel_tx),
    }
}

async fn run_discord_qr_auth(
    rest: DiscordRest,
    user_agent: String,
    event_tx: mpsc::Sender<QrAuthEvent>,
) -> Result<(), String> {
    #[cfg(not(windows))]
    {
        let _ = (rest, user_agent, event_tx);
        return Err("Discord QR auth uses Windows CNG (Windows only)".to_string());
    }
    #[cfg(windows)]
    {
        let _ = event_tx
            .send(QrAuthEvent::Status("Generando clave segura RSA-2048...".to_string()))
            .await;
        let rsa = CngRsa2048::generate()?;
        let spki_der = rsa.export_public_spki_der()?;
        let encoded_pub = base64::engine::general_purpose::STANDARD.encode(&spki_der);

        let mut req = "wss://remote-auth-gateway.discord.gg/?v=2"
            .into_client_request()
            .map_err(|e| format!("Bad QR WS request: {e}"))?;
        req.headers_mut().insert(
            "Origin",
            "https://discord.com".parse().map_err(|_| "bad origin header")?,
        );
        if let Ok(ua) = user_agent.parse() {
            req.headers_mut().insert("User-Agent", ua);
        }

        let (ws, _) = tokio_tungstenite::connect_async(req)
            .await
            .map_err(|e| format!("Remote Auth WS connect failed: {e}"))?;
        let (mut sink, mut stream) = ws.split();
        let mut hb = tokio::time::interval(Duration::from_secs(41));
        hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut hb_ready = false;

        loop {
            tokio::select! {
                _ = hb.tick(), if hb_ready => {
                    let msg = json!({ "op": "heartbeat" });
                    if sink.send(WsMsg::Text(msg.to_string().into())).await.is_err() {
                        break;
                    }
                }
                incoming = stream.next() => {
                    let Some(frame) = incoming else {
                        warn!("Discord QR WS stream ended unexpectedly");
                        break;
                    };
                    let text = match frame {
                        Ok(WsMsg::Text(t)) => t.to_string(),
                        Ok(WsMsg::Close(cf)) => {
                            warn!("Discord QR WS closed by server: {cf:?}");
                            break;
                        }
                        Err(e) => return Err(format!("QR WS error: {e}")),
                        _ => continue,
                    };
                    let Ok(v) = serde_json::from_str::<Value>(&text) else { continue; };
                    let op = v.get("op").and_then(Value::as_str).unwrap_or("");
                    match op {
                        "hello" => {
                            let iv = v.get("heartbeat_interval").and_then(Value::as_u64).unwrap_or(41250);
                            info!("Discord QR WS hello (hb={iv}ms), sending init");
                            hb = tokio::time::interval(Duration::from_millis(iv));
                            hb.reset();
                            hb_ready = true;
                            let init = json!({
                                "op": "init",
                                "encoded_public_key": encoded_pub
                            });
                            sink.send(WsMsg::Text(init.to_string().into()))
                                .await
                                .map_err(|e| format!("QR init send failed: {e}"))?;
                        }
                        "nonce_proof" => {
                            let enc_b64 = v.get("encrypted_nonce").and_then(Value::as_str).unwrap_or("");
                            let enc_bytes = base64::engine::general_purpose::STANDARD
                                .decode(enc_b64)
                                .map_err(|e| format!("Bad encrypted_nonce b64: {e}"))?;
                            let plain = rsa.decrypt_oaep_sha256(&enc_bytes)?;
                            let digest = cng_sha256(&plain)?;
                            let proof = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
                            info!("Discord QR nonce_proof solved, sending proof");
                            let msg = json!({ "op": "nonce_proof", "proof": proof });
                            sink.send(WsMsg::Text(msg.to_string().into()))
                                .await
                                .map_err(|e| format!("nonce_proof send failed: {e}"))?;
                        }
                        "pending_remote_init" => {
                            let fp = v.get("fingerprint").and_then(Value::as_str).unwrap_or("");
                            if !fp.is_empty() {
                                let url = format!("https://discord.com/ra/{fp}");
                                let (size, modules) = generate_qr_matrix(&url)?;
                                info!("Discord QR Remote Auth ready (size={size})");
                                let _ = event_tx.send(QrAuthEvent::QrReady {
                                    url,
                                    size,
                                    modules,
                                    status: "Escanea con la app móvil de Discord".to_string(),
                                }).await;
                            }
                        }
                        "pending_ticket" => {
                            info!("Discord QR scanned by mobile app (pending_ticket)");
                            let enc_user = v.get("encrypted_user_payload").and_then(Value::as_str).unwrap_or("");
                            let mut username = "Discord User".to_string();
                            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(enc_user) {
                                if let Ok(plain) = rsa.decrypt_oaep_sha256(&bytes) {
                                    let s = String::from_utf8_lossy(&plain);
                                    let parts: Vec<&str> = s.split(':').collect();
                                    if parts.len() >= 4 && !parts[3].is_empty() {
                                        username = parts[3].to_string();
                                    }
                                }
                            }
                            let _ = event_tx.send(QrAuthEvent::Scanned { username }).await;
                        }
                        "pending_login" => {
                            let ticket = v.get("ticket").and_then(Value::as_str).unwrap_or("");
                            if ticket.is_empty() {
                                return Err("QR login missing ticket".to_string());
                            }
                            let _ = event_tx.send(QrAuthEvent::Status("Iniciando sesión...".to_string())).await;
                            let enc_tok_b64 = rest
                                .exchange_remote_auth_ticket(ticket)
                                .await
                                .map_err(|e| format!("Ticket exchange failed: {e}"))?;
                            let enc_tok = base64::engine::general_purpose::STANDARD
                                .decode(enc_tok_b64)
                                .map_err(|e| format!("Bad encrypted_token b64: {e}"))?;
                            let plain = rsa.decrypt_oaep_sha256(&enc_tok)?;
                            let token = String::from_utf8(plain)
                                .map_err(|_| "Decrypted token was not UTF-8".to_string())?;
                            info!("Discord QR login succeeded!");
                            let _ = event_tx.send(QrAuthEvent::Success { token }).await;
                            return Ok(());
                        }
                        "cancel" => {
                            return Err("Inicio de sesión QR cancelado en el teléfono.".to_string());
                        }
                        _ => {}
                    }
                }
            }
        }
        Err("Sesión QR expirada. Pulsa Generar nuevo QR.".to_string())
    }
}

/// Spawns a local LAN Wi-Fi QR setup HTTP server (adapted from PSCordia's `remote_auth.cpp`).
pub fn spawn_wifi_qr_auth(event_tx: mpsc::Sender<QrAuthEvent>) -> QrAuthHandle {
    let (cancel_tx, cancel_rx) = oneshot::channel();
    tokio::spawn(async move {
        tokio::select! {
            _ = cancel_rx => {}
            res = run_wifi_qr_auth(event_tx.clone()) => {
                if let Err(e) = res {
                    let _ = event_tx.send(QrAuthEvent::Error(e)).await;
                }
            }
        }
    });
    QrAuthHandle {
        cancel_tx: Some(cancel_tx),
    }
}

fn detect_lan_ip() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("1.1.1.1:53").ok()?;
    let ip = sock.local_addr().ok()?.ip().to_string();
    if ip.starts_with("127.") || ip == "0.0.0.0" {
        None
    } else {
        Some(ip)
    }
}

async fn run_wifi_qr_auth(event_tx: mpsc::Sender<QrAuthEvent>) -> Result<(), String> {
    let mut bound = None;
    for port in [8088u16, 8089, 8090] {
        if let Ok(l) = TcpListener::bind(("0.0.0.0", port)).await {
            bound = Some((l, port));
            break;
        }
    }
    let Some((listener, port)) = bound else {
        return Err("No se pudo abrir puerto Wi-Fi local (8088-8090)".to_string());
    };
    let ip = detect_lan_ip().unwrap_or_else(|| "127.0.0.1".to_string());
    let url = format!("http://{ip}:{port}");
    let (size, modules) = generate_qr_matrix(&url)?;
    let _ = event_tx
        .send(QrAuthEvent::QrReady {
            url: url.clone(),
            size,
            modules,
            status: format!("Abre {url} en tu teléfono (misma Wi-Fi)"),
        })
        .await;

    const HTML: &str = r#"<!DOCTYPE html><html lang="es"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Potacord Wi-Fi Setup</title><style>body{font-family:system-ui,sans-serif;background:#11131a;color:#eee;display:flex;justify-content:center;align-items:center;min-height:100vh;margin:0;padding:16px}.c{background:#1b1e28;border:1px solid #2f3548;border-radius:14px;padding:24px;max-width:420px;width:100%}input{width:100%;box-sizing:border-box;padding:12px;border-radius:8px;border:1px solid #353b50;background:#0e1017;color:#fff;margin:10px 0}button{width:100%;padding:12px;border:none;border-radius:8px;background:#5865f2;color:#fff;font-weight:700;cursor:pointer}#m{margin-top:12px;font-size:14px}</style></head><body><div class="c"><h2>Potacord Setup</h2><p>Pega tu token de Discord (se envía solo por tu red local).</p><form id="f"><input id="t" type="password" placeholder="Token de Discord..." required><button type="submit">Conectar</button></form><div id="m"></div></div><script>f.onsubmit=async e=>{e.preventDefault();const r=await fetch('/save',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({token:t.value})});const j=await r.json();m.textContent=j.ok?'Conectado! Ya puedes volver a Potacord.':(j.error||'Error');};</script></body></html>"#;

    loop {
        let (mut sock, _) = listener
            .accept()
            .await
            .map_err(|e| format!("accept failed: {e}"))?;
        let mut buf = vec![0u8; 8192];
        let n = sock.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            continue;
        }
        let req = String::from_utf8_lossy(&buf[..n]);
        if req.starts_with("POST /save") {
            let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
            if let Ok(v) = serde_json::from_str::<Value>(body) {
                let tok = v
                    .get("token")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"')
                    .to_string();
                if tok.len() >= 20 {
                    let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = event_tx.send(QrAuthEvent::Success { token: tok }).await;
                    return Ok(());
                }
            }
            let body_err = "{\"ok\":false,\"error\":\"Token inválido\"}";
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_err}",
                body_err.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        } else {
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{HTML}",
                HTML.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    }
}

#[cfg(windows)]
mod cng {
    use windows::Win32::Security::Cryptography::{
        BCRYPT_ALG_HANDLE, BCRYPT_KEY_HANDLE, BCRYPT_OAEP_PADDING_INFO,
        BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS, BCRYPT_PAD_OAEP, BCRYPT_RSA_ALGORITHM,
        BCRYPT_RSAKEY_BLOB, BCRYPT_RSAPUBLIC_BLOB, BCRYPT_SHA256_ALGORITHM,
        BCryptCloseAlgorithmProvider, BCryptDecrypt, BCryptDestroyKey, BCryptExportKey,
        BCryptFinalizeKeyPair, BCryptGenerateKeyPair, BCryptHash, BCryptOpenAlgorithmProvider,
    };
    #[cfg(test)]
    use windows::Win32::Security::Cryptography::BCryptEncrypt;

    pub struct CngRsa2048 {
        alg: BCRYPT_ALG_HANDLE,
        key: BCRYPT_KEY_HANDLE,
    }

    // CNG handles are thread-safe when not mutated concurrently after finalization.
    unsafe impl Send for CngRsa2048 {}
    unsafe impl Sync for CngRsa2048 {}

    impl Drop for CngRsa2048 {
        fn drop(&mut self) {
            unsafe {
                let _ = BCryptDestroyKey(self.key);
                let _ = BCryptCloseAlgorithmProvider(self.alg, 0);
            }
        }
    }

    impl CngRsa2048 {
        pub fn generate() -> Result<Self, String> {
            unsafe {
                let mut alg = BCRYPT_ALG_HANDLE::default();
                let s = BCryptOpenAlgorithmProvider(
                    &mut alg,
                    BCRYPT_RSA_ALGORITHM,
                    None,
                    BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
                );
                if s.is_err() {
                    return Err(format!("BCryptOpenAlgorithmProvider(RSA) failed: {s:?}"));
                }
                let mut key = BCRYPT_KEY_HANDLE::default();
                let s = BCryptGenerateKeyPair(alg, &mut key, 2048, 0);
                if s.is_err() {
                    let _ = BCryptCloseAlgorithmProvider(alg, 0);
                    return Err(format!("BCryptGenerateKeyPair(2048) failed: {s:?}"));
                }
                let s = BCryptFinalizeKeyPair(key, 0);
                if s.is_err() {
                    let _ = BCryptDestroyKey(key);
                    let _ = BCryptCloseAlgorithmProvider(alg, 0);
                    return Err(format!("BCryptFinalizeKeyPair failed: {s:?}"));
                }
                Ok(Self { alg, key })
            }
        }

        pub fn export_public_spki_der(&self) -> Result<Vec<u8>, String> {
            unsafe {
                let mut needed = 0u32;
                let s = BCryptExportKey(
                    self.key,
                    None,
                    BCRYPT_RSAPUBLIC_BLOB,
                    None,
                    &mut needed,
                    0,
                );
                if s.is_err() || needed < std::mem::size_of::<BCRYPT_RSAKEY_BLOB>() as u32 {
                    return Err(format!("BCryptExportKey size failed: {s:?}"));
                }
                let mut blob = vec![0u8; needed as usize];
                let s = BCryptExportKey(
                    self.key,
                    None,
                    BCRYPT_RSAPUBLIC_BLOB,
                    Some(&mut blob),
                    &mut needed,
                    0,
                );
                if s.is_err() {
                    return Err(format!("BCryptExportKey failed: {s:?}"));
                }
                let hdr = &*(blob.as_ptr() as *const BCRYPT_RSAKEY_BLOB);
                let exp_off = std::mem::size_of::<BCRYPT_RSAKEY_BLOB>();
                let exp_end = exp_off + hdr.cbPublicExp as usize;
                let mod_end = exp_end + hdr.cbModulus as usize;
                if mod_end > blob.len() {
                    return Err("Invalid BCRYPT_RSAPUBLIC_BLOB".to_string());
                }
                let exponent = &blob[exp_off..exp_end];
                let modulus = &blob[exp_end..mod_end];
                Ok(encode_rsa_spki_der(modulus, exponent))
            }
        }

        pub fn decrypt_oaep_sha256(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
            unsafe {
                let pad = BCRYPT_OAEP_PADDING_INFO {
                    pszAlgId: BCRYPT_SHA256_ALGORITHM,
                    pbLabel: std::ptr::null_mut(),
                    cbLabel: 0,
                };
                let mut needed = 0u32;
                let s = BCryptDecrypt(
                    self.key,
                    Some(ciphertext),
                    Some(&pad as *const _ as *const core::ffi::c_void),
                    None,
                    None,
                    &mut needed,
                    BCRYPT_PAD_OAEP,
                );
                if s.is_err() {
                    return Err(format!("BCryptDecrypt size failed: {s:?}"));
                }
                let mut plain = vec![0u8; needed as usize];
                let s = BCryptDecrypt(
                    self.key,
                    Some(ciphertext),
                    Some(&pad as *const _ as *const core::ffi::c_void),
                    None,
                    Some(&mut plain),
                    &mut needed,
                    BCRYPT_PAD_OAEP,
                );
                if s.is_err() {
                    return Err(format!("BCryptDecrypt failed: {s:?}"));
                }
                plain.truncate(needed as usize);
                Ok(plain)
            }
        }

        #[cfg(test)]
        pub fn encrypt_oaep_sha256(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
            unsafe {
                let pad = BCRYPT_OAEP_PADDING_INFO {
                    pszAlgId: BCRYPT_SHA256_ALGORITHM,
                    pbLabel: std::ptr::null_mut(),
                    cbLabel: 0,
                };
                let mut needed = 0u32;
                let s = BCryptEncrypt(
                    self.key,
                    Some(plaintext),
                    Some(&pad as *const _ as *const core::ffi::c_void),
                    None,
                    None,
                    &mut needed,
                    BCRYPT_PAD_OAEP,
                );
                if s.is_err() {
                    return Err(format!("BCryptEncrypt size failed: {s:?}"));
                }
                let mut ct = vec![0u8; needed as usize];
                let s = BCryptEncrypt(
                    self.key,
                    Some(plaintext),
                    Some(&pad as *const _ as *const core::ffi::c_void),
                    None,
                    Some(&mut ct),
                    &mut needed,
                    BCRYPT_PAD_OAEP,
                );
                if s.is_err() {
                    return Err(format!("BCryptEncrypt failed: {s:?}"));
                }
                ct.truncate(needed as usize);
                Ok(ct)
            }
        }
    }

    pub fn cng_sha256(data: &[u8]) -> Result<[u8; 32], String> {
        unsafe {
            let mut alg = BCRYPT_ALG_HANDLE::default();
            let s = BCryptOpenAlgorithmProvider(
                &mut alg,
                BCRYPT_SHA256_ALGORITHM,
                None,
                BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0),
            );
            if s.is_err() {
                return Err(format!("BCryptOpenAlgorithmProvider(SHA256) failed: {s:?}"));
            }
            let mut hash = [0u8; 32];
            let res = BCryptHash(alg, None, data, &mut hash);
            let _ = BCryptCloseAlgorithmProvider(alg, 0);
            if res.is_err() {
                return Err(format!("BCryptHash failed: {res:?}"));
            }
            Ok(hash)
        }
    }

    fn der_len(len: usize) -> Vec<u8> {
        if len < 128 {
            vec![len as u8]
        } else if len < 256 {
            vec![0x81, len as u8]
        } else {
            vec![0x82, (len >> 8) as u8, (len & 0xFF) as u8]
        }
    }

    fn der_wrap(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + body.len());
        out.push(tag);
        out.extend_from_slice(&der_len(body.len()));
        out.extend_from_slice(body);
        out
    }

    fn der_integer(bytes: &[u8]) -> Vec<u8> {
        let mut start = 0;
        while start + 1 < bytes.len() && bytes[start] == 0 {
            start += 1;
        }
        let trimmed = &bytes[start..];
        let mut body = Vec::with_capacity(trimmed.len() + 1);
        if trimmed[0] & 0x80 != 0 {
            body.push(0);
        }
        body.extend_from_slice(trimmed);
        der_wrap(0x02, &body)
    }

    /// Encodes `(modulus, exponent)` into ASN.1 DER SubjectPublicKeyInfo for `rsaEncryption`.
    pub fn encode_rsa_spki_der(modulus: &[u8], exponent: &[u8]) -> Vec<u8> {
        let mut rsa_pub_seq_body = Vec::new();
        rsa_pub_seq_body.extend_from_slice(&der_integer(modulus));
        rsa_pub_seq_body.extend_from_slice(&der_integer(exponent));
        let rsa_pub_seq = der_wrap(0x30, &rsa_pub_seq_body);

        let mut bit_string_body = Vec::with_capacity(1 + rsa_pub_seq.len());
        bit_string_body.push(0x00); // 0 unused bits
        bit_string_body.extend_from_slice(&rsa_pub_seq);
        let bit_string = der_wrap(0x03, &bit_string_body);

        // AlgorithmIdentifier: OID 1.2.840.113549.1.1.1 (rsaEncryption) + NULL
        const RSA_ALG_ID: [u8; 15] = [
            0x30, 0x0D, 0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01, 0x05,
            0x00,
        ];
        let mut spki_body = Vec::with_capacity(RSA_ALG_ID.len() + bit_string.len());
        spki_body.extend_from_slice(&RSA_ALG_ID);
        spki_body.extend_from_slice(&bit_string);
        der_wrap(0x30, &spki_body)
    }
}

#[cfg(windows)]
use cng::{CngRsa2048, cng_sha256};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_matrix_generates() {
        let (size, mods) = generate_qr_matrix("https://discord.com/ra/test123").unwrap();
        assert!(size >= 21);
        assert_eq!(mods.len(), size * size);
    }

    #[cfg(windows)]
    #[test]
    fn cng_rsa_oaep_sha256_and_spki_roundtrip() {
        let rsa = CngRsa2048::generate().unwrap();
        let spki = rsa.export_public_spki_der().unwrap();
        assert_eq!(spki[0], 0x30); // ASN.1 SEQUENCE
        assert!(spki.len() > 280 && spki.len() < 310);
        let secret = b"potacord-remote-auth-nonce";
        let ct = rsa.encrypt_oaep_sha256(secret).unwrap();
        let pt = rsa.decrypt_oaep_sha256(&ct).unwrap();
        assert_eq!(pt, secret);
        let digest = cng_sha256(&pt).unwrap();
        assert_eq!(digest.len(), 32);
    }
}
