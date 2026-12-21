use super::{nvenc::Nvenc, pixels::pack, Preset};
use anyhow::{ensure, Context, Result};
use riv_hybrid::{AccessUnit, Region, Session, Size};
use std::mem::ManuallyDrop;
use std::sync::Arc;
use windows::{
    core::Interface,
    Win32::Graphics::{
        Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0},
        Direct3D11::*,
        Dxgi::{Common::*, *},
    },
};

const NVIDIA_VENDOR_ID: u32 = 0x10de;

pub struct Device {
    pub(super) device: ID3D11Device,
    pub(super) ctx: ID3D11DeviceContext,
    pub(super) size: Size,
    shared: Option<ID3D11Multithread>,
}

pub(super) struct ComputeGuard<'a>(Option<&'a ID3D11Multithread>);

impl Drop for ComputeGuard<'_> {
    fn drop(&mut self) {
        if let Some(lock) = self.0 {
            // SAFETY: paired with Enter below, on this same thread.
            unsafe { lock.Leave() };
        }
    }
}

/// Immutable capture lease. The last published and last lossless texture
/// can outlive the call that submitted them.
#[derive(Clone)]
pub struct Frame {
    pub(super) tex: ID3D11Texture2D,
    pub(super) view: ID3D11ShaderResourceView,
    pub(super) owner: ID3D11Device,
    pub(super) size: Size,
    // A COM reference alone cannot stop an application pool reusing a texture.
    lease: Option<Arc<dyn Send + Sync>>,
}

impl Device {
    /// Standalone test device. For a host renderer use its device instead.
    pub fn nvidia(size: Size) -> Result<Self> {
        // SAFETY: the factory and owned adapter references outlive device creation.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            for index in 0.. {
                let adapter = factory
                    .EnumAdapters1(index)
                    .context("NVIDIA adapter not found")?;
                if adapter.GetDesc1()?.VendorId != NVIDIA_VENDOR_ID {
                    continue;
                }
                let mut device = None;
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    Some(&[D3D_FEATURE_LEVEL_11_0]),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    None,
                )?;
                return Self::attach(device.context("no D3D device")?, size);
            }
        }
        unreachable!()
    }

    /// # Safety
    /// Serialize immediate-context access on this thread. Compute shader,
    /// SRV 0..2, constant buffer 0 and UAV 0 are scratch state for this pipeline.
    pub unsafe fn attach(device: ID3D11Device, size: Size) -> Result<Self> {
        let ctx = device.GetImmediateContext()?;
        Ok(Self {
            device,
            ctx,
            size,
            shared: None,
        })
    }

    /// Attach a capture device shared by multiple streams. D3D11 protects
    /// individual calls; also serialize each bind/dispatch/unbind sequence.
    ///
    /// # Safety
    /// Keep multithread protection enabled. Other users must not rely on the
    /// compute slots listed on `attach` remaining bound across submissions.
    pub unsafe fn attach_shared(device: ID3D11Device, size: Size) -> Result<Self> {
        let ctx = device.GetImmediateContext()?;
        let lock: ID3D11Multithread = ctx.cast()?;
        ensure!(
            lock.GetMultithreadProtected().as_bool(),
            "unprotected D3D11 context"
        );
        Ok(Self {
            device,
            ctx,
            size,
            shared: Some(lock),
        })
    }

    pub(super) fn lock_compute(&self) -> ComputeGuard<'_> {
        if let Some(lock) = &self.shared {
            // SAFETY: attach_shared checked protection and the guard is local
            // to the dispatch. Never hold the lock while waiting on NVENC.
            unsafe { lock.Enter() };
        }
        ComputeGuard(self.shared.as_ref())
    }

    pub(super) fn check_nvenc_adapter(&self) -> Result<()> {
        let dxgi: IDXGIDevice = self.device.cast()?;
        // SAFETY: query the adapter of this live device, not the system default.
        let adapter = unsafe { dxgi.GetAdapter()?.GetDesc()? };
        ensure!(
            adapter.VendorId == NVIDIA_VENDOR_ID,
            "NVENC requires an NVIDIA adapter"
        );
        Ok(())
    }

    pub(super) fn desc(&self) -> D3D11_TEXTURE2D_DESC {
        D3D11_TEXTURE2D_DESC {
            Width: self.size.width() as u32,
            Height: self.size.height() as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        }
    }

    /// # Safety
    /// The allocation must stay immutable while any Frame clone exists,
    /// including those retained by the encoder. A duplicated desktop texture
    /// invalidated by ReleaseFrame is NOT such a lease.
    pub unsafe fn import(&self, tex: ID3D11Texture2D) -> Result<Frame> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut desc);
        let own = self.desc();
        ensure!(
            tex.GetDevice()? == self.device
                && desc.Format == own.Format
                && desc.Width == own.Width
                && desc.Height == own.Height
                && desc.ArraySize == 1
                && desc.MipLevels == 1
                && desc.SampleDesc.Count == 1,
            "incompatible BGRA texture"
        );
        let mut view = None;
        self.device
            .CreateShaderResourceView(&tex, None, Some(&mut view))?;
        Ok(Frame {
            tex,
            view: view.context("no input SRV")?,
            owner: self.device.clone(),
            size: self.size,
            lease: None,
        })
    }

    /// Import a pooled texture. Every retained reference holds `lease`, even
    /// after a switch to video, until neither prediction chain needs it.
    ///
    /// # Safety
    /// As for `import`: the producer must not modify or invalidate `tex`
    /// until all copies of the lease are released.
    pub unsafe fn import_leased(
        &self,
        tex: ID3D11Texture2D,
        lease: Arc<dyn Send + Sync>,
    ) -> Result<Frame> {
        let mut frame = self.import(tex)?;
        frame.lease = Some(lease);
        Ok(frame)
    }

    /// Upload synthetic data for testing only. Not part of the submission path.
    pub fn upload(&self, rgb: &[u8]) -> Result<Frame> {
        ensure!(rgb.len() == self.size.bytes(), "wrong source size");
        let mut pixels = vec![[0; 4]; rgb.len() / 3];
        pack(rgb, &mut pixels);
        let desc = D3D11_TEXTURE2D_DESC {
            BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
            ..self.desc()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: desc.Width * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        // SAFETY: one fully initialized BGRA subresource, never modified after creation.
        unsafe {
            self.device
                .CreateTexture2D(&desc, Some(&data), Some(&mut tex))?;
            self.import(tex.context("missing test texture")?)
        }
    }
}

