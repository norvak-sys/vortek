//! Windows Graphics Capture single-frame backend.
//!
//! Capture is strictly opt-in (`--allow-capture`), reads exactly one frame through
//! a `Direct3D11CaptureFramePool`, reduces it to a digest/luma summary and never
//! writes or keeps the pixels.

use std::ffi::c_void;
use std::time::Instant;

use windows::core::{Interface, HSTRING};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::RoGetActivationFactory;

use crate::contract::CaptureInfo;

const FIRST_FRAME_TIMEOUT_MS: u64 = 2500;

/// Capture one frame of `hwnd` with Windows Graphics Capture. Returns metadata only.
pub fn capture_window_once(hwnd: u64, opt_in: bool) -> Result<CaptureInfo, String> {
    if !opt_in {
        return Err("capture_disabled: explicit opt-in required".into());
    }
    if hwnd == 0 {
        return Err("no_foreground_window".into());
    }
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_initialized = hr.is_ok();
    let result = capture_inner(hwnd as usize as *mut c_void);
    if com_initialized {
        unsafe { CoUninitialize() };
    }
    result
}

fn capture_inner(raw_hwnd: *mut c_void) -> Result<CaptureInfo, String> {
    let hwnd = HWND(raw_hwnd);
    let started = Instant::now();

    // 1. Direct3D 11 device with BGRA support (required by WGC).
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| format!("d3d11_create_device: {e}"))?;
    }
    let device = device.ok_or("d3d11 device missing")?;
    let context = context.ok_or("d3d11 context missing")?;
    let dxgi_device: IDXGIDevice = device
        .cast()
        .map_err(|e| format!("dxgi_device_cast: {e}"))?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
        .map_err(|e| format!("create_direct3d11_device: {e}"))?;
    let direct3d_device: IDirect3DDevice = inspectable
        .cast()
        .map_err(|e| format!("winrt_direct3d_device_cast: {e}"))?;

    // 2. Capture item for the target window.
    let interop: IGraphicsCaptureItemInterop = unsafe {
        RoGetActivationFactory(&HSTRING::from(
            "Windows.Graphics.Capture.GraphicsCaptureItem",
        ))
        .map_err(|e| format!("capture_item_factory: {e}"))?
    };
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
        .map_err(|e| format!("create_capture_item: {e}"))?;
    let size = item.Size().map_err(|e| format!("capture_item_size: {e}"))?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err(format!(
            "invalid_capture_size: {}x{}",
            size.Width, size.Height
        ));
    }

    // 3. Free-threaded frame pool and session.
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &direct3d_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        size,
    )
    .map_err(|e| format!("create_frame_pool: {e}"))?;
    let session = pool
        .CreateCaptureSession(&item)
        .map_err(|e| format!("create_capture_session: {e}"))?;
    let _ = session.SetIsCursorCaptureEnabled(false);
    let _ = session.SetIsBorderRequired(false);
    session.StartCapture().map_err(|e| format!("start_capture: {e}"))?;

    // 4. Wait for exactly one frame.
    let frame = loop {
        match pool.TryGetNextFrame() {
            Ok(frame) => break frame,
            Err(_) if started.elapsed().as_millis() as u64 >= FIRST_FRAME_TIMEOUT_MS => {
                let _ = session.Close();
                let _ = pool.Close();
                return Err("capture_timeout: no frame arrived".into());
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    };
    let first_frame_ms = started.elapsed().as_millis() as u64;

    // 5. Copy the frame to a CPU-readable staging texture and reduce it.
    let reduced = (|| -> Result<(String, u8, u32, u32), String> {
        let surface = frame.Surface().map_err(|e| format!("frame_surface: {e}"))?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|e| format!("dxgi_access_cast: {e}"))?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }
            .map_err(|e| format!("dxgi_get_texture: {e}"))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: desc.Width,
            Height: desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
            .map_err(|e| format!("create_staging_texture: {e}"))?;
        let staging = staging.ok_or("staging_texture_missing")?;
        unsafe { context.CopyResource(&staging, &texture) };
        let mut mapped = windows::Win32::Graphics::Direct3D11::D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
            .map_err(|e| format!("map_staging_texture: {e}"))?;
        let result = reduce_bgra(
            mapped.pData as *const u8,
            mapped.RowPitch as usize,
            desc.Width,
            desc.Height,
        );
        unsafe { context.Unmap(&staging, 0) };
        Ok((result.0, result.1, desc.Width, desc.Height))
    })();

    let _ = frame.Close();
    let _ = session.Close();
    let _ = pool.Close();
    let (frame_digest, mean_luma, width, height) = reduced?;

    Ok(CaptureInfo {
        backend: "windows-graphics-capture".into(),
        width,
        height,
        first_frame_ms,
        frame_digest,
        mean_luma,
        persisted: false,
    })
}

/// FNV-1a 64 over BGRA pixels plus mean luma (0..=255). Pure function; unit tested.
pub(crate) fn reduce_bgra(
    data: *const u8,
    row_pitch: usize,
    width: u32,
    height: u32,
) -> (String, u8) {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut luma_sum: u128 = 0;
    let mut pixels: u128 = 0;
    let row_bytes = width as usize * 4;
    if data.is_null() || row_bytes == 0 || height == 0 {
        return (format!("{hash:016x}"), 0);
    }
    for y in 0..height as usize {
        let row = unsafe { std::slice::from_raw_parts(data.add(y * row_pitch), row_bytes) };
        for px in row.chunks_exact(4) {
            for b in px {
                hash ^= u64::from(*b);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            let (b, g, r) = (u32::from(px[0]), u32::from(px[1]), u32::from(px[2]));
            luma_sum += u128::from((54 * r + 183 * g + 19 * b) >> 8);
            pixels += 1;
        }
    }
    let mean_luma = if pixels == 0 {
        0
    } else {
        (luma_sum / pixels).min(255) as u8
    };
    (format!("{hash:016x}"), mean_luma)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduce_bgra_is_deterministic_and_measures_luma() {
        // 2x1 frame: black pixel then white pixel, 8-byte rows.
        let pixels: [u8; 8] = [0, 0, 0, 255, 255, 255, 255, 255];
        let (digest_a, luma) = reduce_bgra(pixels.as_ptr(), 8, 2, 1);
        let (digest_b, _) = reduce_bgra(pixels.as_ptr(), 8, 2, 1);
        assert_eq!(digest_a, digest_b);
        assert_eq!(digest_a.len(), 16);
        assert_eq!(luma, 127);
    }

    #[test]
    fn reduce_bgra_handles_empty_input() {
        let (digest, luma) = reduce_bgra(std::ptr::null(), 0, 0, 0);
        assert_eq!(digest, "cbf29ce484222325");
        assert_eq!(luma, 0);
    }
}
