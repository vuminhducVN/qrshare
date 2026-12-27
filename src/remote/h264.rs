use anyhow::{anyhow, Result};
use std::collections::VecDeque;
use std::sync::Once;
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID, VARIANT};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFActivate, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTransform,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFStartup,
    MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    METransformHaveOutput, METransformNeedInput, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFSTARTUP_NOSOCKET, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_E_NO_EVENTS_AVAILABLE, MF_LOW_LATENCY, MF_MT_AVG_BITRATE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_SUBTYPE,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

const CLSID_CMS_H264_ENCODER_MFT: GUID = GUID::from_u128(0x6ca50344_051a_4ded_9779_a43305165e35);
const CLSID_CMS_H264_DECODER_MFT: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);

const CODECAPI_AV_LOW_LATENCY_MODE: GUID = GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);
const CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE: GUID = GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const CODECAPI_AV_ENC_COMMON_MEAN_BITRATE: GUID = GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
const CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT: GUID = GUID::from_u128(0x8d390aac_dc5c_4200_b57f_814d04babab2);
const CODECAPI_AV_ENC_MPV_GOP_SIZE: GUID = GUID::from_u128(0x95f31b26_95a4_41aa_9303_246a7fc6eef1);
const CODECAPI_AV_ENC_VIDEO_FORCE_KEYFRAME: GUID = GUID::from_u128(0x398c1b98_8353_475a_9ef2_8f265d260345);
const CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED: GUID = GUID::from_u128(0x98332df8_03cd_476b_89fa_3f9e442dec9f);
const CODECAPI_AV_ENC_COMMON_QUALITY: GUID = GUID::from_u128(0xfcbf57a3_7ea5_4b0c_9644_69b40c39c391);
const CODECAPI_AV_ENC_COMMON_MAX_BITRATE: GUID = GUID::from_u128(0x9651eae4_39b9_4ebf_85ef_d7f444ec7465);
const CODECAPI_AV_DEC_NUM_WORKER_THREADS: GUID = GUID::from_u128(0x9561c3e8_ea9e_4435_9b1e_a93e691894d8);

const H264_PROFILE_HIGH: u32 = 100;
const H264_PROFILE_MAIN: u32 = 77;

static MF_INIT: Once = Once::new();

pub fn ensure_mf_initialized() {
    MF_INIT.call_once(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
    });
}

#[inline]
fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
fn unpack_u32_pair(val: u64) -> (u32, u32) {
    ((val >> 32) as u32, (val & 0xFFFF_FFFF) as u32)
}

pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
}

pub struct H264Encoder {
    mft: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    is_async: bool,
    mft_provides_output_samples: bool,
    output_buf_size: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub name: String,
    frame_index: u64,
    cached_sps_pps: Vec<u8>,
    /// Event credits of an async encoder that were announced but not used yet.
    need_input: u32,
    have_output: u32,
    /// Pictures handed in whose result was not collected yet.
    in_flight: u32,
    activate: Option<IMFActivate>,
    /// Pictures that were finished only after `encode_nv12` had stopped waiting.
    late: VecDeque<EncodedFrame>,
    /// How long to wait for the picture just handed in.
    pub patience: Duration,
}

unsafe impl Send for H264Encoder {}

impl Drop for H264Encoder {
    /// GeForce cards only allow a handful of encoders at a time. Without the explicit shutdown each
    /// reconnect or quality change used one up, until the PC fell back to a slower encoder.
    fn drop(&mut self) {
        // The GPU may still be working on a picture; pulling the encoder away under it crashes
        // inside the driver.
        let end = Instant::now() + Duration::from_millis(500);
        while self.is_async && self.in_flight > 0 && Instant::now() < end {
            if self.have_output > 0 {
                self.have_output -= 1;
                if unsafe { self.pull_one_output_sample() }.is_err() {
                    break;
                }
            } else if !matches!(self.next_event(Duration::from_millis(100)), Ok(true)) {
                break;
            }
        }
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            self.event_gen = None;
            self.codec_api = None;
            if let Ok(s) = self.mft.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
            if let Some(a) = self.activate.take() {
                let _ = a.ShutdownObject();
            }
        }
    }
}