pub(super) struct VideoPath {
    pub requested_kbps: u32,
    pub(super) session: Session,
    preset: Preset,
    full: Option<Pipe>,
    crop: Option<(Region, Pipe, u32)>,
}

struct Pipe {
    encoder: Nvenc,
    device: ID3D11VideoDevice,
    ctx: ID3D11VideoContext1,
    formats: ID3D11VideoProcessorEnumerator,
    convert: ID3D11VideoProcessor,
    view: ID3D11VideoProcessorOutputView,
}

impl VideoPath {
    pub fn new(d: &Device, s: Session, kbps: u32, preset: Preset) -> Result<Self> {
        Ok(Self {
            requested_kbps: kbps,
            session: s,
            preset,
            full: s
                .video()
                .map(|_| Pipe::new(d, s, kbps, preset, None))
                .transpose()?,
            crop: None,
        })
    }

    pub fn kbps(&self) -> u32 {
        self.full.as_ref().map_or(0, |pipe| pipe.encoder.kbps())
    }

    pub fn dynamic(&self) -> bool {
        self.full
            .as_ref()
            .is_some_and(|pipe| pipe.encoder.dynamic())
    }

    pub fn set_bitrate(&mut self, kbps: u32) -> Result<bool> {
        let Some(full) = self.full.as_mut() else {
            return Ok(false);
        };
        let changed = full.encoder.set_bitrate(kbps)?;
        self.requested_kbps = kbps;
        Ok(changed)
    }

    pub fn encode(&mut self, frame: &Frame, key: bool) -> Result<AccessUnit> {
        self.full
            .as_mut()
            .context("video disabled")?
            .encode(frame, key)
    }

