use anyhow::{Context as _, Result, bail};
use gpui_kit::{Bounds, DevicePixels, DynamicTexture, Pixels, Size, Window};
use std::cell::Cell;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use wgpu::hal::dx12;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::{
    Direct3D11::*,
    Direct3D12::*,
    Dxgi::{Common::*, IDXGIAdapter1},
};
use windows::core::{Interface as _, PCWSTR};

use super::Gpu;
use super::native::{DeviceFailure, Import, Sprite, target_descriptor};

type Graphics = (IDXGIAdapter1, ID3D11Device, ID3D11DeviceContext, Import<ID3D11Texture2D>, fn(DynamicTexture));

pub(crate) struct Backend {
    gpu: Gpu,
    d3d12: ID3D12Device,
    d3d11: ID3D11Device5,
    immediate: ID3D11DeviceContext4,
    ready: SharedFence,
    retired: SharedFence,
    import: Import<ID3D11Texture2D>,
    release: fn(DynamicTexture),
    failure: DeviceFailure,
}

pub(crate) struct Slot {
    sprite: Sprite,
    target: wgpu::Texture,
}

impl Slot {
    pub(crate) fn paint(&self, window: &mut Window, bounds: Bounds<Pixels>) -> Result<()> {
        self.sprite.paint(window, bounds)
    }
}

impl Backend {
    pub(crate) fn open(window: &Window) -> Result<Self> {
        let (adapter, d3d11, immediate, import, release) = window.graphics_context::<Graphics>().context("GPUI window has no Direct3D context")?;
        let gpu = shared_device(&adapter)?;
        // SAFETY: The guard only lends the handle; the clone keeps the device alive.
        let d3d12 = unsafe { gpu.device.as_hal::<dx12::Api>() }
            .context("Shared map device is not D3D12")?
            .raw_device()
            .clone();
        let d3d11 = d3d11.cast::<ID3D11Device5>().context("Shared textures require D3D11 fences")?;
        let immediate = immediate
            .cast::<ID3D11DeviceContext4>()
            .context("GPUI context does not support shared fences")?;
        let ready = SharedFence::new(&d3d12, &d3d11)?;
        let retired = SharedFence::new(&d3d12, &d3d11)?;
        let failure = DeviceFailure::watch(&gpu.device);
        Ok(Self {
            gpu,
            d3d12,
            d3d11,
            immediate,
            ready,
            retired,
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
            // SAFETY: The producer device is retained by this backend.
            let removed = unsafe { self.d3d12.GetDeviceRemovedReason() }.err();
            let removed = removed.map_or_else(String::new, |reason| format!(" (D3D12 removal reason: {reason})"));
            bail!("The shared D3D12 map device failed: {failure}{removed}");
        }
        // SAFETY: The consumer device is retained by this backend.
        unsafe { self.d3d11.GetDeviceRemovedReason() }.context("GPUI's D3D11 device was lost")
    }

    pub(crate) fn allocate(&self, size: Size<DevicePixels>) -> Result<(wgpu::Texture, Slot)> {
        let descriptor = target_descriptor(size);
        let resource = shared_resource(&self.d3d12, descriptor.size)?;
        let handle = share_handle(&self.d3d12, &resource)?;
        // SAFETY: The handle names this live D3D12 resource on the same adapter.
        let native = unsafe { self.d3d11.OpenSharedResource1::<ID3D11Texture2D>(raw_handle(&handle)) }?;
        let sprite = Sprite::new(native, size, self.import, self.release)?;
        // SAFETY: The resource is on wgpu's own D3D12 device, matches the
        // descriptor and was created in COMMON. MapLibre clears it before it is
        // published for sampling, and the fences order external access.
        let target = unsafe {
            let texture = dx12::Device::texture_from_raw(resource, descriptor.format, descriptor.dimension, descriptor.size, 1, 1, None);
            self.gpu
                .device
                .create_texture_from_hal::<dx12::Api>(texture, &descriptor, wgpu::TextureUses::UNINITIALIZED, false)
        };
        Ok((target.clone(), Slot { sprite, target }))
    }

    pub(crate) fn prepare_sample(&self, slot: &Slot) -> Result<()> {
        let mut encoder = self.gpu.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Hand the map texture to D3D11"),
        });
        // PRESENT maps to COMMON on D3D12. External D3D11 access must start
        // with the resource in COMMON, not in MapLibre's render-target state.
        encoder.transition_resources(
            std::iter::empty(),
            std::iter::once(wgpu::TextureTransition {
                texture: &slot.target,
                selector: None,
                state: wgpu::TextureUses::PRESENT,
            }),
        );
        let value = self.ready.next_value();
        // SAFETY: Both fence views refer to the same retained shared fence.
        let queue = unsafe { self.gpu.queue.as_hal::<dx12::Api>() }.context("Shared map queue is not D3D12")?;
        queue.add_signal_fence(self.ready.producer.clone(), value);
        drop(queue);
        self.gpu.queue.submit(Some(encoder.finish()));
        // SAFETY: Only the window thread uses the immediate context. This
        // queues a GPU wait before GPUI's following draws, without a CPU wait.
        unsafe { self.immediate.Wait(&self.ready.consumer, value) }?;
        Ok(())
    }

    pub(crate) fn finish_draw(&self) -> Result<()> {
        let value = self.retired.next_value();
        // SAFETY: The window thread has submitted the replacement scene. Signal
        // after all D3D11 samples, and flush even if the window now becomes idle.
        unsafe {
            self.immediate.Signal(&self.retired.consumer, value)?;
            self.immediate.Flush();
        }
        // SAFETY: This is the queue of MapLibre's borrowed textures. The wait
        // is enqueued before any later write to the retired ring slot.
        let queue = unsafe { self.gpu.queue.as_hal::<dx12::Api>() }.context("Shared map queue is not D3D12")?;
        queue.add_wait_fence(self.retired.producer.clone(), value);
        Ok(())
    }
}

