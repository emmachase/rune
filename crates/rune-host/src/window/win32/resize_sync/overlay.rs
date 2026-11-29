//! Drag frames shown in a window of their own ([`ResizeSync::Overlay`](crate::ResizeSync)).
//!
//! A window's place on screen and its pixels reach DWM by separate routes, and nothing makes
//! one composed frame take both: a resize drag shows the new frame around the old pixels, or
//! the other way round, every so often. Here the drag's frames don't go to the window at all.
//! A second window, transparent, as large as the desktop and never moved, shows the whole
//! picture of the app window at each size: its content, and around it what DWM draws for a
//! window (border, rounded corners, shadow, and a standard title bar). The app window itself is
//! cloaked for the length of the drag, so each present of the overlay is one complete picture
//! and there is no second route to fall out of step with.
//!
//! The content is the drag frame Rune renders into its shared texture (`gpu`), copied on the
//! D3D11 side. The decoration is made from DWM's own picture of the window as the drag begins
//! (`grab`, `decor`), the shadow the way DWM makes it (`shadow`), the title bar's text and
//! buttons drawn as DWM draws them (`caption`). All of it is computed on the CPU for the few
//! strips of pixels it covers and uploaded with the frame.
//!
//! Taking over and handing back are each two steps a frame apart, so no composed frame is
//! without the window or shows it twice: the overlay first shows the same picture on top of the
//! window, without the shadow, and then takes the shadow as the window is cloaked; at the end
//! the window draws at its final size while still cloaked, the overlay gives the shadow back as
//! the cloak lifts, and hides a few frames later.

#![allow(unsafe_code)]

#[doc(hidden)] pub mod caption;
#[doc(hidden)] pub mod decor;
mod grab;
#[doc(hidden)] pub mod shadow;

use std::rc::Rc;
use std::sync::Once;
use std::time::Duration;

use caption::Painter;
use decor::{Decor, Title};
use grab::Grabber;
use shadow::Tile;
use windows::Win32::Foundation::RECT as ViewRect;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext4, ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::DirectComposition::{IDCompositionDevice, IDCompositionTarget, IDCompositionVisual};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_PRESENT_PARAMETERS, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice1, IDXGIFactory2, IDXGISwapChain1,
};
use windows::core::{BOOL, Interface};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CLOAK, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmFlush, DwmGetWindowAttribute,
    DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GW_HWNDPREV, GWL_EXSTYLE, GetClientRect, GetCursorPos, GetSystemMetrics,
    GetWindow, GetWindowLongW, HTTRANSPARENT, HWND_NOTOPMOST, HWND_TOPMOST, RegisterClassExW, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SetPropW, SetWindowPos, ShowWindow, WM_NCHITTEST, WNDCLASSEXW, WS_EX_LAYOUTRTL, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use rune_gpu::win_com::DxWrapper;

use super::gpu::{DragDevice, DragSeam, SharedDragTarget};
use crate::time::Instant;

/// As far as a texture can reach; the overlay of a desktop wider than that is cut short.
const MAX_SIDE: i32 = 16384;
/// The swap chain's size while no drag is near: its buffers are freed down to this.
const IDLE_SIDE: i32 = 8;
/// How long a drag's start waits for DWM's picture of the window before it gives up on the
/// overlay for that drag.
const PICTURE_WAIT: Duration = Duration::from_millis(300);
/// A window that became active less than this long ago may not show as active in DWM's picture
/// of it yet.
const ACTIVATION_SETTLE: Duration = Duration::from_millis(100);

const CLEAR: [f32; 4] = [0.0; 4];

