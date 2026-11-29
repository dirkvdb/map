use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme as _, TitleBar};
use gpui_kit::{
    AppContext as _, Bounds, Context, FocusHandle, InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Pixels, QuitMode, Render,
    SharedString, Styled as _, Window, WindowBounds, WindowCompositionSurface, canvas, deferred, div, px, size,
};
use mln_rs::mln_engine::camera::{CameraOptions, CameraUpdate};
use mln_rs::mln_style::geo::LatLng;
use mln_rs::mln_style::size::Size;
use mln_rs::{
    AttachOptions, DemandMode, Device, FrameDemand, FrameDisposition, LogicalExtent, Map, MapOptions, RenderSession, RenderTarget, Runtime, RuntimeOptions,
    Surface,
};
use wgpu::rwh::{HasDisplayHandle as _, RawDisplayHandle, RawWindowHandle};

const STYLE: &str = r##"{
  "version":8,
  "sources":{"fixture":{"type":"geojson","data":{"type":"Feature","properties":{},
    "geometry":{"type":"Polygon","coordinates":[[[-18,-14],[21,-8],[13,16],[-11,13],[-18,-14]]]}}}},
  "layers":[
    {"id":"water","type":"background","paint":{"background-color":"#164461"}},
    {"id":"land","type":"fill","source":"fixture","paint":{"fill-color":"#77ba82"}}
  ]
}"##;

gpui_kit::actions!(wayland_present, [ToggleZoom]);

pub(super) fn run() {
    env_logger::init();
    gpui_kit::application().with_assets(gpui_kit::assets::AllAssets).run(|cx| {
        gpui_kit::init(cx);
        cx.bind_keys([KeyBinding::new("z", ToggleZoom, None)]);
        cx.set_quit_mode(QuitMode::LastWindowClosed);
        let mut options = TitleBar::window_options();
        options.window_bounds = Some(WindowBounds::Windowed(Bounds::centered(None, size(px(720.), px(480.)), cx)));
        if let Err(error) = gpui_kit::open_window(options, cx, |window, cx| {
            window.set_window_title("Wayland map presentation");
            cx.new(|cx| Probe::new(window, cx))
        }) {
            eprintln!("Could not open presentation window: {error:#}");
            cx.quit();
        }
        cx.activate(true);
    });
}

struct Probe {
    // Drop the last session handle (which joins its core worker) before the
    // GPUI composition attachment and its wl_surface are released.
    presentation: Option<Presentation>,
    child: Option<WindowCompositionSurface>,
    last_layout: Option<(Bounds<Pixels>, f32)>,
    error: Option<SharedString>,
    focus: FocusHandle,
}

