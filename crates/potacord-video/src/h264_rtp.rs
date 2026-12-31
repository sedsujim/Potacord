use std::collections::{BTreeMap, VecDeque};

pub const H264_PT: u8 = 101;
pub const H264_RTX_PT: u8 = 102;
pub const MAX_RTP_PAYLOAD: usize = 1150;

/// Splits an Annex-B H.264 bitstream into individual NAL units (without start codes).
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            starts.push((i, 4usize));
            i += 4;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, 3usize));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::new();
    for idx in 0..starts.len() {
        let begin = starts[idx].0 + starts[idx].1;
        let end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if begin < end {
            nals.push(&data[begin..end]);
        }
    }
    nals
}

pub fn has_idr_nal(annex_b: &[u8]) -> bool {
    split_annex_b(annex_b)
        .iter()
        .any(|nal| !nal.is_empty() && (nal[0] & 0x1F) == 5)
}

/// Packetizes H.264 Annex-B into RFC 6184 Single-NAL / FU-A RTP payloads.
/// Returns `(marker, rtp_payload)` pairs.
pub fn packetize_h264_annex_b(annex_b: &[u8], max_payload: usize) -> Vec<(bool, Vec<u8>)> {
    let nals = split_annex_b(annex_b);
    let mut out = Vec::new();
    let limit = max_payload.max(64);

    for (idx, nal) in nals.iter().enumerate() {
        if nal.is_empty() {
            continue;
        }
        let is_last_nal = idx + 1 == nals.len();
        if nal.len() <= limit {
            out.push((is_last_nal, nal.to_vec()));
        } else {
            let nal_hdr = nal[0];
            let fu_indicator = (nal_hdr & 0xE0) | 28; // FU-A type 28
            let nal_type = nal_hdr & 0x1F;
            let body = &nal[1..];
            let chunk_max = limit - 2;
            let mut offset = 0usize;
            while offset < body.len() {
                let end = (offset + chunk_max).min(body.len());
                let is_first = offset == 0;
                let is_last_frag = end == body.len();
                let mut fu_hdr = nal_type;
                if is_first {
                    fu_hdr |= 0x80; // S
                }
                if is_last_frag {
                    fu_hdr |= 0x40; // E
                }
                let mut pkt = Vec::with_capacity(2 + (end - offset));
                pkt.push(fu_indicator);
                pkt.push(fu_hdr);
                pkt.extend_from_slice(&body[offset..end]);
                out.push((is_last_nal && is_last_frag, pkt));
                offset = end;
            }
        }
    }
    out
}

/// Reassembles RFC 6184 Single-NAL / FU-A RTP payloads into Annex-B access units.
#[derive(Default)]
pub struct H264Depacketizer {
    current_au: Vec<u8>,
    fu_buf: Vec<u8>,
    in_fu: bool,
    reorder: BTreeMap<u16, (bool, u32, Vec<u8>)>,
    next_seq: Option<u16>,
}

impl H264Depacketizer {
    pub fn push_rtp(&mut self, seq: u16, ts: u32, marker: bool, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.is_empty() {
            return None;
        }
        if self.reorder.len() > 64 {
            self.reorder.pop_first();
        }
        self.reorder.insert(seq, (marker, ts, payload.to_vec()));

        let mut completed = None;
        loop {
            let pop_key = match self.next_seq {
                Some(exp) if self.reorder.contains_key(&exp) => Some(exp),
                Some(_) if self.reorder.len() >= 12 => self.reorder.keys().next().copied(),
                None => self.reorder.keys().next().copied(),
                _ => None,
            };
            let Some(s) = pop_key else { break; };
            let (mk, _t, pl) = self.reorder.remove(&s)?;
            self.next_seq = Some(s.wrapping_add(1));
            if let Some(au) = self.consume_in_order(mk, &pl) {
                completed = Some(au);
            }
        }
        completed
    }