/// The same COM object as `from`, as the `windows` crate's type for that interface, with a
/// reference of its own.
///
/// # Safety
/// `T` is the interface `F` wraps, or one it inherits from.
unsafe fn com<F: DxWrapper, T: Interface + Clone>(from: &F) -> Result<T, String> {
    let raw = from.as_raw();
    // SAFETY: `raw` is a live pointer to the interface `T` (the caller's word), borrowed for as
    // long as it takes to add a reference to it.
    unsafe { T::from_raw_borrowed(&raw) }.cloned().ok_or_else(|| "a COM object is missing".into())
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn empty(r: [i32; 4]) -> bool {
    r[2] <= r[0] || r[3] <= r[1]
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        // SAFETY: forwards a message of this window to the default procedure.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// Where the app window is: its client area's top-left corner on screen, the frame DWM draws
/// around it, and how far the client area is from that frame's edges.
struct Geometry {
    origin: (i32, i32),
    frame: (i32, i32),
    bounds: RECT,
    insets: [i32; 4],
    dpi: u32,
}

impl Geometry {
    fn of(owner: HWND) -> Result<Self, String> {
        // SAFETY: plain queries on a live window of this thread, each filling a struct of the
        // size it is given.
        unsafe {
            let (mut client, mut origin, mut bounds): (RECT, POINT, RECT) = (std::mem::zeroed(), std::mem::zeroed(), std::mem::zeroed());
            if GetClientRect(owner, &mut client) == 0 || ClientToScreen(owner, &mut origin) == 0 {
                return Err("the window's client area could not be read".into());
            }
            if DwmGetWindowAttribute(owner, DWMWA_EXTENDED_FRAME_BOUNDS as u32, (&raw mut bounds).cast(), size_of::<RECT>() as u32) < 0 {
                return Err("the window's frame could not be read".into());
            }
            let insets = [
                origin.x - bounds.left,
                origin.y - bounds.top,
                bounds.right - (origin.x + client.right),
                bounds.bottom - (origin.y + client.bottom),
            ];
            if insets.iter().any(|i| *i < 0) {
                return Err("the window's client area reaches past its frame".into());
            }
            Ok(Self {
                origin: (origin.x, origin.y),
                frame: (bounds.right - bounds.left, bounds.bottom - bounds.top),
                bounds,
                insets,
                dpi: GetDpiForWindow(owner),
            })
        }
    }
}

/// Where the pointer is on screen.
pub(super) fn pointer() -> (i32, i32) {
    let mut p = POINT { x: 0, y: 0 };
    // SAFETY: fills one POINT.
    unsafe { GetCursorPos(&mut p) };
    (p.x, p.y)
}

fn client_origin(owner: HWND) -> (i32, i32) {
    let mut p = POINT { x: 0, y: 0 };
    // SAFETY: converts a point for a live window of this thread.
    unsafe { ClientToScreen(owner, &mut p) };
    (p.x, p.y)
}

fn cloak(owner: HWND, on: bool) {
    let value = i32::from(on);
    // SAFETY: DWMWA_CLOAK reads one BOOL from `value` for a window this thread owns.
    unsafe { DwmSetWindowAttribute(owner, DWMWA_CLOAK as u32, (&raw const value).cast(), 4) };
}

/// Whether the window's frame is drawn for dark mode, which gives it the stronger shadow.
fn dark_frame(owner: HWND) -> bool {
    let mut dark = 0i32;
    // SAFETY: DWMWA_USE_IMMERSIVE_DARK_MODE writes one BOOL to `dark` for a window of this thread.
    unsafe { DwmGetWindowAttribute(owner, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, (&raw mut dark).cast(), 4) >= 0 && dark != 0 }
}

fn flush() {
    // SAFETY: waits for DWM's next composition.
    unsafe { DwmFlush() };
}

/// What fills a block of pixels: the block's rows, how many pixels wide they are, and where in
/// the frame its top-left pixel is.
type Fill<'a> = &'a dyn Fn(&mut [u8], usize, i32, i32);

/// The pixels of some rectangles of a drag frame, read back for the decoration to blend with.
#[derive(Default)]
struct Patches {
    /// Each rectangle (in the frame) and its rows of BGR pixels.
    parts: Vec<([i32; 4], Vec<[u8; 3]>)>,
}

impl Patches {
    fn at(&self, x: i32, y: i32) -> [u8; 3] {
        self.parts
            .iter()
            .find(|(r, _)| x >= r[0] && x < r[2] && y >= r[1] && y < r[3])
            .and_then(|(r, px)| px.get(((y - r[1]) * (r[2] - r[0]) + x - r[0]) as usize))
            .copied()
            .unwrap_or_default()
    }
}

/// The window that carries the app window's picture during a drag, and what draws into it.
pub(super) struct Overlay {
    hwnd: HWND,
    /// The app window.
    owner: HWND,
    device: ID3D11Device,
    context: ID3D11DeviceContext4,
    swap_chain: IDXGISwapChain1,
    _composition: (IDCompositionDevice, IDCompositionTarget, IDCompositionVisual),
    format: DXGI_FORMAT,
    /// Its top-left corner on screen, and its swap chain's size.
    origin: (i32, i32),
    size: (i32, i32),
    shown: bool,
    /// The app window is cloaked: the overlay is all there is of it on screen.
    cloaked: bool,
    /// What each of the swap chain's two buffers holds: the part of it last drawn in, or `None`
    /// when its contents aren't known. Only that part is cleared and redrawn, and only what
    /// changed is presented, so a desktop-sized overlay costs what the window costs.
    painted: [Option<[i32; 4]>; 2],
    /// Which of the two is the back buffer now.
    turn: usize,
    /// What the next present changes on screen; `None` for everything.
    dirty: Option<[i32; 4]>,
    /// DWM's shadow tile for a dpi, rounded or square corners, and a dark or light frame.
    tile: Option<((u32, bool, bool), Tile)>,
    /// The window's decoration, from DWM's picture of it when the drag began.
    decor: Option<Decor>,
    /// The drag frame last shown, to draw again when the drag ends.
    last: Option<(ID3D11Texture2D, (u32, u32))>,
    painter: Option<Rc<Painter>>,
    grabber: Option<Grabber>,
    /// A texture the frame's patches are read back through, and its size.
    staging: Option<(ID3D11Texture2D, (u32, u32), DXGI_FORMAT)>,
}

impl Overlay {
    /// The overlay for `owner` on `drag`'s device, showing frames of `format`: the one in
    /// `slot` if it is that, or a new one.
    pub(super) fn ensure<'a>(slot: &'a mut Option<Self>, drag: &DragDevice, owner: HWND, format: rune_gpu::TextureFormat) -> Result<&'a mut Self, String> {
        let format = match format {
            rune_gpu::TextureFormat::Rgba8Unorm | rune_gpu::TextureFormat::Rgba8UnormSrgb => DXGI_FORMAT_R8G8B8A8_UNORM,
            _ => DXGI_FORMAT_B8G8R8A8_UNORM,
        };
        if slot.as_ref().is_some_and(|o| o.owner != owner || o.format != format || o.device.as_raw() != drag.d3d11.device.as_raw()) {
            *slot = None;
        }
        if slot.is_none() {
            *slot = Some(Self::new(drag, owner, format)?);
        }
        slot.as_mut().ok_or_else(|| "no overlay".into())
    }

    fn new(drag: &DragDevice, owner: HWND, format: DXGI_FORMAT) -> Result<Self, String> {
        // Before Windows 11 a window can't be captured without a border drawn around it, and
        // windows have another frame and shadow than the ones made here.
        if crate::platform::win32::dark_mode::windows_build().is_none_or(|build| build < 22000) {
            return Err("the resize overlay needs Windows 11".into());
        }
        static CLASS: Once = Once::new();
        let class = wide("RuneResizeOverlay");
        // SAFETY: registers a window class of this module and makes a window of it on this
        // thread; the swap chain and the DirectComposition objects are made on live devices and
        // kept as long as the window.
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            CLASS.call_once(|| {
                let mut wc: WNDCLASSEXW = std::mem::zeroed();
                wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
                wc.lpfnWndProc = Some(overlay_proc);
                wc.hInstance = instance;
                wc.lpszClassName = class.as_ptr();
                RegisterClassExW(&wc);
            });
            // Sized and placed when a drag is near. It can't be an owned window, which would
            // keep it above the app window by itself: cloaking the owner cloaks those.
            let ex = WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
            let hwnd = CreateWindowExW(
                ex,
                class.as_ptr(),
                wide("").as_ptr(),
                WS_POPUP,
                0,
                0,
                IDLE_SIDE,
                IDLE_SIDE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return Err("the overlay window could not be made".into());
            }
            // A window that covers a whole monitor is, to the shell, a full-screen app: it
            // silences notifications and takes the taskbar off the top. This property is how
            // a window says it isn't one (see ITaskbarList2::MarkFullscreenWindow).
            SetPropW(hwnd, wide("NonRudeHWND").as_ptr(), std::ptr::dangling_mut());
            let made = (|| {
                let device: ID3D11Device = com(&drag.d3d11.device)?;
                let context: ID3D11DeviceContext4 = com(&drag.d3d11.context)?;
                let factory: IDXGIFactory2 = com(&drag.d3d11.factory2)?;
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: IDLE_SIDE as u32,
                    Height: IDLE_SIDE as u32,
                    Format: format,
                    Stereo: BOOL(0),
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    // Sequential, so each buffer keeps what was drawn in it.
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                    AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                    Flags: 0,
                };
                let swap_chain = factory
                    .CreateSwapChainForComposition(&device, &desc, None)
                    .map_err(|e| format!("overlay swap chain: {e}"))?;
                // One frame queued at most: a frame reaches the screen at the next composition.
                if let Ok(dxgi) = device.cast::<IDXGIDevice1>() {
                    dxgi.SetMaximumFrameLatency(1).ok();
                }
                let composition: IDCompositionDevice = com(&crate::platform::win32::dcomp_handover::create_device()?)?;
                let target = composition
                    .CreateTargetForHwnd(windows::Win32::Foundation::HWND(hwnd), true)
                    .map_err(|e| format!("overlay CreateTargetForHwnd: {e}"))?;
                let visual = composition.CreateVisual().map_err(|e| format!("overlay CreateVisual: {e}"))?;
                visual.SetContent(&swap_chain).map_err(|e| format!("overlay SetContent: {e}"))?;
                target.SetRoot(&visual).map_err(|e| format!("overlay SetRoot: {e}"))?;
                composition.Commit().map_err(|e| format!("overlay Commit: {e}"))?;
                Ok::<_, String>((device, context, swap_chain, (composition, target, visual)))
            })();
            let (device, context, swap_chain, composition) = match made {
                Ok(made) => made,
                Err(e) => {
                    DestroyWindow(hwnd);
                    return Err(e);
                }
            };
            Ok(Self {
                hwnd,
                owner,
                device,
                context,
                swap_chain,
                _composition: composition,
                format,
                origin: (0, 0),
                size: (IDLE_SIDE, IDLE_SIDE),
                shown: false,
                cloaked: false,
                painted: [None, None],
                turn: 0,
                dirty: None,
                tile: None,
                decor: None,
                last: None,
                painter: None,
                grabber: None,
                staging: None,
            })
        }
    }

    /// Whether the overlay is showing the app window in its place.
    pub(super) fn active(&self) -> bool {
        self.cloaked
    }

    /// Gets ready for a drag that may follow (the pointer is on a sizing border): the overlay
    /// takes the desktop's size, the capture of the window starts, and what a first use
    /// otherwise pays for (the shadow, the title's font, the theme's buttons) is made now.
    pub(super) fn arm(&mut self) -> Result<(), String> {
        self.span()?;
        self.grab()?;
        let geometry = Geometry::of(self.owner)?;
        self.tile_for(geometry.dpi, true, dark_frame(self.owner));
        if let (Some(painter), Some(title)) = (self.painter(), Title::of(self.owner, geometry.dpi, geometry.bounds, geometry.insets[1])) {
            title.warm(&painter);
        }
        Ok(())
    }

    /// Lets go of what `arm` took, when no drag followed.
    pub(super) fn disarm(&mut self) {
        if self.cloaked || self.shown {
            return;
        }
        self.grabber = None;
        self.shrink();
    }

    fn grab(&mut self) -> Result<(), String> {
        if self.grabber.is_none() {
            self.grabber = Some(Grabber::start(windows::Win32::Foundation::HWND(self.owner), &self.device)?);
        }
        Ok(())
    }

    fn painter(&mut self) -> Option<Rc<Painter>> {
        if self.painter.is_none() {
            self.painter = Painter::new().ok().map(Rc::new);
        }
        self.painter.clone()
    }

    fn tile_for(&mut self, dpi: u32, round: bool, dark: bool) -> Option<&Tile> {
        if self.tile.as_ref().is_none_or(|(key, _)| *key != (dpi, round, dark)) {
            self.tile = Some(((dpi, round, dark), Tile::new(dpi, round, dark)));
        }
        self.tile.as_ref().map(|(_, tile)| tile)
    }

    /// Sizes the swap chain to `side`s, forgetting what its buffers held.
    fn resize(&mut self, size: (i32, i32)) -> Result<(), String> {
        if self.size == size {
            return Ok(());
        }
        // SAFETY: no reference to a buffer of the swap chain is kept between frames.
        unsafe {
            self.swap_chain
                .ResizeBuffers(0, size.0 as u32, size.1 as u32, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
                .map_err(|e| format!("overlay ResizeBuffers: {e}"))?;
        }
        self.size = size;
        self.painted = [None, None];
        self.turn = 0;
        self.dirty = None;
        Ok(())
    }

    /// Covers the whole desktop, so the window can be dragged across monitors.
    fn span(&mut self) -> Result<(), String> {
        // SAFETY: plain metric queries.
        let (x, y, w, h) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN).clamp(1, MAX_SIDE),
                GetSystemMetrics(SM_CYVIRTUALSCREEN).clamp(1, MAX_SIDE),
            )
        };
        self.resize((w, h))?;
        self.origin = (x, y);
        Ok(())
    }

    /// Frees the swap chain's desktop-sized buffers.
    fn shrink(&mut self) {
        self.staging = None;
        self.resize((IDLE_SIDE, IDLE_SIDE)).ok();
    }

    /// Puts the overlay window over the desktop, just above the app window in the z-order and
    /// not above everything: the taskbar and whatever else is over the window stay over its
    /// picture.
    fn place(&self) {
        let (hwnd, owner, (x, y), (w, h)) = (self.hwnd, self.owner, self.origin, self.size);
        // SAFETY: z-order queries and moves of windows of this thread.
        unsafe {
            let topmost = |h: HWND| GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0;
            let above = Some(GetWindow(owner, GW_HWNDPREV)).filter(|h| !h.is_null() && *h != hwnd);
            if topmost(owner) {
                SetWindowPos(hwnd, above.unwrap_or(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
            } else {
                // The top of the windows that aren't always on top, then under whichever of
                // those is above the app window.
                SetWindowPos(hwnd, HWND_NOTOPMOST, x, y, w, h, SWP_NOACTIVATE);
                if let Some(above) = above.filter(|h| !topmost(*h)) {
                    SetWindowPos(hwnd, above, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
            }
        }
    }

    /// Reads rectangles of `content` back: the drag frame's pixels the decoration blends with.
    fn patches(&mut self, content: &ID3D11Texture2D, size: (u32, u32), needs: &[[i32; 4]]) -> Result<Patches, String> {
        let needs: Vec<[i32; 4]> = needs
            .iter()
            .map(|r| [r[0].max(0), r[1].max(0), r[2].min(size.0 as i32), r[3].min(size.1 as i32)])
            .filter(|r| !empty(*r))
            .collect();
        if needs.is_empty() {
            return Ok(Patches::default());
        }
        // The rectangles go one under another in a texture the CPU can read.
        let width = needs.iter().map(|r| r[2] - r[0]).max().unwrap_or(0) as u32;
        let height = needs.iter().map(|r| r[3] - r[1]).sum::<i32>() as u32;
        // SAFETY: copies inside the bounds of both textures (the rectangles are clamped to the
        // frame, the staging texture is at least as large as they are together), and reads the
        // mapped rows, `RowPitch` apart and at least `width * 4` bytes long.
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            content.GetDesc(&mut desc);
            if self.staging.as_ref().is_none_or(|(_, s, f)| s.0 < width || s.1 < height || *f != desc.Format) {
                let (w, h) = (width.next_multiple_of(64), height.next_multiple_of(16));
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: desc.Format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging = None;
                self.device.CreateTexture2D(&staging_desc, None, Some(&mut staging)).map_err(|e| format!("overlay staging texture: {e}"))?;
                self.staging = Some((staging.ok_or("overlay staging texture")?, (w, h), desc.Format));
            }
            let Some((staging, ..)) = &self.staging else { return Err("overlay staging texture".into()) };
            let mut row = 0u32;
            for r in &needs {
                let from = D3D11_BOX { left: r[0] as u32, top: r[1] as u32, front: 0, right: r[2] as u32, bottom: r[3] as u32, back: 1 };
                self.context.CopySubresourceRegion(staging, 0, 0, row, 0, content, 0, Some(&from));
                row += (r[3] - r[1]) as u32;
            }
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map)).map_err(|e| format!("overlay staging map: {e}"))?;
            let rgba = matches!(desc.Format, DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB);
            let mut parts = Vec::with_capacity(needs.len());
            let mut row = 0usize;
            for r in &needs {
                let (w, h) = ((r[2] - r[0]) as usize, (r[3] - r[1]) as usize);
                let mut px = Vec::with_capacity(w * h);
                for y in 0..h {
                    let line = std::slice::from_raw_parts((map.pData as *const u8).add((row + y) * map.RowPitch as usize), w * 4);
                    px.extend(line.as_chunks::<4>().0.iter().map(|p| if rgba { [p[2], p[1], p[0]] } else { [p[0], p[1], p[2]] }));
                }
                row += h;
                parts.push((*r, px));
            }
            self.context.Unmap(staging, 0);
            Ok(Patches { parts })
        }
    }

    /// DWM's picture of the window at `w` x `h`, waiting a while for one.
    fn picture(&mut self, w: i32, h: i32) -> Result<Vec<u8>, String> {
        let started = crate::time::now();
        loop {
            // Not started by the pointer (a drag begun from the keyboard, say), or its frames
            // are for a smaller window than this: start now and wait.
            if self.grabber.as_ref().is_none_or(Grabber::take_stale) {
                self.grabber = None;
                self.grab()?;
            }
            let Some(grabber) = &self.grabber else { return Err("no capture of the window".into()) };
            match grabber.take(&self.device, &self.context, w, h) {
                Ok(px) => return Ok(px),
                Err(e) if started.elapsed() > PICTURE_WAIT => return Err(e),
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }

    /// Makes the decoration from DWM's picture of the window as it is now, showing `content`.
    fn decorate(&mut self, geometry: &Geometry, content: &ID3D11Texture2D, size: (u32, u32), activated: Option<Instant>) -> Result<(), String> {
        let (w, h) = geometry.frame;
        // If the window only just became active (the click that starts the drag does that), a
        // frame's wait, so the picture shows it active.
        if activated.is_some_and(|at| at.elapsed() < ACTIVATION_SETTLE) {
            flush();
        }
        let px = self.picture(w, h)?;
        // A rounded window's corner pixel is outside its shape, and shows the shadow alone:
        // which shadow, a dark frame's or a light one's, is the one that comes closest to it.
        let corner = px.get(((h - 1) * w * 4 + 3) as usize).map_or(1.0, |a| f32::from(*a) / 255.0);
        let round = corner < 0.98;
        let mut dark = dark_frame(self.owner);
        if round {
            let off = |overlay: &mut Self, dark| overlay.tile_for(geometry.dpi, round, dark).map_or(1.0, |t| (t.sample(0, h - 1, w, h) - corner).abs());
            if off(self, dark) > 0.04 && off(self, !dark) < off(self, dark) {
                dark = !dark;
            }
        }
        self.tile_for(geometry.dpi, round, dark);
        let radius = if round { (shadow::RADIUS * geometry.dpi as f32 / 96.0).round() as i32 } else { 0 };
        let insets = geometry.insets;
        let patches = self.patches(content, size, &Decor::solve_needs(w, h, insets, radius))?;
        let title = match (insets[1] > insets[0], self.painter()) {
            (true, Some(painter)) => Title::of(self.owner, geometry.dpi, geometry.bounds, insets[1]).map(|t| (t, painter)),
            _ => None,
        };
        let Some((_, tile)) = &self.tile else { return Err("no shadow".into()) };
        self.decor = Some(Decor::new(&px, w, h, insets, tile, radius, title, &|x, y| patches.at(x, y))?);
        Ok(())
    }

    /// Draws the app window as it looks with the client area `size` at `origin` (on screen)
    /// into the back buffer: `content`, what DWM would draw around it, and with `shadow` a
    /// shadow. Not presented yet.
    fn render(&mut self, content: &ID3D11Texture2D, size: (u32, u32), origin: (i32, i32), shadow: bool) -> Result<(), String> {
        let (w, h) = (size.0 as i32, size.1 as i32);
        let off = (origin.0 - self.origin.0, origin.1 - self.origin.1);
        let (insets, needs) = match &self.decor {
            Some(decor) => (decor.insets, decor.needs(w + decor.insets[0] + decor.insets[2], h + decor.insets[1] + decor.insets[3])),
            None => return Err("no decoration".into()),
        };
        let patches = self.patches(content, size, &needs)?;
        let (Some(decor), Some((_, tile))) = (&self.decor, &self.tile) else { return Err("no decoration".into()) };
        // The frame is the client area and what DWM draws around it.
        let (fx, fy, fw, fh) = (off.0 - insets[0], off.1 - insets[1], w + insets[0] + insets[2], h + insets[1] + insets[3]);
        // The picture is the frame and the shadow around it, as much as the swap chain holds.
        let m = tile.margins;
        let picture = [(fx - m[0]).max(0), (fy - m[1]).max(0), (fx + fw + m[2]).min(self.size.0), (fy + fh + m[3]).min(self.size.1)];
        let rgba = self.format == DXGI_FORMAT_R8G8B8A8_UNORM;
        // SAFETY: draws into the swap chain's back buffer on its own device: clears and copies
        // inside the buffer's bounds, and uploads blocks of exactly the size their boxes say.
        unsafe {
            let back: ID3D11Texture2D = self.swap_chain.GetBuffer(0).map_err(|e| format!("overlay GetBuffer: {e}"))?;
            let mut view: Option<ID3D11RenderTargetView> = None;
            self.device.CreateRenderTargetView(&back, None, Some(&mut view)).map_err(|e| format!("overlay render target: {e}"))?;
            let view = view.ok_or("overlay render target")?;
            let rect = |r: [i32; 4]| ViewRect { left: r[0], top: r[1], right: r[2], bottom: r[3] };
            // This buffer still holds the picture from two frames back: clear that, not everything.
            match self.painted[self.turn] {
                Some(old) if empty(old) => {}
                Some(old) => self.context.ClearView(&view, &CLEAR, Some(&[rect(old)])),
                None => self.context.ClearView(&view, &CLEAR, None),
            }
            // The present changes what the frame on screen (the other buffer) has and what this has.
            self.dirty = self.painted[1 - self.turn].map(|p| {
                if empty(p) { picture } else { [p[0].min(picture[0]), p[1].min(picture[1]), p[2].max(picture[2]), p[3].max(picture[3])] }
            });
            self.painted[self.turn] = Some(picture);
            // A block of pixels made here goes to the swap chain, as much of it as is on it.
            let put = |part: [i32; 4], fill: Fill<'_>| {
                let (x0, y0) = ((part[0] + fx).max(0), (part[1] + fy).max(0));
                let (x1, y1) = ((part[2] + fx).min(self.size.0), (part[3] + fy).min(self.size.1));
                if x1 <= x0 || y1 <= y0 {
                    return;
                }
                let width = (x1 - x0) as usize;
                let mut px = vec![0u8; width * (y1 - y0) as usize * 4];
                fill(&mut px, width, x0 - fx, y0 - fy);
                if rgba {
                    px.as_chunks_mut::<4>().0.iter_mut().for_each(|p| p.swap(0, 2));
                }
                let to = D3D11_BOX { left: x0 as u32, top: y0 as u32, front: 0, right: x1 as u32, bottom: y1 as u32, back: 1 };
                self.context.UpdateSubresource(&back, 0, Some(&to), px.as_ptr().cast(), (width * 4) as u32, 0);
            };
            if shadow {
                // The window is cloaked, so its shadow is drawn here: above and below the frame
                // at full width, then the sides between them.
                for band in [[-m[0], -m[1], fw + m[2], 0], [-m[0], fh, fw + m[2], fh + m[3]], [-m[0], 0, 0, fh], [fw, 0, fw + m[2], fh]] {
                    put(band, &|px, width, x, y| tile.fill(px, width, x, y, fw, fh));
                }
            }
            // The content, as much of it as lands on the overlay.
            let (x0, y0) = (off.0.max(0), off.1.max(0));
            let (x1, y1) = ((off.0 + w).min(self.size.0), (off.1 + h).min(self.size.1));
            if x1 > x0 && y1 > y0 {
                let from = D3D11_BOX {
                    left: (x0 - off.0) as u32,
                    top: (y0 - off.1) as u32,
                    front: 0,
                    right: (x1 - off.0) as u32,
                    bottom: (y1 - off.1) as u32,
                    back: 1,
                };
                self.context.CopySubresourceRegion(&back, 0, x0 as u32, y0 as u32, 0, content, 0, Some(&from));
            }
            // Then everything DWM draws on and around it: title bar, border, rounded corners
            // and the shadow showing through them.
            decor.prepare(fw);
            for part in decor.parts(fw, fh) {
                put(part, &|px, width, x0, y0| decor.fill(px, width, x0, y0, fw, fh, tile, shadow, &|x, y| patches.at(x, y)));
            }
            drop((view, back));
            // Hand the drawing to the GPU now, so presenting later is all that's left.
            self.context.Flush();
        }
        Ok(())
    }

    fn present(&mut self) -> Result<(), String> {
        // SAFETY: presents this overlay's swap chain; the dirty rectangle lies inside it and
        // outlives the call.
        let presented = unsafe {
            match self.dirty.take() {
                Some(d) if !empty(d) => {
                    let mut d = ViewRect { left: d[0], top: d[1], right: d[2], bottom: d[3] };
                    let params = DXGI_PRESENT_PARAMETERS {
                        DirtyRectsCount: 1,
                        pDirtyRects: &mut d,
                        pScrollRect: std::ptr::null_mut(),
                        pScrollOffset: std::ptr::null_mut(),
                    };
                    self.swap_chain.Present1(1, DXGI_PRESENT(0), &params)
                }
                _ => self.swap_chain.Present(1, DXGI_PRESENT(0)),
            }
        };
        self.turn = 1 - self.turn;
        presented.ok().map_err(|e| format!("overlay Present: {e}"))
    }

    /// A resize drag began: the overlay takes over the window's picture. It first shows the
    /// same picture on top of the window; once that's on screen the window is cloaked, so
    /// nothing DWM draws for it is left to trail or lead what the overlay shows.
    fn begin(&mut self, content: &ID3D11Texture2D, size: (u32, u32), activated: Option<Instant>) -> Result<(), String> {
        // SAFETY: reads a style of a live window of this thread.
        if unsafe { GetWindowLongW(self.owner, GWL_EXSTYLE) } as u32 & WS_EX_LAYOUTRTL != 0 {
            return Err("the resize overlay doesn't draw a right-to-left frame".into());
        }
        let geometry = Geometry::of(self.owner)?;
        self.decorate(&geometry, content, size, activated)?;
        self.span()?;
        self.place();
        // Its first frame goes out before it is shown, so what it shows first is this drag's
        // picture: only the pixels the window covers fully, with the window's own still around them.
        self.render(content, size, geometry.origin, false)?;
        self.present()?;
        flush();
        // SAFETY: shows a window of this thread without activating it.
        unsafe { ShowWindow(self.hwnd, SW_SHOWNA) };
        self.shown = true;
        // One frame for that to be on screen; the hand-over below waits for another.
        flush();
        // The shadow changes hands: the overlay's comes with its next frame, the window's goes
        // with the cloak, both sent at the start of one composition.
        self.render(content, size, geometry.origin, true)?;
        flush();
        self.present()?;
        cloak(self.owner, true);
        self.cloaked = true;
        Ok(())
    }

    /// The drag ended, or can't go on: the window (which has drawn at its final size while
    /// cloaked) comes back under the overlay, and only then does the overlay go.
    pub(super) fn end(&mut self) {
        if self.cloaked {
            // The shadow goes back first: the overlay's leaves with its next frame, the window's
            // comes with the cloak's lifting.
            flush();
            if let Some((content, size)) = self.last.clone()
                && self.render(&content, size, client_origin(self.owner), false).is_ok()
            {
                flush();
                self.present().ok();
            }
            cloak(self.owner, false);
            self.cloaked = false;
            for _ in 0..3 {
                flush();
            }
        }
        if self.shown {
            // SAFETY: hides a window of this thread.
            unsafe { ShowWindow(self.hwnd, SW_HIDE) };
            self.shown = false;
            self.blank();
        }
        self.last = None;
        self.decor = None;
    }

    /// Empties the swap chain once the overlay is hidden. Otherwise the last picture of this
    /// drag is still on it when it is shown for the next one, and shows for a frame where the
    /// window was then.
    fn blank(&mut self) {
        for _ in 0..2 {
            // SAFETY: clears the swap chain's back buffer on its own device and presents it.
            unsafe {
                let Ok(back) = self.swap_chain.GetBuffer::<ID3D11Texture2D>(0) else { return };
                let mut view: Option<ID3D11RenderTargetView> = None;
                if self.device.CreateRenderTargetView(&back, None, Some(&mut view)).is_err() {
                    return;
                }
                let Some(view) = view else { return };
                match self.painted[self.turn] {
                    Some(old) if empty(old) => {}
                    Some(old) => self.context.ClearView(&view, &CLEAR, Some(&[ViewRect { left: old[0], top: old[1], right: old[2], bottom: old[3] }])),
                    None => self.context.ClearView(&view, &CLEAR, None),
                }
                self.painted[self.turn] = Some([0; 4]);
                self.dirty = None;
                self.swap_chain.Present(0, DXGI_PRESENT(0)).ok().ok();
                self.turn = 1 - self.turn;
            }
        }
    }

    /// Ends a drag and frees what the drag used: the capture and the swap chain's buffers.
    pub(super) fn release(&mut self) {
        self.end();
        self.grabber = None;
        self.shrink();
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        // The app window never stays cloaked past its overlay.
        if self.cloaked {
            cloak(self.owner, false);
        }
        // SAFETY: destroys the window this overlay made, on the thread that made it.
        unsafe { DestroyWindow(self.hwnd) };
    }
}

/// The seam for [`ResizeSync::Overlay`](crate::ResizeSync): a drag frame goes to the overlay
/// window, and the app window is cloaked rather than taken off DirectComposition.
pub(super) struct OverlaySeam<'a> {
    pub(super) hwnd: HWND,
    pub(super) overlay: &'a mut Option<Overlay>,
}

