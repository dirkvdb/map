use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use image::RgbaImage;
use mln_rs::mln_engine::RenderMode;
use mln_rs::mln_engine::camera::ConstrainMode;
use mln_rs::mln_engine::geo::ScreenCoordinate;
use mln_rs::mln_style::bitmap::PremultipliedImage;
use mln_rs::mln_style::size::Size;
use mln_rs::{
    AttachOptions, BackendType, Completion, DemandMode, Device, DeviceOptions, FrameDemand, FrameDisposition, FrameResult, LogicalExtent, Map, MapOptions,
    RenderSession, RenderTarget, RenderedQueryGeometry, RenderedQueryOptions, Runtime, RuntimeOptions, ViewportOptions,
};
use serde_json::{Value, json};

use super::shared::TextureTarget;
use super::{BasemapStyle, FeatureQuery, FrameOutput, MapRequest, PlaybackFrame, PreparedTarget, RasterSource, RenderRequest, VectorSource, Viewport};
use crate::raster_layer::RasterLayer;
use crate::raster_playback::PlaybackRequest;

#[path = "mln_numeric.rs"]
mod numeric;

use numeric::NumericState;

#[path = "mln_raster.rs"]
mod raster;

use raster::{RasterOverlay, RasterResources};

const TIMEOUT: Duration = Duration::from_secs(30);
const FRAME_WAIT: Duration = Duration::from_millis(16);
const RASTER_SOURCE: &str = "local-raster";
const RASTER_LAYER: &str = "local-raster-layer";
const VECTOR_SOURCE: &str = "local-vector";

pub(super) struct RustMap {
    session: RenderSession,
    map: Map,
    viewport: Viewport,
    camera: Option<MapRequest>,
    unconstrained: bool,
    basemap: BasemapStyle,
    globe: Option<bool>,
    raster_resources: RasterResources,
    registry: Arc<mln_rs::layer::Registry>,
    numeric: NumericState,
    raster: Option<RasterAttachment>,
    raster_style: Option<u64>,
    raster_opacity: f32,
    vector: Option<Arc<VectorSource>>,
    vector_opacity: f32,
    vector_color: String,
    playback_playing: bool,
    frames: Frames,
}

impl RustMap {
    pub(super) fn new(request: &RenderRequest, json: Option<&str>, target: Option<PreparedTarget>) -> Result<Self> {
        let viewport = request.map.viewport;
        let size = viewport_size(viewport);
        let registry = numeric::registry()?;
        let runtime = Runtime::with_registry(&RuntimeOptions::default(), registry.clone())?;
        let raster_resources = RasterResources::default();
        raster_resources.install(&runtime)?;
        let mut options = MapOptions::default();
        options.map.size = size;
        options.map.pixel_ratio = viewport.scale;
        options.map.constrain_mode = constrain_mode(request.unconstrained_camera);
        let (map, created) = runtime.create_map(options)?;
        created.wait()?;
        let texture = request.texture.as_deref();
        let (frames, options) = Frames::new(target.is_some(), texture.map(|texture| texture.generation));
        let (session, numeric) = match texture {
            Some(texture) => attach_texture(&map, viewport, options, texture)?,
            None => attach(&map, viewport, options, target)?,
        };
        load_style(&map, request.basemap, json)?;
        Ok(Self {
            session,
            map,
            viewport,
            camera: None,
            unconstrained: request.unconstrained_camera,
            basemap: request.basemap,
            globe: None,
            raster_resources,
            registry,
            numeric,
            raster: None,
            raster_style: None,
            raster_opacity: 1.0,
            vector: None,
            vector_opacity: 1.0,
            vector_color: String::new(),
            playback_playing: false,
            frames,
        })
    }

    fn update_style(&mut self, request: &RenderRequest) -> Result<()> {
        if self.basemap != request.basemap {
            load_style(&self.map, request.basemap, None)?;
            self.basemap = request.basemap;
            self.raster_resources.set(None)?;
            self.raster = None;
            self.vector = None;
            self.globe = None;
            self.camera = None;
        }
        if self.globe != Some(request.globe) {
            let projection = if request.globe { "globe" } else { "mercator" };
            self.map
                .set_style_root_property("projection", json!({"type": projection}).to_string())?
                .wait()?;
            self.globe = Some(request.globe);
        }
        Ok(())
    }

