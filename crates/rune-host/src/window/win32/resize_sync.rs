//! Windows opt-in synchronized drag resize (`RUNE_RESIZE_SYNC=1`).
//!
//! Off by default until verified visually on a live Windows 11 display. With `RUNE_RESIZE_SYNC`
//! unset or `0`, every Windows window stays on its normal DirectComposition flip-model path with
//! zero D3D11 devices, zero shared textures, zero second swap chains, and unchanged `Slot`
//! behaviour.
//!
//! When opted in on an opaque app window with a settled Rune-owned DirectComposition `Handover`,
//! resizing inside `WM_ENTERSIZEMOVE..WM_EXITSIZEMOVE` renders drag frames off screen into a
//! capacited 2-slot D3D12 shared texture ring synchronized via shared fences into a D3D11
//! `DXGI_SWAP_EFFECT_DISCARD` copy-model HWND swap chain presented inside `WM_PAINT`
//! (`BeginPaint`/`EndPaint`), with zero presents to the hidden D3D12 composition swap chain
//! during the drag. On `WM_EXITSIZEMOVE`, one normal D3D12 flip-model frame is presented and
//! completed before re-attaching DirectComposition and releasing all drag GPU resources (shared
//! textures, D3D11 copy-model swap chain, shared fences, and the D3D11 device).
//!
//! `RUNE_RESIZE_SYNC=overlay` (`ResizeSync::Overlay`) sends the same drag frames to an overlay
//! window instead, with the app window cloaked for the drag (`overlay`): it begins at the first
//! `WM_SIZING`, before the window's size has changed, and has no copy-model swap chain. The
//! overlay window and the D3D11 device stay for the next drag, until the window hides.

#[doc(hidden)] pub mod effects;
mod events;
#[doc(hidden)] pub mod frame;
#[doc(hidden)] pub mod gpu;
#[doc(hidden)] pub mod machine;
#[doc(hidden)] pub mod overlay;
#[doc(hidden)] pub mod present;


use gpu::{DragDevice, DragSlot, DragTargetRing, SharedDragTarget};
#[doc(hidden)] pub use machine::{DETACH_DWM_FRAMES, Effect, Eligibility, Event, State, step, valid_rects};
use overlay::Overlay;
use present::DxgiDragSwapChain;

use crate::machine::Seq;
use crate::time::Instant;

/// Transient D3D11/shared-texture GPU resources owned strictly for the duration of one resize
/// drag and dropped as a unit once steady-state DirectComposition presentation resumes.
///
/// Fields drop in declaration order: the copy-model swap chain and shared render-target ring drop
/// before the D3D11 device they were opened on, and `DragDevice::drop` flushes and trims DXGI so
/// idle windows retain zero D3D11 memory.
#[doc(hidden)] pub struct ActiveDragGpu {
    swap_chain: Option<DxgiDragSwapChain>,
    /// The window drag frames go to with `ResizeSync::Overlay`, in place of `swap_chain`.
    overlay: Option<Overlay>,
    #[doc(hidden)] pub ring: DragTargetRing,
    #[doc(hidden)] pub device: DragDevice,
}

/// Per-window synchronized drag resize state and transient active-drag GPU resources.
#[derive(Default)]
#[doc(hidden)] pub struct DragResizeSync {
    #[doc(hidden)] pub state: State,
    #[doc(hidden)] pub seq: Seq,
    #[doc(hidden)] pub gpu: Option<ActiveDragGpu>,
    #[doc(hidden)] pub dcomp_detached: bool,
    /// `WM_SIZING` arrived: the overlay takes over at the paint that follows.
    sizing: bool,
    /// When the last size step of a drag shown in the overlay began, and where the pointer was.
    stepped: Option<(Instant, (i32, i32))>,
    /// Hidden D3D12 swap-chain size at the start of the active drag, restored on mid-drag
    /// fallback so `Win::resize_surface` never skips `ResizeBuffers`.
    #[doc(hidden)] pub surface_size_before_drag: Option<(u32, u32)>,
    #[doc(hidden)] pub logged_error: bool,
    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)] pub device_creations: u64,
}