impl DragSeam for OverlaySeam<'_> {
    fn present_shared(
        &mut self,
        drag: &mut DragDevice,
        target: &SharedDragTarget,
        copy_size: (u32, u32),
        ready_value: u64,
        _wait_for_present: bool,
    ) -> Result<u64, String> {
        let overlay = Overlay::ensure(self.overlay, drag, self.hwnd, target.format)?;
        // SAFETY: both are `ID3D11Texture2D`.
        let content: ID3D11Texture2D = unsafe { com(&target.d3d11_texture) }?;
        // SAFETY: orders the D3D11 work below after the D3D12 frame on the shared fence.
        unsafe { drag.d3d11.context.Wait(&drag.ready.d3d11, ready_value) }.map_err(|e| format!("D3D11 context Wait: {e}"))?;
        let shown = if overlay.active() {
            overlay.render(&content, copy_size, client_origin(self.hwnd), true).and_then(|()| overlay.present())
        } else {
            overlay.begin(&content, copy_size, crate::platform::win32::resize_sync_activated(self.hwnd))
        };
        // The frame's texture is read: D3D12 may draw into it again, whether or not it was shown.
        let release_value = drag.next_release_value();
        // SAFETY: signals the shared fence after the reads above, on the same context, and hands
        // the signal to the GPU now rather than with the next frame.
        unsafe {
            drag.d3d11.context.Signal(&drag.release.d3d11, release_value).map_err(|e| format!("D3D11 context Signal: {e}"))?;
            drag.d3d11.context.Flush();
        }
        shown?;
        overlay.last = Some((content, copy_size));
        Ok(release_value)
    }

    fn dwm_frame_count(&mut self) -> Option<u64> {
        crate::platform::win32::dwm_composed_frame()
    }

    /// The window was cloaked as the overlay took over (`present_shared`): nothing to detach.
    fn detach_dcomp(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn attach_dcomp(&mut self) -> Result<(), String> {
        if let Some(overlay) = self.overlay.as_mut() {
            overlay.end();
        }
        Ok(())
    }

    /// The window is off screen for the drag, so what Windows keeps of its old pixels doesn't
    /// show; the flag is still what lets the drag's timer tick, which keeps animations moving
    /// while the border is held still.
    fn set_valid_rects_active(&mut self, active: bool) {
        crate::platform::win32::set_resize_sync_active(self.hwnd, active);
    }

    fn release_swap_chain(&mut self) {
        if let Some(overlay) = self.overlay.as_mut() {
            overlay.release();
        }
    }
}