    fn update_view(&mut self, request: &RenderRequest) -> Result<()> {
        if self.unconstrained != request.unconstrained_camera {
            self.map
                .set_viewport_options(ViewportOptions {
                    constrain_mode: Some(constrain_mode(request.unconstrained_camera)),
                    ..Default::default()
                })?
                .wait()?;
            self.unconstrained = request.unconstrained_camera;
            self.camera = None;
        }
        self.resize(request.map.viewport)?;
        if self.camera != Some(request.map) {
            self.map.update_camera(request.map.camera.mln_update()?)?.wait()?;
            self.camera = Some(request.map);
        }
        Ok(())
    }

    fn resize(&mut self, viewport: Viewport) -> Result<()> {
        if self.viewport != viewport {
            let extent = LogicalExtent::new(viewport_size(viewport), f64::from(viewport.scale));
            bounded(self.session.resize(extent)?)?;
            if self.viewport.scale != viewport.scale {
                self.update_raster_scale(viewport.scale)?;
            }
            self.viewport = viewport;
        }
        Ok(())
    }

    fn update_raster_scale(&mut self, scale: f32) -> Result<()> {
        self.remove_raster_attachment()?;
        self.raster = None;
        self.raster_style = None;
        self.numeric
            .lock()
            .map_err(|_| anyhow::anyhow!("Numeric raster lock poisoned"))?
            .set_pixel_ratio(scale);
        Ok(())
    }

    fn update_raster(&mut self, request: &RenderRequest) -> Result<()> {
        let source = request
            .playback
            .as_ref()
            .map_or_else(|| request.raster.as_ref(), |playback| playback.bands().first());
        let dpi = (self.viewport.scale.ceil() as u8).clamp(1, 4);
        let style = source.map(|source| source.id());
        self.update_raster_attachment(source, dpi, request.opacity)?;
        let mut numeric = self.numeric.lock().map_err(|_| anyhow::anyhow!("Numeric raster lock poisoned"))?;
        numeric.set_reduce_motion(request.reduce_motion);
        numeric.set_debug(request.tile_boundaries);
        if self.raster_style != style || self.raster_opacity != request.opacity {
            numeric.set_source(source.filter(|source| source.is_numeric()).cloned(), request.opacity, dpi);
        }
        numeric.set_playback(request.playback.clone(), request.opacity)?;
        self.playback_playing = request.playback.as_ref().is_some_and(PlaybackRequest::is_playing);
        self.raster_style = style;
        self.raster_opacity = request.opacity;
        Ok(())
    }

    fn update_raster_attachment(&mut self, source: Option<&Arc<RasterSource>>, dpi: u8, opacity: f32) -> Result<()> {
        let attachment = source.map(|source| RasterAttachment::for_source(source));
        if self.raster == attachment {
            if matches!(attachment, Some(RasterAttachment::Image(_))) && self.raster_opacity != opacity {
                self.map.set_style_layer_property(RASTER_LAYER, "raster-opacity", opacity.to_string())?.wait()?;
            }
            return Ok(());
        }
        self.remove_raster_attachment()?;
        if let Some(source) = source {
            self.install_raster(source, dpi, opacity)?;
        }
        self.raster = attachment;
        Ok(())
    }

    fn remove_raster_attachment(&self) -> Result<()> {
        if self.raster.is_some() {
            self.map.remove_style_layer(RASTER_LAYER)?.wait()?;
        }
        if matches!(self.raster, Some(RasterAttachment::Image(_))) {
            self.map.remove_style_source(RASTER_SOURCE)?.wait()?;
            self.raster_resources.set(None)?;
        }
        Ok(())
    }

    fn install_raster(&self, source: &Arc<RasterSource>, dpi: u8, opacity: f32) -> Result<()> {
        if source.is_numeric() {
            let layer = numeric::style_layer(RASTER_LAYER, &self.numeric, &self.registry);
            self.map.add_style_layer(layer, None)?.wait()?;
        } else {
            let overlay = Arc::new(RasterOverlay::new(source.clone(), dpi, self.frames.request + 1));
            self.raster_resources.set(Some(overlay.clone()))?;
            self.map.add_style_source_json(RASTER_SOURCE, overlay.source_json().to_string())?.wait()?;
            self.map.add_style_layer_json(source.layer_json(opacity).to_string(), None)?.wait()?;
        }
        Ok(())
    }

