use davey::{Codec, DaveSession, MediaType, ProposalsOperationType};
use std::num::NonZeroU16;
use tracing::{info, warn};

/// Fail-closed wrapper around `davey::DaveSession` following Discord DAVE v1 transition rules.
///
/// Key invariants adapted from PSCordia audits:
/// - `OP 25` external sender is persisted across session resets.
/// - TX ratchet switches ONLY on `OP 22` Execute Transition (or immediate transition_id == 0).
/// - When `negotiated_version > 0`, `encrypt()` NEVER falls back to plaintext if session is not ready.
pub struct DaveController {
    session: Option<DaveSession>,
    protocol_version: u16,
    user_id: u64,
    channel_id: u64,
    external_sender: Option<Vec<u8>>,
    pending_transition_id: Option<u16>,
    active: bool,
}

impl DaveController {
    pub fn new(user_id: u64, channel_id: u64) -> Self {
        Self {
            session: None,
            protocol_version: 0,
            user_id,
            channel_id,
            external_sender: None,
            pending_transition_id: None,
            active: false,
        }
    }

    pub fn protocol_version(&self) -> u16 {
        self.protocol_version
    }

    pub fn is_active(&self) -> bool {
        self.active && self.protocol_version > 0
    }

    pub fn is_required(&self) -> bool {
        self.protocol_version > 0
    }

    pub fn init_version(&mut self, version: u16) -> Option<Vec<u8>> {
        self.protocol_version = version;
        self.pending_transition_id = None;
        if version == 0 {
            self.session = None;
            self.active = false;
            return None;
        }
        let ver = NonZeroU16::new(version)?;
        match DaveSession::new(ver, self.user_id, self.channel_id, None) {
            Ok(mut s) => {
                if let Some(ext) = &self.external_sender {
                    let _ = s.set_external_sender(ext);
                }
                let kp = s.create_key_package().ok();
                self.session = Some(s);
                self.active = false;
                info!("DAVE session initialized (v{version})");
                kp
            }
            Err(e) => {
                warn!("Failed to initialize DAVE v{version}: {e:?}");
                self.session = None;
                self.active = false;
                None
            }
        }
    }

    pub fn handle_external_sender(&mut self, data: &[u8]) {
        self.external_sender = Some(data.to_vec());
        if let Some(s) = &mut self.session {
            if let Err(e) = s.set_external_sender(data) {
                warn!("DAVE OP 25 set_external_sender failed: {e:?}");
            }
        }
    }

    pub fn handle_proposals(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.is_empty() {
            return None;
        }
        let op_type = match payload[0] {
            0 => ProposalsOperationType::APPEND,
            1 => ProposalsOperationType::REVOKE,
            _ => return None,
        };
        let s = self.session.as_mut()?;
        match s.process_proposals(op_type, &payload[1..], None) {
            Ok(Some(res)) => {
                let mut c = res.commit;
                if let Some(w) = res.welcome {
                    c.extend_from_slice(&w);
                }
                Some(c)
            }
            Ok(None) => None,
            Err(e) => {
                warn!("DAVE OP 27 process_proposals failed: {e:?}");
                None
            }
        }
    }

    pub fn handle_announce_commit(&mut self, payload: &[u8]) -> Result<Option<u16>, String> {
        if payload.len() < 2 {
            return Err("short OP 29".to_string());
        }
        let transition_id = u16::from_be_bytes([payload[0], payload[1]]);
        let commit = &payload[2..];
        let s = self
            .session
            .as_mut()
            .ok_or_else(|| "no DAVE session".to_string())?;
        s.process_commit(commit, None)
            .map_err(|e| format!("process_commit failed: {e:?}"))?;
        if transition_id == 0 {
            self.active = true;
            self.pending_transition_id = None;
            Ok(None)
        } else {
            self.pending_transition_id = Some(transition_id);
            Ok(Some(transition_id))
        }
    }

    pub fn handle_welcome(&mut self, payload: &[u8]) -> Result<Option<u16>, String> {
        if payload.len() < 2 {
            return Err("short OP 30".to_string());
        }
        let transition_id = u16::from_be_bytes([payload[0], payload[1]]);
        let welcome = &payload[2..];
        let s = self
            .session
            .as_mut()
            .ok_or_else(|| "no DAVE session".to_string())?;
        s.process_welcome(welcome, None)
            .map_err(|e| format!("process_welcome failed: {e:?}"))?;
        if transition_id == 0 {
            self.active = true;
            self.pending_transition_id = None;
            Ok(None)
        } else {
            self.pending_transition_id = Some(transition_id);
            Ok(Some(transition_id))
        }
    }

    pub fn handle_prepare_transition(&mut self, transition_id: u16, version: u16) -> bool {
        if version == 0 {
            self.pending_transition_id = Some(transition_id);
            return transition_id != 0;
        }
        self.pending_transition_id = Some(transition_id);
        transition_id != 0
    }

    pub fn handle_execute_transition(&mut self, transition_id: u16) -> bool {
        if self.pending_transition_id == Some(transition_id) || transition_id == 0 {
            self.pending_transition_id = None;
            self.active = self.protocol_version > 0 && self.session.is_some();
            return self.active;
        }
        false
    }

    pub fn reset_and_rekey(&mut self) -> Option<Vec<u8>> {
        let ver = self.protocol_version;
        self.init_version(ver)
    }

    /// Fail-closed encryption: if DAVE is required (`protocol_version > 0`) and not ready, returns `None`.
    pub fn encrypt_audio_opus(&mut self, opus: &[u8]) -> Option<Vec<u8>> {
        if self.protocol_version == 0 {
            return Some(opus.to_vec());
        }
        if !self.active {
            return None;
        }
        let s = self.session.as_mut()?;
        s.encrypt(MediaType::AUDIO, Codec::OPUS, opus)
            .ok()
            .map(|cow| cow.into_owned())
    }

    pub fn decrypt_audio_opus(&mut self, sender_user_id: u64, frame: &[u8]) -> Option<Vec<u8>> {
        if self.protocol_version == 0 {
            return Some(frame.to_vec());
        }
        let s = self.session.as_mut()?;
        s.decrypt(sender_user_id, MediaType::AUDIO, frame).ok()
    }

    pub fn encrypt_video_h264(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        if self.protocol_version == 0 {
            return Some(frame.to_vec());
        }
        if !self.active {
            return None;
        }
        let s = self.session.as_mut()?;
        s.encrypt(MediaType::VIDEO, Codec::H264, frame)
            .ok()
            .map(|cow| cow.into_owned())
    }

    pub fn decrypt_video_h264(&mut self, sender_user_id: u64, frame: &[u8]) -> Option<Vec<u8>> {
        if self.protocol_version == 0 {
            return Some(frame.to_vec());
        }
        let s = self.session.as_mut()?;
        s.decrypt(sender_user_id, MediaType::VIDEO, frame).ok()
    }
}