impl Probe {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut probe = Self {
            presentation: None,
            child: None,
            last_layout: None,
            error: None,
            focus,
        };
        let result = if matches!(window.display_handle().map(|handle| handle.as_raw()), Ok(RawDisplayHandle::Wayland(_))) {
            window.enable_window_composition().and_then(|composition| composition.create_native_surface())
        } else {
            Err(anyhow::anyhow!("Run this example in a Wayland session"))
        };
        match result {
            Ok(child) => probe.child = Some(child),
            Err(error) => probe.report_error(error, cx),
        }
        let view = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = view.update(cx, |view, _| view.presentation = None);
            true
        });
        cx.on_app_quit(|view, _| {
            view.presentation = None;
            std::future::ready(())
        })
        .detach();
        probe
    }

    fn apply_layout(&mut self, bounds: Bounds<Pixels>, scale: f32, window: &Window, cx: &mut Context<Self>) -> Result<()> {
        let Some(child) = &self.child else { return Ok(()) };
        let size = Size::new(f32::from(bounds.size.width).round() as u32, f32::from(bounds.size.height).round() as u32);
        if size.is_empty() || self.last_layout == Some((bounds, scale)) || self.error.is_some() {
            return Ok(());
        }
        child.platform_surface()?.set_bounds(bounds.to_device_pixels(scale))?;
        let extent = LogicalExtent::new(size, f64::from(scale));
        match &self.presentation {
            Some(presentation) => presentation.resize(extent)?,
            None => self.presentation = Some(Presentation::new(window, child, extent, cx)?),
        }
        self.last_layout = Some((bounds, scale));
        cx.notify();
        Ok(())
    }

    fn on_layout(&mut self, bounds: Bounds<Pixels>, scale: f32, window: &Window, cx: &mut Context<Self>) {
        if let Err(error) = self.apply_layout(bounds, scale, window, cx) {
            self.report_error(error, cx);
        }
    }

    fn toggle_zoom(&mut self, cx: &mut Context<Self>) {
        if let Some(presentation) = &mut self.presentation {
            match presentation.toggle_zoom() {
                Ok(()) => cx.notify(),
                Err(error) => self.report_error(error, cx),
            }
        }
    }

    fn on_wake(&mut self, wake: Wake, cx: &mut Context<Self>) {
        if let Some(presentation) = &self.presentation
            && let Err(error) = presentation.handle_wake(wake)
        {
            self.report_error(error, cx);
        }
    }

    fn measure_pane(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let weak = cx.entity().downgrade();
        let last_layout = self.last_layout;
        canvas(
            move |bounds, window, cx| {
                let scale = window.scale_factor();
                if last_layout == Some((bounds, scale)) {
                    return;
                }
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |view, cx| view.on_layout(bounds, scale, window, cx));
                });
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
    }

    fn report_error(&mut self, error: anyhow::Error, cx: &mut Context<Self>) {
        eprintln!("Wayland presentation: {error:#}");
        self.presentation = None;
        self.error = Some(format!("Couldn’t present the map. {error}").into());
        cx.notify();
    }
}

impl Render for Probe {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let label = if self.presentation.as_ref().is_some_and(|presentation| presentation.zoomed) {
            "Zoom out (Z)"
        } else {
            "Zoom in (Z)"
        };
        let zoom = Button::new("zoom").label(label).on_click(cx.listener(|view, _, _, cx| view.toggle_zoom(cx)));
        let feedback = self
            .error
            .clone()
            .map_or_else(|| zoom.into_any_element(), |error| div().p_3().child(error).into_any_element());
        let title = TitleBar::new()
            .child("Wayland map presentation")
            .on_close_window(cx.listener(|view, _, window, _| {
                view.presentation = None;
                window.remove_window();
            }));
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .track_focus(&self.focus)
            .on_action(cx.listener(|view, _: &ToggleZoom, _, cx| view.toggle_zoom(cx)))
            .child(title)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(self.measure_pane(cx))
                    .child(deferred(div().absolute().top_3().left_3().bg(cx.theme().background).child(feedback))),
            )
    }
}

enum Wake {
    Draw,
    Frame,
}

struct Presentation {
    session: RenderSession,
    map: Map,
    zoomed: bool,
}