impl H264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        ensure_mf_initialized();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }

        if let Ok(hw) = Self::try_create_hardware(width, height, fps, bitrate_bps) {
            return Ok(hw);
        }

        Self::create_software(width, height, fps, bitrate_bps)
    }

    /// CPU encoder, for GPUs whose driver keeps failing.
    pub fn new_software(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        ensure_mf_initialized();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        Self::create_software(width, height, fps, bitrate_bps)
    }

    /// Older pictures to be sent before the one `encode_nv12` just returned.
    pub fn take_late(&mut self) -> Option<EncodedFrame> {
        self.late.pop_front()
    }

    pub fn is_software(&self) -> bool {
        self.activate.is_none()
    }

    pub fn set_bitrate(&self, bitrate_bps: u32) {
        if let Some(ref api) = self.codec_api {
            unsafe {
                let _ = api.SetValue(&CODECAPI_AV_ENC_COMMON_MEAN_BITRATE, &VARIANT::from(bitrate_bps));
                let _ = api.SetValue(&CODECAPI_AV_ENC_COMMON_MAX_BITRATE, &VARIANT::from(bitrate_bps.saturating_mul(18) / 10));
            }
        }
    }

    fn try_create_hardware(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        unsafe {
            let in_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let out_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };
            let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;

            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&in_info),
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )?;

            if count == 0 || activates_ptr.is_null() {
                return Err(anyhow!("No hardware H.264 MFT found"));
            }

            // Take ownership of every entry, otherwise the drivers never let go of their encoders.
            let list: Vec<IMFActivate> = (0..count as usize).filter_map(|i| std::ptr::read(activates_ptr.add(i))).collect();
            CoTaskMemFree(Some(activates_ptr as *const std::ffi::c_void));

            let mut chosen: Option<Self> = None;
            for act in list {
                let friendly = read_friendly_name(&act).unwrap_or_else(|| "GPU H.264 MFT".to_string());
                if let Ok(mft) = act.ActivateObject::<IMFTransform>() {
                    if let Ok(mut enc) = Self::configure_mft(mft, friendly, width, height, fps, bitrate_bps) {
                        enc.activate = Some(act);
                        chosen = Some(enc);
                        break;
                    }
                    let _ = act.ShutdownObject();
                }
            }

            chosen.ok_or_else(|| anyhow!("Hardware H.264 MFT failed configuration"))
        }
    }

    fn create_software(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        unsafe {
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_CMS_H264_ENCODER_MFT, None, CLSCTX_INPROC_SERVER)?;
            Self::configure_mft(
                mft,
                "Microsoft H.264 MFT".to_string(),
                width,
                height,
                fps,
                bitrate_bps,
            )
        }
    }

    fn configure_mft(
        mft: IMFTransform,
        name: String,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
    ) -> Result<Self> {
        unsafe {
            let mut is_async = false;
            if let Ok(attrs) = mft.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    is_async = true;
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }

            let codec_api: Option<ICodecAPI> = mft.cast().ok();
            if let Some(ref api) = codec_api {
                let _ = api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &VARIANT::from(true));
                let _ = api.SetValue(&CODECAPI_AV_ENC_COMMON_RATE_CONTROL_MODE, &VARIANT::from(2u32));
                let _ = api.SetValue(&CODECAPI_AV_ENC_COMMON_MEAN_BITRATE, &VARIANT::from(bitrate_bps));
                let _ = api.SetValue(&CODECAPI_AV_ENC_COMMON_MAX_BITRATE, &VARIANT::from(bitrate_bps.saturating_mul(18) / 10));
                let _ = api.SetValue(&CODECAPI_AV_ENC_COMMON_QUALITY, &VARIANT::from(88u32));
                let _ = api.SetValue(&CODECAPI_AV_ENC_MPV_DEFAULT_B_PICTURE_COUNT, &VARIANT::from(0u32));
                let _ = api.SetValue(&CODECAPI_AV_ENC_MPV_GOP_SIZE, &VARIANT::from(fps * 600)); // keyframes are sent on request; at 4K each one is over 1 MB
                let _ = api.SetValue(&CODECAPI_AV_ENC_COMMON_QUALITY_VS_SPEED, &VARIANT::from(45u32));
            }

            let out_type: IMFMediaType = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
            out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, H264_PROFILE_HIGH)?;
            if mft.SetOutputType(0, &out_type, 0).is_err() {
                out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, H264_PROFILE_MAIN)?;
                mft.SetOutputType(0, &out_type, 0)?;
            }

            let in_type: IMFMediaType = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
            in_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, width)?;
            mft.SetInputType(0, &in_type, 0)?;

            let out_info = mft.GetOutputStreamInfo(0)?;
            let provides = (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
            let buf_size = out_info.cbSize.max(width * height);

            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let event_gen = if is_async {
                Some(mft.cast::<IMFMediaEventGenerator>()?)
            } else {
                None
            };

            Ok(Self {
                mft,
                codec_api,
                event_gen,
                is_async,
                mft_provides_output_samples: provides,
                output_buf_size: buf_size,
                width,
                height,
                fps,
                name,
                frame_index: 0,
                cached_sps_pps: Vec::new(),
                need_input: 0,
                have_output: 0,
                in_flight: 0,
                activate: None,
                late: VecDeque::new(),
                patience: Duration::from_millis(60),
            })
        }
    }

    pub fn force_keyframe(&self) {
        if let Some(ref api) = self.codec_api {
            unsafe {
                let _ = api.SetValue(&CODECAPI_AV_ENC_VIDEO_FORCE_KEYFRAME, &VARIANT::from(1u32));
            }
        }
    }

    pub fn encode_nv12(&mut self, nv12: &[u8], force_kf: bool) -> Result<Option<EncodedFrame>> {
        if force_kf {
            self.force_keyframe();
        }

        let sample = create_sample_from_bytes(nv12, self.frame_index, self.fps)?;
        self.frame_index += 1;

        if self.is_async {
            self.encode_async(&sample)
        } else {
            self.encode_sync(&sample)
        }
    }

    fn encode_sync(&mut self, sample: &IMFSample) -> Result<Option<EncodedFrame>> {
        unsafe {
            self.mft.ProcessInput(0, sample, 0)?;
            self.pull_one_output_sample()
        }
    }

    /// Collects one pending event; false = nothing happened within `wait`.
    fn next_event(&mut self, wait: Duration) -> Result<bool> {
        let gen = self.event_gen.as_ref().ok_or_else(|| anyhow!("Missing event gen"))?;
        let end = Instant::now() + wait;
        loop {
            match unsafe { gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(ev) => {
                    let ty = unsafe { ev.GetType()? };
                    if ty == METransformNeedInput.0 as u32 {
                        self.need_input += 1;
                    } else if ty == METransformHaveOutput.0 as u32 {
                        self.have_output += 1;
                    }
                    return Ok(true);
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if Instant::now() >= end {
                        return Ok(false);
                    }
                    std::thread::sleep(Duration::from_micros(300));
                }
                Err(e) => return Err(anyhow!("Encoder event failed: {:?}", e)),
            }
        }
    }

    fn encode_async(&mut self, sample: &IMFSample) -> Result<Option<EncodedFrame>> {
        while self.need_input == 0 {
            // The previous picture took longer than we waited for it (4K keyframes do). The encoder
            // asks for more only after that one is collected; not doing so stops both sides for good.
            if self.have_output > 0 {
                self.have_output -= 1;
                if let Some(out) = unsafe { self.pull_one_output_sample()? } {
                    self.late.push_back(out);
                }
                continue;
            }
            // A blocking GetEvent here used to freeze the whole session on some drivers.
            if !self.next_event(Duration::from_millis(700))? {
                return Err(anyhow!("Encoder stalled"));
            }
        }
        unsafe { self.mft.ProcessInput(0, sample, 0)? };
        self.need_input -= 1;
        self.in_flight += 1;

        let end = Instant::now() + self.patience;
        loop {
            while self.have_output > 0 {
                self.have_output -= 1;
                if let Some(out) = unsafe { self.pull_one_output_sample()? } {
                    return Ok(Some(out));
                }
            }
            // Encoders with a pipeline ask for the next picture before handing this one out.
            let wait = if self.need_input > 0 { self.patience.min(Duration::from_millis(12)) } else { end.saturating_duration_since(Instant::now()) };
            if !self.next_event(wait)? {
                return Ok(None);
            }
        }
    }

    unsafe fn renegotiate_output_type(&mut self) -> Result<()> {
        let mut idx = 0u32;
        while let Ok(mt) = self.mft.GetOutputAvailableType(0, idx) {
            idx += 1;
            if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
                if sub == MFVideoFormat_H264 {
                    self.mft.SetOutputType(0, &mt, 0)?;
                    if let Ok(blob_len) = mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                        if blob_len > 0 && blob_len < 4096 {
                            let mut hdr = vec![0u8; blob_len as usize];
                            if mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut hdr, None).is_ok() {
                                self.cached_sps_pps = hdr;
                            }
                        }
                    }
                    let info = self.mft.GetOutputStreamInfo(0)?;
                    self.mft_provides_output_samples =
                        (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                    self.output_buf_size = info.cbSize.max(self.width * self.height);
                    return Ok(());
                }
            }
        }
        Err(anyhow!("Encoder did not expose H.264 output type on stream change"))
    }

    unsafe fn pull_one_output_sample(&mut self) -> Result<Option<EncodedFrame>> {
        for _ in 0..3 {
            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };

            if !self.mft_provides_output_samples {
                let s = MFCreateSample()?;
                let mem = MFCreateMemoryBuffer(self.output_buf_size)?;
                s.AddBuffer(&mem)?;
                out_buf.pSample = std::mem::ManuallyDrop::new(Some(s));
            }

            let mut status = 0u32;
            let hr = self.mft.ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status);

            let sample_opt = std::mem::ManuallyDrop::into_inner(out_buf.pSample);
            let _events_opt = std::mem::ManuallyDrop::into_inner(out_buf.pEvents);

            if let Err(e) = hr {
                if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                    self.renegotiate_output_type()?;
                    if self.is_async {
                        return Ok(None);
                    }
                    continue;
                }
                if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT {
                    return Ok(None);
                }
                return Err(anyhow!("Encoder ProcessOutput failed: {:?}", e));
            }

            let sample = match sample_opt {
                Some(s) => s,
                None => return Ok(None),
            };

            self.in_flight = self.in_flight.saturating_sub(1);
            let raw = copy_sample_to_vec(&sample)?;
            if raw.is_empty() {
                return Ok(None);
            }

            let (has_sps_pps, is_idr) = inspect_h264_nals(&raw, &mut self.cached_sps_pps);
            let final_data = if is_idr && !has_sps_pps && !self.cached_sps_pps.is_empty() {
                let mut combined = Vec::with_capacity(self.cached_sps_pps.len() + raw.len());
                combined.extend_from_slice(&self.cached_sps_pps);
                combined.extend_from_slice(&raw);
                combined
            } else {
                raw
            };

            return Ok(Some(EncodedFrame {
                data: final_data,
                is_keyframe: is_idr,
            }));
        }
        Ok(None)
    }
}

