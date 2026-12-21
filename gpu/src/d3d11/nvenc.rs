//! NVENC 12.1 DirectX interop. One registered NV12 texture, one synchronous
//! output. The session, D3D immediate context and texture stay on one thread.
use super::Preset;
use anyhow::{ensure, Result};
use libloading::os::windows::{Library, LOAD_LIBRARY_SEARCH_SYSTEM32};
use riv_hybrid::{AccessUnit, Session, Video};
use rusty_nvenc::abi::*;
use std::{ffi::c_void, ptr};
use windows::{core::Interface, Win32::Graphics::Direct3D11::*};

pub(super) struct Nvenc {
    api: NV_ENCODE_API_FUNCTION_LIST,
    session: *mut c_void,
    registration: NV_ENC_REGISTERED_PTR,
    output: NV_ENC_OUTPUT_PTR,
    initialized: bool,
    dynamic: bool,
    // Keep the template pointer-free; install a live config only during FFI.
    init: NV_ENC_INITIALIZE_PARAMS,
    config: Box<NV_ENC_CONFIG>,
    width: u32,
    height: u32,
    pts: u64,
    _input: ID3D11Texture2D,
    _driver: Library,
}

fn ok(status: NVENCSTATUS, op: &str) -> Result<()> {
    ensure!(status == NV_ENC_SUCCESS, "{op}: NVENC status {}", status.0);
    Ok(())
}

const FORMAT: NV_ENC_BUFFER_FORMAT = NV_ENC_BUFFER_FORMAT_NV12;
const PRIMARIES: NV_ENC_VUI_COLOR_PRIMARIES = NV_ENC_VUI_COLOR_PRIMARIES_BT709;
const TRANSFER: NV_ENC_VUI_TRANSFER_CHARACTERISTIC = NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
const MATRIX: NV_ENC_VUI_MATRIX_COEFFS = NV_ENC_VUI_MATRIX_COEFFS_BT709;

fn set_vui(v: &mut NV_ENC_CONFIG_H264_VUI_PARAMETERS) {
    v.videoSignalTypePresentFlag = 1;
    v.videoFullRangeFlag = 0;
    v.colourDescriptionPresentFlag = 1;
    v.colourPrimaries = PRIMARIES;
    v.transferCharacteristics = TRANSFER;
    v.colourMatrix = MATRIX;
}

fn set_rate(rc: &mut NV_ENC_RC_PARAMS, kbps: u32, fps: u32) {
    rc.averageBitRate = kbps * 1000;
    rc.maxBitRate = rc.averageBitRate;
    rc.vbvBufferSize = 2 * rc.averageBitRate / fps;
    rc.vbvInitialDelay = rc.vbvBufferSize;
}