impl Presentation {
    fn new(window: &Window, child: &WindowCompositionSurface, extent: LogicalExtent, cx: &mut Context<Probe>) -> Result<Self> {
        let target = render_target(window, child, extent.size)?;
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
            ..Default::default()
        };
        let (session, attached) = map.attach(target, options)?;
        attached.wait()?;
        let capabilities = session.capabilities()?;
        ensure!(
            capabilities.presentation && !capabilities.readback,
            "Expected a presentation-only render session"
        );
        eprintln!("GPU presentation active (CPU readback disabled)");
        let presentation = Self { session, map, zoomed: false };
        presentation.update_camera()?;
        presentation.draw(DemandMode::Force)?;
        watch_frames(receive, cx);
        Ok(presentation)
    }

    fn draw(&self, mode: DemandMode) -> Result<()> {
        self.session.demand_frame(FrameDemand::new(mode, 0))?;
        Ok(())
    }

    fn resize(&self, extent: LogicalExtent) -> Result<()> {
        self.session.resize(extent)?.wait()?;
        self.draw(DemandMode::Force)
    }

    fn toggle_zoom(&mut self) -> Result<()> {
        self.zoomed = !self.zoomed;
        self.update_camera()
    }

    fn zoom(&self) -> f64 {
        if self.zoomed { 3.0 } else { 2.0 }
    }

    fn update_camera(&self) -> Result<()> {
        self.map
            .update_camera(CameraUpdate {
                camera: CameraOptions {
                    center: Some(LatLng::new(0.0, 0.0)?),
                    zoom: Some(self.zoom()),
                    ..Default::default()
                },
                ..Default::default()
            })?
            .wait()?;
        Ok(())
    }

    fn handle_wake(&self, wake: Wake) -> Result<()> {
        match wake {
            Wake::Draw => self.draw(DemandMode::IfChanged),
            Wake::Frame => self.report_frames(),
        }
    }

    fn report_frames(&self) -> Result<()> {
        for frame in self.session.drain_frame_results()? {
            if frame.disposition == FrameDisposition::Failed {
                anyhow::bail!("{:?}", self.session.snapshot()?.failure);
            }
            if let Some(view) = frame.view {
                eprintln!(
                    "Presented GPU frame {} (zoom {}, generation {}, {}×{} at {}×)",
                    frame.frame_generation, view.camera.zoom, frame.generation, view.extent.size.width, view.extent.size.height, view.extent.scale_factor,
                );
            }
        }
        Ok(())
    }
}

fn create_map(extent: LogicalExtent) -> Result<Map> {
    let runtime = Runtime::new(&RuntimeOptions::default())?;
    let mut options = MapOptions::default();
    options.map.size = extent.size;
    options.map.pixel_ratio = extent.scale_factor as f32;
    let (map, created) = runtime.create_map(options)?;
    created.wait()?;
    map.set_style_json(STYLE)?.wait()?;
    Ok(map)
}

fn watch_frames(receive: async_channel::Receiver<Wake>, cx: &mut Context<Probe>) {
    // Wake messages carry no handles or pixels. The view owns the session.
    cx.spawn(async move |view, cx| -> Option<()> {
        loop {
            let wake = receive.recv().await.ok()?;
            view.update(cx, |view, cx| view.on_wake(wake, cx)).ok()?;
        }
    })
    .detach();
}

fn render_target(window: &Window, child: &WindowCompositionSurface, size: Size) -> Result<RenderTarget> {
    let raw_display_handle = window.display_handle()?.as_raw();
    let raw_window_handle = *child
        .platform_surface()?
        .platform_handle()?
        .downcast::<RawWindowHandle>()
        .map_err(|_| anyhow::anyhow!("GPUI did not expose a child-window handle"))?;
    ensure!(matches!(raw_window_handle, RawWindowHandle::Wayland(_)), "Expected a Wayland child surface");
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(descriptor);
    // SAFETY: GPUI owns both handles. Probe drops its only RenderSession
    // (joining the render thread) before destroying the child or window.
    let surface = unsafe {
        instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(raw_display_handle),
            raw_window_handle,
        })
    }?;
    let (adapter, device, queue) = futures_lite::future::block_on(async {
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                compatible_surface: Some(&surface),
                ..Default::default()
            })
            .await?;
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                required_features: adapter.features() & wgpu::Features::DEPTH32FLOAT_STENCIL8,
                ..Default::default()
            })
            .await?;
        Ok::<_, anyhow::Error>((adapter, device, queue))
    })?;
    // Match the offscreen map's unorm color target; an sRGB attachment would
    // apply an extra conversion to the colors produced by the map shaders.
    let supported = surface.get_capabilities(&adapter).formats;
    let format = [wgpu::TextureFormat::Bgra8Unorm, wgpu::TextureFormat::Rgba8Unorm]
        .into_iter()
        .find(|format| supported.contains(format))
        .context("No unorm surface format supported")?;
    Ok(RenderTarget::Surface {
        size,
        surface: Surface::wgpu(surface),
        device: Some(Device::webgpu(instance, device, queue, format)),
    })
}
