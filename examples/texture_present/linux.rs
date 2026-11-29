use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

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
    AcquiredFrame, AttachOptions, BorrowedRing, Completion, ConsumerSync, DemandMode, Device, Driver, DriverWork, FrameDemand, FrameDisposition, GpuSync,
    LogicalExtent, Map, MapOptions, RenderSession, RenderTarget, Runtime, RuntimeOptions, SyncKind, SyncKinds,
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
                before_smoke_resize: None,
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
    before_smoke_resize: Option<Size>,
    painted: Rc<Cell<u32>>,
    failure: Rc<RefCell<Option<SharedString>>>,
}

impl Probe {
    fn resize(&mut self, extent: LogicalExtent, window: &mut Window, cx: &mut Context<Self>) {
        if self.extent == Some(extent) || self.failure.borrow().is_some() {
            return;
        }
        self.extent = Some(extent);
        let previous = self.presentation.as_ref().and_then(|p| p.paint.borrow().displayed_texture());
        match Presentation::new(extent, self.zoomed, previous, window, cx) {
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

    fn on_painted(&mut self, frame: PaintedMap, cx: &mut Context<Self>) {
        if !self.smoke || !self.is_expected_frame(frame) {
            return;
        }
        let count = self.painted.get() + 1;
        self.painted.set(count);
        match count {
            SMOKE_FRAMES => cx.quit(),
            2 => {
                self.before_smoke_resize = Some(frame.extent.size);
                // Resize the canvas even if the window manager tiles the window.
                cx.notify();
                self.toggle_zoom(cx);
            }
            _ => self.toggle_zoom(cx),
        }
    }

    fn is_expected_frame(&self, frame: PaintedMap) -> bool {
        self.extent == Some(frame.extent) && self.before_smoke_resize != Some(frame.extent.size) && (frame.zoom - zoom_level(self.zoomed)).abs() <= 0.001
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
            Ok(Some(Some(frame))) => self.on_painted(frame, cx),
            Ok(_) => {}
            Err(error) => self.fail(error, cx),
        }
    }

    fn viewport(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let resize = cx.entity().downgrade();
        let painted = resize.clone();
        let extent = self.extent;
        let inset = px(if self.before_smoke_resize.is_some() { 64. } else { 0. });
        let paint = self.presentation.as_ref().map(|presentation| presentation.paint.clone());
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
                let Some(paint) = &paint else { return };
                let result = paint.borrow_mut().paint(bounds, window);
                if matches!(result, Ok(None)) {
                    return;
                }
                window.defer(cx, move |_, cx| {
                    let _ = painted.update(cx, |view, cx| view.finish_paint(result, cx));
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .right(inset)
        .bottom(inset)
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

enum Wake {
    Draw,
    Paint,
    Failed(mln_rs::Error),
}

struct Presentation {
    _watch: Task<Option<()>>,
    map: Map,
    wake: async_channel::Sender<Wake>,
    paint: Rc<RefCell<MapPaint>>,
}

impl Presentation {
    fn new(extent: LogicalExtent, zoomed: bool, previous: Option<Rc<WgpuDynamicTexture>>, window: &mut Window, cx: &mut Context<Probe>) -> Result<Self> {
        let gpu = window_context(window)?;
        let (textures, target) = create_target(&gpu, extent)?;
        let (wake, receive) = async_channel::unbounded();
        let map = create_map(extent, &wake)?;
        let (session, attached) = map.attach(target, attach_options(&wake))?;
        report_errors(attached, &wake);
        let driver = session.take_driver_work()?;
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
        let paint = Rc::new(RefCell::new(MapPaint {
            driver,
            session,
            gpu,
            textures,
            shown: None,
            previous,
        }));
        let presentation = Self {
            _watch: watch,
            map,
            wake,
            paint,
        };
        presentation.set_zoom(zoomed)?;
        Ok(presentation)
    }

    fn set_zoom(&self, zoomed: bool) -> Result<()> {
        report_errors(
            self.map.update_camera(CameraUpdate {
                camera: CameraOptions {
                    zoom: Some(zoom_level(zoomed)),
                    ..Default::default()
                },
                ..Default::default()
            })?,
            &self.wake,
        );
        self.paint.borrow().session.demand_frame(FrameDemand::new(DemandMode::Force, 0))?;
        Ok(())
    }

    fn on_wake(&self, wake: Wake) -> Result<bool> {
        match wake {
            Wake::Draw => {
                self.paint.borrow().session.demand_frame(FrameDemand::new(DemandMode::IfChanged, 0))?;
                Ok(false)
            }
            Wake::Paint => Ok(true),
            Wake::Failed(error) => Err(error.into()),
        }
    }
}

fn attach_options(wake: &async_channel::Sender<Wake>) -> AttachOptions {
    let draw = wake.clone();
    let driver_work = wake.clone();
    let frame = wake.clone();
    AttachOptions {
        driver: Driver::CallerThread,
        redraw_wake: Some(Arc::new(move || {
            let _ = draw.try_send(Wake::Draw);
        })),
        driver_work_wake: Some(Arc::new(move || {
            let _ = driver_work.try_send(Wake::Paint);
        })),
        frame_wake: Some(Arc::new(move || {
            let _ = frame.try_send(Wake::Paint);
        })),
        producer_sync_kinds: SyncKinds::of(&[SyncKind::QueueOrder]),
    }
}

struct MapPaint {
    driver: DriverWork,
    session: RenderSession,
    gpu: WgpuContext,
    textures: Vec<Rc<WgpuDynamicTexture>>,
    shown: Option<AcquiredFrame>,
    previous: Option<Rc<WgpuDynamicTexture>>,
}

impl MapPaint {
    fn displayed_texture(&self) -> Option<Rc<WgpuDynamicTexture>> {
        self.shown
            .as_ref()
            .map(|frame| self.textures[frame.slot()].clone())
            .or_else(|| self.previous.clone())
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window) -> Result<Option<FrameSwap>> {
        ensure!(!self.gpu.device_lost(), "GPUI's shared GPU device was lost");
        // This is the only place MapLibre can submit to GPUI's queue. The UI
        // thread cannot be reconfiguring its swapchain at the same time.
        self.driver.service()?;
        let Some(next) = self.acquire()? else {
            if let Some(texture) = self.displayed_texture() {
                texture.paint(window, bounds)?;
            }
            return Ok(None);
        };
        self.textures[next.slot()].paint(window, bounds)?;
        let frame = next.result().view.map(|view| PaintedMap {
            zoom: view.camera.zoom,
            extent: view.extent,
        });
        log_frame(&next, frame);
        // GPUI can replay the current scene. Retire its frame (or the last
        // texture from before a resize) only after the replacement is presented.
        Ok(Some(FrameSwap {
            retired: self.shown.replace(next),
            _previous: self.previous.take(),
            frame,
        }))
    }

    fn acquire(&self) -> Result<Option<AcquiredFrame>> {
        for frame in self.session.drain_frame_results()? {
            ensure!(frame.disposition != FrameDisposition::Failed, "{:?}", self.session.snapshot()?.failure);
        }
        let Some(frame) = self.session.acquire_frame()? else { return Ok(None) };
        ensure!(
            frame.producer_sync().kind == SyncKind::QueueOrder,
            "Expected a submitted texture on GPUI's queue"
        );
        Ok(Some(frame))
    }
}

#[derive(Clone, Copy)]
struct PaintedMap {
    zoom: f64,
    extent: LogicalExtent,
}

fn log_frame(next: &AcquiredFrame, frame: Option<PaintedMap>) {
    if let Some(frame) = frame {
        eprintln!(
            "Painted GPU frame {} in slot {} (zoom {}, {}×{} at {}×; CPU readback disabled)",
            next.result().frame_generation,
            next.slot(),
            frame.zoom,
            frame.extent.size.width,
            frame.extent.size.height,
            frame.extent.scale_factor
        );
    }
}

struct FrameSwap {
    retired: Option<AcquiredFrame>,
    _previous: Option<Rc<WgpuDynamicTexture>>,
    frame: Option<PaintedMap>,
}

impl FrameSwap {
    fn release(self) -> Result<Option<PaintedMap>> {
        if let Some(frame) = self.retired {
            frame
                .release(ConsumerSync::of(GpuSync::of(SyncKind::QueueOrder)))
                .map_err(|(_, _, error)| error)?;
        }
        Ok(self.frame)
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

fn create_target(gpu: &WgpuContext, extent: LogicalExtent) -> Result<(Vec<Rc<WgpuDynamicTexture>>, RenderTarget)> {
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
        textures.push(Rc::new(texture));
    }
    let ring = BorrowedRing::webgpu(BorrowedTextures {
        textures: targets,
        size: mln_rs::mln_gfx::Size::new(physical.width, physical.height),
        depth_textures: Vec::new(),
    });
    let device = Device::webgpu(gpu.instance.clone(), (*gpu.device).clone(), (*gpu.queue).clone(), gpu.color_texture_format());
    Ok((
        textures,
        RenderTarget::Borrowed {
            size: extent.size,
            ring,
            device,
        },
    ))
}

fn create_map(extent: LogicalExtent, wake: &async_channel::Sender<Wake>) -> Result<Map> {
    let runtime = Runtime::new(&RuntimeOptions::default())?;
    let mut options = MapOptions::default();
    options.map.size = extent.size;
    options.map.pixel_ratio = extent.scale_factor as f32;
    let (map, created) = runtime.create_map(options)?;
    report_errors(created, wake);
    report_errors(map.set_style_json(STYLE)?, wake);
    Ok(map)
}

fn report_errors<T: Send + 'static>(completion: Completion<T>, wake: &async_channel::Sender<Wake>) {
    let wake = wake.clone();
    completion.on_complete(move |result| {
        if let Err(error) = result {
            let _ = wake.try_send(Wake::Failed(error));
        }
    });
}
