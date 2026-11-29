use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use gpui_kit::component::{ActiveTheme as _, TitleBar, button::Button};
use gpui_kit::{
    AppContext as _, Bounds, Context, IntoElement, ParentElement as _, Pixels, QuitMode, Render, SharedString, Styled as _, Task, Window, WindowBounds, canvas,
    div, px, size,
};
use gpui_wgpu::{WgpuContext, WgpuDynamicTexture};
use mln_rs::mln_engine::camera::{CameraOptions, CameraUpdate};
use mln_rs::mln_style::size::Size;
use mln_rs::mln_webgpu::BorrowedTextures;
use mln_rs::{
    AcquiredFrame, AttachOptions, BorrowedRing, Completion, ConsumerSync, DemandMode, Device, FrameDemand, FrameDisposition, GpuSync, LogicalExtent, Map,
    MapOptions, RenderSession, RenderTarget, Runtime, RuntimeOptions, SyncKind, SyncKinds,
};
use wgpu::rwh::{HasDisplayHandle as _, RawDisplayHandle};

const STYLE: &str = r##"{
  "version":8,
  "sources":{"fixture":{"type":"geojson","data":{"type":"Feature","properties":{},
    "geometry":{"type":"Polygon","coordinates":[[[-18,-14],[21,-8],[13,16],[-11,13],[-18,-14]]]}}}},
  "layers":[{"id":"land","type":"fill","source":"fixture","paint":{"fill-color":"#77ba82","fill-opacity":0.75}}]
}"##;
const SMOKE_FRAMES: u32 = 4;

pub(super) fn run() -> Result<()> {
    env_logger::init();
    let smoke = std::env::var_os("MAP_TEXTURE_PROBE_SMOKE").is_some();
    let painted = Rc::new(Cell::new(0));
    let count = painted.clone();
    let failure = Rc::new(RefCell::new(None));
    let error = failure.clone();
    gpui_kit::application().with_assets(gpui_kit::assets::AllAssets).run(move |cx| {
        gpui_kit::init(cx);
        cx.set_quit_mode(QuitMode::LastWindowClosed);
        let mut options = TitleBar::window_options();
        options.window_bounds = Some(WindowBounds::Windowed(Bounds::centered(None, size(px(720.), px(480.)), cx)));
        if let Err(err) = gpui_kit::open_window(options, cx, |window, cx| {
            window.set_window_title("Shared GPU map texture");
            cx.new(|_| Probe {
                presentation: None,
                extent: None,
                zoomed: false,
                smoke,
                painted: count,
                failure: error.clone(),
            })
        }) {
            *error.borrow_mut() = Some(err.to_string().into());
            cx.quit();
        }
        cx.activate(true);
    });
    if let Some(error) = failure.borrow().as_ref() {
        anyhow::bail!("{error}");
    }
    ensure!(!smoke || painted.get() >= SMOKE_FRAMES, "Probe closed before painting {SMOKE_FRAMES} frames");
    Ok(())
}

struct Probe {
    presentation: Option<Presentation>,
    extent: Option<LogicalExtent>,
    zoomed: bool,
    smoke: bool,
    painted: Rc<Cell<u32>>,
    failure: Rc<RefCell<Option<SharedString>>>,
}

impl Probe {
    fn resize(&mut self, extent: LogicalExtent, window: &mut Window, cx: &mut Context<Self>) {
        if self.extent == Some(extent) || self.failure.borrow().is_some() {
            return;
        }
        self.extent = Some(extent);
        match Presentation::new(extent, self.zoomed, window, cx) {
            Ok(presentation) => self.presentation = Some(presentation),
            Err(error) => self.fail(error, cx),
        }
        cx.notify();
    }

    fn toggle_zoom(&mut self, cx: &mut Context<Self>) {
        if let Some(presentation) = &self.presentation {
            self.zoomed = !self.zoomed;
            if let Err(error) = presentation.set_zoom(self.zoomed) {
                self.fail(error, cx);
            }
        }
    }

    fn on_wake(&mut self, wake: Wake, cx: &mut Context<Self>) {
        if let Some(presentation) = &self.presentation {
            match presentation.on_wake(wake) {
                Ok(true) => cx.notify(),
                Ok(false) => {}
                Err(error) => self.fail(error, cx),
            }
        }
    }

    fn on_painted(&mut self, zoom: Option<f64>, cx: &mut Context<Self>) {
        if !self.smoke || zoom.is_none_or(|zoom| (zoom - zoom_level(self.zoomed)).abs() > 0.001) {
            return;
        }
        self.painted.set(self.painted.get() + 1);
        if self.painted.get() == SMOKE_FRAMES {
            cx.quit();
        } else {
            self.toggle_zoom(cx);
        }
    }

