use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce as AesNonce,
    aead::{Aead, Payload},
};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AeadMode {
    Aes256GcmRtpSize,
    XChaCha20Poly1305RtpSize,
}

impl AeadMode {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "aead_aes256_gcm_rtpsize" => Some(Self::Aes256GcmRtpSize),
            "aead_xchacha20_poly1305_rtpsize" => Some(Self::XChaCha20Poly1305RtpSize),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aes256GcmRtpSize => "aead_aes256_gcm_rtpsize",
            Self::XChaCha20Poly1305RtpSize => "aead_xchacha20_poly1305_rtpsize",
        }
    }
}

#[derive(Debug, Error)]
pub enum RtpError {
    #[error("Packet too short")]
    TooShort,
    #[error("Invalid RTP version")]
    InvalidVersion,
    #[error("AEAD encrypt failed")]
    EncryptFailed,
    #[error("AEAD decrypt failed")]
    DecryptFailed,
    #[error("Invalid key length")]
    InvalidKey,
}

#[derive(Debug, Clone, Copy)]
pub struct RtpHeader {
    pub marker: bool,
    pub payload_type: u8,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub header_len: usize,
    pub aad_len: usize,
    pub has_extension: bool,
}

/// Computes Discord `_rtpsize` AAD length: 12-byte base + CSRC list + 4-byte extension preamble if X=1.
pub fn parse_rtp_header(pkt: &[u8]) -> Result<RtpHeader, RtpError> {
    if pkt.len() < 12 {
        return Err(RtpError::TooShort);
    }
    let version = pkt[0] >> 6;
    if version != 2 {
        return Err(RtpError::InvalidVersion);
    }
    let has_extension = (pkt[0] & 0x10) != 0;
    let csrc_count = (pkt[0] & 0x0F) as usize;
    let marker = (pkt[1] & 0x80) != 0;
    let payload_type = pkt[1] & 0x7F;
    let sequence = u16::from_be_bytes([pkt[2], pkt[3]]);
    let timestamp = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    let ssrc = u32::from_be_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);

    let base_plus_csrc = 12usize + csrc_count * 4;
    if pkt.len() < base_plus_csrc {
        return Err(RtpError::TooShort);
    }
    let (aad_len, header_len) = if has_extension {
        if pkt.len() < base_plus_csrc + 4 {
            return Err(RtpError::TooShort);
        }
        let ext_words = u16::from_be_bytes([pkt[base_plus_csrc + 2], pkt[base_plus_csrc + 3]]) as usize;
        let full = base_plus_csrc + 4 + ext_words * 4;
        if pkt.len() < full {
            return Err(RtpError::TooShort);
        }
        (base_plus_csrc + 4, full)
    } else {
        (base_plus_csrc, base_plus_csrc)
    };

    Ok(RtpHeader {
        marker,
        payload_type,
        sequence,
        timestamp,
        ssrc,
        header_len,
        aad_len,
        has_extension,
    })
}

pub fn build_rtp_header(payload_type: u8, marker: bool, seq: u16, ts: u32, ssrc: u32) -> [u8; 12] {
    let mut h = [0u8; 12];
    h[0] = 0x80; // V=2
    h[1] = if marker { 0x80 | (payload_type & 0x7F) } else { payload_type & 0x7F };
    h[2..4].copy_from_slice(&seq.to_be_bytes());
    h[4..8].copy_from_slice(&ts.to_be_bytes());
    h[8..12].copy_from_slice(&ssrc.to_be_bytes());
    h
}

pub fn encrypt_rtp_packet(
    mode: AeadMode,
    key: &[u8; 32],
    header: &[u8],
    payload: &[u8],
    nonce_counter: u32,
) -> Result<Vec<u8>, RtpError> {
    let nonce_le = nonce_counter.to_le_bytes();
    let ct = match mode {
        AeadMode::Aes256GcmRtpSize => {
            let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| RtpError::InvalidKey)?;
            let mut n = [0u8; 12];
            n[0..4].copy_from_slice(&nonce_le);
            cipher
                .encrypt(
                    AesNonce::from_slice(&n),
                    Payload {
                        msg: payload,
                        aad: header,
                    },
                )
                .map_err(|_| RtpError::EncryptFailed)?
        }
        AeadMode::XChaCha20Poly1305RtpSize => {
            let cipher =
                XChaCha20Poly1305::new_from_slice(key).map_err(|_| RtpError::InvalidKey)?;
            let mut n = [0u8; 24];
            n[0..4].copy_from_slice(&nonce_le);
            cipher
                .encrypt(
                    XNonce::from_slice(&n),
                    Payload {
                        msg: payload,
                        aad: header,
                    },
                )
                .map_err(|_| RtpError::EncryptFailed)?
        }
    };
    let mut out = Vec::with_capacity(header.len() + ct.len() + 4);
    out.extend_from_slice(header);
    out.extend_from_slice(&ct);
    out.extend_from_slice(&nonce_le);
    Ok(out)
}