    pub fn encode_region(
        &mut self,
        d: &Device,
        frame: &Frame,
        r: Region,
        key: bool,
        rgb: Option<&[u8]>,
    ) -> Result<AccessUnit> {
        let size = self.session.region_size(r)?;
        let create = self.crop.as_ref().is_none_or(|(old, ..)| *old != r);
        if create {
            ensure!(key, "crop changed without reset");
            self.crop = None;
            let s = Session::new(1, size, self.session.fps(), self.session.video())?;
            let percent = self.session.region_percent(r, rgb)?;
            let rate = (self.requested_kbps * percent / 100).max(64);
            self.crop = Some((r, Pipe::new(d, s, rate, self.preset, Some(r))?, percent));
        }
        let (_, pipe, percent) = self.crop.as_mut().unwrap();
        if !create && key && rgb.is_some() && pipe.encoder.dynamic() {
            *percent = self.session.region_percent(r, rgb)?;
        }
        let rate = (self.requested_kbps * *percent / 100).max(64);
        if pipe.encoder.kbps() != rate {
            pipe.encoder.set_bitrate(rate)?;
        }
        pipe.encode(frame, key)
    }
}

impl Pipe {
    fn new(
        d: &Device,
        s: Session,
        kbps: u32,
        preset: Preset,
        crop: Option<Region>,
    ) -> Result<Self> {
        let codec = s.video().context("select a hardware codec")?;
        let device: ID3D11VideoDevice = d.device.cast()?;
        let ctx: ID3D11VideoContext1 = d.ctx.cast()?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: s.size().width() as u32,
            Height: s.size().height() as u32,
            Format: DXGI_FORMAT_NV12,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..d.desc()
        };
        let rate = DXGI_RATIONAL {
            Numerator: s.fps().into(),
            Denominator: 1,
        };
        // SAFETY: all resources use the same device. Input covers the desktop;
        // output and NVENC use the validated, unscaled rectangle dimensions.
        unsafe {
            let formats =
                device.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: rate,
                    InputWidth: d.size.width() as u32,
                    InputHeight: d.size.height() as u32,
                    OutputFrameRate: rate,
                    OutputWidth: desc.Width,
                    OutputHeight: desc.Height,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                })?;
            let convert = device.CreateVideoProcessor(&formats, 0)?;
            if let Some(r) = crop {
                let src = windows::Win32::Foundation::RECT {
                    left: r.left as i32,
                    top: r.top as i32,
                    right: r.right as i32,
                    bottom: r.bottom as i32,
                };
                ctx.VideoProcessorSetStreamSourceRect(&convert, 0, true, Some(&src));
            }
            ctx.VideoProcessorSetStreamFrameFormat(
                &convert,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            ctx.VideoProcessorSetStreamAutoProcessingMode(&convert, 0, false);
            ctx.VideoProcessorSetStreamColorSpace1(
                &convert,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            ctx.VideoProcessorSetOutputColorSpace1(
                &convert,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            let mut out = None;
            d.device.CreateTexture2D(&desc, None, Some(&mut out))?;
            let tex = out.context("missing NV12 surface")?;
            let mut view = None;
            device.CreateVideoProcessorOutputView(
                &tex,
                &formats,
                &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut view),
            )?;
            let encoder = Nvenc::new(&d.device, tex, s, codec, kbps, preset)?;
            Ok(Self {
                encoder,
                device,
                ctx,
                formats,
                convert,
                view: view.context("no NV12 view")?,
            })
        }
    }

    pub fn encode(&mut self, frame: &Frame, key: bool) -> Result<AccessUnit> {
        // SAFETY: input is an immutable, validated texture. The previous
        // synchronous NVENC call unmapped the output before we reuse it.
        unsafe {
            let mut input = None;
            self.device.CreateVideoProcessorInputView(
                &frame.tex,
                &self.formats,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut input),
            )?;
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(input.context("no VP input")?)),
                ..Default::default()
            };
            let r = self.ctx.VideoProcessorBlt(
                &self.convert,
                &self.view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            r?;
        }
        self.encoder.encode(key)
    }
}
