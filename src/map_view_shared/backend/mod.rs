#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg_attr(target_os = "windows", path = "windows.rs")]
mod platform;

pub(super) use platform::{Backend, Slot};

pub(crate) struct Gpu {
    pub(super) instance: wgpu::Instance,
    pub(super) device: wgpu::Device,
    pub(super) queue: wgpu::Queue,
    pub(super) format: wgpu::TextureFormat,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod native {
    use std::sync::{Arc, OnceLock};

    use anyhow::Result;
    use gpui_kit::{Bounds, DevicePixels, DynamicTexture, Pixels, Size, Window};

    pub(super) type Import<T> = fn(T, Size<DevicePixels>) -> Result<DynamicTexture>;

    pub(super) struct Sprite {
        handle: DynamicTexture,
        release: fn(DynamicTexture),
    }

    impl Sprite {
        pub(super) fn new<T>(texture: T, size: Size<DevicePixels>, import: Import<T>, release: fn(DynamicTexture)) -> Result<Self> {
            Ok(Self {
                handle: import(texture, size)?,
                release,
            })
        }

        pub(super) fn paint(&self, window: &mut Window, bounds: Bounds<Pixels>) -> Result<()> {
            window.paint_dynamic_texture(bounds, self.handle)
        }
    }

    impl Drop for Sprite {
        fn drop(&mut self) {
            (self.release)(self.handle);
        }
    }

    /// The first fatal error on the shared device, reported from any thread.
    #[derive(Clone, Default)]
    pub(super) struct DeviceFailure(Arc<OnceLock<String>>);

    impl DeviceFailure {
        pub(super) fn watch(device: &wgpu::Device) -> Self {
            let failure = Self::default();
            let lost = failure.clone();
            device.set_device_lost_callback(move |reason, message| lost.report(format!("device lost ({reason:?}): {message}")));
            // wgpu's default handler panics, which silently stops the map
            // worker. mln-rs leaves this handler to the owner of the device.
            let uncaptured = failure.clone();
            device.on_uncaptured_error(Arc::new(move |error| uncaptured.report(error.to_string())));
            failure
        }

        fn report(&self, failure: String) {
            log::error!("Shared map device failure: {failure}");
            let _ = self.0.set(failure);
        }

        pub(super) fn get(&self) -> Option<&str> {
            self.0.get().map(String::as_str)
        }
    }

    pub(super) fn target_descriptor(size: Size<DevicePixels>) -> wgpu::TextureDescriptor<'static> {
        wgpu::TextureDescriptor {
            label: Some("Shared map texture"),
            size: wgpu::Extent3d {
                width: size.width.0 as u32,
                height: size.height.0 as u32,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        }
    }
}