    fn update_vector(&mut self, request: &RenderRequest) -> Result<()> {
        let previous = self.vector.as_deref();
        let source = request.vector.as_deref();
        let source_changed = source.map(VectorSource::id) != previous.map(VectorSource::id);
        let previous_style = (previous.map(VectorSource::style_id), self.vector_opacity, self.vector_color.as_str());
        let style = (source.map(VectorSource::style_id), request.opacity, request.vector_color.as_str());
        if !source_changed && style == previous_style {
            return Ok(());
        }
        self.remove_vector_layers(previous, source_changed)?;
        if let Some(source) = source {
            self.add_vector_layers(source, request, source_changed)?;
        }
        self.vector = request.vector.clone();
        self.vector_opacity = request.opacity;
        self.vector_color.clone_from(&request.vector_color);
        Ok(())
    }

    fn remove_vector_layers(&self, source: Option<&VectorSource>, remove_source: bool) -> Result<()> {
        let Some(source) = source else { return Ok(()) };
        for id in vector_layers(source) {
            self.map.remove_style_layer(id)?.wait()?;
        }
        if remove_source {
            self.map.remove_style_source(VECTOR_SOURCE)?.wait()?;
        }
        Ok(())
    }

    fn add_vector_layers(&self, source: &VectorSource, request: &RenderRequest, source_changed: bool) -> Result<()> {
        if source_changed {
            let json = if let Some(data) = source.geojson() {
                format!(r#"{{"type":"geojson","data":{data}}}"#)
            } else {
                json!({"type":"vector", "url": source.tile_url().context("Missing vector tile URL")?}).to_string()
            };
            self.map.add_style_source_json(VECTOR_SOURCE, json)?.wait()?;
        }
        for layer in source.layers_json(request.opacity, &request.vector_color) {
            self.map.add_style_layer_json(layer.to_string(), None)?.wait()?;
        }
        Ok(())
    }

    pub(super) fn apply_render_request(&mut self, request: &RenderRequest) -> Result<()> {
        self.update_style(request)?;
        self.update_view(request)?;
        self.update_raster(request)?;
        self.update_vector(request)?;
        self.frames.invalidate();
        Ok(())
    }

    pub(super) fn poll_frame(&mut self) -> Result<Option<FrameOutput>> {
        {
            let mut numeric = self.numeric.lock().map_err(|_| anyhow::anyhow!("Numeric raster lock poisoned"))?;
            if numeric.poll_tiles() {
                self.frames.redraw.store(true, Ordering::Relaxed);
            }
            if self.playback_playing && self.frames.settled && !numeric.is_loading() {
                self.frames.deadline = Some(Instant::now() + TIMEOUT);
            }
        }
        self.frames.poll(&self.session, &self.numeric)
    }

    pub(super) fn needs_new_target(&self, request: &RenderRequest) -> bool {
        if let Some(texture) = &request.texture {
            return self.frames.texture != Some(texture.generation);
        }
        !self.frames.presentation && self.viewport.scale != request.map.viewport.scale
    }

    pub(super) fn is_settled(&self) -> bool {
        self.frames.settled
    }

    pub(super) fn playback_frame(&self) -> Option<PlaybackFrame> {
        self.numeric.lock().ok()?.playback_frame()
    }

    pub(super) fn matches_query(&self, query: &FeatureQuery) -> bool {
        self.frames.displayed && self.camera == Some(query.map) && self.vector.as_ref().is_some_and(|source| source.id() == query.layer_id)
    }

    pub(super) fn query_vector_features(&mut self, (x, y): (f64, f64)) -> Result<Vec<Value>> {
        let Some(source) = &self.vector else { return Ok(Vec::new()) };
        let geometry = if source.points_only() {
            RenderedQueryGeometry::Box {
                min: ScreenCoordinate::new(x - 4.0, y - 4.0),
                max: ScreenCoordinate::new(x + 4.0, y + 4.0),
            }
        } else {
            RenderedQueryGeometry::Point(ScreenCoordinate::new(x, y))
        };
        let options = RenderedQueryOptions::new(Some(vector_layers(source).into()), None);
        bounded(self.session.query_rendered_features(geometry, options)?)?
            .iter()
            .map(|feature| serde_json::to_value(mln_rs::geojson::Feature::from(&feature.to_geojson_feature())).map_err(Into::into))
            .collect()
    }
}

struct Frames {
    request: u64,
    in_flight: Option<(u64, Instant)>,
    presentation: bool,
    texture: Option<u64>,
    redraw: Arc<AtomicBool>,
    ready: mpsc::Receiver<()>,
    deadline: Option<Instant>,
    settled: bool,
    displayed: bool,
}

impl Frames {
    fn new(presentation: bool, texture: Option<u64>) -> (Self, AttachOptions) {
        let redraw = Arc::new(AtomicBool::new(false));
        let (notify, ready) = mpsc::sync_channel(1);
        let options = AttachOptions {
            redraw_wake: Some(Arc::new({
                let redraw = redraw.clone();
                move || redraw.store(true, Ordering::Relaxed)
            })),
            frame_wake: Some(Arc::new(move || {
                let _ = notify.try_send(());
            })),
            ..Default::default()
        };
        let frames = Self {
            request: 0,
            in_flight: None,
            presentation,
            texture,
            redraw,
            ready,
            deadline: None,
            settled: false,
            displayed: false,
        };
        (frames, options)
    }