struct SharedFence {
    producer: ID3D12Fence,
    consumer: ID3D11Fence,
    value: Cell<u64>,
}

impl SharedFence {
    fn new(d3d12: &ID3D12Device, d3d11: &ID3D11Device5) -> Result<Self> {
        // SAFETY: The devices are retained and on the same DXGI adapter.
        let producer: ID3D12Fence = unsafe { d3d12.CreateFence(0, D3D12_FENCE_FLAG_SHARED) }?;
        let handle = share_handle(d3d12, &producer)?;
        let mut consumer = None;
        // SAFETY: `handle` names our live D3D12 fence and `consumer` is writable.
        unsafe { d3d11.OpenSharedFence(raw_handle(&handle), &mut consumer) }?;
        Ok(Self {
            producer,
            consumer: consumer.context("D3D11 did not return a shared fence")?,
            value: Cell::new(0),
        })
    }

    fn next_value(&self) -> u64 {
        let value = self.value.get() + 1;
        self.value.set(value);
        value
    }
}

fn raw_handle(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

fn share_handle(device: &ID3D12Device, object: &ID3D12DeviceChild) -> Result<OwnedHandle> {
    // SAFETY: Shared-handle creation returns an owned handle on success.
    let handle = unsafe { device.CreateSharedHandle(object, None, 0x1000_0000, PCWSTR::null()) }?;
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

fn shared_resource(device: &ID3D12Device, size: wgpu::Extent3d) -> Result<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size.width),
        Height: size.height,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        ..Default::default()
    };
    let mut resource = None;
    // SAFETY: The descriptors and output slot live throughout the call. A
    // committed shared allocation is required by OpenSharedResource1.
    unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_SHARED, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut resource) }?;
    resource.context("D3D12 did not return a shared texture")
}

fn shared_device(adapter: &IDXGIAdapter1) -> Result<Gpu> {
    // SAFETY: GPUI returned a retained DXGI adapter, so reading its LUID is valid.
    let expected = unsafe { adapter.GetDesc1()? }.AdapterLuid;
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::DX12;
    let instance = wgpu::Instance::new(descriptor);
    let adapter = futures_lite::future::block_on(instance.enumerate_adapters(wgpu::Backends::DX12))
        .into_iter()
        .find(|adapter| {
            // SAFETY: The HAL adapter is borrowed only to read its description.
            unsafe { adapter.as_hal::<dx12::Api>().and_then(|raw| raw.raw_adapter().GetDesc1().ok()) }
                .is_some_and(|desc| desc.AdapterLuid.HighPart == expected.HighPart && desc.AdapterLuid.LowPart == expected.LowPart)
        })
        .context("No D3D12 adapter matches GPUI's D3D11 device")?;
    let descriptor = wgpu::DeviceDescriptor {
        required_features: adapter.features() & wgpu::Features::DEPTH32FLOAT_STENCIL8,
        ..Default::default()
    };
    let info = adapter.get_info();
    log::info!(
        "Shared map device: {} ({:?}, driver {} {})",
        info.name,
        info.device_type,
        info.driver,
        info.driver_info
    );
    let (device, queue) = futures_lite::future::block_on(adapter.request_device(&descriptor))?;
    Ok(Gpu {
        instance,
        device,
        queue,
        format: wgpu::TextureFormat::Bgra8Unorm,
    })
}
