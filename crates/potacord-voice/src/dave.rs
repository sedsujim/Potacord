use davey::{Codec, DaveSession, MediaType, ProposalsOperationType};
use std::collections::HashSet;
use std::num::NonZeroU16;
use tracing::{debug, info, warn};

/// Full Discord DAVE v1 controller around `davey::DaveSession`.
///
/// Follows the DAVE MLS transition lifecycle accurately:
/// - `OP 25` external sender is persisted across session resets/re-inits.
/// - `OP 29` (commit) and `OP 30` (welcome) call `prepare_transition(tid, ver)` immediately.
/// - `transition_id == 0` executes immediately inside `davey` (no `OP 23` sent).
/// - `transition_id > 0` waits for `OP 22` (`execute_transition(tid)`) before switching TX ratchet.
/// - `OP 24` only resets/rekeys when `epoch == 1`.
/// - On `OP 29`/`OP 30` failure, returns `Err((tid, reason))` so caller sends `OP 31` + `OP 26`.
pub struct DaveController {
    session: Option<DaveSession>,
    protocol_version: u16,
    user_id: u64,
    group_id: u64,
    external_sender: Option<Vec<u8>>,
    recognized_users: HashSet<u64>,
    active: bool,
    logged_wait_tx: bool,
    logged_unmapped_rx: bool,
}

impl DaveController {
    pub fn new(user_id: u64, group_id: u64) -> Self {
        Self {
            session: None,
            protocol_version: 0,
            user_id,
            group_id,
            external_sender: None,
            recognized_users: HashSet::new(),
            active: false,
            logged_wait_tx: false,
            logged_unmapped_rx: false,
        }
    }

    pub fn protocol_version(&self) -> u16 {
        self.protocol_version
    }

    pub fn is_active(&self) -> bool {
        self.protocol_version > 0 && self.active && self.session.as_ref().is_some_and(|s| s.can_encrypt())
    }

    pub fn is_required(&self) -> bool {
        self.protocol_version > 0
    }

    pub fn can_encrypt(&self) -> bool {
        if self.protocol_version == 0 {
            return true;
        }
        self.session.as_ref().is_some_and(|s| s.can_encrypt())
    }

    pub fn add_users(&mut self, ids: &[u64]) {
        for &id in ids {
            if id != 0 {
                self.recognized_users.insert(id);
            }
        }
    }

    pub fn remove_user(&mut self, id: u64) {
        self.recognized_users.remove(&id);
    }

    pub fn init_version(&mut self, version: u16) -> Option<Vec<u8>> {
        self.protocol_version = version;
        self.logged_wait_tx = false;
        if version == 0 {
            self.session = None;
            self.active = false;
            info!("DAVE disabled (protocol_version=0)");
            return None;
        }
        let ver = NonZeroU16::new(version)?;
        let kp_res = if let Some(s) = &mut self.session {
            if let Err(e) = s.reinit(ver, self.user_id, self.group_id, None) {
                warn!("DAVE reinit failed ({e:?}); creating fresh session");
                self.session = None;
                self.init_fresh_session(ver)
            } else {
                if let Some(ext) = &self.external_sender {
                    let _ = s.set_external_sender(ext);
                }
                s.set_passthrough_mode(true, Some(10));
                self.active = s.can_encrypt();
                info!("DAVE session reinitialized (v{version}, group={})", self.group_id);
                s.create_key_package().ok()
            }
        } else {
            self.init_fresh_session(ver)
        };
        kp_res
    }

