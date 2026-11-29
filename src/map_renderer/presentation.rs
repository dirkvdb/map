use anyhow::{Context as _, Result};
use gpui_kit::{Bounds, DevicePixels, Window, WindowCompositionSurface};
use wgpu::rwh::{HasDisplayHandle as _, RawDisplayHandle};

use super::MapRenderer;
use super::surface::NativeTarget;

pub(crate) struct NativePresentation {
    child: WindowCompositionSurface,
    commit_pending: bool,
}

impl NativePresentation {
    pub(crate) fn set_bounds(&mut self, bounds: Bounds<DevicePixels>) -> Result<()> {
        self.child.platform_surface()?.set_bounds(bounds)?;
        self.commit_pending = true;
        Ok(())
    }

    pub(crate) fn frame_presented(&mut self) -> Result<()> {
        if cfg!(target_os = "windows") && std::mem::take(&mut self.commit_pending) {
            // wgpu attaches a newly configured swapchain to the visual but does not
            // commit it. GPUI's bounds setter commits on the visual's owning device.
            let portal = self.child.platform_surface()?;
            portal.set_bounds(portal.bounds())?;
        }
        Ok(())
    }

    pub(crate) fn remove(self, window: &Window) {
        if let Err(error) = window
            .enable_window_composition()
            .and_then(|composition| composition.remove_surface(self.child.id()))
        {
            log::warn!("Could not remove the native map surface: {error:#}");
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresentationMode {
    SharedTexture,
    NativeSurface,
    Readback,
}

impl PresentationMode {
    pub(crate) fn from_env() -> Self {
        Self::from_value(std::env::var("MAP_GPU_PRESENT").ok().as_deref())
    }

    fn from_value(value: Option<&str>) -> Self {
        match value {
            Some("0") => Self::Readback,
            Some("1") => Self::NativeSurface,
            _ => Self::SharedTexture,
        }
    }
}

pub(crate) fn open(window: &Window) -> Result<(MapRenderer, NativePresentation)> {
    let display = window.display_handle()?.as_raw();
    let composition = window.enable_window_composition()?;
    let child = composition.create_native_surface()?;
    let presentation = NativePresentation { child, commit_pending: true };
    match start_renderer(display, &presentation.child) {
        Ok(renderer) => Ok((renderer, presentation)),
        Err(error) => {
            presentation.remove(window);
            Err(error)
        }
    }
}

fn start_renderer(display: RawDisplayHandle, child: &WindowCompositionSurface) -> Result<MapRenderer> {
    let portal = child.platform_surface()?;
    // SAFETY: MapView joins the worker before releasing the portal. On macOS this
    // runs on the UI thread, so wgpu can install the Metal layer in the AppKit view.
    let target = unsafe { platform_target(display, portal.platform_handle()?) }?;
    #[cfg(target_os = "windows")]
    {
        let failure = target.failure();
        portal.set_compositor_recreated_callback(std::rc::Rc::new(move |_| {
            failure.record("GPUI recreated the compositor".into());
            Ok(())
        }))?;
    }
    MapRenderer::for_surface(target)
}

#[cfg(target_os = "linux")]
unsafe fn platform_target(display: RawDisplayHandle, handle: Box<dyn std::any::Any>) -> Result<NativeTarget> {
    use wgpu::rwh::RawWindowHandle;

    let window = *handle.downcast::<RawWindowHandle>().ok().context("Expected a Linux child window handle")?;
    let matches_display = matches!(
        (display, window),
        (RawDisplayHandle::Wayland(_), RawWindowHandle::Wayland(_))
            | (
                RawDisplayHandle::Xcb(_) | RawDisplayHandle::Xlib(_),
                RawWindowHandle::Xcb(_) | RawWindowHandle::Xlib(_)
            )
    );
    anyhow::ensure!(matches_display, "The map child surface does not match GPUI's display backend");
    // SAFETY: The validated Linux child and display outlive the renderer.
    unsafe { NativeTarget::new(wgpu::Backends::VULKAN, raw_target(display, window)) }
}

#[cfg(target_os = "macos")]
unsafe fn platform_target(display: RawDisplayHandle, handle: Box<dyn std::any::Any>) -> Result<NativeTarget> {
    use std::ptr::NonNull;
    use wgpu::rwh::{AppKitWindowHandle, RawWindowHandle};

    anyhow::ensure!(matches!(display, RawDisplayHandle::AppKit(_)), "Expected an AppKit display");
    // The GPUI AppKit portal exposes its layer-backed NSView as a usize.
    let ns_view = *handle.downcast::<usize>().ok().context("Expected an AppKit child view")?;
    let ns_view = NonNull::new(ns_view as *mut std::ffi::c_void).context("The AppKit child view is null")?;
    let window = RawWindowHandle::AppKit(AppKitWindowHandle::new(ns_view));
    // SAFETY: The AppKit portal retains the view until the renderer stops.
    unsafe { NativeTarget::new(wgpu::Backends::METAL, raw_target(display, window)) }
}

#[cfg(target_os = "windows")]
unsafe fn platform_target(display: RawDisplayHandle, handle: Box<dyn std::any::Any>) -> Result<NativeTarget> {
    use windows::Win32::Graphics::DirectComposition::IDCompositionVisual;
    use windows::core::{IUnknown, Interface as _};

    anyhow::ensure!(matches!(display, RawDisplayHandle::Windows(_)), "Expected a Windows display");
    let unknown = handle.downcast::<IUnknown>().ok().context("Expected a DirectComposition visual")?;
    let visual = unknown.cast::<IDCompositionVisual>()?;
    // SAFETY: The queried interface stays live until wgpu takes its own reference.
    unsafe { NativeTarget::new(wgpu::Backends::DX12, wgpu::SurfaceTargetUnsafe::CompositionVisual(visual.as_raw())) }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
unsafe fn platform_target(_: RawDisplayHandle, _: Box<dyn std::any::Any>) -> Result<NativeTarget> {
    anyhow::bail!("Native map presentation is not supported on this platform")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn raw_target(display: RawDisplayHandle, window: wgpu::rwh::RawWindowHandle) -> wgpu::SurfaceTargetUnsafe {
    wgpu::SurfaceTargetUnsafe::RawHandle {
        raw_display_handle: Some(display),
        raw_window_handle: window,
    }
}

#[cfg(test)]
mod tests {
    use super::PresentationMode;

    #[test]
    fn shared_textures_are_the_default() {
        for value in [None, Some("texture"), Some(""), Some("typo")] {
            assert_eq!(PresentationMode::from_value(value), PresentationMode::SharedTexture, "{value:?}");
        }
    }

    #[test]
    fn explicit_modes_override_shared_textures() {
        assert_eq!(PresentationMode::from_value(Some("0")), PresentationMode::Readback);
        assert_eq!(PresentationMode::from_value(Some("1")), PresentationMode::NativeSurface);
    }
}