    fn consume_in_order(&mut self, marker: bool, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.is_empty() {
            return None;
        }
        let nal_type = payload[0] & 0x1F;
        if nal_type <= 23 {
            self.in_fu = false;
            self.fu_buf.clear();
            self.current_au.extend_from_slice(&[0, 0, 0, 1]);
            self.current_au.extend_from_slice(payload);
        } else if nal_type == 28 && payload.len() >= 2 {
            let fu_hdr = payload[1];
            let start = (fu_hdr & 0x80) != 0;
            let end = (fu_hdr & 0x40) != 0;
            let orig_hdr = (payload[0] & 0xE0) | (fu_hdr & 0x1F);
            if start {
                self.fu_buf.clear();
                self.fu_buf.extend_from_slice(&[0, 0, 0, 1, orig_hdr]);
                self.fu_buf.extend_from_slice(&payload[2..]);
                self.in_fu = true;
            } else if self.in_fu {
                self.fu_buf.extend_from_slice(&payload[2..]);
            }
            if end && self.in_fu {
                self.current_au.extend_from_slice(&self.fu_buf);
                self.fu_buf.clear();
                self.in_fu = false;
            }
        }
        if marker && !self.current_au.is_empty() {
            return Some(std::mem::take(&mut self.current_au));
        }
        None
    }
}

/// Bounded RFC 4588 RTX retransmission cache keyed by original RTP sequence number.
pub struct RtxCache {
    entries: VecDeque<(u16, Vec<u8>)>,
    capacity: usize,
}

impl RtxCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub fn insert(&mut self, seq: u16, payload: Vec<u8>) {
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back((seq, payload));
    }

    /// Returns RFC 4588 RTX payload (`[OSN: u16 BE][original payload]`).
    pub fn build_rtx_payload(&self, seq: u16) -> Option<Vec<u8>> {
        let (_, payload) = self.entries.iter().find(|(s, _)| *s == seq)?;
        let mut out = Vec::with_capacity(2 + payload.len());
        out.extend_from_slice(&seq.to_be_bytes());
        out.extend_from_slice(payload);
        Some(out)
    }
}

/// Extracts original sequence number + payload from an incoming RFC 4588 RTX packet.
pub fn unwrap_rtx_payload(payload: &[u8]) -> Option<(u16, &[u8])> {
    if payload.len() < 3 {
        return None;
    }
    let osn = u16::from_be_bytes([payload[0], payload[1]]);
    Some((osn, &payload[2..]))
}

#[derive(Debug, Clone)]
pub enum RtcpFeedback {
    Pli { media_ssrc: u32 },
    Fir { media_ssrc: u32 },
    Nack { media_ssrc: u32, seqs: Vec<u16> },
}

/// Builds an RTCP Sender Report (PT=200) carrying NTP/RTP timestamps and packet/octet counts.
pub fn build_rtcp_sr(
    ssrc: u32,
    ntp_sec: u32,
    ntp_frac: u32,
    rtp_ts: u32,
    pkt_count: u32,
    octet_count: u32,
) -> [u8; 28] {
    let mut b = [0u8; 28];
    b[0] = 0x80; // V=2, RC=0
    b[1] = 200; // SR
    b[2..4].copy_from_slice(&6u16.to_be_bytes()); // length in 32-bit words minus 1
    b[4..8].copy_from_slice(&ssrc.to_be_bytes());
    b[8..12].copy_from_slice(&ntp_sec.to_be_bytes());
    b[12..16].copy_from_slice(&ntp_frac.to_be_bytes());
    b[16..20].copy_from_slice(&rtp_ts.to_be_bytes());
    b[20..24].copy_from_slice(&pkt_count.to_be_bytes());
    b[24..28].copy_from_slice(&octet_count.to_be_bytes());
    b
}

/// Builds an RTCP PLI (PT=206, FMT=1) packet requesting a keyframe (IDR).
pub fn build_rtcp_pli(sender_ssrc: u32, media_ssrc: u32) -> [u8; 12] {
    let mut b = [0u8; 12];
    b[0] = 0x81; // V=2, FMT=1 (PLI)
    b[1] = 206; // PSFB
    b[2..4].copy_from_slice(&2u16.to_be_bytes());
    b[4..8].copy_from_slice(&sender_ssrc.to_be_bytes());
    b[8..12].copy_from_slice(&media_ssrc.to_be_bytes());
    b
}