    fn invalidate(&mut self) {
        self.request += 1;
        self.redraw.store(true, Ordering::Relaxed);
        self.deadline = Some(Instant::now() + TIMEOUT);
        self.settled = false;
        self.displayed = false;
    }

    fn poll(&mut self, session: &RenderSession, numeric: &NumericState) -> Result<Option<FrameOutput>> {
        if let Some(image) = self.take_frame(session, numeric)? {
            return Ok(Some(image));
        }
        ensure!(
            self.settled || self.deadline.is_none_or(|deadline| Instant::now() < deadline),
            "mln-rs rendering timed out"
        );
        if self.in_flight.is_none() && self.redraw.swap(false, Ordering::Relaxed) {
            let _ = self.ready.try_recv();
            let started = Instant::now();
            session.demand_frame(FrameDemand::new(DemandMode::Force, self.request))?;
            self.in_flight = Some((self.request, started));
        }
        if self.in_flight.is_some() {
            // Avoid adding a whole UI poll interval to every cheaply rendered frame.
            let _ = self.ready.recv_timeout(FRAME_WAIT);
            return self.take_frame(session, numeric);
        }
        Ok(None)
    }

    fn take_frame(&mut self, session: &RenderSession, numeric: &NumericState) -> Result<Option<FrameOutput>> {
        for frame in session.drain_frame_results()? {
            let Some((request, started)) = self.in_flight else { continue };
            if frame.token == Some(request) {
                self.in_flight = None;
                return self.finish_frame(session, frame, numeric, started);
            }
        }
        Ok(None)
    }

    fn finish_frame(&mut self, session: &RenderSession, frame: FrameResult, numeric: &NumericState, started: Instant) -> Result<Option<FrameOutput>> {
        if frame.disposition == FrameDisposition::Failed {
            return Err(session.snapshot()?.failure.context("mln-rs render session failed")?.into());
        }
        if frame.token != Some(self.request) {
            return Ok(None);
        }
        if frame.disposition != FrameDisposition::Rendered {
            self.redraw.store(true, Ordering::Relaxed);
            return Ok(None);
        }
        let output = self.frame_output(session, frame, started)?;
        let loading = numeric.lock().map_err(|_| anyhow::anyhow!("Numeric raster lock poisoned"))?.is_loading();
        self.note_rendered(frame, loading);
        Ok(Some(output))
    }

    fn frame_output(&self, session: &RenderSession, frame: FrameResult, started: Instant) -> Result<FrameOutput> {
        let rendered = Instant::now();
        let output = self.output(session)?;
        if let Some(view) = frame.view {
            let size = view.extent.size;
            let (name, readback) = match output {
                FrameOutput::Image(_) => ("image", rendered.elapsed()),
                FrameOutput::Presented => ("surface", Duration::ZERO),
                FrameOutput::Texture => ("texture", Duration::ZERO),
            };
            log::debug!(target: "map::frame_timing", "output={} frame={} {}x{} scale={} render_us={} readback_us={}",
                name, frame.frame_generation, size.width, size.height,
                view.extent.scale_factor, (rendered - started).as_micros(), readback.as_micros());
        }
        Ok(output)
    }

    fn output(&self, session: &RenderSession) -> Result<FrameOutput> {
        if self.texture.is_some() {
            // GPUI acquires the slot in the same paint that submits it. The
            // worker forwards only its normal playback and readiness metadata.
            return Ok(FrameOutput::Texture);
        }
        if self.presentation {
            return Ok(FrameOutput::Presented);
        }
        let pixels = to_bgra(bounded(session.read_texture()?)?)?;
        Ok(FrameOutput::from_pixels(pixels))
    }

