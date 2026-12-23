//! Reads one monitor and scales it to the size being sent. Frames come out as NV12, which the encoder takes.
use crate::Res;
use serde::Serialize;
use std::mem::ManuallyDrop;
use windows::Win32::Foundation::{HMODULE, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows::core::{BOOL, Interface};

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Monitor {
    pub id: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

/// Every monitor, left to right. The calling thread must be DPI aware, or sizes come back scaled.
pub fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn add(m: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `list` is the Vec below, and the size field says this is the extended struct.
        unsafe {
            if GetMonitorInfoW(m, (&raw mut info).cast()).as_bool() {
                let r = info.monitorInfo.rcMonitor;
                (*(list.0 as *mut Vec<Monitor>)).push(Monitor {
                    id: wide_to_string(&info.szDevice),
                    x: r.left,
                    y: r.top,
                    width: r.right - r.left,
                    height: r.bottom - r.top,
                    primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                });
            }
        }
        TRUE
    }
    let mut list: Vec<Monitor> = Vec::new();
    // SAFETY: the callback only runs during this call.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(add), LPARAM(&raw mut list as isize)) };
    list.sort_by_key(|m| (m.x, m.y));
    list
}

fn wide_to_string(s: &[u16]) -> String {
    String::from_utf16_lossy(s.split(|c| *c == 0).next().unwrap_or_default())
}

/// The size to send: never larger than the monitor, and even, because NV12 stores colour for 2x2 blocks.
pub fn fit(m: &Monitor, max_side: u32) -> (u32, u32) {
    let (w, h) = (m.width as u32, m.height as u32);
    // The longer side is limited, so a monitor standing upright is not sent larger than a wide one.
    let scale = (max_side as f64 / w.max(h) as f64).min(1.0);
    let even = |v: u32| ((v as f64 * scale) as u32).max(64) & !1;
    (even(w), even(h))
}

pub enum Capture {
    /// Fast: the graphics card copies, scales and converts, and Windows says when something changed.
    Dxgi(Box<Dxgi>),
    /// Works on every display, including virtual machines without a graphics driver.
    Gdi(Gdi),
}

impl Capture {
    /// Returns with the first picture already read.
    pub fn open(m: &Monitor, size: (u32, u32)) -> Res<Self> {
        if let Ok(mut d) = Dxgi::open(m, size) {
            for _ in 0..10 {
                if d.next(50)? {
                    return Ok(Self::Dxgi(Box::new(d)));
                }
            }
        }
        let mut g = Gdi::open(m, size)?;
        g.next(0)?;
        Ok(Self::Gdi(g))
    }

    /// Waits up to `ms` for a change. `false` means the picture is the same as last time.
    /// An error means the display changed or is locked; open it again.
    pub fn next(&mut self, ms: u32) -> Res<bool> {
        match self {
            Self::Dxgi(d) => d.next(ms),
            Self::Gdi(g) => g.next(ms),
        }
    }

    pub fn picture(&self) -> &[u8] {
        match self {
            Self::Dxgi(d) => &d.nv12,
            Self::Gdi(g) => &g.nv12,
        }
    }
}

pub struct Dxgi {
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    video: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    from: ID3D11VideoProcessorInputView,
    to: ID3D11VideoProcessorOutputView,
    copy: ID3D11Texture2D,
    scaled: ID3D11Texture2D,
    readable: ID3D11Texture2D,
    size: (u32, u32),
    nv12: Vec<u8>,
}

impl Dxgi {
    pub fn open(m: &Monitor, size: (u32, u32)) -> Res<Self> {
        // SAFETY: plain COM calls; every out pointer is a live local.
        unsafe {
            let output = find_output(&m.id)?;
            let adapter: IDXGIAdapter = output.GetParent()?;
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let (device, context) = (device.ok_or("no device")?, context.ok_or("no device")?);
            let duplication = output.DuplicateOutput(&device)?;
            // The size before any rotation, which is how the picture arrives.
            let desc = duplication.GetDesc();
            let (w, h) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
            let texture = |(w, h): (u32, u32), format, staging: bool| -> Res<ID3D11Texture2D> {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: if staging { D3D11_USAGE_STAGING } else { D3D11_USAGE_DEFAULT },
                    BindFlags: if staging { 0 } else { D3D11_BIND_RENDER_TARGET.0 as u32 },
                    CPUAccessFlags: if staging { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 },
                    MiscFlags: 0,
                };
                let mut t = None;
                device.CreateTexture2D(&desc, None, Some(&mut t))?;
                Ok(t.ok_or("no texture")?)
            };
            let copy = texture((w, h), DXGI_FORMAT_B8G8R8A8_UNORM, false)?;
            let scaled = texture(size, DXGI_FORMAT_NV12, false)?;
            let readable = texture(size, DXGI_FORMAT_NV12, true)?;

            let maker: ID3D11VideoDevice = device.cast()?;
            let rate = DXGI_RATIONAL { Numerator: 30, Denominator: 1 };
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: w,
                InputHeight: h,
                OutputFrameRate: rate,
                OutputWidth: size.0,
                OutputHeight: size.1,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
            };
            let kinds = maker.CreateVideoProcessorEnumerator(&content)?;
            let processor = maker.CreateVideoProcessor(&kinds, 0)?;
            let (mut from, mut to) = (None, None);
            let input = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            maker.CreateVideoProcessorInputView(&copy, &kinds, &input, Some(&mut from))?;
            let out = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            maker.CreateVideoProcessorOutputView(&scaled, &kinds, &out, Some(&mut to))?;

            let video: ID3D11VideoContext = context.cast()?;
            video.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let turn = match desc.Rotation {
                DXGI_MODE_ROTATION_ROTATE90 => D3D11_VIDEO_PROCESSOR_ROTATION_90,
                DXGI_MODE_ROTATION_ROTATE180 => D3D11_VIDEO_PROCESSOR_ROTATION_180,
                DXGI_MODE_ROTATION_ROTATE270 => D3D11_VIDEO_PROCESSOR_ROTATION_270,
                _ => D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
            };
            video.VideoProcessorSetStreamRotation(&processor, 0, turn != D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY, turn);
            // Full-range RGB in, BT.709 studio range out: the matrix is bit 2, the range bits 4 and 5.
            video.VideoProcessorSetStreamColorSpace(&processor, 0, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 });
            let studio_709 = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 | 1 << 4 };
            video.VideoProcessorSetOutputColorSpace(&processor, &studio_709);
            Ok(Self {
                context,
                duplication,
                video,
                processor,
                from: from.ok_or("no view")?,
                to: to.ok_or("no view")?,
                copy,
                scaled,
                readable,
                size,
                nv12: Vec::new(),
            })
        }
    }

    fn next(&mut self, ms: u32) -> Res<bool> {
        let (mut info, mut image) = (DXGI_OUTDUPL_FRAME_INFO::default(), None);
        // SAFETY: plain COM calls; the mapped pointer is only read between Map and Unmap.
        unsafe {
            match self.duplication.AcquireNextFrame(ms, &mut info, &mut image) {
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
                r => r?,
            }
            // Zero means only the pointer moved. It is also zero for the first frame, which is black.
            let changed = info.LastPresentTime != 0;
            if let (true, Some(image)) = (changed, &image) {
                self.context.CopyResource(&self.copy, &image.cast::<ID3D11Texture2D>()?);
            }
            self.duplication.ReleaseFrame()?;
            if !changed {
                return Ok(false);
            }
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: TRUE,
                pInputSurface: ManuallyDrop::new(Some(self.from.clone())),
                ..Default::default()
            };
            let done = self.video.VideoProcessorBlt(&self.processor, &self.to, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            done?;
            self.context.CopyResource(&self.readable, &self.scaled);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&self.readable, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let (w, h) = (self.size.0 as usize, self.size.1 as usize);
            self.nv12.resize(w * h * 3 / 2, 0);
            // Brightness rows, then half as many colour rows, all with the same padding.
            for (y, row) in self.nv12.chunks_exact_mut(w).enumerate() {
                let from = map.pData.cast::<u8>().add(y * map.RowPitch as usize);
                row.copy_from_slice(std::slice::from_raw_parts(from, w));
            }
            self.context.Unmap(&self.readable, 0);
        }
        Ok(true)
    }
}

