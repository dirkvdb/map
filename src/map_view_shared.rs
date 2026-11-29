use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use gpui_kit::{App, Bounds, Context, DevicePixels, Pixels, Task, WeakEntity, Window, size};
use mln_rs::mln_gfx::Size;
use mln_rs::mln_webgpu::BorrowedTextures;
use mln_rs::{AcquiredFrame, BorrowedRing, ConsumerSync, DriverWork, GpuSync, RenderSession, SyncKind};

use super::{MapRenderer, MapView, Viewport};
use crate::map_renderer::shared::TextureTarget;

#[path = "map_view_shared/backend/mod.rs"]
mod backend;

use backend::{Backend, Slot};

enum DriverEvent {
    Attach(u64, RenderSession),
    WorkReady,
}

pub(super) struct SharedPresentation {
    _watch: Task<Option<()>>,
    events: async_channel::Sender<DriverEvent>,
    viewport: Option<Viewport>,
    pub(super) paint: Rc<RefCell<SharedPaint>>,
}

impl SharedPresentation {
    fn new(window: &Window, cx: &mut Context<MapView>) -> Result<Self> {
        let backend = Backend::open(window)?;
        let (events, receive) = async_channel::unbounded();
        let watch = cx.spawn_in(window, async move |view, cx| {
            loop {
                let event = receive.recv().await.ok()?;
                view.update_in(cx, |view, _, cx| view.shared_event(event, cx)).ok()?;
            }
        });
        Ok(Self {
            _watch: watch,
            events,
            viewport: None,
            paint: Rc::new(RefCell::new(SharedPaint {
                backend,
                active: None,
                generation: 0,
                textures: Vec::new(),
                displayed: None,
            })),
        })
    }

    fn resize(&mut self, viewport: Viewport) -> Result<Option<TextureTarget>> {
        if self.viewport == Some(viewport) {
            return Ok(None);
        }
        let target = self.paint.borrow_mut().replace_ring(viewport, &self.events)?;
        self.viewport = Some(viewport);
        Ok(Some(target))
    }
}

pub(super) struct SharedPaint {
    active: Option<ActiveSession>,
    backend: Backend,
    generation: u64,
    textures: Vec<Rc<Slot>>,
    displayed: Option<DisplayFrame>,
}

struct ActiveSession {
    driver: DriverWork,
    session: RenderSession,
    generation: u64,
}

impl ActiveSession {
    fn new(generation: u64, session: RenderSession) -> Result<Self> {
        let driver = session.take_driver_work()?;
        Ok(Self { driver, session, generation })
    }
}

struct DisplayFrame {
    lease: Option<AcquiredFrame>,
    texture: Rc<Slot>,
}

impl Drop for DisplayFrame {
    fn drop(&mut self) {
        if let Some(frame) = self.lease.take()
            && let Err((_, _, error)) = frame.release(ConsumerSync::of(GpuSync::of(SyncKind::QueueOrder)))
        {
            log::warn!("Could not release shared map texture: {error}");
        }
    }
}

impl SharedPaint {
    fn replace_ring(&mut self, viewport: Viewport, events: &async_channel::Sender<DriverEvent>) -> Result<TextureTarget> {
        let physical = Size::new(
            (viewport.width.get() as f32 * viewport.scale) as u32,
            (viewport.height.get() as f32 * viewport.scale) as u32,
        );
        let pixels = size(DevicePixels(physical.width.try_into()?), DevicePixels(physical.height.try_into()?));
        let mut textures = Vec::new();
        let mut targets = Vec::new();
        for _ in 0..3 {
            let (target, texture) = self.backend.allocate(pixels)?;
            targets.push(target);
            textures.push(Rc::new(texture));
        }
        self.generation += 1;
        self.textures = textures;
        // Keep the last displayed texture and its lease while the new session attaches.
        let wake = events.clone();
        let attach = events.clone();
        let generation = self.generation;
        let gpu = self.backend.gpu();
        Ok(TextureTarget {
            generation,
            ring: BorrowedRing::webgpu(BorrowedTextures {
                textures: targets,
                size: physical,
                depth_textures: Vec::new(),
            }),
            instance: gpu.instance.clone(),
            device: gpu.device.clone(),
            queue: gpu.queue.clone(),
            format: gpu.format,
            wake: Arc::new(move || {
                let _ = wake.try_send(DriverEvent::WorkReady);
            }),
            attach: Arc::new(move |session| attach.try_send(DriverEvent::Attach(generation, session)).context("Map paint task stopped")),
        })
    }

