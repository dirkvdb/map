use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context as _, Result, ensure};
use mln_rs::{AcquiredFrame, BorrowedRing, ConsumerSync, Device, GpuSync, Map, SyncKind};

pub(crate) struct TextureTarget {
    pub(crate) generation: u64,
    pub(crate) ring: BorrowedRing,
    pub(crate) instance: wgpu::Instance,
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    pub(crate) format: wgpu::TextureFormat,
    pub(crate) frames: Arc<TextureFrames>,
}

impl TextureTarget {
    pub(super) fn device(&self) -> Device {
        Device::webgpu(self.instance.clone(), self.device.clone(), self.queue.clone(), self.format)
    }
}

/// One exchange per ring. Only the worker acquires/releases leases on the map.
#[derive(Default)]
pub(crate) struct TextureFrames(Mutex<FrameExchange>);

#[derive(Default)]
struct FrameExchange {
    latest: Option<AcquiredFrame>,
    // Taking a lease for paint doesn't unblock rendering. The map shares GPU
    // queue ordering with GPUI, so let GPUI submit its scene first.
    awaiting_submission: bool,
    // A ring replacement can return the displayed lease before the worker
    // has collected the previous one.
    retired: VecDeque<AcquiredFrame>,
}

impl TextureFrames {
    fn lock(&self) -> Result<MutexGuard<'_, FrameExchange>> {
        self.0.lock().map_err(|_| anyhow::anyhow!("Map texture exchange poisoned"))
    }

    pub(super) fn awaiting_submission(&self) -> Result<bool> {
        Ok(self.lock()?.awaiting_submission)
    }

    pub(super) fn publish(&self, map: &mut Map) -> Result<()> {
        let frame = map.acquire_frame()?.context("Rendered map did not publish a texture")?;
        let mut exchange = self.lock()?;
        ensure!(!exchange.awaiting_submission, "Previous shared frame has not been submitted");
        exchange.latest = Some(frame);
        exchange.awaiting_submission = true;
        Ok(())
    }

    pub(crate) fn take_latest(&self) -> Result<Option<AcquiredFrame>> {
        Ok(self.lock()?.latest.take())
    }

    pub(crate) fn submitted(&self) -> Result<()> {
        let mut exchange = self.lock()?;
        ensure!(exchange.awaiting_submission && exchange.latest.is_none(), "No acquired shared frame to submit");
        exchange.awaiting_submission = false;
        Ok(())
    }

    pub(crate) fn retire(&self, frame: AcquiredFrame) -> Result<()> {
        self.lock()?.retired.push_back(frame);
        Ok(())
    }

    pub(super) fn release_retired(&self, map: &mut Map) -> Result<()> {
        loop {
            let retired = self.lock()?.retired.pop_front();
            let Some(frame) = retired else { return Ok(()) };
            release(map, frame)?;
        }
    }
}

fn release(map: &mut Map, frame: AcquiredFrame) -> Result<()> {
    map.release_frame(frame, ConsumerSync::of(GpuSync::of(SyncKind::QueueOrder)))
        .map_err(|release| release.error)
        .context("Could not release shared map texture")
}