fn find_output(id: &str) -> Res<IDXGIOutput1> {
    // SAFETY: plain COM calls.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        for a in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(a) else {
                break;
            };
            for o in 0.. {
                let Ok(output) = adapter.EnumOutputs(o) else {
                    break;
                };
                if wide_to_string(&output.GetDesc()?.DeviceName) == id {
                    return Ok(output.cast()?);
                }
            }
        }
    }
    Err("that monitor is not connected".into())
}

pub struct Gdi {
    screen: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    pixels: *const u8,
    monitor: Monitor,
    size: (u32, u32),
    nv12: Vec<u8>,
}

impl Gdi {
    pub fn open(m: &Monitor, size: (u32, u32)) -> Res<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.0 as i32,
                // Negative puts the top row first.
                biHeight: -(size.1 as i32),
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = std::ptr::null_mut();
        // SAFETY: handles are released in Drop, and the pixels live as long as the bitmap.
        unsafe {
            let screen = GetDC(None);
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut pixels, None, 0)?;
            SelectObject(memory, bitmap.into());
            SetStretchBltMode(memory, HALFTONE);
            Ok(Self { screen, memory, bitmap, pixels: pixels.cast(), monitor: m.clone(), size, nv12: Vec::new() })
        }
    }

    pub fn next(&mut self, ms: u32) -> Res<bool> {
        let (m, (w, h)) = (&self.monitor, self.size);
        // SAFETY: the bitmap holds w * h four-byte pixels.
        let bgra = unsafe {
            StretchBlt(self.memory, 0, 0, w as i32, h as i32, Some(self.screen), m.x, m.y, m.width, m.height, SRCCOPY)
                .ok()?;
            let _ = GdiFlush();
            std::slice::from_raw_parts(self.pixels, (w * h * 4) as usize)
        };
        let new = to_nv12(bgra, w as usize, h as usize);
        if new == self.nv12 {
            // Windows cannot say when something changes here, so look again after a pause.
            std::thread::sleep(std::time::Duration::from_millis(ms.into()));
            return Ok(false);
        }
        self.nv12 = new;
        Ok(true)
    }
}