    fn init_fresh_session(&mut self, ver: NonZeroU16) -> Option<Vec<u8>> {
        match DaveSession::new(ver, self.user_id, self.group_id, None) {
            Ok(mut s) => {
                if let Some(ext) = &self.external_sender {
                    if let Err(e) = s.set_external_sender(ext) {
                        warn!("DAVE persisted OP 25 apply failed: {e:?}");
                    }
                }
                // Allow passthrough during initial MLS bootstrap so already-speaking peers don't drop.
                s.set_passthrough_mode(true, Some(10));
                let kp = s.create_key_package().ok();
                self.session = Some(s);
                self.active = false;
                info!(
                    "DAVE session initialized (v{}, uid={}, group={}, kp_len={})",
                    ver.get(),
                    self.user_id,
                    self.group_id,
                    kp.as_ref().map(|k| k.len()).unwrap_or(0)
                );
                kp
            }
            Err(e) => {
                warn!("Failed to initialize DAVE v{}: {e:?}", ver.get());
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
            } else {
                info!("DAVE OP 25 external sender applied ({} bytes)", data.len());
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
                let has_welcome = res.welcome.is_some();
                if let Some(w) = res.welcome {
                    c.extend_from_slice(&w);
                }
                debug!(
                    "DAVE OP 27 -> OP 28 commit+welcome ({} bytes, welcome={})",
                    c.len(),
                    has_welcome
                );
                Some(c)
            }
            Ok(None) => None,
            Err(e) => {
                warn!("DAVE OP 27 process_proposals failed: {e:?}");
                None
            }
        }
    }

    /// Handles OP 29 (`dave_mls_announce_commit_transition`).
    /// Returns `Ok(Some(tid))` when caller should send `OP 23`, or `Err((tid, msg))` when caller should send `OP 31` + rekey.
    pub fn handle_announce_commit(&mut self, payload: &[u8]) -> Result<Option<u16>, (u16, String)> {
        if payload.len() < 2 {
            return Err((0, "short OP 29".to_string()));
        }
        let transition_id = u16::from_be_bytes([payload[0], payload[1]]);
        let commit = &payload[2..];
        let s = self
            .session
            .as_mut()
            .ok_or_else(|| (transition_id, "no DAVE session".to_string()))?;
        let should_prepare = s
            .process_commit(commit, None)
            .map_err(|e| (transition_id, format!("process_commit failed: {e:?}")))?;
        if !should_prepare {
            debug!("DAVE OP 29 ignored (tid={transition_id})");
            return Ok(None);
        }
        s.prepare_transition(transition_id, self.protocol_version)
            .map_err(|e| (transition_id, format!("prepare_transition failed: {e:?}")))?;
        if transition_id == 0 {
            s.set_passthrough_mode(false, Some(10));
            self.active = s.can_encrypt();
            self.logged_wait_tx = false;
            info!("DAVE OP 29 executed immediately (tid=0, active={})", self.active);
            Ok(None)
        } else {
            info!("DAVE OP 29 prepared (tid={transition_id}), sending OP 23");
            Ok(Some(transition_id))
        }
    }

    /// Handles OP 30 (`dave_mls_welcome`).
    /// Returns `Ok(Some(tid))` when caller should send `OP 23`, or `Err((tid, msg))` when caller should send `OP 31` + rekey.
    pub fn handle_welcome(&mut self, payload: &[u8]) -> Result<Option<u16>, (u16, String)> {
        if payload.len() < 2 {
            return Err((0, "short OP 30".to_string()));
        }
        let transition_id = u16::from_be_bytes([payload[0], payload[1]]);
        let welcome = &payload[2..];
        let s = self
            .session
            .as_mut()
            .ok_or_else(|| (transition_id, "no DAVE session".to_string()))?;
        s.process_welcome(welcome, None)
            .map_err(|e| (transition_id, format!("process_welcome failed: {e:?}")))?;
        s.prepare_transition(transition_id, self.protocol_version)
            .map_err(|e| (transition_id, format!("prepare_transition failed: {e:?}")))?;
        if transition_id == 0 {
            s.set_passthrough_mode(false, Some(10));
            self.active = s.can_encrypt();
            self.logged_wait_tx = false;
            info!("DAVE OP 30 welcome executed immediately (tid=0, active={})", self.active);
            Ok(None)
        } else {
            info!("DAVE OP 30 welcome prepared (tid={transition_id}), sending OP 23");
            Ok(Some(transition_id))
        }
    }

