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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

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

    pub(super) fn lost_flag(device: &wgpu::Device) -> Arc<AtomicBool> {
        let lost = Arc::new(AtomicBool::new(false));
        let reported = lost.clone();
        device.set_device_lost_callback(move |_, _| reported.store(true, Ordering::Relaxed));
        lost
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
        }
    }
}