impl DragResizeSync {
    /// Whether the window is currently presenting drag frames through the D3D11 copy-model path.
    #[doc(hidden)] pub fn is_dragging(&self) -> bool {
        self.state.is_dragging()
    }

    /// Whether the window is waiting for DWM to compose enough frames before detaching DComp.
    #[doc(hidden)] pub fn is_priming(&self) -> bool {
        self.state.is_priming()
    }

    /// DWM composed frame count recorded at the first drag present while priming.
    #[doc(hidden)] pub fn priming_presented_at(&self) -> Option<u64> {
        self.state.priming_presented_at()
    }

    /// Whether the window is waiting for one completed post-drag D3D12 flip-model frame before
    /// re-attaching DirectComposition.
    #[doc(hidden)] pub fn is_leaving(&self) -> bool {
        self.state.is_leaving()
    }

    /// The `Leaving` safety timer deadline, when armed.
    #[doc(hidden)] pub fn deadline(&self) -> Option<Instant> {
        self.state.deadline()
    }

    /// Whether an existing active drag D3D11 device is stale or mismatched against `device` and
    /// must be replaced (so any swap chain opened on it drops first).
    #[doc(hidden)] pub fn has_stale_device(&self, device: &rune_gpu::Device) -> bool {
        self.gpu.as_ref().is_some_and(|g| !g.device.matches(device))
    }

    /// Temporarily removes the active copy-model swap chain so `Win32DragSeam` can borrow it
    /// alongside `&mut DragResizeSync`.
    fn take_swap_chain(&mut self) -> Option<DxgiDragSwapChain> {
        self.gpu.as_mut().and_then(|g| g.swap_chain.take())
    }

    /// Returns the copy-model swap chain to the active drag GPU bundle (or drops it if the bundle
    /// was already released).
    fn put_swap_chain(&mut self, swap_chain: Option<DxgiDragSwapChain>) {
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.swap_chain = swap_chain;
        }
    }

    /// Temporarily removes the overlay so `OverlaySeam` can borrow it alongside
    /// `&mut DragResizeSync`.
    fn take_overlay(&mut self) -> Option<Overlay> {
        self.gpu.as_mut().and_then(|g| g.overlay.take())
    }

    /// Returns the overlay to the GPU bundle (or drops it if the bundle was already released).
    fn put_overlay(&mut self, overlay: Option<Overlay>) {
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.overlay = overlay;
        }
    }

    /// Ensures a live D3D11 device matching `device` and acquires the next capacited shared
    /// texture slot covering `(size, format)`.
    #[doc(hidden)] pub fn ensure_gpu_target(
        &mut self,
        device: &rune_gpu::Device,
        size: (u32, u32),
        format: rune_gpu::TextureFormat,
        exact: bool,
    ) -> Result<(&mut DragDevice, usize, &DragSlot), String> {
        let gpu = self.ensure_gpu(device)?;
        let (idx, slot) = gpu.ring.acquire_slot(device, &gpu.device, size, format, exact)?;
        Ok((&mut gpu.device, idx, slot))
    }

    /// Ensures a live D3D11 device matching `device`.
    fn ensure_gpu(&mut self, device: &rune_gpu::Device) -> Result<&mut ActiveDragGpu, String> {
        if self.gpu.as_ref().is_none_or(|g| !g.device.matches(device)) {
            // Drop any prior swap chain, ring, and D3D11 device before creating a replacement.
            self.gpu = None;
            let drag_device = DragDevice::for_wgpu(device)?;
            #[cfg(any(test, feature = "test-hooks"))]
            { self.device_creations += 1; }
            self.gpu = Some(ActiveDragGpu {
                swap_chain: None,
                overlay: None,
                ring: DragTargetRing::default(),
                device: drag_device,
            });
        }
        self.gpu.as_mut().ok_or_else(|| "drag device missing".into())
    }

    /// Borrows the live D3D11 device and slot `idx` simultaneously for encode/present.
    #[doc(hidden)] pub fn borrow_slot(&mut self, idx: usize) -> Result<(&mut DragDevice, &SharedDragTarget), String> {
        let gpu = self.gpu.as_mut().ok_or("drag device missing")?;
        let slot = gpu.ring.slot(idx).ok_or("shared drag target missing")?;
        Ok((&mut gpu.device, &slot.target))
    }

    /// Records the D3D11 release-fence value after presenting slot `idx`.
    #[doc(hidden)] pub fn note_slot_release(&mut self, idx: usize, release_value: u64) {
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.ring.note_release(idx, release_value);
        }
    }

    /// Frees all per-drag GPU resources (the copy-model swap chain, shared render-target ring,
    /// shared fences, and lazily created D3D11 device) so idle windows retain zero drag memory.
    /// An overlay stays with its device, with its own large buffers let go: the pointer is
    /// still at the border, and making them anew for the next drag takes a while.
    #[doc(hidden)] pub fn release_drag_resources(&mut self) {
        match self.gpu.as_mut().filter(|g| g.overlay.is_some()) {
            Some(gpu) => gpu.ring = DragTargetRing::default(),
            None => self.gpu = None,
        }
        self.surface_size_before_drag = None;
    }

    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)] pub fn has_device(&self) -> bool {
        self.gpu.is_some()
    }

    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)] pub fn ring_is_empty(&self) -> bool {
        self.gpu.as_ref().is_none_or(|g| g.ring.is_empty())
    }

    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)] pub fn ring_allocations(&self) -> u64 {
        self.gpu.as_ref().map_or(0, |g| g.ring.allocations)
    }

    #[cfg(any(test, feature = "test-hooks"))]
    #[doc(hidden)] pub fn ring_capacity(&self) -> Option<(u32, u32)> {
        self.gpu.as_ref().and_then(|g| g.ring.capacity())
    }

    /// Logs the first fallback error once per window so a broken driver never spams stderr.
    fn log_error_once(&mut self, error: &str) {
        if !self.logged_error {
            self.logged_error = true;
            eprintln!("rune: RUNE_RESIZE_SYNC fell back to normal resize: {error}");
        }
    }
}

/// Commits `drag_size` into `config` only when the drag step succeeded; on failure, restores
/// `config` to `surface_size_before_drag` (the true dimensions of the hidden D3D12 swap chain)
/// so `Win::resize_surface` never mistakes the swap chain as already at `drag_size` and skips
/// `ResizeBuffers`.
#[doc(hidden)] pub fn commit_or_rollback_config(
    config: &mut rune_gpu::SurfaceConfiguration,
    drag_size: (u32, u32),
    surface_size_before_drag: (u32, u32),
    succeeded: bool,
) {
    if succeeded {
        config.width = drag_size.0;
        config.height = drag_size.1;
    } else {
        config.width = surface_size_before_drag.0;
        config.height = surface_size_before_drag.1;
    }
}