    /// Handles OP 21 (`dave_protocol_prepare_transition`).
    /// Returns `true` if caller should send `OP 23` ready ack.
    pub fn handle_prepare_transition(&mut self, transition_id: u16, version: u16) -> bool {
        info!("DAVE OP 21 prepare_transition tid={transition_id} ver={version}");
        if let Some(s) = &mut self.session {
            if version == 0 {
                s.set_passthrough_mode(true, Some(10));
            }
            if let Err(e) = s.prepare_transition(transition_id, version) {
                warn!("DAVE prepare_transition({transition_id}, {version}) failed: {e:?}");
            }
            if transition_id == 0 {
                self.protocol_version = version;
                self.active = version > 0 && s.can_encrypt();
                if self.active {
                    s.set_passthrough_mode(false, Some(10));
                }
                return false;
            }
        } else if transition_id == 0 {
            self.protocol_version = version;
            self.active = false;
            return false;
        }
        true
    }

    /// Handles OP 22 (`dave_protocol_execute_transition`).
    /// Returns whether DAVE encryption is now active.
    pub fn handle_execute_transition(&mut self, transition_id: u16) -> bool {
        if let Some(s) = &mut self.session {
            match s.execute_transition(transition_id) {
                Ok(executed) => {
                    self.active = self.protocol_version > 0 && s.can_encrypt();
                    if self.active {
                        s.set_passthrough_mode(false, Some(10));
                        self.logged_wait_tx = false;
                    }
                    info!(
                        "DAVE OP 22 execute_transition tid={transition_id} executed={executed} active={}",
                        self.active
                    );
                }
                Err(e) => {
                    warn!("DAVE execute_transition({transition_id}) failed: {e:?}");
                    self.active = s.can_encrypt();
                }
            }
        }
        self.active
    }

    /// Handles OP 24 (`dave_mls_prepare_epoch`).
    /// Per DAVE protocol, only reinit/rekey when `epoch == 1`.
    pub fn handle_prepare_epoch(&mut self, epoch: u64, version: u16) -> Option<Vec<u8>> {
        info!("DAVE OP 24 prepare_epoch epoch={epoch} ver={version}");
        if epoch == 1 {
            return self.init_version(version);
        }
        None
    }

    pub fn reset_and_rekey(&mut self) -> Option<Vec<u8>> {
        let ver = self.protocol_version;
        self.init_version(ver)
    }

    /// Fail-closed encryption: if DAVE is required (`protocol_version > 0`) and not ready yet, returns `None`.
    pub fn encrypt_audio_opus(&mut self, opus: &[u8]) -> Option<Vec<u8>> {
        if self.protocol_version == 0 {
            return Some(opus.to_vec());
        }
        let s = self.session.as_mut()?;
        if !s.can_encrypt() {
            if !self.logged_wait_tx {
                self.logged_wait_tx = true;
                debug!("DAVE TX audio waiting for MLS key ratchet...");
            }
            return None;
        }
        s.encrypt(MediaType::AUDIO, Codec::OPUS, opus)
            .ok()
            .map(|cow| cow.into_owned())
    }

    pub fn decrypt_audio_opus(&mut self, sender_user_id: u64, frame: &[u8]) -> Option<Vec<u8>> {
        if self.protocol_version == 0 {
            return Some(frame.to_vec());
        }
        if sender_user_id == 0 {
            if !self.logged_unmapped_rx {
                self.logged_unmapped_rx = true;
                debug!("DAVE RX audio dropped: SSRC not yet mapped to user_id");
            }
            return None;
        }
        let s = self.session.as_mut()?;
        s.decrypt(sender_user_id, MediaType::AUDIO, frame).ok()
    }

    pub fn encrypt_video_h264(&mut self, frame: &[u8]) -> Option<Vec<u8>> {
        if self.protocol_version == 0 {
            return Some(frame.to_vec());
        }
        let s = self.session.as_mut()?;
        if !s.can_encrypt() {
            if !self.logged_wait_tx {
                self.logged_wait_tx = true;
                debug!("DAVE TX video waiting for MLS key ratchet...");
            }
            return None;
        }
        s.encrypt(MediaType::VIDEO, Codec::H264, frame)
            .ok()
            .map(|cow| cow.into_owned())
    }

    pub fn decrypt_video_h264(&mut self, sender_user_id: u64, frame: &[u8]) -> Option<Vec<u8>> {
        if self.protocol_version == 0 {
            return Some(frame.to_vec());
        }
        if sender_user_id == 0 {
            return None;
        }
        let s = self.session.as_mut()?;
        s.decrypt(sender_user_id, MediaType::VIDEO, frame).ok()
    }
}
