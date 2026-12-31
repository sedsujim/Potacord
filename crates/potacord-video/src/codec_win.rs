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
    event_gen: Option<windows::Win32::Media::MediaFoundation::IMFMediaEventGenerator>,
    codec_api: Option<windows::Win32::Media::MediaFoundation::ICodecAPI>,
    backend: EncoderBackend,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    frame_idx: u64,
    out_stream_provides_samples: bool,
    out_min_size: u32,
    sps_pps: Vec<u8>,
    is_async: bool,
}

#[cfg(windows)]
impl MfH264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Result<Self, String> {
        Self::new_inner(width, height, fps, bitrate_kbps, true)
    }

    pub fn new_software_fallback(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, String> {
        Self::new_inner(width, height, fps, bitrate_kbps, false)
    }

    fn new_inner(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        try_hardware: bool,
    ) -> Result<Self, String> {
        use windows::Win32::Media::MediaFoundation::{
            CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
            CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate, IMFMediaEventGenerator,
            IMFMediaType, IMFTransform, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
            MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE,
            MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
            MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
            MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
            MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
            MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFCreateMediaType,
            MFMediaType_Video, MFSTARTUP_NOSOCKET, MFStartup, MFTEnumEx, MFVideoFormat_H264,
            MFVideoFormat_NV12, MFVideoInterlace_Progressive,
        };
        use windows::Win32::System::Com::{
            COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree,
        };
        use windows::core::{Interface, PWSTR, VARIANT};

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| format!("MFStartup failed: {e}"))?;

            let out_type_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };

            let sw_attempt = (
                false,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            );
            let hw_attempt = (
                true,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            );
            let attempts: Vec<(bool, _)> = if try_hardware {
                vec![hw_attempt, sw_attempt]
            } else {
                vec![sw_attempt]
            };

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

                    // Unlock Async Hardware MFTs (required for AMD AMF/VCE, NVENC, QuickSync).
                    let mut is_async = false;
                    let mut event_gen = None;
                    if let Ok(attrs) = mft.GetAttributes() {
                        if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                            let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                            is_async = true;
                            event_gen = mft.cast::<IMFMediaEventGenerator>().ok();
                        }
                    }

                    // Configure low-latency Baseline H.264 before/after media types.
                    let codec_api = mft.cast::<ICodecAPI>().ok();
                    if let Some(api) = &codec_api {
                        let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                        let _ = api.SetValue(
                            &CODECAPI_AVEncMPVDefaultBPictureCount,
                            &VARIANT::from(0u32),
                        );
                        let _ = api.SetValue(
                            &CODECAPI_AVEncMPVGOPSize,
                            &VARIANT::from((fps.max(1) * 2) as u32),
                        );
                    }

                    // Output type (H.264 Baseline profile = 66) first.
                    let Ok(out_mt) = MFCreateMediaType() else {
                        continue;
                    };
                    let _ = out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                    let _ = out_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264);
                    let _ = out_mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps * 1000);
                    let _ = out_mt.SetUINT32(&MF_MT_MPEG2_PROFILE, 66); // eAVEncH264VProfile_Base
                    let _ = out_mt.SetUINT32(
                        &MF_MT_INTERLACE_MODE,
                        MFVideoInterlace_Progressive.0 as u32,
                    );
                    let _ = out_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height));
                    let _ = out_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps.max(1), 1));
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
                    let _ = in_mt.SetUINT32(
                        &MF_MT_INTERLACE_MODE,
                        MFVideoInterlace_Progressive.0 as u32,
                    );
                    let _ = in_mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height));
                    let _ = in_mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps.max(1), 1));
                    let _ = in_mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1));

                    if let Err(e) = mft.SetInputType(0, &in_mt, 0) {
                        last_err = format!("{name} SetInputType failed: {e}");
                        continue;
                    }

                    let out_info = mft.GetOutputStreamInfo(0).unwrap_or_default();
                    let provides =
                        (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                    let min_sz = out_info.cbSize.max(1024 * 1024);

                    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

                    let backend = if is_hw {
                        EncoderBackend::Hardware(name)
                    } else {
                        EncoderBackend::Software(name)
                    };
                    info!(
                        "Media Foundation H.264 encoder active: {} async={} ({}x{}@{} {}kbps)",
                        backend.badge(),
                        is_async,
                        width,
                        height,
                        fps,
                        bitrate_kbps
                    );

                    CoTaskMemFree(Some(acts_ptr as _));
                    return Ok(Self {
                        transform: mft,
                        event_gen,
                        codec_api,
                        backend,
                        width,
                        height,
                        fps: fps.max(1),
                        bitrate_kbps,
                        frame_idx: 0,
                        out_stream_provides_samples: provides,
                        out_min_size: min_sz,
                        sps_pps: Vec::new(),
                        is_async,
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

    pub fn is_hardware(&self) -> bool {
        matches!(self.backend, EncoderBackend::Hardware(_))
    }

    pub fn dims(&self) -> (u32, u32, u32, u32) {
        (self.width, self.height, self.fps, self.bitrate_kbps)
    }

    pub fn encode_nv12(&mut self, nv12: &[u8]) -> Result<Option<Vec<u8>>, String> {
        use windows::Win32::Media::MediaFoundation::{
            IMFMediaBuffer, METransformHaveOutput, METransformNeedInput,
            MF_E_TRANSFORM_NEED_MORE_INPUT, MFCreateMemoryBuffer, MFCreateSample,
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

            if self.is_async {
                let Some(egen) = self.event_gen.clone() else {
                    return Err("Async MFT missing IMFMediaEventGenerator".to_string());
                };
                let mut fed_input = false;
                // Wait up to a few events for METransformNeedInput then METransformHaveOutput.
                for _ in 0..8 {
                    let ev = egen
                        .GetEvent(windows::Win32::Media::MediaFoundation::MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                        .map_err(|e| format!("Async MFT GetEvent failed: {e}"))?;
                    let et = ev.GetType().map_err(|e| format!("GetType failed: {e}"))?;
                    if et == METransformNeedInput.0 as u32 && !fed_input {
                        self.transform
                            .ProcessInput(0, &sample, 0)
                            .map_err(|e| format!("Async ProcessInput failed: {e}"))?;
                        fed_input = true;
                    } else if et == METransformHaveOutput.0 as u32 {
                        let out = self.pull_output_sample()?;
                        if fed_input || out.is_some() {
                            return Ok(out);
                        }
                    }
                }
                let _ = MF_E_TRANSFORM_NEED_MORE_INPUT;
                return Ok(None);
            }

            self.transform
                .ProcessInput(0, &sample, 0)
                .map_err(|e| format!("ProcessInput failed: {e}"))?;

            self.pull_output_sample()
        }
    }

    unsafe fn pull_output_sample(&mut self) -> Result<Option<Vec<u8>>, String> {
        use windows::Win32::Media::MediaFoundation::{
            MF_E_TRANSFORM_NEED_MORE_INPUT, MFCreateMemoryBuffer, MFCreateSample,
            MFT_OUTPUT_DATA_BUFFER,
        };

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

        let nals = crate::h264_rtp::split_annex_b(&data);
        let mut has_sps = false;
        let mut has_pps = false;
        let mut has_idr = false;
        let mut hdr = Vec::new();
        for n in &nals {
            if n.is_empty() {
                continue;
            }
            match n[0] & 0x1F {
                7 => {
                    has_sps = true;
                    hdr.extend_from_slice(&[0, 0, 0, 1]);
                    hdr.extend_from_slice(n);
                }
                8 => {
                    has_pps = true;
                    hdr.extend_from_slice(&[0, 0, 0, 1]);
                    hdr.extend_from_slice(n);
                }
                5 => has_idr = true,
                _ => {}
            }
        }
        if has_sps && has_pps {
            self.sps_pps = hdr;
        }
        // Guarantee every IDR frame is self-contained with SPS+PPS for late viewers / PLI recovery.
        if has_idr && !(has_sps && has_pps) && !self.sps_pps.is_empty() {
            let mut merged = Vec::with_capacity(self.sps_pps.len() + data.len());
            merged.extend_from_slice(&self.sps_pps);
            merged.extend_from_slice(&data);
            return Ok(Some(merged));
        }
        Ok(Some(data))
    }

    pub fn request_keyframe(&self) {
        use windows::Win32::Media::MediaFoundation::CODECAPI_AVEncVideoForceKeyFrame;
        use windows::core::VARIANT;
        if let Some(api) = &self.codec_api {
            unsafe {
                if let Err(e) = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))
                {
                    warn!("ForceKeyFrame failed: {e}");
                }
            }
        }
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
                            let rgba = crate::capture_win::nv12_to_rgba(
                                nv12,
                                self.width,
                                self.height,
                                self.width,
                            );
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
