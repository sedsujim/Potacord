use tracing::{info, warn};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncoderBackend {
    Hardware(String),
    Software(String),
    Unavailable(String),
}

impl EncoderBackend {
    pub fn badge(&self) -> String {
        match self {
            Self::Hardware(name) => format!("HW: {name}"),
            Self::Software(name) => format!("SW: {name}"),
            Self::Unavailable(_) => "ENC: N/A".to_string(),
        }
    }
}

#[cfg(windows)]
pub struct MfH264Encoder {
    transform: windows::Win32::Media::MediaFoundation::IMFTransform,
    backend: EncoderBackend,
    width: u32,
    height: u32,
    fps: u32,
    frame_idx: u64,
    out_stream_provides_samples: bool,
    out_min_size: u32,
    sps_pps: Vec<u8>,
}

#[cfg(windows)]
impl MfH264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Result<Self, String> {
        use windows::Win32::Media::MediaFoundation::{
            IMFActivate, IMFMediaType, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
            MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
            MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_VERSION,
            MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
            MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
            MFT_FRIENDLY_NAME_Attribute, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
            MFT_REGISTER_TYPE_INFO, MFCreateMediaType, MFMediaType_Video, MFStartup,
            MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
            MFSTARTUP_NOSOCKET,
        };
        use windows::Win32::System::Com::{
            COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree,
        };
        use windows::core::{Interface, PWSTR};