impl Nvenc {
    pub fn new(
        device: &ID3D11Device,
        input: ID3D11Texture2D,
        s: Session,
        codec: Video,
        kbps: u32,
        preset: Preset,
    ) -> Result<Self> {
        ensure!((64..=500_000).contains(&kbps), "bad video rate");
        // SAFETY: resolve only the system driver, keep it loaded for the life
        // of the function table. All pointers below refer to live COM objects
        // or initialized ABI 12.1 objects for the duration of each call.
        unsafe {
            let dll = Library::load_with_flags("nvEncodeAPI64.dll", LOAD_LIBRARY_SEARCH_SYSTEM32)?;
            let create = dll.get::<NvEncodeAPICreateInstanceFn>(b"NvEncodeAPICreateInstance\0")?;
            let mut api = NV_ENCODE_API_FUNCTION_LIST {
                version: NV_ENCODE_API_FUNCTION_LIST_VER,
                ..NV_ENCODE_API_FUNCTION_LIST::ZERO
            };
            ok(create(&mut api), "create API")?;
            macro_rules! require {
                ($($name:ident),+) => { $(ensure!(api.$name.is_some(), "missing {}", stringify!($name));)+ };
            }
            require!(
                nvEncOpenEncodeSessionEx,
                nvEncGetEncodePresetConfigEx,
                nvEncInitializeEncoder,
                nvEncRegisterResource,
                nvEncUnregisterResource,
                nvEncMapInputResource,
                nvEncUnmapInputResource,
                nvEncEncodePicture,
                nvEncLockBitstream,
                nvEncUnlockBitstream,
                nvEncCreateBitstreamBuffer,
                nvEncDestroyBitstreamBuffer,
                nvEncDestroyEncoder
            );
            let mut open = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
                version: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
                apiVersion: NVENCAPI_VERSION,
                deviceType: NV_ENC_DEVICE_TYPE_DIRECTX,
                device: device.as_raw(),
                ..NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS::ZERO
            };
            let mut session = ptr::null_mut();
            ok(
                api.nvEncOpenEncodeSessionEx.unwrap()(&mut open, &mut session),
                "open DX11",
            )?;
            let mut enc = Self {
                api,
                session,
                registration: ptr::null_mut(),
                output: ptr::null_mut(),
                width: s.size().width() as u32,
                height: s.size().height() as u32,
                initialized: false,
                dynamic: false,
                init: NV_ENC_INITIALIZE_PARAMS::ZERO,
                config: Box::new(NV_ENC_CONFIG::ZERO),
                pts: 0,
                _input: input,
                _driver: dll,
            };
            let guid = match codec {
                Video::Av1 => NV_ENC_CODEC_AV1_GUID,
                Video::H264 => NV_ENC_CODEC_H264_GUID,
                Video::Hevc => NV_ENC_CODEC_HEVC_GUID,
            };
            let tune = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
            let preset_guid = match preset {
                Preset::P1 => NV_ENC_PRESET_P1_GUID,
                Preset::P2 => NV_ENC_PRESET_P2_GUID,
                Preset::P3 => NV_ENC_PRESET_P3_GUID,
                Preset::P4 => NV_ENC_PRESET_P4_GUID,
                Preset::P5 => NV_ENC_PRESET_P5_GUID,
                Preset::P6 => NV_ENC_PRESET_P6_GUID,
                Preset::P7 => NV_ENC_PRESET_P7_GUID,
            };
            if let Some(query) = enc.api.nvEncGetEncodeCaps {
                let mut params = NV_ENC_CAPS_PARAM {
                    version: NV_ENC_CAPS_PARAM_VER,
                    capsToQuery: NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE,
                    ..NV_ENC_CAPS_PARAM::ZERO
                };
                let mut supported = 0;
                enc.dynamic = enc.api.nvEncReconfigureEncoder.is_some()
                    && query(session, guid, &mut params, &mut supported) == NV_ENC_SUCCESS
                    && supported != 0;
            }
            let mut preset = NV_ENC_PRESET_CONFIG {
                version: NV_ENC_PRESET_CONFIG_VER,
                presetCfg: NV_ENC_CONFIG {
                    version: NV_ENC_CONFIG_VER,
                    ..NV_ENC_CONFIG::ZERO
                },
                ..NV_ENC_PRESET_CONFIG::ZERO
            };
            ok(
                enc.api.nvEncGetEncodePresetConfigEx.unwrap()(
                    session,
                    guid,
                    preset_guid,
                    tune,
                    &mut preset,
                ),
                "get low-latency preset",
            )?;
            let cfg = &mut preset.presetCfg;
            cfg.gopLength = NVENC_INFINITE_GOPLENGTH;
            cfg.frameIntervalP = 1;
            let rc = &mut cfg.rcParams;
            rc.rateControlMode = NV_ENC_PARAMS_RC_CBR;
            set_rate(rc, kbps, s.fps().into());
            rc.lookaheadDepth = 0;
            rc.bitfields = NV_ENC_RC_PARAMS::enableLookahead.insert(rc.bitfields, 0);
            rc.bitfields = NV_ENC_RC_PARAMS::enableExtLookahead.insert(rc.bitfields, 0);
            rc.bitfields = NV_ENC_RC_PARAMS::zeroReorderDelay.insert(rc.bitfields, 1);
            // Only access the preset union member selected by `guid`.
            match codec {
                Video::Av1 => {
                    let c = &mut cfg.encodeCodecConfig.av1Config;
                    c.idrPeriod = cfg.gopLength;
                    c.bitfields = NV_ENC_CONFIG_AV1::repeatSeqHdr.insert(c.bitfields, 1);
                    c.bitfields = NV_ENC_CONFIG_AV1::chromaFormatIDC.insert(c.bitfields, 1);
                    c.colorPrimaries = PRIMARIES;
                    c.transferCharacteristics = TRANSFER;
                    c.matrixCoefficients = MATRIX;
                    c.colorRange = 0;
                }
                Video::Hevc => {
                    let c = &mut cfg.encodeCodecConfig.hevcConfig;
                    c.idrPeriod = cfg.gopLength;
                    c.bitfields = NV_ENC_CONFIG_HEVC::repeatSPSPPS.insert(c.bitfields, 1);
                    c.bitfields = NV_ENC_CONFIG_HEVC::chromaFormatIDC.insert(c.bitfields, 1);
                    set_vui(&mut c.hevcVUIParameters);
                }
                Video::H264 => {
                    let c = &mut cfg.encodeCodecConfig.h264Config;
                    c.idrPeriod = cfg.gopLength;
                    c.bitfields = NV_ENC_CONFIG_H264::repeatSPSPPS.insert(c.bitfields, 1);
                    c.chromaFormatIDC = 1;
                    set_vui(&mut c.h264VUIParameters);
                    // This IP-only stream has no presentation reordering. Signal
                    // max_num_reorder_frames=0 in the SPS; otherwise decoders can
                    // wait for an entire DPB before displaying even the first IDR.
                    c.h264VUIParameters.bitstreamRestrictionFlag = 1;
                }
            }
            let mut init = NV_ENC_INITIALIZE_PARAMS {
                version: NV_ENC_INITIALIZE_PARAMS_VER,
                encodeGUID: guid,
                presetGUID: preset_guid,
                tuningInfo: tune,
                encodeWidth: enc.width,
                encodeHeight: enc.height,
                darWidth: enc.width,
                darHeight: enc.height,
                frameRateNum: u32::from(s.fps()),
                frameRateDen: 1,
                enablePTD: 1,
                encodeConfig: cfg,
                ..NV_ENC_INITIALIZE_PARAMS::ZERO
            };
            ok(
                enc.api.nvEncInitializeEncoder.unwrap()(session, &mut init),
                "initialize",
            )?;
            enc.initialized = true;
            init.encodeConfig = ptr::null_mut();
            enc.init = init;
            *enc.config = *cfg;
            let mut reg = NV_ENC_REGISTER_RESOURCE {
                version: NV_ENC_REGISTER_RESOURCE_VER,
                resourceType: NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX,
                width: enc.width,
                height: enc.height,
                bufferFormat: FORMAT,
                resourceToRegister: enc._input.as_raw(),
                ..NV_ENC_REGISTER_RESOURCE::ZERO
            };
            ok(
                enc.api.nvEncRegisterResource.unwrap()(session, &mut reg),
                "register NV12",
            )?;
            enc.registration = reg.registeredResource;
            let mut out = NV_ENC_CREATE_BITSTREAM_BUFFER {
                version: NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
                ..NV_ENC_CREATE_BITSTREAM_BUFFER::ZERO
            };
            ok(
                enc.api.nvEncCreateBitstreamBuffer.unwrap()(session, &mut out),
                "create output",
            )?;
            enc.output = out.bitstreamBuffer;
            Ok(enc)
        }
    }

    pub fn dynamic(&self) -> bool {
        self.dynamic
    }

    pub fn kbps(&self) -> u32 {
        self.config.rcParams.averageBitRate / 1000
    }

    pub fn set_bitrate(&mut self, kbps: u32) -> Result<bool> {
        ensure!((64..=500_000).contains(&kbps), "bad video rate");
        if kbps == self.kbps() {
            return Ok(false);
        }
        ensure!(self.dynamic, "NVENC dynamic bitrate unavailable");
        let mut next = self.config.clone();
        set_rate(&mut next.rcParams, kbps, self.init.frameRateNum);
        let mut request = NV_ENC_RECONFIGURE_PARAMS {
            version: NV_ENC_RECONFIGURE_PARAMS_VER,
            reInitEncodeParams: self.init,
            ..NV_ENC_RECONFIGURE_PARAMS::ZERO
        };
        request.reInitEncodeParams.encodeConfig = &mut *next;
        // SAFETY: called between synchronous access units, with no mapped
        // resource. Both structures live until the call returns. No reset,
        // no forced IDR and no changes to GOP, device or format.
        unsafe {
            ok(
                self.api.nvEncReconfigureEncoder.unwrap()(self.session, &mut request),
                "reconfigure bitrate",
            )?;
        }
        self.config = next;
        Ok(true)
    }

    pub fn encode(&mut self, reset: bool) -> Result<AccessUnit> {
        // SAFETY: exclusive access through the complete map -> submit ->
        // lock -> copy -> unlock -> unmap sequence. Never reuse delayed input.
        unsafe {
            let mut m = NV_ENC_MAP_INPUT_RESOURCE {
                version: NV_ENC_MAP_INPUT_RESOURCE_VER,
                registeredResource: self.registration,
                ..NV_ENC_MAP_INPUT_RESOURCE::ZERO
            };
            ok(
                self.api.nvEncMapInputResource.unwrap()(self.session, &mut m),
                "map input",
            )?;
            let result = self.submit(m.mappedResource, reset);
            ok(
                self.api.nvEncUnmapInputResource.unwrap()(self.session, m.mappedResource),
                "unmap input",
            )?;
            result
        }
    }

    unsafe fn submit(&mut self, input: NV_ENC_INPUT_PTR, reset: bool) -> Result<AccessUnit> {
        let flags = if reset {
            NV_ENC_PIC_FLAG_FORCEIDR.0 | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS.0
        } else {
            0
        };
        let mut pic = NV_ENC_PIC_PARAMS {
            version: NV_ENC_PIC_PARAMS_VER,
            inputBuffer: input,
            bufferFmt: FORMAT,
            inputWidth: self.width,
            inputHeight: self.height,
            encodePicFlags: flags,
            inputTimeStamp: self.pts,
            inputDuration: 1,
            outputBitstream: self.output,
            pictureStruct: NV_ENC_PIC_STRUCT_FRAME,
            ..NV_ENC_PIC_PARAMS::ZERO
        };
        ok(
            self.api.nvEncEncodePicture.unwrap()(self.session, &mut pic),
            "encode",
        )?;
        let mut lock = NV_ENC_LOCK_BITSTREAM {
            version: NV_ENC_LOCK_BITSTREAM_VER,
            outputBitstream: self.output,
            ..NV_ENC_LOCK_BITSTREAM::ZERO
        };
        ok(
            self.api.nvEncLockBitstream.unwrap()(self.session, &mut lock),
            "lock output",
        )?;
        let n = lock.bitstreamSizeInBytes as usize;
        let ptr = lock.bitstreamBufferPtr.cast::<u8>();
        let bytes = if ptr.is_null() || n > (self.width * self.height * 3 + 65536) as usize {
            Vec::new()
        } else {
            // The driver owns this many initialized bytes until unlock.
            std::slice::from_raw_parts(ptr, n).to_vec()
        };
        ok(
            self.api.nvEncUnlockBitstream.unwrap()(self.session, self.output),
            "unlock output",
        )?;
        ensure!(
            lock.outputTimeStamp == self.pts && !bytes.is_empty(),
            "delayed or empty access unit"
        );
        self.pts += 1;
        Ok(AccessUnit {
            bytes,
            key: lock.pictureType == NV_ENC_PIC_TYPE_IDR,
        })
    }
}

impl Drop for Nvenc {
    fn drop(&mut self) {
        // SAFETY: handles are installed only after successful creation. No
        // outstanding calls, and COM and DLL guards are alive throughout Drop.
        unsafe {
            if self.initialized {
                let mut eos = NV_ENC_PIC_PARAMS {
                    version: NV_ENC_PIC_PARAMS_VER,
                    encodePicFlags: NV_ENC_PIC_FLAG_EOS.0,
                    ..NV_ENC_PIC_PARAMS::ZERO
                };
                self.api.nvEncEncodePicture.unwrap()(self.session, &mut eos);
            }
            if !self.output.is_null() {
                self.api.nvEncDestroyBitstreamBuffer.unwrap()(self.session, self.output);
            }
            if !self.registration.is_null() {
                self.api.nvEncUnregisterResource.unwrap()(self.session, self.registration);
            }
            self.api.nvEncDestroyEncoder.unwrap()(self.session);
        }
    }
}
