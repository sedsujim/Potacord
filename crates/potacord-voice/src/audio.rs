use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use rusty_opus::{Application, OpusDecoder, OpusEncoder};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::{info, warn};

pub const SAMPLE_RATE: usize = 48_000;
pub const FRAME_SIZE: usize = 960; // 20 ms at 48 kHz
pub const CHANNELS: usize = 2;
pub const OPUS_SILENCE: [u8; 3] = [0xF8, 0xFF, 0xFE];

pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    host.input_devices()
        .map(|it| it.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

pub fn list_output_devices() -> Vec<String> {
    let host = cpal::default_host();
    host.output_devices()
        .map(|it| it.filter_map(|d| d.name().ok()).collect())
        .unwrap_or_default()
}

/// Simple first-order DC-blocker high-pass filter adapted from PSCordia Ps4Audio.
pub struct DcBlocker {
    prev_in: f32,
    prev_out: f32,
}

impl Default for DcBlocker {
    fn default() -> Self {
        Self {
            prev_in: 0.0,
            prev_out: 0.0,
        }
    }
}

impl DcBlocker {
    pub fn process(&mut self, x: f32) -> f32 {
        let y = x - self.prev_in + 0.995 * self.prev_out;
        self.prev_in = x;
        self.prev_out = y;
        y
    }
}

/// Per-SSRC jitter reorder buffer + pure-Rust Opus decoder + bounded stereo 48 kHz PCM ring.
struct PeerAudioState {
    decoder: OpusDecoder,
    reorder: BTreeMap<u16, Vec<u8>>,
    pcm_ring: VecDeque<f32>, // interleaved stereo 48 kHz
    next_seq: Option<u16>,
    volume: f32,
    muted: bool,
}

const MAX_PEER_PCM_SAMPLES: usize = (SAMPLE_RATE * CHANNELS * 180) / 1000; // 180 ms cap per peer

pub struct VoiceMixer {
    peers: HashMap<u32, PeerAudioState>,
    deafen: bool,
    // Output resampler state (48 kHz -> device output sample rate)
    resample_pos: f64,
    prev_l: f32,
    prev_r: f32,
    cur_l: f32,
    cur_r: f32,
    has_cur: bool,
}

impl Default for VoiceMixer {
    fn default() -> Self {
        Self {
            peers: HashMap::new(),
            deafen: false,
            resample_pos: 0.0,
            prev_l: 0.0,
            prev_r: 0.0,
            cur_l: 0.0,
            cur_r: 0.0,
            has_cur: false,
        }
    }
}

impl VoiceMixer {
    pub fn set_deafen(&mut self, deafen: bool) {
        self.deafen = deafen;
        if deafen {
            for p in self.peers.values_mut() {
                p.pcm_ring.clear();
            }
        }
    }

    pub fn set_peer_volume(&mut self, ssrc: u32, volume: f32, muted: bool) {
        if let Some(p) = self.peers.get_mut(&ssrc) {
            p.volume = volume.clamp(0.0, 2.0);
            p.muted = muted;
            if muted {
                p.pcm_ring.clear();
            }
        }
    }

    pub fn remove_peer(&mut self, ssrc: u32) {
        self.peers.remove(&ssrc);
    }

    pub fn push_opus(&mut self, ssrc: u32, seq: u16, opus: &[u8], volume: f32, muted: bool) -> f32 {
        if self.deafen || muted {
            return 0.0;
        }
        let state = self.peers.entry(ssrc).or_insert_with(|| PeerAudioState {
            decoder: OpusDecoder::new(SAMPLE_RATE as i32, CHANNELS)
                .expect("opus decoder init"),
            reorder: BTreeMap::new(),
            pcm_ring: VecDeque::with_capacity(FRAME_SIZE * CHANNELS * 4),
            next_seq: None,
            volume,
            muted,
        });
        state.volume = volume.clamp(0.0, 2.0);
        state.muted = muted;
        if state.reorder.len() > 8 {
            state.reorder.pop_first();
        }
        state.reorder.insert(seq, opus.to_vec());

        // Drain all ready in-order packets (wait at most 2 packets for jitter reordering).
        let mut last_rms = 0.0f32;
        loop {
            let pkt_to_decode = if let Some(expected) = state.next_seq {
                if let Some(p) = state.reorder.remove(&expected) {
                    state.next_seq = Some(expected.wrapping_add(1));
                    Some(p)
                } else if state.reorder.len() >= 3 {
                    state.reorder.pop_first().map(|(s, p)| {
                        state.next_seq = Some(s.wrapping_add(1));
                        p
                    })
                } else {
                    None
                }
            } else {
                state.reorder.pop_first().map(|(s, p)| {
                    state.next_seq = Some(s.wrapping_add(1));
                    p
                })
            };

            let Some(pkt) = pkt_to_decode else {
                break;
            };

            let mut pcm = [0.0f32; FRAME_SIZE * CHANNELS];
            let Ok(decoded) = state.decoder.decode(&pkt, FRAME_SIZE, &mut pcm) else {
                continue;
            };
            let n = decoded * CHANNELS;
            let mut sum_sq = 0.0f32;
            for s in &pcm[..n] {
                let scaled = *s * state.volume;
                sum_sq += scaled * scaled;
                if state.pcm_ring.len() >= MAX_PEER_PCM_SAMPLES {
                    state.pcm_ring.pop_front();
                }
                state.pcm_ring.push_back(scaled);
            }
            let rms = (sum_sq / (n.max(1) as f32)).sqrt();
            if rms > last_rms {
                last_rms = rms;
            }
        }
        last_rms
    }

    /// Pulls a single mixed stereo 48 kHz frame from all active peers.
    fn next_mixed_frame(&mut self) -> (f32, f32) {
        if self.deafen {
            return (0.0, 0.0);
        }
        let mut l = 0.0f32;
        let mut r = 0.0f32;
        let mut any = false;
        for p in self.peers.values_mut() {
            if p.muted {
                p.pcm_ring.clear();
                continue;
            }
            if let (Some(pl), Some(pr)) = (p.pcm_ring.pop_front(), p.pcm_ring.pop_front()) {
                l += pl;
                r += pr;
                any = true;
            }
        }
        if !any {
            return (0.0, 0.0);
        }
        // Soft limiter prevents harsh digital clipping when multiple people talk at once.
        (soft_clip(l), soft_clip(r))
    }

    /// Reads interleaved samples at `out_rate` Hz and `out_ch` channels.
    pub fn read_output(&mut self, out: &mut [f32], out_rate: u32, out_ch: usize) {
        let ch = out_ch.max(1);
        let rate = out_rate.max(8_000) as f64;
        let frames = out.len() / ch;

        if out_rate == SAMPLE_RATE as u32 {
            // Fast 1:1 zero-resample path.
            for f in 0..frames {
                let (l, r) = self.next_mixed_frame();
                write_frame(&mut out[f * ch..(f + 1) * ch], l, r);
            }
            return;
        }

        let step = (SAMPLE_RATE as f64) / rate;
        if !self.has_cur {
            let (l, r) = self.next_mixed_frame();
            self.prev_l = l;
            self.prev_r = r;
            let (l2, r2) = self.next_mixed_frame();
            self.cur_l = l2;
            self.cur_r = r2;
            self.has_cur = true;
        }

        for f in 0..frames {
            while self.resample_pos >= 1.0 {
                self.resample_pos -= 1.0;
                self.prev_l = self.cur_l;
                self.prev_r = self.cur_r;
                let (nl, nr) = self.next_mixed_frame();
                self.cur_l = nl;
                self.cur_r = nr;
            }
            let t = self.resample_pos as f32;
            let l = self.prev_l + (self.cur_l - self.prev_l) * t;
            let r = self.prev_r + (self.cur_r - self.prev_r) * t;
            write_frame(&mut out[f * ch..(f + 1) * ch], l, r);
            self.resample_pos += step;
        }
    }
}

#[inline]
fn soft_clip(x: f32) -> f32 {
    if x > 1.0 {
        1.0
    } else if x < -1.0 {
        -1.0
    } else {
        x
    }
}

#[inline]
fn write_frame(dst: &mut [f32], l: f32, r: f32) {
    match dst.len() {
        1 => dst[0] = (l + r) * 0.5,
        2 => {
            dst[0] = l;
            dst[1] = r;
        }
        _ => {
            dst[0] = l;
            dst[1] = r;
            for s in &mut dst[2..] {
                *s = 0.0;
            }
        }
    }
}

pub struct CapturePacket {
    pub opus: Vec<u8>,
    pub rms: f32,
    pub speaking: bool,
    pub send_udp: bool,
}

pub struct WasapiAudio {
    _in_stream: Option<Stream>,
    _out_stream: Option<Stream>,
    pub mixer: Arc<Mutex<VoiceMixer>>,
}

impl WasapiAudio {
    pub fn start(
        input_name: Option<&str>,
        output_name: Option<&str>,
        mic_gain: Arc<Mutex<f32>>,
        vad_threshold: Arc<Mutex<f32>>,
        mic_muted: Arc<std::sync::atomic::AtomicBool>,
        tx_out: mpsc::Sender<CapturePacket>,
    ) -> Self {
        let mixer = Arc::new(Mutex::new(VoiceMixer::default()));
        let host = cpal::default_host();

        let out_dev = find_output_device(&host, output_name);
        let out_stream = out_dev.and_then(|d| open_output_stream(d, Arc::clone(&mixer)));
        if out_stream.is_none() {
            warn!("No WASAPI output stream could be opened!");
        }

        let in_dev = find_input_device(&host, input_name);
        let in_stream =
            in_dev.and_then(|d| open_input_stream(d, mic_gain, vad_threshold, mic_muted, tx_out));
        if in_stream.is_none() {
            warn!("No WASAPI input stream could be opened!");
        }

        Self {
            _in_stream: in_stream,
            _out_stream: out_stream,
            mixer,
        }
    }
}

fn find_input_device(host: &cpal::Host, wanted: Option<&str>) -> Option<Device> {
    if let Some(name) = wanted {
        if let Ok(mut devs) = host.input_devices() {
            if let Some(d) = devs.find(|d| d.name().ok().as_deref() == Some(name)) {
                return Some(d);
            }
        }
    }
    host.default_input_device()
}

fn find_output_device(host: &cpal::Host, wanted: Option<&str>) -> Option<Device> {
    if let Some(name) = wanted {
        if let Ok(mut devs) = host.output_devices() {
            if let Some(d) = devs.find(|d| d.name().ok().as_deref() == Some(name)) {
                return Some(d);
            }
        }
    }
    host.default_output_device()
}

fn open_output_stream(dev: Device, mixer: Arc<Mutex<VoiceMixer>>) -> Option<Stream> {
    let supported = dev.default_output_config().ok()?;
    let config: StreamConfig = supported.clone().into();
    let out_rate = config.sample_rate.0;
    let out_ch = config.channels as usize;
    info!(
        "WASAPI output opened: {:?} {}Hz {}ch fmt={:?}",
        dev.name().ok(),
        out_rate,
        out_ch,
        supported.sample_format()
    );

    let err_fn = |err| warn!("WASAPI output error: {err}");
    let stream = match supported.sample_format() {
        SampleFormat::F32 => dev.build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                if let Ok(mut mx) = mixer.lock() {
                    mx.read_output(data, out_rate, out_ch);
                } else {
                    data.fill(0.0);
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => {
            let mut scratch = Vec::<f32>::new();
            dev.build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    scratch.resize(data.len(), 0.0);
                    if let Ok(mut mx) = mixer.lock() {
                        mx.read_output(&mut scratch, out_rate, out_ch);
                    } else {
                        scratch.fill(0.0);
                    }
                    for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                        *dst = (src.clamp(-1.0, 1.0) * 32767.0) as i16;
                    }
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut scratch = Vec::<f32>::new();
            dev.build_output_stream(
                &config,
                move |data: &mut [u16], _| {
                    scratch.resize(data.len(), 0.0);
                    if let Ok(mut mx) = mixer.lock() {
                        mx.read_output(&mut scratch, out_rate, out_ch);
                    } else {
                        scratch.fill(0.0);
                    }
                    for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                        *dst = ((src.clamp(-1.0, 1.0) * 0.5 + 0.5) * 65535.0) as u16;
                    }
                },
                err_fn,
                None,
            )
        }
        other => {
            warn!("Unsupported WASAPI output sample format: {other:?}");
            return None;
        }
    }
    .ok()?;

    let _ = stream.play();
    Some(stream)
}