pub struct DecodedNv12Frame {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub uv_offset_rows: usize,
    pub data: Vec<u8>,
}

pub struct H264Decoder {
    mft: IMFTransform,
    width: usize,
    height: usize,
    stride: usize,
    uv_offset_rows: usize,
    mft_provides_samples: bool,
    output_buf_size: u32,
    frame_index: u64,
}

unsafe impl Send for H264Decoder {}

impl H264Decoder {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        ensure_mf_initialized();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

            let mft: IMFTransform =
                CoCreateInstance(&CLSID_CMS_H264_DECODER_MFT, None, CLSCTX_INPROC_SERVER)?;

            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Ok(api) = mft.cast::<ICodecAPI>() {
                let _ = api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &VARIANT::from(true));
                let _ = api.SetValue(&CODECAPI_AV_DEC_NUM_WORKER_THREADS, &VARIANT::from(0u32));
            }

            let in_type: IMFMediaType = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            mft.SetInputType(0, &in_type, 0)?;

            let mut dec = Self {
                mft,
                width: width as usize,
                height: height as usize,
                stride: width as usize,
                uv_offset_rows: height as usize,
                mft_provides_samples: false,
                output_buf_size: width * height * 3 / 2,
                frame_index: 0,
            };
            dec.select_nv12_output_type()?;
            dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(dec)
        }
    }

    unsafe fn select_nv12_output_type(&mut self) -> Result<()> {
        let mut idx = 0u32;
        while let Ok(mt) = self.mft.GetOutputAvailableType(0, idx) {
            idx += 1;
            if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
                if sub == MFVideoFormat_NV12 {
                    self.mft.SetOutputType(0, &mt, 0)?;
                    if let Ok(fs) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                        let (w, h) = unpack_u32_pair(fs);
                        if w > 0 && h > 0 {
                            self.uv_offset_rows = h as usize;
                            self.stride = mt
                                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                                .map(|s| (s as i32).unsigned_abs() as usize)
                                .unwrap_or(w as usize)
                                .max(w as usize);
                        }
                    }
                    let info = self.mft.GetOutputStreamInfo(0)?;
                    self.mft_provides_samples =
                        (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                    self.output_buf_size = info.cbSize.max((self.stride * self.uv_offset_rows * 3 / 2) as u32);
                    return Ok(());
                }
            }
        }
        Err(anyhow!("Decoder did not expose NV12 output type"))
    }

    pub fn decode(
        &mut self,
        annex_b: &[u8],
        display_width: usize,
        display_height: usize,
    ) -> Result<Option<DecodedNv12Frame>> {
        self.width = display_width;
        self.height = display_height;

        let sample = create_sample_from_bytes(annex_b, self.frame_index, 60)?;
        self.frame_index += 1;

        unsafe {
            self.mft.ProcessInput(0, &sample, 0)?;

            let mut latest: Option<DecodedNv12Frame> = None;
            for _ in 0..8 {
                let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(None),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                };

                if !self.mft_provides_samples {
                    let s = MFCreateSample()?;
                    let mem = MFCreateMemoryBuffer(self.output_buf_size)?;
                    s.AddBuffer(&mem)?;
                    out_buf.pSample = std::mem::ManuallyDrop::new(Some(s));
                }

                let mut status = 0u32;
                let hr = self.mft.ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status);
                let sample_opt = std::mem::ManuallyDrop::into_inner(out_buf.pSample);
                let _events = std::mem::ManuallyDrop::into_inner(out_buf.pEvents);

                match hr {
                    Ok(()) => {
                        if let Some(s) = sample_opt {
                            let bytes = copy_sample_to_vec(&s)?;
                            if !bytes.is_empty() {
                                latest = Some(DecodedNv12Frame {
                                    width: self.width,
                                    height: self.height,
                                    stride: self.stride,
                                    uv_offset_rows: self.uv_offset_rows,
                                    data: bytes,
                                });
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.select_nv12_output_type()?;
                        continue;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        break;
                    }
                    Err(e) => return Err(anyhow!("Decoder ProcessOutput failed: {:?}", e)),
                }
            }
            Ok(latest)
        }
    }
}

