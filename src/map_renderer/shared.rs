use anyhow::{Result, ensure};
use mln_rs::{AttachOptions, BorrowedRing, Device, Driver, RenderSession, SyncKind, SyncKinds};
use std::sync::Arc;

pub(crate) struct TextureTarget {
    pub(crate) generation: u64,
    pub(crate) ring: BorrowedRing,
    pub(crate) instance: wgpu::Instance,
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    pub(crate) format: wgpu::TextureFormat,
    pub(crate) wake: mln_rs::Wake,
    pub(crate) attach: Arc<dyn Fn(RenderSession) -> Result<()> + Send + Sync>,
}

impl TextureTarget {
    pub(super) fn device(&self) -> Device {
        Device::webgpu(self.instance.clone(), self.device.clone(), self.queue.clone(), self.format)
    }

    pub(super) fn configure(&self, options: &mut AttachOptions) {
        options.driver = Driver::CallerThread;
        options.producer_sync_kinds = SyncKinds::of(&[SyncKind::QueueOrder]);
        options.driver_work_wake = Some(self.wake.clone());
    }

    pub(super) fn handoff(&self, session: &RenderSession) -> Result<()> {
        (self.attach)(session.clone())?;
        let caps = session.capabilities()?;
        ensure!(
            caps.frame_acquisition && !caps.readback && caps.consumer_sync_kinds.contains(SyncKind::QueueOrder),
            "Expected a queue-ordered texture ring without readback"
        );
        Ok(())
    }
}