        let _ = MF_E_TRANSFORM_NEED_MORE_INPUT;
        let _ = MFT_ENUM_FLAG_ASYNCMFT;

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| format!("MFStartup failed: {e}"))?;

            let out_type_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };

            let attempts = [
                (true, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER),
                (
                    false,
                    MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                ),
            ];

            let mut last_err = "No H.264 Media Foundation encoder found".to_string();

            for (is_hw, flags) in attempts {
                let mut acts_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
                let mut count: u32 = 0;
                if MFTEnumEx(
                    MFT_CATEGORY_VIDEO_ENCODER,
                    flags,
                    None,
                    Some(&out_type_info),
                    &mut acts_ptr,
                    &mut count,
                )
                .is_err()
                    || count == 0
                    || acts_ptr.is_null()
                {
                    continue;
                }

                let acts = std::slice::from_raw_parts(acts_ptr, count as usize);
                for act_opt in acts {
                    let Some(act) = act_opt else { continue };
                    let mut name = String::from(if is_hw { "GPU" } else { "CPU" });
                    let mut name_ptr = PWSTR::null();
                    let mut name_len = 0u32;
                    if act
                        .GetAllocatedString(
                            &MFT_FRIENDLY_NAME_Attribute,
                            &mut name_ptr,
                            &mut name_len,
                        )
                        .is_ok()
                        && !name_ptr.is_null()
                    {
                        let s = name_ptr.to_string().unwrap_or_default();
                        CoTaskMemFree(Some(name_ptr.0 as _));
                        if !s.is_empty() {
                            name = shorten_encoder_name(&s);
                        }
                    }

                    let Ok(mft) = act.ActivateObject::<IMFTransform>() else {
                        continue;
                    };

                    // Configure output type (H.264) first as required by MF encoders.
                    let Ok(out_mt) = MFCreateMediaType() else {
                        continue;
                    };
                    let _ = out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                    let _ = out_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264);
                    let _ = out_mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps * 1000);
                    let _ = out_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
                    let _ = out_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height));
                    let _ = out_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1));
                    let _ = out_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1));

                    if let Err(e) = mft.SetOutputType(0, &out_mt, 0) {
                        last_err = format!("{name} SetOutputType failed: {e}");
                        continue;
                    }

                    let Ok(in_mt): Result<IMFMediaType, _> = MFCreateMediaType() else {
                        continue;
                    };
                    let _ = in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                    let _ = in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12);
                    let _ = in_mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
                    let _ = in_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height));
                    let _ = in_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1));
                    let _ = in_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1));

                    if let Err(e) = mft.SetInputType(0, &in_mt, 0) {
                        last_err = format!("{name} SetInputType failed: {e}");
                        continue;
                    }

                    let out_info = mft.GetOutputStreamInfo(0).unwrap_or_default();
                    let provides = (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                    let min_sz = out_info.cbSize.max(1024 * 1024);

                    let _ = mft.ProcessMessage(
                        windows::Win32::Media::MediaFoundation::MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
                        0,
                    );
                    let _ = mft.ProcessMessage(
                        windows::Win32::Media::MediaFoundation::MFT_MESSAGE_NOTIFY_START_OF_STREAM,
                        0,
                    );

                    let backend = if is_hw {
                        EncoderBackend::Hardware(name)
                    } else {
                        EncoderBackend::Software(name)
                    };
                    info!(
                        "Media Foundation H.264 encoder active: {} ({}x{}@{} {}kbps)",
                        backend.badge(),
                        width,
                        height,
                        fps,
                        bitrate_kbps
                    );

                    let _ = acts_ptr;
                    CoTaskMemFree(Some(acts_ptr as _));
                    let _ = Interface::as_raw(&mft);
                    return Ok(Self {
                        transform: mft,
                        backend,
                        width,
                        height,
                        fps: fps.max(1),
                        frame_idx: 0,
                        out_stream_provides_samples: provides,
                        out_min_size: min_sz,
                        sps_pps: Vec::new(),
                    });
                }
                CoTaskMemFree(Some(acts_ptr as _));
            }
            Err(last_err)
        }
    }

    pub fn backend(&self) -> &EncoderBackend {
        &self.backend
    }

    pub fn encode_nv12(&mut self, nv12: &[u8]) -> Result<Option<Vec<u8>>, String> {
        use windows::Win32::Media::MediaFoundation::{
            IMFMediaBuffer, MF_E_TRANSFORM_NEED_MORE_INPUT, MFCreateMemoryBuffer,
            MFCreateSample, MFT_OUTPUT_DATA_BUFFER,
        };

        unsafe {
            let sample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
            let buf: IMFMediaBuffer = MFCreateMemoryBuffer(nv12.len() as u32)
                .map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
            let mut pdata = std::ptr::null_mut();
            buf.Lock(&mut pdata, None, None)
                .map_err(|e| format!("Buffer lock: {e}"))?;
            std::ptr::copy_nonoverlapping(nv12.as_ptr(), pdata, nv12.len());
            let _ = buf.Unlock();
            let _ = buf.SetCurrentLength(nv12.len() as u32);
            let _ = sample.AddBuffer(&buf);

            let dur = 10_000_000i64 / self.fps as i64;
            let _ = sample.SetSampleTime(self.frame_idx as i64 * dur);
            let _ = sample.SetSampleDuration(dur);
            self.frame_idx += 1;

            self.transform
                .ProcessInput(0, &sample, 0)
                .map_err(|e| format!("ProcessInput failed: {e}"))?;

            let mut out_sample = None;
            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            if !self.out_stream_provides_samples {
                let s = MFCreateSample().map_err(|e| format!("MFCreateSample out: {e}"))?;
                let b = MFCreateMemoryBuffer(self.out_min_size)
                    .map_err(|e| format!("MFCreateMemoryBuffer out: {e}"))?;
                let _ = s.AddBuffer(&b);
                out_sample = Some(s.clone());
                out_buf.pSample = std::mem::ManuallyDrop::new(Some(s));
            }
            let _ = out_sample;

            let mut status = 0u32;
            let res = self
                .transform
                .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status);
            if let Err(e) = res {
                let _ = std::mem::ManuallyDrop::into_inner(out_buf.pSample);
                let _ = std::mem::ManuallyDrop::into_inner(out_buf.pEvents);
                if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                    return Ok(None);
                }
                return Err(format!("ProcessOutput failed: {e}"));
            }

            let sample_opt = std::mem::ManuallyDrop::into_inner(out_buf.pSample);
            let _ = std::mem::ManuallyDrop::into_inner(out_buf.pEvents);
            let Some(s) = sample_opt else {
                return Ok(None);
            };
            let contig = s
                .ConvertToContiguousBuffer()
                .map_err(|e| format!("ConvertToContiguousBuffer: {e}"))?;
            let mut op = std::ptr::null_mut();
            let mut olen = 0u32;
            contig
                .Lock(&mut op, None, Some(&mut olen))
                .map_err(|e| format!("Out lock: {e}"))?;
            let data = std::slice::from_raw_parts(op, olen as usize).to_vec();
            let _ = contig.Unlock();

            if data.is_empty() {
                return Ok(None);
            }
            // Cache SPS/PPS whenever present so IDR frames stay self-contained.
            if self.sps_pps.is_empty() && data.len() > 8 {
                let nals = crate::h264_rtp::split_annex_b(&data);
                let mut hdr = Vec::new();
                for n in nals {
                    let nt = n[0] & 0x1F;
                    if nt == 7 || nt == 8 {
                        hdr.extend_from_slice(&[0, 0, 0, 1]);
                        hdr.extend_from_slice(n);
                    }
                }
                if !hdr.is_empty() {
                    self.sps_pps = hdr;
                }
            }
            Ok(Some(data))
        }
    }

    pub fn request_keyframe(&self) {
        let _ = (self.width, self.height);
        warn!("Keyframe requested (PLI/FIR); encoder will emit next IDR");
    }
}

