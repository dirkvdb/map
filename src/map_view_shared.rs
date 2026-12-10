use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use gpui_kit::{App, Bounds, Context, DevicePixels, Pixels, WeakEntity, Window, size};
use mln_rs::mln_gfx::Size as GpuSize;
use mln_rs::mln_style::size::Size;
use mln_rs::mln_webgpu::BorrowedTextures;
use mln_rs::{AcquiredFrame, BorrowedRing, LogicalExtent, SyncKind};

use super::{MapRenderer, MapView, Viewport};
use crate::map_renderer::shared::{TextureFrames, TextureTarget};

#[path = "map_view_shared/backend/mod.rs"]
mod backend;

use backend::{Backend, Slot};

pub(super) struct SharedPresentation {
    viewport: Option<Viewport>,
    pub(super) paint: Rc<RefCell<SharedPaint>>,
}

impl SharedPresentation {
    fn new(window: &Window) -> Result<Self> {
        let backend = Backend::open(window)?;
        Ok(Self {
            viewport: None,
            paint: Rc::new(RefCell::new(SharedPaint {
                backend,
                frames: None,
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
        let target = self.paint.borrow_mut().replace_ring(viewport)?;
        self.viewport = Some(viewport);
        Ok(Some(target))
    }
}

pub(super) struct SharedPaint {
    frames: Option<Arc<TextureFrames>>,
    backend: Backend,
    generation: u64,
    textures: Vec<Rc<Slot>>,
    displayed: Option<DisplayFrame>,
}

struct DisplayFrame {
    lease: AcquiredFrame,
    texture: Rc<Slot>,
    frames: Arc<TextureFrames>,
}

struct PaintedFrame {
    frames: Arc<TextureFrames>,
    retired: Option<DisplayFrame>,
}

impl SharedPaint {
    fn replace_ring(&mut self, viewport: Viewport) -> Result<TextureTarget> {
        let physical = LogicalExtent::new(Size::new(viewport.width.get(), viewport.height.get()), f64::from(viewport.scale))
            .physical_size()
            .context("Invalid physical size for the shared map textures")?;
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
        // Keep the last displayed texture and its lease until the new ring has a frame.
        let frames = Arc::new(TextureFrames::default());
        self.frames = Some(frames.clone());
        let gpu = self.backend.gpu();
        Ok(TextureTarget {
            generation: self.generation,
            ring: BorrowedRing::webgpu(BorrowedTextures {
                textures: targets,
                size: GpuSize::new(physical.width, physical.height),
                depth_textures: Vec::new(),
            }),
            instance: gpu.instance.clone(),
            device: gpu.device.clone(),
            queue: gpu.queue.clone(),
            format: gpu.format,
            frames,
        })
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window) -> Result<Option<PaintedFrame>> {
        self.backend.check()?;
        if let Some(frames) = &self.frames
            && let Some(frame) = frames.take_latest()?
        {
            return self.paint_new(frame, frames.clone(), bounds, window);
        }
        if let Some(frame) = &self.displayed {
            frame.texture.paint(window, bounds)?;
        }
        Ok(None)
    }

    fn paint_new(&mut self, frame: AcquiredFrame, frames: Arc<TextureFrames>, bounds: Bounds<Pixels>, window: &mut Window) -> Result<Option<PaintedFrame>> {
        ensure!(
            frame.producer_sync().kind == SyncKind::QueueOrder,
            "Expected a shared texture submitted on GPUI's queue"
        );
        let texture = self.textures.get(frame.slot()).context("Shared map ring published an invalid slot")?.clone();
        self.backend.prepare_sample(&texture)?;
        texture.paint(window, bounds)?;
        log::trace!(target: "map::frame_timing", "GPUI painted shared map texture frame={} ring={}", frame.result().frame_generation, self.generation);
        let retired = self.displayed.replace(DisplayFrame {
            lease: frame,
            texture,
            frames: frames.clone(),
        });
        Ok(Some(PaintedFrame { frames, retired }))
    }

    fn submit_painted(&self, painted: Option<PaintedFrame>) -> Result<()> {
        let Some(painted) = painted else { return Ok(()) };
        if let Some(retired) = painted.retired {
            self.backend.finish_draw()?;
            retired.frames.retire(retired.lease)?;
        }
        painted.frames.submitted()
    }
}

impl MapView {
    pub(super) fn start_shared(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Err(error) = self.open_shared(window, cx) {
            self.fail_presentation(&error, cx);
        }
    }

    fn open_shared(&mut self, window: &Window, cx: &mut Context<Self>) -> Result<()> {
        self.shared = Some(SharedPresentation::new(window)?);
        self.install_renderer(MapRenderer::for_viewport()?, cx)
    }

    pub(super) fn resize_shared(&mut self, viewport: Viewport) -> Result<()> {
        if let (Some(shared), Some(renderer)) = (&mut self.shared, &mut self.renderer)
            && let Some(target) = shared.resize(viewport)?
        {
            renderer.set_texture(target);
        }
        Ok(())
    }

    pub(super) fn paint_shared(paint: &Rc<RefCell<SharedPaint>>, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App, view: WeakEntity<Self>) {
        let result = paint.borrow_mut().paint(bounds, window);
        if matches!(result, Ok(None)) {
            return;
        }
        // GPUI can replay the current scene. Insert the consumer-to-producer
        // sync and return the slot only after GPUI submits its replacement.
        let paint = paint.clone();
        window.defer(cx, move |_, cx| {
            let _ = view.update(cx, |view, cx| view.finish_shared_paint(&paint, result, cx));
        });
    }

    fn finish_shared_paint(&mut self, paint: &Rc<RefCell<SharedPaint>>, result: Result<Option<PaintedFrame>>, cx: &mut Context<Self>) {
        let Some(shared) = &self.shared else { return };
        if !Rc::ptr_eq(&shared.paint, paint) {
            return;
        }
        match result.and_then(|frame| paint.borrow().submit_painted(frame)) {
            Ok(()) => {
                if let Some(renderer) = &self.renderer {
                    renderer.frame_submitted();
                }
            }
            Err(error) => self.fail_presentation(&error, cx),
        }
    }
}
