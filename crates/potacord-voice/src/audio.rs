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

/// Per-SSRC jitter reorder buffer + pure-Rust Opus decoder.
struct PeerAudioState {
    decoder: OpusDecoder,
    reorder: BTreeMap<u16, Vec<u8>>,
    next_seq: Option<u16>,
    volume: f32,
    muted: bool,
}

pub struct VoiceMixer {
    peers: HashMap<u32, PeerAudioState>,
    out_ring: VecDeque<f32>,
    deafen: bool,
    max_ring_samples: usize,
}

impl Default for VoiceMixer {
    fn default() -> Self {
        Self {
            peers: HashMap::new(),
            out_ring: VecDeque::with_capacity(SAMPLE_RATE * CHANNELS / 2),
            deafen: false,
            max_ring_samples: SAMPLE_RATE * CHANNELS / 4, // 250 ms cap
        }
    }
}

impl VoiceMixer {
    pub fn set_deafen(&mut self, deafen: bool) {
        self.deafen = deafen;
        if deafen {
            self.out_ring.clear();
        }
    }

    pub fn set_peer_volume(&mut self, ssrc: u32, volume: f32, muted: bool) {
        if let Some(p) = self.peers.get_mut(&ssrc) {
            p.volume = volume.clamp(0.0, 2.0);
            p.muted = muted;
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

        // Drain in-order packets (wait at most 2 packets for reordering to keep latency ultra low).
        let mut pkt_to_decode = None;
        if let Some(expected) = state.next_seq {
            if let Some(p) = state.reorder.remove(&expected) {
                state.next_seq = Some(expected.wrapping_add(1));
                pkt_to_decode = Some(p);
            } else if state.reorder.len() >= 3 {
                if let Some((s, p)) = state.reorder.pop_first() {
                    state.next_seq = Some(s.wrapping_add(1));
                    pkt_to_decode = Some(p);
                }
            }
        } else if let Some((s, p)) = state.reorder.pop_first() {
            state.next_seq = Some(s.wrapping_add(1));
            pkt_to_decode = Some(p);
        }

        let Some(pkt) = pkt_to_decode else {
            return 0.0;
        };

        let mut pcm = [0.0f32; FRAME_SIZE * CHANNELS];
        let Ok(decoded) = state.decoder.decode(&pkt, FRAME_SIZE, &mut pcm) else {
            return 0.0;
        };
        let n = decoded * CHANNELS;
        let mut sum_sq = 0.0f32;
        for s in &pcm[..n] {
            let scaled = *s * state.volume;
            sum_sq += scaled * scaled;
            if self.out_ring.len() < self.max_ring_samples {
                self.out_ring.push_back(scaled.clamp(-1.0, 1.0));
            }
        }
        (sum_sq / (n.max(1) as f32)).sqrt()
    }

    pub fn read_samples(&mut self, out: &mut [f32]) {
        for sample in out.iter_mut() {
            *sample = self.out_ring.pop_front().unwrap_or(0.0);
        }
    }
}

pub struct CapturePacket {
    pub opus: Vec<u8>,
    pub rms: f32,
    pub speaking: bool,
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

        let in_dev = find_input_device(&host, input_name);
        let in_stream =
            in_dev.and_then(|d| open_input_stream(d, mic_gain, vad_threshold, mic_muted, tx_out));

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
    let ch = config.channels as usize;
    info!(
        "WASAPI output opened: {:?} {}Hz {}ch",
        dev.name().ok(),
        config.sample_rate.0,
        ch
    );

    let err_fn = |err| warn!("WASAPI output error: {err}");
    let stream = match supported.sample_format() {
        SampleFormat::F32 => dev.build_output_stream(
            &config,
            move |data: &mut [f32], _| {
                if let Ok(mut mx) = mixer.lock() {
                    if ch == 2 {
                        mx.read_samples(data);
                    } else {
                        for frame in data.chunks_mut(ch) {
                            let mut st = [0.0f32; 2];
                            mx.read_samples(&mut st);
                            let mono = (st[0] + st[1]) * 0.5;
                            for s in frame.iter_mut() {
                                *s = mono;
                            }
                        }
                    }
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => dev.build_output_stream(
            &config,
            move |data: &mut [i16], _| {
                if let Ok(mut mx) = mixer.lock() {
                    for s in data.iter_mut() {
                        let mut one = [0.0f32; 1];
                        mx.read_samples(&mut one);
                        *s = (one[0].clamp(-1.0, 1.0) * 32767.0) as i16;
                    }
                }
            },
            err_fn,
            None,
        ),
        _ => return None,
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
        "WASAPI input opened: {:?} {}Hz {}ch",
        dev.name().ok(),
        in_rate,
        in_ch
    );

    let mut encoder = OpusEncoder::new(SAMPLE_RATE as i32, CHANNELS, Application::Voip).ok()?;
    encoder.bitrate_bps = 64_000;
    let mut accum: Vec<f32> = Vec::with_capacity(FRAME_SIZE * CHANNELS * 2);
    let mut dc_l = DcBlocker::default();
    let mut dc_r = DcBlocker::default();
    let mut was_speaking = false;
    let mut silence_frames_left = 0u8;
    let mut out_opus = [0u8; 1500];
    let step = (in_rate as f32) / (SAMPLE_RATE as f32);
    let mut frac = 0.0f32;

    let mut process_block = move |mono_samples: &[f32]| {
        let gain = mic_gain.lock().map(|g| *g).unwrap_or(1.0);
        let vad = vad_threshold.lock().map(|v| *v).unwrap_or(0.018);
        let muted = mic_muted.load(std::sync::atomic::Ordering::Relaxed);

        for &raw in mono_samples {
            frac += 1.0;
            while frac >= step {
                frac -= step;
                let s = (raw * gain).clamp(-1.0, 1.0);
                accum.push(dc_l.process(s));
                accum.push(dc_r.process(s));
            }
        }

        while accum.len() >= FRAME_SIZE * CHANNELS {
            let frame: Vec<f32> = accum.drain(..FRAME_SIZE * CHANNELS).collect();
            if muted {
                if was_speaking {
                    was_speaking = false;
                    silence_frames_left = 5;
                }
                if silence_frames_left > 0 {
                    silence_frames_left -= 1;
                    let _ = tx_out.try_send(CapturePacket {
                        opus: OPUS_SILENCE.to_vec(),
                        rms: 0.0,
                        speaking: false,
                    });
                }
                continue;
            }
            let sum_sq: f32 = frame.iter().map(|s| s * s).sum();
            let rms = (sum_sq / (frame.len() as f32)).sqrt();
            let speaking = rms >= vad;

            if speaking {
                was_speaking = true;
                silence_frames_left = 5;
                if let Ok(len) = encoder.encode(&frame, FRAME_SIZE, &mut out_opus) {
                    let _ = tx_out.try_send(CapturePacket {
                        opus: out_opus[..len].to_vec(),
                        rms,
                        speaking: true,
                    });
                }
            } else if was_speaking {
                was_speaking = false;
                let _ = tx_out.try_send(CapturePacket {
                    opus: OPUS_SILENCE.to_vec(),
                    rms,
                    speaking: false,
                });
                silence_frames_left = 4;
            } else if silence_frames_left > 0 {
                silence_frames_left -= 1;
                let _ = tx_out.try_send(CapturePacket {
                    opus: OPUS_SILENCE.to_vec(),
                    rms,
                    speaking: false,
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
        _ => return None,
    }
    .ok()?;

    let _ = stream.play();
    Some(stream)
}