    fn fail(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        eprintln!("Shared GPU map texture: {error:#}");
        self.presentation = None;
        *self.failure.borrow_mut() = Some(format!("{error:#}").into());
        if self.smoke {
            cx.quit();
        }
        cx.notify();
    }

    fn finish_paint(&mut self, result: Result<Option<FrameSwap>>, cx: &mut Context<Self>) {
        match result.and_then(|swap| swap.map(FrameSwap::release).transpose()) {
            Ok(Some(zoom)) => self.on_painted(zoom, cx),
            Ok(None) => {}
            Err(error) => self.fail(error, cx),
        }
    }

    fn viewport(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let resize = cx.entity().downgrade();
        let painted = resize.clone();
        let extent = self.extent;
        let buffer = self.presentation.as_ref().map(|presentation| presentation.buffer.clone());
        canvas(
            move |bounds, window, cx| {
                let size = Size::new(f32::from(bounds.size.width).round() as u32, f32::from(bounds.size.height).round() as u32);
                let next = LogicalExtent::new(size, f64::from(window.scale_factor()));
                if size.is_empty() || extent == Some(next) {
                    return;
                }
                window.defer(cx, move |window, cx| {
                    let _ = resize.update(cx, |view, cx| view.resize(next, window, cx));
                });
            },
            move |bounds, (), window, cx| {
                let Some(buffer) = &buffer else { return };
                let result = buffer.borrow_mut().paint(bounds, window);
                if matches!(result, Ok(None)) {
                    return;
                }
                window.defer(cx, move |_, cx| {
                    let _ = painted.update(cx, |view, cx| view.finish_paint(result, cx));
                });
            },
        )
        .absolute()
        .size_full()
    }
}

impl Render for Probe {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let error = self.failure.borrow().clone();
        let label = if self.zoomed { "Zoom out" } else { "Zoom in" };
        let feedback = error.map_or_else(
            || {
                Button::new("zoom")
                    .label(label)
                    .on_click(cx.listener(|view, _, _, cx| view.toggle_zoom(cx)))
                    .into_any_element()
            },
            |message| div().child(message).into_any_element(),
        );
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                TitleBar::new()
                    .child("Shared GPU map texture")
                    .on_close_window(|_, window, _| window.remove_window()),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(self.viewport(cx))
                    .child(div().absolute().top_3().left_3().child(feedback)),
            )
    }
}

#[derive(Clone, Copy)]
enum Wake {
    Draw,
    Frame,
}

struct Presentation {
    _watch: Task<Option<()>>,
    session: RenderSession,
    map: Map,
    buffer: Rc<RefCell<GpuBuffer>>,
}

impl Presentation {
    fn new(extent: LogicalExtent, zoomed: bool, window: &mut Window, cx: &mut Context<Probe>) -> Result<Self> {
        let (buffer, target) = create_target(&window_context(window)?, extent)?;
        let map = create_map(extent)?;
        let (send, receive) = async_channel::unbounded();
        let frames = send.clone();
        let options = AttachOptions {
            redraw_wake: Some(Arc::new(move || {
                let _ = send.try_send(Wake::Draw);
            })),
            frame_wake: Some(Arc::new(move || {
                let _ = frames.try_send(Wake::Frame);
            })),
            producer_sync_kinds: SyncKinds::of(&[SyncKind::QueueOrder]),
            ..Default::default()
        };
        let (session, attached) = map.attach(target, options)?;
        wait(attached)?;
        let caps = session.capabilities()?;
        ensure!(
            caps.frame_acquisition && !caps.readback && caps.consumer_sync_kinds.contains(SyncKind::QueueOrder),
            "Expected a queue-ordered texture ring without readback"
        );
        let watch = cx.spawn(async move |view, cx| {
            loop {
                let wake = receive.recv().await.ok()?;
                view.update(cx, |view, cx| view.on_wake(wake, cx)).ok()?;
            }
        });
        let presentation = Self {
            _watch: watch,
            session,
            map,
            buffer: Rc::new(RefCell::new(buffer)),
        };
        presentation.set_zoom(zoomed)?;
        Ok(presentation)
    }

    fn set_zoom(&self, zoomed: bool) -> Result<()> {
        wait(self.map.update_camera(CameraUpdate {
            camera: CameraOptions {
                zoom: Some(zoom_level(zoomed)),
                ..Default::default()
            },
            ..Default::default()
        })?)?;
        self.session.demand_frame(FrameDemand::new(DemandMode::Force, 0))?;
        Ok(())
    }

