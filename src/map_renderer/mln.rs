use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use image::RgbaImage;
use mln_rs::mln_engine::RenderMode;
use mln_rs::mln_engine::camera::{BearingLimit, CameraSettingsOptions, ConstrainMode, PitchLimit};
use mln_rs::mln_engine::geo::ScreenCoordinate;
use mln_rs::mln_engine::map::MapEvent;
use mln_rs::mln_style::bitmap::PremultipliedImage;
use mln_rs::mln_style::size::Size;
use mln_rs::{
    BackendType, Context as MlnContext, ContextOptions, DemandMode, Device, DeviceOptions, FrameDisposition, FrameResult, LogicalExtent, Map, MapOptions,
    MapTarget, RenderedQueryGeometry, RenderedQueryOptions, SyncKind, SyncKinds,
};
use serde_json::{Value, json};

use super::shared::TextureTarget;
use super::{BasemapStyle, FeatureQuery, FrameOutput, MapRequest, PlaybackFrame, RasterSource, RenderRequest, VectorSource, Viewport};
use crate::map_camera::MAX_PITCH;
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
const VECTOR_QUERY_TOLERANCE: f64 = 4.0;

pub(super) struct RustMap {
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
    pub(super) fn new(request: &RenderRequest, json: Option<&str>) -> Result<Self> {
        let viewport = request.map.viewport;
        let registry = numeric::registry()?;
        let context = MlnContext::with_registry(&ContextOptions::default(), registry.clone())?;
        let raster_resources = RasterResources::default();
        raster_resources.install(&context)?;
        let mut map = create_map(&context, viewport, request.unconstrained_camera)?;
        let texture = request.target.shared().cloned();
        let numeric = attach_target(&mut map, viewport, texture.as_deref())?;
        load_style(&mut map, request.basemap, json)?;
        Ok(Self {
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
            frames: Frames { texture, ..Default::default() },
        })
    }

    fn update_style(&mut self, request: &RenderRequest) -> Result<()> {
        if self.basemap != request.basemap {
            load_style(&mut self.map, request.basemap, None)?;
            self.basemap = request.basemap;
            self.raster_resources.set(None)?;
            self.raster = None;
            self.vector = None;
            self.globe = None;
            self.camera = None;
        }
        if self.globe != Some(request.globe) {
            let projection = if request.globe { "globe" } else { "mercator" };
            self.map.set_style_root_property("projection", &json!({"type": projection}).to_string())?;
            self.globe = Some(request.globe);
        }
        Ok(())
    }

    fn update_view(&mut self, request: &RenderRequest) -> Result<()> {
        if self.unconstrained != request.unconstrained_camera {
            self.map.set_camera_settings(&CameraSettingsOptions {
                constrain_mode: Some(constrain_mode(request.unconstrained_camera)),
                ..Default::default()
            })?;
            self.unconstrained = request.unconstrained_camera;
            self.camera = None;
        }
        self.resize(request.map.viewport)?;
        if self.camera != Some(request.map) {
            self.map.update_camera(&request.map.camera.mln_update()?);
            self.camera = Some(request.map);
        }
        Ok(())
    }

