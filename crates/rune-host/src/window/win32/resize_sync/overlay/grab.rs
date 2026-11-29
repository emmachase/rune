//! DWM's own picture of a window, frame and title bar included, kept up to date: a capture of
//! the window (Windows.Graphics.Capture) that holds on to the latest frame. The overlay makes
//! the window's decoration from it (`decor`). Starting one takes some 60 ms before the first
//! frame comes, so it is started ahead of need, when the pointer reaches a sizing border.

#![allow(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_SINGLETHREADED, RoInitialize};
use windows::core::{Interface, Ref};

/// A frame pool is made with this much room past the window's size, so a window that grows a
/// little still fits its frames.
const ROOM: i32 = 256;

pub(super) struct Grabber {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    latest: Arc<Mutex<Option<Direct3D11CaptureFrame>>>,
    /// The window has to draw again before a whole frame of it can come.
    stale: Arc<AtomicBool>,
}

fn capture_error(e: windows::core::Error) -> String {
    format!("window capture: {e}")
}

impl Grabber {
    /// Starts capturing `hwnd` on `device`. An error where the system can't capture a window
    /// without marking it with a border.
    pub(super) fn start(hwnd: HWND, device: &ID3D11Device) -> Result<Self, String> {
        // SAFETY: WinRT and COM calls on objects made here, for a live window of this thread.
        // The frames arrive on another thread, which uses the device there: the device is told
        // to guard its context for that.
        unsafe {
            // The thread already has COM: this only adds the Windows Runtime to it.
            RoInitialize(RO_INIT_SINGLETHREADED).ok();
            if let Ok(guard) = device.cast::<ID3D11Multithread>() {
                let _was = guard.SetMultithreadProtected(true);
            }
            let dxgi: IDXGIDevice = device.cast().map_err(capture_error)?;
            let d3d: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)
                .and_then(|d| d.cast())
                .map_err(capture_error)?;
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(capture_error)?;
            let item: GraphicsCaptureItem = interop.CreateForWindow(hwnd).map_err(capture_error)?;
            let format = DirectXPixelFormat::B8G8R8A8UIntNormalized;
            let size = item.Size().map_err(capture_error)?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d, format, 2, size).map_err(capture_error)?;
            let latest = Arc::new(Mutex::new(None));
            let stale = Arc::new(AtomicBool::new(false));
            // The device goes to whichever thread the frames arrive on.
            struct Shared(IDirect3DDevice);
            // SAFETY: the Direct3D device behind it is free-threaded.
            unsafe impl Send for Shared {}
            let (slot, wants, device, size) = (latest.clone(), stale.clone(), Shared(d3d), Mutex::new(size));
            // Each frame replaces the one kept. A frame is as large as the pool was made for:
            // when the window has outgrown that, the frame is cut short and no use; the pool is
            // made over with room to spare, and a whole frame comes once the window draws again.
            pool.FrameArrived(&TypedEventHandler::new(move |pool: Ref<Direct3D11CaptureFramePool>, _| {
                let Some(pool) = pool.as_ref() else { return Ok(()) };
                let Ok(frame) = pool.TryGetNextFrame() else { return Ok(()) };
                let now = frame.ContentSize()?;
                let Ok(mut size) = size.lock() else { return Ok(()) };
                if now.Width > size.Width || now.Height > size.Height {
                    *size = SizeInt32 { Width: now.Width.max(size.Width) + ROOM, Height: now.Height.max(size.Height) + ROOM };
                    let device = &device;
                    pool.Recreate(&device.0, format, 2, *size)?;
                    wants.store(true, Ordering::Relaxed);
                } else if let Ok(mut slot) = slot.lock() {
                    wants.store(false, Ordering::Relaxed);
                    *slot = Some(frame);
                }
                Ok(())
            }))
            .map_err(capture_error)?;
            let session = pool.CreateCaptureSession(&item).map_err(capture_error)?;
            session.SetIsCursorCaptureEnabled(false).ok();
            // The capture's own yellow border around the window: without the means to turn it
            // off, no capture.
            if let Err(e) = session.SetIsBorderRequired(false) {
                session.Close().ok();
                pool.Close().ok();
                return Err(capture_error(e));
            }
            session.StartCapture().map_err(capture_error)?;
            Ok(Self { pool, session, latest, stale })
        }
    }

    /// Whether the window has to draw again before a whole picture of it can come; asking
    /// clears it.
    pub(super) fn take_stale(&self) -> bool {
        self.stale.swap(false, Ordering::Relaxed)
    }

    /// The latest picture if it is `w` x `h`: BGRA rows, premultiplied, with the shadow showing
    /// where the window's corners are cut.
    pub(super) fn take(&self, device: &ID3D11Device, context: &ID3D11DeviceContext, w: i32, h: i32) -> Result<Vec<u8>, String> {
        let frame = match self.latest.lock().ok().and_then(|slot| slot.clone()) {
            Some(f) if f.ContentSize().is_ok_and(|s| (s.Width, s.Height) == (w, h)) => f,
            _ => return Err("no picture of the window at its size yet".into()),
        };
        // SAFETY: reads the frame's texture back through a staging copy on the device it was
        // made on; the mapped rows are `RowPitch` apart and at least `w * 4` bytes long.
        unsafe {
            let texture: ID3D11Texture2D = frame
                .Surface()
                .and_then(|s| s.cast::<IDirect3DDxgiInterfaceAccess>())
                .and_then(|a| a.GetInterface())
                .map_err(capture_error)?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            if (desc.Width as i32) < w || (desc.Height as i32) < h {
                return Err("the picture of the window is cut short".into());
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..desc
            };
            let mut staging = None;
            device.CreateTexture2D(&desc, None, Some(&mut staging)).map_err(capture_error)?;
            let staging = staging.ok_or("window capture: no staging texture")?;
            context.CopyResource(&staging, &texture);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).map_err(capture_error)?;
            let (w, h) = (w as usize, h as usize);
            let mut px = vec![0u8; w * h * 4];
            for y in 0..h {
                std::ptr::copy_nonoverlapping((map.pData as *const u8).add(y * map.RowPitch as usize), px.as_mut_ptr().add(y * w * 4), w * 4);
            }
            context.Unmap(&staging, 0);
            Ok(px)
        }
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        self.session.Close().ok();
        self.pool.Close().ok();
    }
}