    fn on_wake(&self, wake: Wake) -> Result<bool> {
        if matches!(wake, Wake::Draw) {
            self.session.demand_frame(FrameDemand::new(DemandMode::IfChanged, 0))?;
            return Ok(false);
        }
        for frame in self.session.drain_frame_results()? {
            ensure!(frame.disposition != FrameDisposition::Failed, "{:?}", self.session.snapshot()?.failure);
        }
        let Some(frame) = self.session.acquire_frame()? else { return Ok(false) };
        ensure!(
            frame.producer_sync().kind == SyncKind::QueueOrder,
            "Expected a submitted texture on GPUI's queue"
        );
        self.buffer.borrow_mut().pending = Some(frame);
        Ok(true)
    }
}

struct GpuBuffer {
    textures: Vec<WgpuDynamicTexture>,
    shown: Option<AcquiredFrame>,
    pending: Option<AcquiredFrame>,
}

impl GpuBuffer {
    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window) -> Result<Option<FrameSwap>> {
        let Some(frame) = self.pending.as_ref().or(self.shown.as_ref()) else {
            return Ok(None);
        };
        self.textures[frame.slot()].paint(window, bounds)?;
        let Some(next) = self.pending.take() else { return Ok(None) };
        let zoom = next.result().view.map(|view| view.camera.zoom);
        eprintln!(
            "Painted GPU frame {} in slot {} (zoom {zoom:?}; CPU readback disabled)",
            next.result().frame_generation,
            next.slot()
        );
        // GPUI can present the same scene again without repainting it. Retain its
        // slot until a replacement scene is painted; retire it after window.present().
        Ok(Some(FrameSwap {
            retired: self.shown.replace(next),
            zoom,
        }))
    }
}

struct FrameSwap {
    retired: Option<AcquiredFrame>,
    zoom: Option<f64>,
}

impl FrameSwap {
    fn release(self) -> Result<Option<f64>> {
        if let Some(frame) = self.retired {
            frame
                .release(ConsumerSync::of(GpuSync::of(SyncKind::QueueOrder)))
                .map_err(|(_, _, error)| error)?;
        }
        Ok(self.zoom)
    }
}

fn zoom_level(zoomed: bool) -> f64 {
    if zoomed { 3.0 } else { 2.0 }
}

fn window_context(window: &Window) -> Result<WgpuContext> {
    let gpu = window.graphics_context::<WgpuContext>().context("GPUI window has no wgpu context")?;
    let display = match window.display_handle()?.as_raw() {
        RawDisplayHandle::Wayland(_) => "Wayland",
        RawDisplayHandle::Xlib(_) | RawDisplayHandle::Xcb(_) => "X11",
        _ => "unknown display",
    };
    eprintln!("Sharing GPUI's {:?} device on {display}", gpu.backend());
    Ok(gpu)
}

fn create_target(gpu: &WgpuContext, extent: LogicalExtent) -> Result<(GpuBuffer, RenderTarget)> {
    // Match mln-rs's conversion from logical pixels and the map's pixel ratio.
    let scale = extent.scale_factor as f32;
    let physical = Size::new((extent.size.width as f32 * scale) as u32, (extent.size.height as f32 * scale) as u32);
    let size = gpui_kit::size(
        gpui_kit::DevicePixels(physical.width.try_into()?),
        gpui_kit::DevicePixels(physical.height.try_into()?),
    );
    let mut textures = Vec::new();
    let mut targets = Vec::new();
    for _ in 0..3 {
        let texture = gpu.create_dynamic_texture(size)?;
        targets.push(texture.target_texture()?);
        textures.push(texture);
    }
    let ring = BorrowedRing::webgpu(BorrowedTextures {
        textures: targets,
        size: mln_rs::mln_gfx::Size::new(physical.width, physical.height),
        depth_textures: Vec::new(),
    });
    let device = Device::webgpu(gpu.instance.clone(), (*gpu.device).clone(), (*gpu.queue).clone(), gpu.color_texture_format());
    Ok((
        GpuBuffer {
            textures,
            shown: None,
            pending: None,
        },
        RenderTarget::Borrowed {
            size: extent.size,
            ring,
            device,
        },
    ))
}

fn create_map(extent: LogicalExtent) -> Result<Map> {
    let runtime = Runtime::new(&RuntimeOptions::default())?;
    let mut options = MapOptions::default();
    options.map.size = extent.size;
    options.map.pixel_ratio = extent.scale_factor as f32;
    let (map, created) = runtime.create_map(options)?;
    wait(created)?;
    wait(map.set_style_json(STYLE)?)?;
    Ok(map)
}

fn wait<T: Send + 'static>(completion: Completion<T>) -> Result<T> {
    let (send, receive) = std::sync::mpsc::channel();
    completion.on_complete(move |result| {
        let _ = send.send(result);
    });
    Ok(receive.recv_timeout(Duration::from_secs(5)).context("MapLibre probe command timed out")??)
}
