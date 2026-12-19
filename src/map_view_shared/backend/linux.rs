use anyhow::{Context as _, Result, ensure};
use gpui_kit::{Bounds, DevicePixels, Pixels, Size, Window};
use gpui_renderer_wgpu::{WgpuContext, WgpuDynamicTexture};

use super::Gpu;

pub(crate) struct Backend {
    context: WgpuContext,
    gpu: Gpu,
}

pub(crate) struct Slot(WgpuDynamicTexture);

impl Backend {
    pub(crate) fn open(window: &Window) -> Result<Self> {
        let context = window.graphics_context::<WgpuContext>().context("GPUI window has no wgpu context")?;
        let gpu = Gpu {
            instance: context.instance.clone(),
            device: (*context.device).clone(),
            queue: (*context.queue).clone(),
            format: context.color_texture_format(),
        };
        Ok(Self { context, gpu })
    }

    pub(crate) fn gpu(&self) -> &Gpu {
        &self.gpu
    }

    pub(crate) fn check(&self) -> Result<()> {
        ensure!(!self.context.device_lost(), "GPUI's shared map device was lost");
        Ok(())
    }

    pub(crate) fn allocate(&self, size: Size<DevicePixels>) -> Result<(wgpu::Texture, Slot)> {
        let slot = self.context.create_dynamic_texture(size)?;
        Ok((slot.target_texture()?, Slot(slot)))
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