    fn acquire_after_service(&mut self) -> Result<Option<AcquiredFrame>> {
        let Some(active) = &self.active else { return Ok(None) };
        let result = active.driver.service();
        if active.driver.is_finished() {
            let current = active.generation == self.generation;
            self.active = None;
            if current {
                result?;
            }
            return Ok(None);
        }
        result?;
        if active.generation != self.generation {
            // Service old work to let the worker finish retiring its session,
            // but never index the new ring with a slot from the old one.
            return Ok(None);
        }
        Ok(active.session.acquire_frame()?)
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window) -> Result<Option<DisplayFrame>> {
        self.backend.check()?;
        let next = self.acquire_after_service()?;
        if let Some(frame) = next {
            return self.paint_new(frame, bounds, window);
        }
        if let Some(frame) = &self.displayed {
            frame.texture.paint(window, bounds)?;
        }
        Ok(None)
    }

    fn paint_new(&mut self, frame: AcquiredFrame, bounds: Bounds<Pixels>, window: &mut Window) -> Result<Option<DisplayFrame>> {
        ensure!(
            frame.producer_sync().kind == SyncKind::QueueOrder,
            "Expected a shared texture submitted on GPUI's queue"
        );
        let texture = self.textures.get(frame.slot()).context("Shared map ring published an invalid slot")?.clone();
        self.backend.prepare_sample(&texture)?;
        texture.paint(window, bounds)?;
        log::trace!(target: "map::frame_timing", "GPUI painted shared map texture frame={} ring={} in the submission paint", frame.result().frame_generation, self.generation);
        Ok(self.displayed.replace(DisplayFrame { lease: Some(frame), texture }))
    }
}

impl MapView {
    pub(super) fn start_shared(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Err(error) = self.open_shared(window, cx) {
            self.fail_presentation(&error, cx);
        }
    }

    fn open_shared(&mut self, window: &Window, cx: &mut Context<Self>) -> Result<()> {
        self.shared = Some(SharedPresentation::new(window, cx)?);
        self.install_renderer(MapRenderer::for_viewport()?, cx)
    }

    fn shared_event(&mut self, event: DriverEvent, cx: &mut Context<Self>) {
        let Some(shared) = &self.shared else { return };
        if let DriverEvent::Attach(generation, session) = event {
            match ActiveSession::new(generation, session) {
                Ok(active) => shared.paint.borrow_mut().active = Some(active),
                Err(error) => return self.fail_presentation(&error, cx),
            }
        }
        cx.notify();
    }

    pub(super) fn resize_shared(&mut self, viewport: Viewport) -> Result<()> {
        if let (Some(shared), Some(renderer)) = (&mut self.shared, &mut self.renderer)
            && let Some(target) = shared.resize(viewport)?
        {
            renderer.set_texture(target);
        }
        Ok(())
    }

    pub(super) fn paint_shared(paint: &RefCell<SharedPaint>, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App, view: WeakEntity<Self>) {
        let result = paint.borrow_mut().paint(bounds, window);
        if matches!(result, Ok(None)) {
            return;
        }
        // GPUI can replay the current scene. Insert the consumer-to-producer
        // sync and return the slot only after GPUI submits its replacement.
        window.defer(cx, move |_, cx| {
            let _ = view.update(cx, |view, cx| view.finish_shared_paint(result, cx));
        });
    }

    fn finish_shared_paint(&mut self, result: Result<Option<DisplayFrame>>, cx: &mut Context<Self>) {
        let Some(shared) = &self.shared else { return };
        let mut paint = shared.paint.borrow_mut();
        let (retired, result) = match result {
            Ok(Some(frame)) => (Some(frame), paint.backend.finish_draw()),
            Ok(None) => return,
            Err(error) => (None, Err(error)),
        };
        if let Err(error) = result {
            // Never give the producer a sampled slot if synchronization failed.
            paint.active.take();
            drop(paint);
            self.fail_presentation(&error, cx);
        }
        drop(retired);
    }
}