impl Drop for Gdi {
    fn drop(&mut self) {
        // SAFETY: created in `open` and not used again.
        unsafe {
            let _ = DeleteDC(self.memory);
            let _ = DeleteObject(self.bitmap.into());
            ReleaseDC(None, self.screen);
        }
    }
}

/// BT.709 studio range, the same as the graphics card path.
fn to_nv12(bgra: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0; w * h * 3 / 2];
    let (luma, chroma) = out.split_at_mut(w * h);
    for (px, y) in bgra.as_chunks::<4>().0.iter().zip(luma) {
        let [b, g, r] = [px[0], px[1], px[2]].map(i32::from);
        *y = (16 + ((47 * r + 157 * g + 16 * b + 128) >> 8)) as u8;
    }
    for (row, uv) in chroma.chunks_exact_mut(w).enumerate() {
        for x in (0..w).step_by(2) {
            let at = |dx: usize, dy: usize, c: usize| i32::from(bgra[((row * 2 + dy) * w + x + dx) * 4 + c]);
            let [b, g, r] = [0, 1, 2].map(|c| (at(0, 0, c) + at(1, 0, c) + at(0, 1, c) + at(1, 1, c)) / 4);
            uv[x] = (128 + ((-26 * r - 86 * g + 112 * b + 128) >> 8)) as u8;
            uv[x + 1] = (128 + ((112 * r - 102 * g - 10 * b + 128) >> 8)) as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_convert_to_video_levels() {
        let solid = |b, g, r| to_nv12(&[b, g, r, 0].repeat(4), 2, 2);
        assert_eq!(solid(0, 0, 0), [16, 16, 16, 16, 128, 128]);
        assert_eq!(solid(255, 255, 255), [235, 235, 235, 235, 128, 128]);
        // Red: the last value, Cr, is at its maximum.
        assert!(solid(0, 0, 255)[5] >= 239);
    }

    #[test]
    fn sizes_fit_and_stay_even() {
        let m = |width, height| Monitor { id: String::new(), x: 0, y: 0, width, height, primary: true };
        assert_eq!(fit(&m(3840, 2400), 1920), (1920, 1200));
        assert_eq!(fit(&m(2160, 3840), 1920), (1080, 1920));
        assert_eq!(fit(&m(1367, 769), 1920), (1366, 768));
    }
}