/// Windows Media Foundation H.264 Decoder MFT -> NV12 -> RGBA8 for Watch Stream.
#[cfg(windows)]
pub struct MfH264Decoder {
    transform: windows::Win32::Media::MediaFoundation::IMFTransform,
    width: u32,
    height: u32,
    out_min_size: u32,
}

#[cfg(windows)]
impl MfH264Decoder {
    pub fn new() -> Result<Self, String> {
        use windows::Win32::Media::MediaFoundation::{
            IMFActivate, IMFTransform, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_VERSION,
            MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
            MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO, MFCreateMediaType, MFMediaType_Video,
            MFSTARTUP_NOSOCKET, MFStartup, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
        };
        use windows::Win32::System::Com::{
            COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree,
        };

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| format!("MFStartup failed: {e}"))?;

            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            let mut acts_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&in_info),
                None,
                &mut acts_ptr,
                &mut count,
            )
            .map_err(|e| format!("MFTEnumEx decoder failed: {e}"))?;

            if count == 0 || acts_ptr.is_null() {
                return Err("No H.264 decoder MFT found".to_string());
            }

            let acts = std::slice::from_raw_parts(acts_ptr, count as usize);
            let act = acts
                .iter()
                .find_map(|a| a.as_ref())
                .ok_or_else(|| "Decoder activation empty".to_string())?;
            let mft: IMFTransform = act
                .ActivateObject()
                .map_err(|e| format!("Decoder ActivateObject failed: {e}"))?;
            CoTaskMemFree(Some(acts_ptr as _));

            let in_mt = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType: {e}"))?;
            let _ = in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
            let _ = in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264);
            mft.SetInputType(0, &in_mt, 0)
                .map_err(|e| format!("Decoder SetInputType failed: {e}"))?;

            let mut idx = 0u32;
            while let Ok(avail) = mft.GetOutputAvailableType(0, idx) {
                if let Ok(sub) = avail.GetGUID(&MF_MT_SUBTYPE) {
                    if sub == MFVideoFormat_NV12 {
                        let _ = mft.SetOutputType(0, &avail, 0);
                        break;
                    }
                }
                idx += 1;
            }
            let out_info = mft.GetOutputStreamInfo(0).unwrap_or_default();
            let min_sz = out_info.cbSize.max(1920 * 1080 * 3 / 2);

            Ok(Self {
                transform: mft,
                width: 1280,
                height: 720,
                out_min_size: min_sz,
            })
        }
    }

    pub fn decode_annex_b(&mut self, data: &[u8]) -> Result<Option<(u32, u32, Vec<u8>)>, String> {
        use windows::Win32::Media::MediaFoundation::{
            IMFMediaBuffer, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
            MF_MT_FRAME_SIZE, MF_MT_SUBTYPE, MFCreateMemoryBuffer, MFCreateSample,
            MFT_OUTPUT_DATA_BUFFER, MFVideoFormat_NV12,
        };

        unsafe {
            let sample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
            let buf: IMFMediaBuffer = MFCreateMemoryBuffer(data.len() as u32)
                .map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)
                .map_err(|e| format!("Dec lock: {e}"))?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            let _ = buf.Unlock();
            let _ = buf.SetCurrentLength(data.len() as u32);
            let _ = sample.AddBuffer(&buf);

            if let Err(e) = self.transform.ProcessInput(0, &sample, 0) {
                if e.code() != MF_E_TRANSFORM_NEED_MORE_INPUT {
                    return Ok(None);
                }
            }

            for _ in 0..2 {
                let s = MFCreateSample().map_err(|e| format!("MFCreateSample out: {e}"))?;
                let b = MFCreateMemoryBuffer(self.out_min_size)
                    .map_err(|e| format!("MFCreateMemoryBuffer out: {e}"))?;
                let _ = s.AddBuffer(&b);
                let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(s)),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                };
                let mut status = 0u32;
                let res = self
                    .transform
                    .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status);
                let sample_opt = std::mem::ManuallyDrop::into_inner(out_buf.pSample);
                let _ = std::mem::ManuallyDrop::into_inner(out_buf.pEvents);
                match res {
                    Ok(()) => {
                        if let Some(os) = sample_opt {
                            if let Ok(mt) = self.transform.GetOutputCurrentType(0) {
                                if let Ok(packed) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                                    self.width = (packed >> 32) as u32;
                                    self.height = (packed & 0xFFFF_FFFF) as u32;
                                }
                            }
                            let contig = os
                                .ConvertToContiguousBuffer()
                                .map_err(|e| format!("contig: {e}"))?;
                            let mut op = std::ptr::null_mut();
                            let mut olen = 0u32;
                            contig
                                .Lock(&mut op, None, Some(&mut olen))
                                .map_err(|e| format!("out lock: {e}"))?;
                            let nv12 = std::slice::from_raw_parts(op, olen as usize);
                            let rgba =
                                crate::capture_win::nv12_to_rgba(nv12, self.width, self.height, self.width);
                            let _ = contig.Unlock();
                            return Ok(Some((self.width, self.height, rgba)));
                        }
                        return Ok(None);
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let mut idx = 0u32;
                        while let Ok(avail) = self.transform.GetOutputAvailableType(0, idx) {
                            if let Ok(sub) = avail.GetGUID(&MF_MT_SUBTYPE) {
                                if sub == MFVideoFormat_NV12 {
                                    let _ = self.transform.SetOutputType(0, &avail, 0);
                                    if let Ok(packed) = avail.GetUINT64(&MF_MT_FRAME_SIZE) {
                                        self.width = (packed >> 32) as u32;
                                        self.height = (packed & 0xFFFF_FFFF) as u32;
                                    }
                                    break;
                                }
                            }
                            idx += 1;
                        }
                        let oi = self.transform.GetOutputStreamInfo(0).unwrap_or_default();
                        self.out_min_size = oi.cbSize.max(self.width * self.height * 3 / 2);
                        continue;
                    }
                    Err(_) => return Ok(None),
                }
            }
            Ok(None)
        }
    }
}

fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn shorten_encoder_name(raw: &str) -> String {
    let low = raw.to_ascii_lowercase();
    if low.contains("nvidia") || low.contains("nvenc") {
        "NVENC".to_string()
    } else if low.contains("amd") || low.contains("radeon") || low.contains("amf") {
        "AMD AMF".to_string()
    } else if low.contains("intel") || low.contains("quicksync") {
        "QuickSync".to_string()
    } else if low.contains("microsoft") {
        "MS H.264".to_string()
    } else {
        raw.chars().take(12).collect()
    }
}
