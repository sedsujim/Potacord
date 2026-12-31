#[derive(Debug, Clone)]
pub struct BgraFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Captures the primary Windows desktop using DXGI Desktop Duplication (`IDXGIOutputDuplication`).
/// Blocks with a timeout waiting for desktop changes so idle CPU stays near 0%.
#[cfg(windows)]
pub struct DxgiCapture {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    duplication: windows::Win32::Graphics::Dxgi::IDXGIOutputDuplication,
    staging: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    width: u32,
    height: u32,
}

#[cfg(windows)]
impl DxgiCapture {
    pub fn open_primary() -> Result<Self, String> {
        use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
            ID3D11DeviceContext,
        };
        use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIOutput1};
        use windows::core::Interface;

        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;

            let device = device.ok_or_else(|| "D3D11 device missing".to_string())?;
            let context = context.ok_or_else(|| "D3D11 context missing".to_string())?;

            let dxgi_dev: IDXGIDevice = device
                .cast()
                .map_err(|e| format!("IDXGIDevice cast failed: {e}"))?;
            let adapter = dxgi_dev
                .GetAdapter()
                .map_err(|e| format!("GetAdapter failed: {e}"))?;
            let output = adapter
                .EnumOutputs(0)
                .map_err(|e| format!("EnumOutputs(0) failed: {e}"))?;
            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|e| format!("IDXGIOutput1 cast failed: {e}"))?;
            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|e| format!("DuplicateOutput failed: {e}"))?;
            let dupl_desc = duplication.GetDesc();
            let width = dupl_desc.ModeDesc.Width.max(1);
            let height = dupl_desc.ModeDesc.Height.max(1);

            Ok(Self {
                device,
                context,
                duplication,
                staging: None,
                width,
                height,
            })
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn acquire_frame(&mut self, timeout_ms: u32) -> Result<Option<BgraFrame>, String> {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
        };
        use windows::Win32::Graphics::Dxgi::DXGI_OUTDUPL_FRAME_INFO;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
        use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAIT_TIMEOUT;
        use windows::core::Interface;

        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            let res = self.duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource);
            if let Err(e) = res {
                if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(None);
                }
                return Err(format!("AcquireNextFrame failed: {e}"));
            }

            let copy_res = (|| -> Result<BgraFrame, String> {
                let res = resource.ok_or_else(|| "DXGI resource missing".to_string())?;
                let tex: ID3D11Texture2D = res
                    .cast()
                    .map_err(|e| format!("ID3D11Texture2D cast failed: {e}"))?;
                let mut tdesc = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut tdesc);
                self.width = tdesc.Width;
                self.height = tdesc.Height;

                if self.staging.is_none() {
                    let sdesc = D3D11_TEXTURE2D_DESC {
                        Width: self.width,
                        Height: self.height,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_STAGING,
                        BindFlags: 0,
                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                        MiscFlags: 0,
                    };
                    let mut stg = None;
                    self.device
                        .CreateTexture2D(&sdesc, None, Some(&mut stg))
                        .map_err(|e| format!("CreateTexture2D staging failed: {e}"))?;
                    self.staging = stg;
                }

                let staging = self.staging.as_ref().unwrap();
                self.context.CopyResource(staging, &tex);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| format!("Map staging failed: {e}"))?;

                let row_bytes = (self.width * 4) as usize;
                let mut bgra = vec![0u8; row_bytes * self.height as usize];
                let src = mapped.pData as *const u8;
                let pitch = mapped.RowPitch as usize;
                for y in 0..self.height as usize {
                    std::ptr::copy_nonoverlapping(
                        src.add(y * pitch),
                        bgra.as_mut_ptr().add(y * row_bytes),
                        row_bytes,
                    );
                }
                self.context.Unmap(staging, 0);
                Ok(BgraFrame {
                    width: self.width,
                    height: self.height,
                    bgra,
                })
            })();

            let _ = self.duplication.ReleaseFrame();
            copy_res.map(Some)
        }
    }
}

/// Converts BGRA to tightly packed NV12 scaled cleanly to `(dst_w, dst_h)` (even dimensions).
pub fn bgra_to_nv12_scaled(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let w = (dst_w & !1).max(2) as usize;
    let h = (dst_h & !1).max(2) as usize;
    let mut out = vec![0u8; w * h * 3 / 2];
    let (y_plane, uv_plane) = out.split_at_mut(w * h);
    let sw = src_w.max(1) as usize;
    let sh = src_h.max(1) as usize;
    let sx_map: Vec<usize> = (0..w).map(|x| ((x * sw) / w) * 4).collect();

    for y in 0..h {
        let sy_row = ((y * sh) / h) * sw * 4;
        let row = y * w;
        let uv_row = (y / 2) * w;
        let even_y = (y & 1) == 0;
        for x in 0..w {
            let idx = sy_row + sx_map[x];
            let b = src[idx] as i32;
            let g = src[idx + 1] as i32;
            let r = src[idx + 2] as i32;
            let yv = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_plane[row + x] = yv.clamp(16, 235) as u8;
            if even_y && (x & 1) == 0 {
                let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
                let uv_idx = uv_row + x;
                uv_plane[uv_idx] = u.clamp(16, 240) as u8;
                uv_plane[uv_idx + 1] = v.clamp(16, 240) as u8;
            }
        }
    }
    out
}

/// Converts NV12 tightly packed frame into RGBA8 for direct upload to `egui` GPU textures.
pub fn nv12_to_rgba(nv12: &[u8], width: u32, height: u32, stride: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let st = stride.max(width) as usize;
    let mut out = vec![255u8; w * h * 4];
    let uv_base = st * h;
    if nv12.len() < uv_base + st * (h / 2) {
        return out;
    }
    for y in 0..h {
        for x in 0..w {
            let yv = nv12[y * st + x] as i32 - 16;
            let uv_idx = uv_base + (y / 2) * st + (x & !1);
            let u = nv12[uv_idx] as i32 - 128;
            let v = nv12[uv_idx + 1] as i32 - 128;
            let c = 298 * yv.max(0);
            let r = (c + 409 * v + 128) >> 8;
            let g = (c - 100 * u - 208 * v + 128) >> 8;
            let b = (c + 516 * u + 128) >> 8;
            let o = (y * w + x) * 4;
            out[o] = r.clamp(0, 255) as u8;
            out[o + 1] = g.clamp(0, 255) as u8;
            out[o + 2] = b.clamp(0, 255) as u8;
            out[o + 3] = 255;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_nv12_rgba_roundtrip_smoke() {
        let bgra = vec![0u8, 0u8, 255u8, 255u8].repeat(16); // 4x4 pure red
        let nv12 = bgra_to_nv12_scaled(&bgra, 4, 4, 4, 4);
        assert_eq!(nv12.len(), 24);
        let rgba = nv12_to_rgba(&nv12, 4, 4, 4);
        assert!(rgba[0] > 200 && rgba[1] < 40 && rgba[2] < 40);
    }
}