/// Parses RTCP feedback packets (PLI, FIR, NACK) with full compound length validation.
pub fn parse_rtcp_feedback(pkt: &[u8]) -> Vec<RtcpFeedback> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off + 4 <= pkt.len() {
        let ver = pkt[off] >> 6;
        if ver != 2 {
            break;
        }
        let fmt = pkt[off] & 0x1F;
        let pt = pkt[off + 1];
        let words = u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) as usize;
        let plen = (words + 1) * 4;
        if off + plen > pkt.len() {
            break;
        }
        let chunk = &pkt[off..off + plen];
        if pt == 206 && chunk.len() >= 12 {
            let media_ssrc = u32::from_be_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]);
            if fmt == 1 {
                out.push(RtcpFeedback::Pli { media_ssrc });
            } else if fmt == 4 {
                out.push(RtcpFeedback::Fir { media_ssrc });
            }
        } else if pt == 205 && fmt == 1 && chunk.len() >= 16 {
            let media_ssrc = u32::from_be_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]);
            let mut seqs = Vec::new();
            let mut i = 12usize;
            while i + 4 <= chunk.len() {
                let pid = u16::from_be_bytes([chunk[i], chunk[i + 1]]);
                let blp = u16::from_be_bytes([chunk[i + 2], chunk[i + 3]]);
                seqs.push(pid);
                for bit in 0..16 {
                    if (blp & (1 << bit)) != 0 {
                        seqs.push(pid.wrapping_add(1 + bit));
                    }
                }
                i += 4;
            }
            out.push(RtcpFeedback::Nack { media_ssrc, seqs });
        }
        off += plen;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_packetize_depacketize_fua_and_rtx() {
        let mut annex_b = vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E]; // SPS
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x65]); // IDR start
        annex_b.extend(vec![0xAB; 2600]); // force FU-A fragmentation
        assert!(has_idr_nal(&annex_b));

        let pkts = packetize_h264_annex_b(&annex_b, MAX_RTP_PAYLOAD);
        assert!(pkts.len() >= 3);

        let mut depkt = H264Depacketizer::default();
        let mut rtx = RtxCache::new(16);
        let mut out = None;
        for (i, (marker, pl)) in pkts.into_iter().enumerate() {
            rtx.insert(i as u16, pl.clone());
            if let Some(au) = depkt.push_rtp(i as u16, 9000, marker, &pl) {
                out = Some(au);
            }
        }
        assert_eq!(out.unwrap(), annex_b);

        let rtx_pl = rtx.build_rtx_payload(1).unwrap();
        let (osn, inner) = unwrap_rtx_payload(&rtx_pl).unwrap();
        assert_eq!(osn, 1);
        assert!(!inner.is_empty());
    }

    #[test]
    fn rtcp_pli_and_nack_parse() {
        let pli = build_rtcp_pli(111, 222);
        let fb = parse_rtcp_feedback(&pli);
        assert!(matches!(fb.as_slice(), [RtcpFeedback::Pli { media_ssrc: 222 }]));

        // NACK for seq 50 and 52 (bit 1 of BLP)
        let mut nack = vec![0x81, 205, 0x00, 0x03];
        nack.extend_from_slice(&111u32.to_be_bytes());
        nack.extend_from_slice(&222u32.to_be_bytes());
        nack.extend_from_slice(&50u16.to_be_bytes());
        nack.extend_from_slice(&0x0002u16.to_be_bytes());
        let fb2 = parse_rtcp_feedback(&nack);
        match &fb2[0] {
            RtcpFeedback::Nack { media_ssrc, seqs } => {
                assert_eq!(*media_ssrc, 222);
                assert_eq!(seqs, &[50, 52]);
            }
            _ => panic!("expected NACK"),
        }
    }
}