fn create_sample_from_bytes(data: &[u8], frame_index: u64, fps: u32) -> Result<IMFSample> {
    unsafe {
        let sample = MFCreateSample()?;
        let mem = MFCreateMemoryBuffer(data.len() as u32)?;
        let mut ptr: *mut u8 = std::ptr::null_mut();
        mem.Lock(&mut ptr, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        mem.Unlock()?;
        mem.SetCurrentLength(data.len() as u32)?;
        sample.AddBuffer(&mem)?;
        let dur = 10_000_000i64 / (fps.max(1) as i64);
        sample.SetSampleTime(frame_index as i64 * dur)?;
        sample.SetSampleDuration(dur)?;
        Ok(sample)
    }
}

unsafe fn copy_sample_to_vec(sample: &IMFSample) -> Result<Vec<u8>> {
    let buf = sample.ConvertToContiguousBuffer()?;
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut len = 0u32;
    buf.Lock(&mut ptr, None, Some(&mut len))?;
    let out = std::slice::from_raw_parts(ptr, len as usize).to_vec();
    buf.Unlock()?;
    Ok(out)
}

unsafe fn read_friendly_name(act: &IMFActivate) -> Option<String> {
    let mut len = 0u32;
    if act.GetStringLength(&MFT_FRIENDLY_NAME_Attribute).is_ok() {
        len = act.GetStringLength(&MFT_FRIENDLY_NAME_Attribute).unwrap_or(0);
    }
    if len == 0 || len > 256 {
        return None;
    }
    let mut wide = vec![0u16; (len + 1) as usize];
    if act
        .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut wide, None)
        .is_ok()
    {
        let s = String::from_utf16_lossy(&wide[..len as usize]);
        return Some(s);
    }
    None
}

fn inspect_h264_nals(data: &[u8], cached_sps_pps: &mut Vec<u8>) -> (bool, bool) {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut has_sps = false;
    let mut has_pps = false;
    let mut is_idr = false;
    let mut fresh_sps_pps = Vec::new();

    for idx in 0..starts.len() {
        let (sc_pos, nal_pos) = starts[idx];
        let end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if nal_pos >= end {
            continue;
        }
        let nal_type = data[nal_pos] & 0x1F;
        if nal_type == 7 {
            has_sps = true;
            fresh_sps_pps.extend_from_slice(&data[sc_pos..end]);
        } else if nal_type == 8 {
            has_pps = true;
            fresh_sps_pps.extend_from_slice(&data[sc_pos..end]);
        } else if nal_type == 5 {
            is_idr = true;
        }
    }

    if has_sps && has_pps {
        *cached_sps_pps = fresh_sps_pps;
    }

    (has_sps && has_pps, is_idr)
}
