use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use mln_rs::{Device, Surface};

pub(crate) struct NativeTarget {
    instance: wgpu::Instance,
    surface: wgpu::Surface<'static>,
    failure: SurfaceFailure,
}

#[derive(Clone, Default)]
pub(super) struct SurfaceFailure(Arc<Mutex<Option<String>>>);

impl SurfaceFailure {
    pub(super) fn record(&self, error: String) {
        if let Ok(mut failure) = self.0.lock() {
            failure.get_or_insert(error);
        }
    }

    pub(super) fn check(&self) -> Result<()> {
        if let Some(failure) = self.0.lock().ok().and_then(|mut failure| failure.take()) {
            anyhow::bail!("Map presentation device or surface failed: {failure}");
        }
        Ok(())
    }
}

impl NativeTarget {
    /// The caller keeps the native target valid for the lifetime required by wgpu.
    pub(super) unsafe fn new(backends: wgpu::Backends, target: wgpu::SurfaceTargetUnsafe) -> Result<Self> {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = backends;
        let instance = wgpu::Instance::new(descriptor);
        // SAFETY: The caller upholds the selected SurfaceTargetUnsafe contract.
        let surface = unsafe { instance.create_surface_unsafe(target) }?;
        Ok(Self {
            instance,
            surface,
            failure: SurfaceFailure::default(),
        })
    }

    pub(super) fn failure(&self) -> SurfaceFailure {
        self.failure.clone()
    }

    pub(super) fn prepare(self) -> Result<PreparedTarget> {
        let (adapter, device, queue) = futures_lite::future::block_on(async {
            let adapter = self
                .instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    compatible_surface: Some(&self.surface),
                    ..Default::default()
                })
                .await?;
            let (device, queue) = adapter
                .request_device(&wgpu::DeviceDescriptor {
                    required_features: adapter.features() & wgpu::Features::DEPTH32FLOAT_STENCIL8,
                    ..Default::default()
                })
                .await?;
            Ok::<_, anyhow::Error>((adapter, device, queue))
        })?;
        let failure = self.failure.clone();
        device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| failure.record(error.to_string())));
        device.set_device_lost_callback(move |reason, message| self.failure.record(format!("{reason:?}: {message}")));
        // Match the offscreen renderer's color encoding; an sRGB attachment
        // would apply another conversion to the colors from the map shaders.
        let supported = self.surface.get_capabilities(&adapter).formats;
        let format = [wgpu::TextureFormat::Bgra8Unorm, wgpu::TextureFormat::Rgba8Unorm]
            .into_iter()
            .find(|format| supported.contains(format))
            .context("No unorm map surface format supported")?;
        Ok(PreparedTarget {
            device: Device::webgpu(self.instance, device, queue, format),
            surface: Surface::wgpu(self.surface),
        })
    }
}

pub(super) struct PreparedTarget {
    device: Device,
    surface: Surface,
}

impl PreparedTarget {
    pub(super) fn into_parts(self) -> (Surface, Device) {
        (self.surface, self.device)
    }
}

#[cfg(test)]
mod tests {
    use super::SurfaceFailure;

    #[test]
    fn surface_failure_forwards_the_first_error_to_the_worker_once() {
        let worker = SurfaceFailure::default();
        let callback = worker.clone();
        callback.record("swapchain unavailable".into());
        callback.record("device lost".into());
        let error = worker.check().unwrap_err().to_string();
        assert!(error.contains("swapchain unavailable"));
        assert!(worker.check().is_ok());
    }
}