fn open_input_stream(
    dev: Device,
    mic_gain: Arc<Mutex<f32>>,
    vad_threshold: Arc<Mutex<f32>>,
    mic_muted: Arc<std::sync::atomic::AtomicBool>,
    tx_out: mpsc::Sender<CapturePacket>,
) -> Option<Stream> {
    let supported = dev.default_input_config().ok()?;
    let config: StreamConfig = supported.clone().into();
    let in_rate = config.sample_rate.0 as usize;
    let in_ch = config.channels as usize;
    info!(
        "WASAPI input opened: {:?} {}Hz {}ch fmt={:?}",
        dev.name().ok(),
        in_rate,
        in_ch,
        supported.sample_format()
    );

    let mut encoder = OpusEncoder::new(SAMPLE_RATE as i32, CHANNELS, Application::Voip).ok()?;
    encoder.bitrate_bps = 64_000;
    let mut accum: Vec<f32> = Vec::with_capacity(FRAME_SIZE * CHANNELS * 2);
    let mut dc_l = DcBlocker::default();
    let mut dc_r = DcBlocker::default();
    let mut was_speaking = false;
    let mut hangover_frames = 0u8;
    let mut silence_frames_left = 0u8;
    let mut out_opus = [0u8; 1500];

    // Proper linear-interpolation resampler state (in_rate -> 48,000 Hz)
    let step = (in_rate as f64) / (SAMPLE_RATE as f64);
    let mut resample_pos = 0.0f64;
    let mut prev_sample = 0.0f32;
    let mut in_buf: Vec<f32> = Vec::with_capacity(4096);

    let mut process_block = move |mono_samples: &[f32]| {
        let gain = mic_gain.lock().map(|g| *g).unwrap_or(1.0);
        let vad = vad_threshold.lock().map(|v| *v).unwrap_or(0.015);
        let muted = mic_muted.load(std::sync::atomic::Ordering::Relaxed);

        if in_rate == SAMPLE_RATE {
            for &raw in mono_samples {
                let s = (raw * gain).clamp(-1.0, 1.0);
                accum.push(dc_l.process(s));
                accum.push(dc_r.process(s));
            }
        } else {
            in_buf.clear();
            in_buf.push(prev_sample);
            in_buf.extend_from_slice(mono_samples);
            let max_idx = in_buf.len().saturating_sub(1);
            while (resample_pos as usize) < max_idx {
                let idx = resample_pos as usize;
                let frac = (resample_pos - idx as f64) as f32;
                let raw = in_buf[idx] + (in_buf[idx + 1] - in_buf[idx]) * frac;
                let s = (raw * gain).clamp(-1.0, 1.0);
                accum.push(dc_l.process(s));
                accum.push(dc_r.process(s));
                resample_pos += step;
            }
            if let Some(&last) = in_buf.last() {
                prev_sample = last;
            }
            resample_pos = (resample_pos - max_idx as f64).max(0.0);
        }

        while accum.len() >= FRAME_SIZE * CHANNELS {
            let frame: Vec<f32> = accum.drain(..FRAME_SIZE * CHANNELS).collect();
            if muted {
                if was_speaking {
                    was_speaking = false;
                    hangover_frames = 0;
                    silence_frames_left = 5;
                }
                let send_udp = if silence_frames_left > 0 {
                    silence_frames_left -= 1;
                    true
                } else {
                    false
                };
                let _ = tx_out.try_send(CapturePacket {
                    opus: OPUS_SILENCE.to_vec(),
                    rms: 0.0,
                    speaking: false,
                    send_udp,
                });
                continue;
            }
            let sum_sq: f32 = frame.iter().map(|s| s * s).sum();
            let rms = (sum_sq / (frame.len() as f32)).sqrt();
            let above_vad = rms >= vad;

            if above_vad {
                hangover_frames = 12; // ~240 ms tail so words aren't clipped
            } else if hangover_frames > 0 {
                hangover_frames -= 1;
            }
            let speaking = above_vad || hangover_frames > 0;

            if speaking {
                was_speaking = true;
                silence_frames_left = 5;
                if let Ok(len) = encoder.encode(&frame, FRAME_SIZE, &mut out_opus) {
                    let _ = tx_out.try_send(CapturePacket {
                        opus: out_opus[..len].to_vec(),
                        rms,
                        speaking: true,
                        send_udp: true,
                    });
                }
            } else if was_speaking {
                was_speaking = false;
                silence_frames_left = 4;
                let _ = tx_out.try_send(CapturePacket {
                    opus: OPUS_SILENCE.to_vec(),
                    rms,
                    speaking: false,
                    send_udp: true,
                });
            } else if silence_frames_left > 0 {
                silence_frames_left -= 1;
                let _ = tx_out.try_send(CapturePacket {
                    opus: OPUS_SILENCE.to_vec(),
                    rms,
                    speaking: false,
                    send_udp: true,
                });
            } else {
                // Keep UI mic meter alive without transmitting UDP silence packets.
                let _ = tx_out.try_send(CapturePacket {
                    opus: Vec::new(),
                    rms,
                    speaking: false,
                    send_udp: false,
                });
            }
        }
    };

    let err_fn = |err| warn!("WASAPI input error: {err}");
    let stream = match supported.sample_format() {
        SampleFormat::F32 => dev.build_input_stream(
            &config,
            move |data: &[f32], _| {
                let mut mono = Vec::with_capacity(data.len() / in_ch.max(1));
                for frame in data.chunks(in_ch.max(1)) {
                    let sum: f32 = frame.iter().sum();
                    mono.push(sum / (frame.len().max(1) as f32));
                }
                process_block(&mono);
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => dev.build_input_stream(
            &config,
            move |data: &[i16], _| {
                let mut mono = Vec::with_capacity(data.len() / in_ch.max(1));
                for frame in data.chunks(in_ch.max(1)) {
                    let sum: f32 = frame.iter().map(|&s| (s as f32) / 32768.0).sum();
                    mono.push(sum / (frame.len().max(1) as f32));
                }
                process_block(&mono);
            },
            err_fn,
            None,
        ),
        SampleFormat::U16 => dev.build_input_stream(
            &config,
            move |data: &[u16], _| {
                let mut mono = Vec::with_capacity(data.len() / in_ch.max(1));
                for frame in data.chunks(in_ch.max(1)) {
                    let sum: f32 = frame
                        .iter()
                        .map(|&s| ((s as f32) / 32768.0) - 1.0)
                        .sum();
                    mono.push(sum / (frame.len().max(1) as f32));
                }
                process_block(&mono);
            },
            err_fn,
            None,
        ),
        SampleFormat::I32 => dev.build_input_stream(
            &config,
            move |data: &[i32], _| {
                let mut mono = Vec::with_capacity(data.len() / in_ch.max(1));
                for frame in data.chunks(in_ch.max(1)) {
                    let sum: f32 = frame
                        .iter()
                        .map(|&s| (s as f64 / 2_147_483_648.0) as f32)
                        .sum();
                    mono.push(sum / (frame.len().max(1) as f32));
                }
                process_block(&mono);
            },
            err_fn,
            None,
        ),
        other => {
            warn!("Unsupported WASAPI input sample format: {other:?}");
            return None;
        }
    }
    .ok()?;

    let _ = stream.play();
    Some(stream)
}