    fn note_rendered(&mut self, frame: FrameResult, raster_loading: bool) {
        self.displayed = true;
        let settled = frame.mode == RenderMode::Full && !frame.needs_repaint && !raster_loading;
        if settled && !self.settled {
            log::debug!("mln-rs frame {} settled for request {}", frame.frame_generation, self.request);
        }
        self.settled = settled;
        if frame.needs_repaint {
            self.redraw.store(true, Ordering::Relaxed);
        }
    }
}

fn to_bgra(image: PremultipliedImage) -> Result<RgbaImage> {
    let mut bytes = image.data;
    // GPUI's RenderImage stores BGRA, not the renderer's premultiplied RGBA.
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    RgbaImage::from_raw(image.size.width, image.size.height, bytes).context("Invalid mln-rs readback dimensions")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RasterAttachment {
    Numeric,
    Image(tiler::LayerId),
}

impl RasterAttachment {
    fn for_source(source: &RasterSource) -> Self {
        if source.is_numeric() {
            Self::Numeric
        } else {
            Self::Image(source.metadata().id)
        }
    }
}

fn attach(map: &Map, viewport: Viewport, options: AttachOptions, surface: Option<PreparedTarget>) -> Result<(RenderSession, NumericState)> {
    let size = viewport_size(viewport);
    let (surface, device) = match surface {
        Some(surface) => {
            let (surface, device) = surface.into_parts();
            (Some(surface), device)
        }
        None => (None, Device::with_backend(BackendType::WebGPU, DeviceOptions::default())?),
    };
    let numeric = numeric_layer(&device, viewport.scale)?;
    let presenting = surface.is_some();
    let target = match surface {
        Some(surface) => RenderTarget::Surface {
            size,
            surface,
            device: Some(device),
        },
        None => RenderTarget::Offscreen { size, device: Some(device) },
    };
    let (session, attached) = map.attach(target, options)?;
    bounded(attached)?;
    if presenting {
        verify_presentation(&session)?;
    }
    Ok((session, numeric))
}

fn attach_texture(map: &Map, viewport: Viewport, mut options: AttachOptions, texture: &TextureTarget) -> Result<(RenderSession, NumericState)> {
    texture.configure(&mut options);
    let device = texture.device();
    let numeric = numeric_layer(&device, viewport.scale)?;
    let (session, attached) = map.attach(
        RenderTarget::Borrowed {
            size: viewport_size(viewport),
            ring: texture.ring.clone(),
            device,
        },
        options,
    )?;
    texture.handoff(&session)?;
    bounded(attached)?;
    log::info!("Shared map textures active (CPU readback disabled)");
    Ok((session, numeric))
}

fn numeric_layer(device: &Device, scale: f32) -> Result<NumericState> {
    let Device::WebGpu(webgpu) = device else {
        anyhow::bail!("Expected a WebGPU device")
    };
    let mut numeric = RasterLayer::new(webgpu.device().clone(), webgpu.queue().clone())?;
    numeric.set_pixel_ratio(scale);
    Ok(Arc::new(Mutex::new(numeric)))
}

fn verify_presentation(session: &RenderSession) -> Result<()> {
    let capabilities = session.capabilities()?;
    ensure!(
        capabilities.presentation && !capabilities.readback,
        "Expected a presentation-only render session"
    );
    log::info!("Native map presentation active (CPU readback disabled)");
    Ok(())
}

fn load_style(map: &Map, basemap: BasemapStyle, json: Option<&str>) -> Result<()> {
    let generated = basemap.style_json();
    let completion = match json.or(generated.as_deref()) {
        Some(json) => map.set_style_json(json)?,
        None => map.set_style_url(basemap.style_url().context("Missing background style URL")?)?,
    };
    bounded(completion).context("Could not load the mln-rs basemap")?;
    Ok(())
}

fn bounded<T: Send + 'static>(completion: Completion<T>) -> Result<T> {
    let (sender, receiver) = mpsc::channel();
    completion.on_complete(move |result| {
        let _ = sender.send(result);
    });
    Ok(receiver.recv_timeout(TIMEOUT).context("mln-rs command timed out")??)
}

fn viewport_size(viewport: Viewport) -> Size {
    Size::new(viewport.width.get(), viewport.height.get())
}

fn constrain_mode(unconstrained: bool) -> ConstrainMode {
    if unconstrained { ConstrainMode::None } else { ConstrainMode::HeightOnly }
}

#[cfg(test)]
#[path = "mln_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "mln_globe_tests.rs"]
mod globe_tests;

#[cfg(test)]
#[path = "mln_vector_tests.rs"]
mod vector_tests;

fn vector_layers(source: &VectorSource) -> [String; 3] {
    ["fill", "line", "circle"].map(|kind| format!("local-vector-{}-{kind}", source.id()))
}