pub fn decrypt_rtp_packet(
    mode: AeadMode,
    key: &[u8; 32],
    pkt: &[u8],
) -> Result<(RtpHeader, Vec<u8>), RtpError> {
    let hdr = parse_rtp_header(pkt)?;
    if pkt.len() < hdr.aad_len + 16 + 4 {
        return Err(RtpError::TooShort);
    }
    let aad = &pkt[..hdr.aad_len];
    let nonce_le = &pkt[pkt.len() - 4..];
    let body = &pkt[hdr.aad_len..pkt.len() - 4];

    let mut plain = match mode {
        AeadMode::Aes256GcmRtpSize => {
            let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| RtpError::InvalidKey)?;
            let mut n = [0u8; 12];
            n[0..4].copy_from_slice(nonce_le);
            cipher
                .decrypt(AesNonce::from_slice(&n), Payload { msg: body, aad })
                .map_err(|_| RtpError::DecryptFailed)?
        }
        AeadMode::XChaCha20Poly1305RtpSize => {
            let cipher =
                XChaCha20Poly1305::new_from_slice(key).map_err(|_| RtpError::InvalidKey)?;
            let mut n = [0u8; 24];
            n[0..4].copy_from_slice(nonce_le);
            cipher
                .decrypt(XNonce::from_slice(&n), Payload { msg: body, aad })
                .map_err(|_| RtpError::DecryptFailed)?
        }
    };

    // Per Discord `_rtpsize`, if X=1 the extension payload body sits encrypted before the media bytes.
    if hdr.has_extension {
        let ext_body_len = hdr.header_len - hdr.aad_len;
        if plain.len() < ext_body_len {
            return Err(RtpError::TooShort);
        }
        plain.drain(0..ext_body_len);
    }

    Ok((hdr, plain))
}

/// Decrypts an incoming Discord AEAD `_rtpsize` RTCP packet (8-byte header AAD, 4-byte LE nonce suffix).
pub fn decrypt_rtcp_packet(
    mode: AeadMode,
    key: &[u8; 32],
    pkt: &[u8],
) -> Result<Vec<u8>, RtpError> {
    if pkt.len() < 8 + 16 + 4 {
        return Err(RtpError::TooShort);
    }
    let version = pkt[0] >> 6;
    if version != 2 {
        return Err(RtpError::InvalidVersion);
    }
    let aad = &pkt[..8];
    let nonce_le = &pkt[pkt.len() - 4..];
    let body = &pkt[8..pkt.len() - 4];

    let plain = match mode {
        AeadMode::Aes256GcmRtpSize => {
            let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| RtpError::InvalidKey)?;
            let mut n = [0u8; 12];
            n[0..4].copy_from_slice(nonce_le);
            cipher
                .decrypt(AesNonce::from_slice(&n), Payload { msg: body, aad })
                .map_err(|_| RtpError::DecryptFailed)?
        }
        AeadMode::XChaCha20Poly1305RtpSize => {
            let cipher =
                XChaCha20Poly1305::new_from_slice(key).map_err(|_| RtpError::InvalidKey)?;
            let mut n = [0u8; 24];
            n[0..4].copy_from_slice(nonce_le);
            cipher
                .decrypt(XNonce::from_slice(&n), Payload { msg: body, aad })
                .map_err(|_| RtpError::DecryptFailed)?
        }
    };

    let mut full = Vec::with_capacity(8 + plain.len());
    full.extend_from_slice(aad);
    full.extend_from_slice(&plain);
    Ok(full)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_aes_and_xchacha_rtpsize() {
        let key = [0x42u8; 32];
        let hdr = build_rtp_header(120, false, 7, 9600, 12345);
        let opus = [0xF8u8, 0xFF, 0xFE, 0x01, 0x02];

        for mode in [AeadMode::Aes256GcmRtpSize, AeadMode::XChaCha20Poly1305RtpSize] {
            let enc = encrypt_rtp_packet(mode, &key, &hdr, &opus, 99).unwrap();
            let (parsed, dec) = decrypt_rtp_packet(mode, &key, &enc).unwrap();
            assert_eq!(parsed.sequence, 7);
            assert_eq!(parsed.ssrc, 12345);
            assert_eq!(dec, opus);
        }
    }

    #[test]
    fn decrypt_strips_extension_body_for_rtpsize() {
        let key = [0x11u8; 32];
        // V=2, X=1, PT=120, seq=1, ts=480, ssrc=77, profile=0xBEDE, length=1 word
        let aad = [
            0x90, 120, 0x00, 0x01, 0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x00, 0x4D, 0xBE, 0xDE,
            0x00, 0x01,
        ];
        let ext_plus_opus = [0xAA, 0xBB, 0xCC, 0xDD, 0xF8, 0xFF, 0xFE];
        let enc = encrypt_rtp_packet(AeadMode::Aes256GcmRtpSize, &key, &aad, &ext_plus_opus, 1)
            .unwrap();
        let (_, dec) = decrypt_rtp_packet(AeadMode::Aes256GcmRtpSize, &key, &enc).unwrap();
        assert_eq!(dec, [0xF8, 0xFF, 0xFE]);
    }

    #[test]
    fn decrypt_rtcp_roundtrip_both_modes() {
        let key = [0x33u8; 32];
        // RTCP PLI (12 bytes: 8-byte header AAD + 4-byte media_ssrc payload)
        let rtcp = [
            0x81, 206, 0x00, 0x02, 0x00, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0x22,
        ];
        for mode in [AeadMode::Aes256GcmRtpSize, AeadMode::XChaCha20Poly1305RtpSize] {
            let enc = encrypt_rtp_packet(mode, &key, &rtcp[..8], &rtcp[8..], 5).unwrap();
            let dec = decrypt_rtcp_packet(mode, &key, &enc).unwrap();
            assert_eq!(dec, rtcp);
        }
    }
}