    fn resize(&mut self, viewport: Viewport) -> Result<()> {
        if self.viewport != viewport {
            self.map.resize(LogicalExtent::new(viewport_size(viewport), f64::from(viewport.scale)))?;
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
                self.map.set_style_layer_property(RASTER_LAYER, "raster-opacity", &opacity.to_string())?;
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

    fn remove_raster_attachment(&mut self) -> Result<()> {
        if self.raster.is_some() {
            self.map.remove_style_layer(RASTER_LAYER)?;
        }
        if matches!(self.raster, Some(RasterAttachment::Image(_))) {
            self.map.remove_style_source(RASTER_SOURCE)?;
            self.raster_resources.set(None)?;
        }
        Ok(())
    }

    fn install_raster(&mut self, source: &Arc<RasterSource>, dpi: u8, opacity: f32) -> Result<()> {
        if source.is_numeric() {
            let layer = numeric::style_layer(RASTER_LAYER, &self.numeric, &self.registry);
            self.map.add_style_layer(layer, None)?;
        } else {
            let overlay = Arc::new(RasterOverlay::new(source.clone(), dpi, self.frames.request + 1));
            self.raster_resources.set(Some(overlay.clone()))?;
            self.map.add_style_source_json(RASTER_SOURCE, &overlay.source_json().to_string())?;
            self.map.add_style_layer_json(&source.layer_json(opacity).to_string(), None)?;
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
        Self::remove_vector_layers(&mut self.map, previous, source_changed)?;
        if let Some(source) = source {
            self.add_vector_layers(source, request, source_changed)?;
        }
        self.vector = request.vector.clone();
        self.vector_opacity = request.opacity;
        self.vector_color.clone_from(&request.vector_color);
        Ok(())
    }

    fn remove_vector_layers(map: &mut Map, source: Option<&VectorSource>, remove_source: bool) -> Result<()> {
        let Some(source) = source else { return Ok(()) };
        for id in vector_layers(source) {
            map.remove_style_layer(&id)?;
        }
        if remove_source {
            map.remove_style_source(VECTOR_SOURCE)?;
        }
        Ok(())
    }

    fn add_vector_layers(&mut self, source: &VectorSource, request: &RenderRequest, source_changed: bool) -> Result<()> {
        if source_changed {
            let json = if let Some(data) = source.geojson() {
                format!(r#"{{"type":"geojson","data":{data}}}"#)
            } else {
                json!({"type":"vector", "url": source.tile_url().context("Missing vector tile URL")?}).to_string()
            };
            self.map.add_style_source_json(VECTOR_SOURCE, &json)?;
        }
        for layer in source.layers_json(request.opacity, &request.vector_color) {
            self.map.add_style_layer_json(&layer.to_string(), None)?;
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
                self.frames.redraw = true;
            }
            if self.playback_playing && self.frames.settled && !numeric.is_loading() {
                self.frames.deadline = Some(Instant::now() + TIMEOUT);
            }
        }
        self.frames.poll(&mut self.map, &self.numeric)
    }

    pub(super) fn needs_new_target(&self, request: &RenderRequest) -> bool {
        if let Some(texture) = request.target.shared() {
            return self.frames.texture.as_ref().map(|target| target.generation) != Some(texture.generation);
        }
        self.viewport.scale != request.map.viewport.scale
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
        let geometry = if source.points_or_lines_only() {
            RenderedQueryGeometry::Box {
                min: ScreenCoordinate::new(x - VECTOR_QUERY_TOLERANCE, y - VECTOR_QUERY_TOLERANCE),
                max: ScreenCoordinate::new(x + VECTOR_QUERY_TOLERANCE, y + VECTOR_QUERY_TOLERANCE),
            }
        } else {
            RenderedQueryGeometry::Point(ScreenCoordinate::new(x, y))
        };
        let options = RenderedQueryOptions::new(Some(vector_layers(source).into()), None);
        self.map
            .query_rendered_features(&geometry, &options)?
            .iter()
            .map(|feature| serde_json::to_value(mln_rs::geojson::Feature::from(&feature.to_geojson_feature())).map_err(Into::into))
            .collect()
    }
}

#[derive(Default)]
struct Frames {
    request: u64,
    texture: Option<Arc<TextureTarget>>,
    redraw: bool,
    deadline: Option<Instant>,
    settled: bool,
    displayed: bool,
}

impl Frames {
    fn invalidate(&mut self) {
        self.request += 1;
        self.redraw = true;
        self.deadline = Some(Instant::now() + TIMEOUT);
        self.settled = false;
        self.displayed = false;
    }

    fn poll(&mut self, map: &mut Map, numeric: &NumericState) -> Result<Option<FrameOutput>> {
        ensure!(
            self.settled || self.deadline.is_none_or(|deadline| Instant::now() < deadline),
            "mln-rs rendering timed out"
        );
        if let Some(texture) = &self.texture {
            texture.frames.release_retired(map)?;
        }
        let started = Instant::now();
        let frame = map.render(if self.redraw { DemandMode::Force } else { DemandMode::IfChanged })?;
        drop(map.drain_command_ends());
        for event in map.drain_events() {
            if let MapEvent::RenderError(error) = event {
                return Err(error.into());
            }
        }
        ensure!(frame.disposition != FrameDisposition::Failed, "mln-rs render failed");
        if frame.disposition != FrameDisposition::Rendered {
            return Ok(None);
        }
        let output = self.frame_output(map, &frame, started)?;
        let loading = numeric.lock().map_err(|_| anyhow::anyhow!("Numeric raster lock poisoned"))?.is_loading();
        self.note_rendered(&frame, loading);
        Ok(Some(output))
    }

    fn frame_output(&self, map: &mut Map, frame: &FrameResult, started: Instant) -> Result<FrameOutput> {
        let rendered = Instant::now();
        let output = self.output(map)?;
        if let Some(view) = &frame.view {
            let size = view.extent.size;
            let (name, readback) = match output {
                FrameOutput::Image(_) => ("image", rendered.elapsed()),
                FrameOutput::Texture => ("texture", Duration::ZERO),
            };
            log::debug!(target: "map::frame_timing", "output={} frame={} {}x{} scale={} render_us={} readback_us={}",
                name, frame.frame_generation, size.width, size.height,
                view.extent.scale_factor, (rendered - started).as_micros(), readback.as_micros());
        }
        Ok(output)
    }

    fn output(&self, map: &mut Map) -> Result<FrameOutput> {
        if let Some(texture) = &self.texture {
            texture.frames.publish(map)?;
            return Ok(FrameOutput::Texture);
        }
        let pixels = to_bgra(map.read_pixels()?)?;
        Ok(FrameOutput::from_pixels(pixels))
    }

    fn note_rendered(&mut self, frame: &FrameResult, raster_loading: bool) {
        self.displayed = true;
        let settled = frame.mode == RenderMode::Full && !frame.needs_repaint && !raster_loading;
        if settled && !self.settled {
            log::debug!("mln-rs frame {} settled for request {}", frame.frame_generation, self.request);
        }
        self.settled = settled;
        self.redraw = frame.needs_repaint;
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

fn attach_target(map: &mut Map, viewport: Viewport, texture: Option<&TextureTarget>) -> Result<NumericState> {
    let size = viewport_size(viewport);
    let device = match texture {
        Some(texture) => texture.device(),
        None => Device::with_backend(BackendType::WebGPU, DeviceOptions::default())?,
    };
    let numeric = numeric_layer(&device, viewport.scale)?;
    if let Some(texture) = texture {
        map.set_target(MapTarget::Borrowed {
            size,
            ring: texture.ring.clone(),
            device,
            producer_sync_kinds: SyncKinds::of(&[SyncKind::QueueOrder]),
        })?;
        ensure!(
            map.ring_plan()
                .is_some_and(|plan| plan.producer == SyncKind::QueueOrder && plan.consumer.contains(SyncKind::QueueOrder)),
            "Expected a queue-ordered texture ring"
        );
        log::info!("Shared map textures active (CPU readback disabled)");
    } else {
        map.set_target(MapTarget::Offscreen { size, device: Some(device) })?;
    }
    Ok(numeric)
}

fn numeric_layer(device: &Device, scale: f32) -> Result<NumericState> {
    let Device::WebGpu(webgpu) = device else {
        anyhow::bail!("Expected a WebGPU device")
    };
    let mut numeric = RasterLayer::new(webgpu.device().clone(), webgpu.queue().clone())?;
    numeric.set_pixel_ratio(scale);
    Ok(Arc::new(Mutex::new(numeric)))
}

fn load_style(map: &mut Map, basemap: BasemapStyle, json: Option<&str>) -> Result<()> {
    let generated = basemap.style_json();
    if let Some(json) = json.or(generated.as_deref()) {
        return map.set_style_json(json).context("Could not load the mln-rs basemap");
    }
    load_style_url(map, basemap.style_url().context("Missing background style URL")?)
}

fn load_style_url(map: &mut Map, url: &str) -> Result<()> {
    map.set_style_url(url);
    let deadline = Instant::now() + TIMEOUT;
    // URL styles load in the background. The overlay edits require the style document, not its tiles.
    loop {
        let events = map.drain_events();
        if map.style_document_loaded() {
            return Ok(());
        }
        for event in events {
            if let MapEvent::LoadingFailed(error) = event {
                return Err(error).context("Could not load the mln-rs basemap");
            }
        }
        ensure!(Instant::now() < deadline, "Timed out loading the mln-rs basemap");
        std::thread::sleep(FRAME_WAIT);
    }
}

fn create_map(context: &MlnContext, viewport: Viewport, unconstrained: bool) -> Result<Map> {
    let mut map = context.create_map(MapOptions {
        size: viewport_size(viewport),
        scale_factor: f64::from(viewport.scale),
        constrain_mode: constrain_mode(unconstrained),
        ..Default::default()
    })?;
    // Match MapCamera: fixed pitch limit and no north-up lock at low zoom.
    map.set_camera_settings(&CameraSettingsOptions {
        max_pitch: Some(PitchLimit::Fixed(MAX_PITCH)),
        bearing: Some(BearingLimit::Free),
        ..Default::default()
    })?;
    Ok(map)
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
