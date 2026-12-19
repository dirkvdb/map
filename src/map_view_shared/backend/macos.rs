use anyhow::{Context as _, Result, bail, ensure};
use gpui_kit::{Bounds, DevicePixels, DynamicTexture, Pixels, Size, Window};
use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_metal::{
    MTLCommandQueue, MTLDevice, MTLHazardTrackingMode, MTLPixelFormat, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
};
use wgpu::hal::{OpenDevice, metal};

use super::Gpu;
use super::native::{DeviceFailure, Import, Sprite, target_descriptor};

type MetalDevice = Retained<ProtocolObject<dyn MTLDevice>>;
type MetalQueue = Retained<ProtocolObject<dyn MTLCommandQueue>>;
type MetalTexture = Retained<ProtocolObject<dyn MTLTexture>>;
type Graphics = (MetalDevice, MetalQueue, Import<MetalTexture>, fn(DynamicTexture));

pub(crate) struct Backend {
    gpu: Gpu,
    device: MetalDevice,
    import: Import<MetalTexture>,
    release: fn(DynamicTexture),
    failure: DeviceFailure,
}

pub(crate) struct Slot(Sprite);

impl Backend {
    pub(crate) fn open(window: &Window) -> Result<Self> {
        let (device, queue, import, release) = window.graphics_context::<Graphics>().context("GPUI window has no Metal context")?;
        let gpu = shared_device(&device, queue)?;
        let failure = DeviceFailure::watch(&gpu.device);
        Ok(Self {
            gpu,
            device,
            import,
            release,
            failure,
        })
    }

    pub(crate) fn gpu(&self) -> &Gpu {
        &self.gpu
    }

    pub(crate) fn check(&self) -> Result<()> {
        if let Some(failure) = self.failure.get() {
            bail!("GPUI's shared Metal map device failed: {failure}");
        }
        Ok(())
    }

    pub(crate) fn allocate(&self, size: Size<DevicePixels>) -> Result<(wgpu::Texture, Slot)> {
        let descriptor = target_descriptor(size);
        let raw = allocate_metal(&self.device, &descriptor)?;
        let slot = Sprite::new(raw.clone(), size, self.import, self.release)?;
        // SAFETY: Both APIs receive a retained reference to the same tracked
        // texture. Its descriptor matches the resource; no external write is
        // allowed while the map still owns the slot.
        let texture = unsafe { wrap_texture(&self.gpu.device, raw, &descriptor) }?;
        Ok((texture, Slot(slot)))
    }

    pub(crate) fn prepare_sample(&self, _: &Slot) -> Result<()> {
        Ok(())
    }

    pub(crate) fn finish_draw(&self) -> Result<()> {
        Ok(())
    }
}

impl Slot {
    pub(crate) fn paint(&self, window: &mut Window, bounds: Bounds<Pixels>) -> Result<()> {
        self.0.paint(window, bounds)
    }
}

fn shared_device(device: &MetalDevice, queue: MetalQueue) -> Result<Gpu> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::METAL;
    let instance = wgpu::Instance::new(descriptor);
    let adapter = futures_lite::future::block_on(instance.enumerate_adapters(wgpu::Backends::METAL))
        .into_iter()
        .find(|adapter| {
            // SAFETY: The borrowed handle is used only for device identity.
            unsafe { adapter.as_hal::<metal::Api>() }.is_some_and(|raw| std::ptr::eq(raw.raw_device(), &**device))
        })
        .context("No wgpu adapter for GPUI's Metal device")?;
    let desc = wgpu::DeviceDescriptor {
        required_features: adapter.features() & wgpu::Features::DEPTH32FLOAT_STENCIL8,
        ..Default::default()
    };
    // SAFETY: Adapter identity was checked on the native device. Both raw
    // objects come from GPUI and are retained, and timestamp queries are disabled.
    let (device, queue) = unsafe {
        let raw = OpenDevice::<metal::Api> {
            device: metal::Device::device_from_raw(device.clone(), desc.required_features, &desc.required_limits),
            queue: metal::Queue::queue_from_raw(queue, 1.0),
        };
        adapter.create_device_from_hal(raw, &desc)?
    };
    Ok(Gpu {
        instance,
        device,
        queue,
        format: wgpu::TextureFormat::Bgra8Unorm,
    })
}

fn allocate_metal(device: &MetalDevice, desc: &wgpu::TextureDescriptor<'_>) -> Result<MetalTexture> {
    let limit = 16_384;
    let (width, height) = (desc.size.width, desc.size.height);
    ensure!(
        (1..=limit).contains(&width) && (1..=limit).contains(&height),
        "Invalid shared Metal texture size"
    );
    // SAFETY: Width and height are checked and do not overflow NSUInteger.
    let descriptor = unsafe {
        MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(MTLPixelFormat::BGRA8Unorm, width as usize, height as usize, false)
    };
    descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
    descriptor.setStorageMode(MTLStorageMode::Private);
    descriptor.setHazardTrackingMode(MTLHazardTrackingMode::Tracked);
    device
        .newTextureWithDescriptor(&descriptor)
        .context("Could not allocate a shared Metal texture")
}

unsafe fn wrap_texture(device: &wgpu::Device, texture: MetalTexture, desc: &wgpu::TextureDescriptor<'_>) -> Result<wgpu::Texture> {
    // SAFETY: The caller keeps the native texture alive and it matches `desc` on this device.
    Ok(unsafe {
        let raw = metal::Device::texture_from_raw(
            texture,
            desc.format,
            MTLTextureType::Type2D,
            1,
            1,
            wgpu::hal::CopyExtent {
                width: desc.size.width,
                height: desc.size.height,
                depth: 1,
            },
            None,
        );
        // MapLibre clears the new texture before it is published for sampling.
        device.create_texture_from_hal::<metal::Api>(raw, desc, wgpu::TextureUses::UNINITIALIZED, false)
    })
}
