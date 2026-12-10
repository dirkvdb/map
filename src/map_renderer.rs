use std::num::NonZeroU32;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use gpui_kit::RenderImage;

pub use crate::background::BasemapStyle;
use crate::map_camera::MapCamera;
use crate::raster_playback::{PlaybackFrame, PlaybackRequest};
use crate::raster_source::RasterSource;
use crate::vector_source::VectorSource;

#[path = "map_renderer/mln.rs"]
mod mln;

#[path = "map_renderer/shared.rs"]
pub(crate) mod shared;

use shared::TextureTarget;

use mln::RustMap;

#[derive(Clone, Copy, PartialEq)]
pub struct Viewport {
    pub width: NonZeroU32,
    pub height: NonZeroU32,
    pub scale: f32,
}

#[derive(Clone, Copy, PartialEq)]
pub struct MapRequest {
    pub viewport: Viewport,
    pub camera: MapCamera,
}

pub struct MapFrame {
    pub viewport: Viewport,
    pub basemap: BasemapStyle,
    pub tile_boundaries: bool,
    pub globe: bool,
    pub raster_layer_id: Option<tiler::LayerId>,
    /// Requested source identity, not evidence that this frame contains its geometry.
    pub vector_layer_id: Option<u64>,
    /// Current-request frame with map resources, render work, and raster fades idle.
    pub settled: bool,
    pub playback: Option<PlaybackFrame>,
    pub output: Result<FrameOutput>,
}

#[derive(Clone)]
pub enum FrameOutput {
    Image(Arc<RenderImage>),
    Texture,
}

impl FrameOutput {
    pub(crate) fn from_pixels(pixels: image::RgbaImage) -> Self {
        Self::Image(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
    }

    pub fn into_image(self) -> Result<Arc<RenderImage>> {
        match self {
            Self::Image(image) => Ok(image),
            Self::Texture => anyhow::bail!("Presented map frames have no CPU image"),
        }
    }

    #[cfg(test)]
    pub(crate) fn image(&self) -> Option<&Arc<RenderImage>> {
        match self {
            Self::Image(image) => Some(image),
            Self::Texture => None,
        }
    }
}

#[derive(Clone)]
pub enum MapSource {
    Raster(Arc<RasterSource>),
    Multiband(Arc<RasterSource>, PlaybackRequest),
    Vector(Arc<VectorSource>, String),
}

#[derive(Clone)]
struct RenderRequest {
    map: MapRequest,
    unconstrained_camera: bool,
    raster: Option<Arc<RasterSource>>,
    playback: Option<PlaybackRequest>,
    vector: Option<Arc<VectorSource>>,
    vector_color: String,
    opacity: f32,
    reduce_motion: bool,
    basemap: BasemapStyle,
    tile_boundaries: bool,
    globe: bool,
    enqueued_at: Option<Instant>,
    target: MapRenderTarget,
}

#[derive(Clone)]
enum MapRenderTarget {
    Shared(Arc<TextureTarget>),
    ExtentPreview,
}

impl MapRenderTarget {
    fn shared(&self) -> Option<&Arc<TextureTarget>> {
        match self {
            Self::Shared(texture) => Some(texture),
            Self::ExtentPreview => None,
        }
    }

    fn ready_to_render(&self, request_changed: bool, not_before: Option<Instant>) -> Result<bool> {
        let due = not_before.is_none_or(|time| Instant::now() >= time);
        match self {
            // Viewport input need not wait for the resource poll, but GPU work
            // must not get ahead of scene submissions.
            Self::Shared(target) => Ok((request_changed || due) && !target.frames.awaiting_submission()?),
            Self::ExtentPreview => Ok(due),
        }
    }
}

impl RenderRequest {
    fn resume_playback(&mut self, frame: Option<PlaybackFrame>) {
        if let Some(playback) = &self.playback {
            self.playback = Some(playback.resumed_from(frame));
        }
    }

    fn playback_frame(&self, frame: Option<PlaybackFrame>) -> Option<PlaybackFrame> {
        let request = self.playback.as_ref()?;
        frame
            .filter(|frame| Some(frame.dataset_id()) == request.dataset_id() && frame.revision() == request.revision())
            .or_else(|| {
                request
                    .dataset_id()
                    .map(|id| PlaybackFrame::new(id, request.revision(), request.position(), true))
            })
    }
}

struct FeatureQuery {
    revision: u64,
    map: MapRequest,
    layer_id: u64,
    point: (f64, f64),
}

pub struct FeatureQueryResult {
    revision: u64,
    features: Result<Vec<serde_json::Value>, String>,
}

impl FeatureQueryResult {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn into_features(self) -> Result<Vec<serde_json::Value>, String> {
        self.features
    }
}

#[derive(Default)]
struct RendererOptions {
    style_json: Option<String>,
    requires_texture: bool,
}

// A camera/style request, or None to wake the worker after a scene submission.
type RenderSignal = Option<RenderRequest>;

pub struct MapRenderer {
    sender: Option<mpsc::Sender<RenderSignal>>,
    worker: Option<std::thread::JoinHandle<()>>,
    frames: async_channel::Receiver<MapFrame>,
    queries: async_channel::Sender<Option<FeatureQuery>>,
    pending_query: async_channel::Receiver<Option<FeatureQuery>>,
    feature_results: async_channel::Receiver<FeatureQueryResult>,
    unconstrained_camera: bool,
    globe: bool,
    texture: Option<Arc<TextureTarget>>,
    requires_texture: bool,
}

impl MapRenderer {
    pub(crate) fn for_extent_preview() -> Result<Self> {
        Self::start_worker(RendererOptions::default())
    }

    pub(crate) fn for_viewport() -> Result<Self> {
        Self::start_worker(RendererOptions {
            requires_texture: true,
            ..Default::default()
        })
    }

    pub(crate) fn is_viewport(&self) -> bool {
        self.requires_texture
    }

    pub(crate) fn set_texture(&mut self, target: TextureTarget) {
        self.texture = Some(Arc::new(target));
    }

    pub(crate) fn frame_submitted(&self) {
        if let Some(sender) = &self.sender {
            // The window can still finish painting after the renderer has stopped.
            let _ = sender.send(None);
        }
    }

    pub fn set_globe(&mut self, globe: bool) {
        self.globe = globe;
    }

    /// Static extent previews need off-world margins and must retain their fitted center.
    pub(crate) fn with_unconstrained_camera(mut self) -> Self {
        self.unconstrained_camera = true;
        self
    }

    /// Uses the normal worker with local style JSON, including after DPI changes.
    /// The initial request supplies its BasemapStyle tag; keep that tag unchanged
    /// so the worker does not reload a remote style. JSON resources must also be
    /// local (a background-only style needs no network).
    #[cfg(test)]
    pub fn with_test_style(json: &str) -> Result<Self> {
        Self::start_worker(RendererOptions {
            style_json: Some(json.to_owned()),
            ..Default::default()
        })
    }

    fn start_worker(options: RendererOptions) -> Result<Self> {
        let (sender, receiver) = mpsc::channel::<RenderSignal>();
        let (frame_sender, frames) = async_channel::bounded(1);
        let pending_frame = frames.clone();
        let (queries, query_receiver) = async_channel::bounded(1);
        let pending_query = query_receiver.clone();
        let (feature_sender, feature_results) = async_channel::bounded(1);
        let pending_result = feature_results.clone();
        // The worker owns mln-rs; GPUI only composites the published textures.
        let requires_texture = options.requires_texture;
        let worker = std::thread::Builder::new()
            .name("map-renderer".into())
            .spawn(move || run_renderer(receiver, frame_sender, pending_frame, query_receiver, feature_sender, pending_result, options))
            .context("Could not start the map rendering thread")?;
        Ok(Self {
            sender: Some(sender),
            worker: Some(worker),
            frames,
            queries,
            pending_query,
            feature_results,
            unconstrained_camera: false,
            globe: false,
            texture: None,
            requires_texture,
        })
    }

    pub fn render_layer(
        &self,
        map: MapRequest,
        source: Option<MapSource>,
        opacity: f32,
        reduce_motion: bool,
        basemap: BasemapStyle,
        tile_boundaries: bool,
    ) -> Result<()> {
        let target = if self.requires_texture {
            MapRenderTarget::Shared(self.texture.clone().context("Map viewport has no shared GPU texture")?)
        } else {
            MapRenderTarget::ExtentPreview
        };
        let (raster, playback, vector, vector_color) = match source {
            Some(MapSource::Raster(source)) => (Some(source), None, None, String::new()),
            Some(MapSource::Multiband(source, playback)) => (Some(source), Some(playback), None, String::new()),
            Some(MapSource::Vector(source, color)) => (None, None, Some(source), color),
            None => (None, None, None, String::new()),
        };
        self.sender
            .as_ref()
            .context("Map rendering thread stopped")?
            .send(Some(RenderRequest {
                map,
                unconstrained_camera: self.unconstrained_camera,
                raster,
                playback,
                vector,
                vector_color,
                opacity,
                reduce_motion,
                basemap,
                tile_boundaries,
                globe: self.globe,
                enqueued_at: log::log_enabled!(target: "map::vector_load", log::Level::Info).then(Instant::now),
                target,
            }))
            .map_err(|_| anyhow::anyhow!("Map rendering thread stopped"))?;
        Ok(())
    }

    #[cfg(test)]
    pub fn render_raster(
        &self,
        map: MapRequest,
        raster: Option<Arc<RasterSource>>,
        opacity: f32,
        reduce_motion: bool,
        basemap: BasemapStyle,
        tile_boundaries: bool,
    ) -> Result<()> {
        self.render_layer(map, raster.map(MapSource::Raster), opacity, reduce_motion, basemap, tile_boundaries)
    }

    #[cfg(test)]
    pub fn render(&self, request: MapRequest) -> Result<()> {
        self.render_raster(request, None, 1.0, false, BasemapStyle::Dark, false)
    }

    pub fn frames(&self) -> async_channel::Receiver<MapFrame> {
        self.frames.clone()
    }

    pub fn feature_results(&self) -> async_channel::Receiver<FeatureQueryResult> {
        self.feature_results.clone()
    }

    pub fn query_features(&self, revision: u64, map: MapRequest, layer_id: u64, point: (f64, f64)) {
        self.queue_query(Some(FeatureQuery {
            revision,
            map,
            layer_id,
            point,
        }));
    }

    pub fn clear_feature_query(&self) {
        self.queue_query(None);
    }

    fn queue_query(&self, query: Option<FeatureQuery>) {
        if let Err(async_channel::TrySendError::Full(query)) = self.queries.try_send(query) {
            let _ = self.pending_query.try_recv();
            let _ = self.queries.try_send(query);
        }
    }
}

impl Drop for MapRenderer {
    fn drop(&mut self) {
        drop(self.sender.take());
        if self.texture.is_some() {
            // Don't block the window on outstanding GPU or style work.
            return;
        }
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            log::error!("Map rendering thread panicked during shutdown");
        }
    }
}

fn run_renderer(
    requests: mpsc::Receiver<RenderSignal>,
    frames: async_channel::Sender<MapFrame>,
    pending_frame: async_channel::Receiver<MapFrame>,
    queries: async_channel::Receiver<Option<FeatureQuery>>,
    feature_results: async_channel::Sender<FeatureQueryResult>,
    pending_result: async_channel::Receiver<FeatureQueryResult>,
    options: RendererOptions,
) {
    let mut map = None;
    let mut current_request: Option<RenderRequest> = None;
    let mut request_changed = false;
    let mut next_frame = Instant::now();
    let mut query_progress = FeatureQueryProgress {
        queries,
        results: feature_results,
        pending_result,
        query: None,
        previous_features: None,
    };
    let mut progress = FrameProgress::default();

    loop {
        let timeout = map.as_ref().map(|_| next_frame.saturating_duration_since(Instant::now()));
        let Ok((request, presented)) = receive_render_work(&requests, timeout) else {
            break;
        };
        if let Some(request) = request {
            log_vector_request(&request, current_request.as_ref());
            // Even unchanged source IDs can accompany a new camera or style.
            progress.reset();
            current_request = Some(request);
            request_changed = true;
        }
        let Some(current_request) = &mut current_request else { continue };

        let frame_started = Instant::now();
        let render_at = if presented { frame_started } else { next_frame };
        let output = poll_map_frame(&mut map, current_request, &mut request_changed, render_at, options.style_json.as_deref());
        let stop = current_request.target.shared().is_some() && output.is_err();
        query_progress.update(map.as_mut(), matches!(&output, Ok(Some(_))));
        let Some((output, settled)) = progress.update_result(&mut map, output) else {
            // Poll for resource and fade updates without busy-waiting.
            if Instant::now() >= next_frame {
                next_frame = Instant::now() + Duration::from_millis(16);
            }
            continue;
        };
        let frame = MapFrame {
            viewport: current_request.map.viewport,
            basemap: current_request.basemap,
            tile_boundaries: current_request.tile_boundaries,
            globe: current_request.globe,
            raster_layer_id: current_request.raster.as_ref().map(|source| source.metadata().id),
            vector_layer_id: current_request.vector.as_ref().map(|source| source.id()),
            settled,
            playback: current_request.playback_frame(map.as_ref().and_then(RustMap::playback_frame)),
            output,
        };
        if let Err(async_channel::TrySendError::Full(frame)) = frames.try_send(frame) {
            // Keep one newest completed frame if GPUI is still busy.
            let _ = pending_frame.try_recv();
            let _ = frames.try_send(frame);
        }
        if stop {
            break;
        }
        next_frame = frame_started + Duration::from_millis(16);
    }
}

fn log_vector_request(request: &RenderRequest, previous: Option<&RenderRequest>) {
    if let Some(source) = &request.vector
        && previous.and_then(|request| request.vector.as_ref().map(|source| source.id())) != Some(source.id())
        && let Some(enqueued_at) = request.enqueued_at
    {
        log::info!(target: "map::vector_load",
            "source={} renderer received new vector request: layer={:?}, queue_delay={:?} (latest retained request)",
            source.id(), source.name(), enqueued_at.elapsed());
    }
}

struct FeatureQueryProgress {
    queries: async_channel::Receiver<Option<FeatureQuery>>,
    results: async_channel::Sender<FeatureQueryResult>,
    pending_result: async_channel::Receiver<FeatureQueryResult>,
    query: Option<FeatureQuery>,
    previous_features: Option<Result<Vec<serde_json::Value>, String>>,
}

impl FeatureQueryProgress {
    fn update(&mut self, map: Option<&mut RustMap>, frame_changed: bool) {
        let mut query_changed = false;
        while let Ok(latest) = self.queries.try_recv() {
            self.query = latest;
            self.previous_features = None;
            query_changed = true;
        }
        // Re-query after streamed tiles repaint, even if the pointer is stationary.
        if !query_changed && !frame_changed {
            return;
        }
        let (Some(map), Some(query)) = (map, &self.query) else { return };
        if !map.matches_query(query) {
            return;
        }
        let features = map.query_vector_features(query.point).map_err(|error| format!("{error:#}"));
        if self.previous_features.as_ref() == Some(&features) {
            return;
        }
        self.previous_features = Some(features.clone());
        let result = FeatureQueryResult {
            revision: query.revision,
            features,
        };
        if let Err(async_channel::TrySendError::Full(result)) = self.results.try_send(result) {
            let _ = self.pending_result.try_recv();
            let _ = self.results.try_send(result);
        }
    }
}

// Retain only the newest output for this request. An idle callback can arrive
// without another render; re-publish readiness without re-reading any pixels.
#[derive(Default)]
struct FrameProgress {
    latest: Option<FrameOutput>,
    settled: bool,
}

impl FrameProgress {
    fn reset(&mut self) {
        self.latest = None;
        self.settled = false;
    }

    fn update_result(&mut self, map: &mut Option<RustMap>, output: Result<Option<FrameOutput>>) -> Option<(Result<FrameOutput>, bool)> {
        match output {
            Ok(output) => self
                .update(output, map.as_ref().is_some_and(RustMap::is_settled))
                .map(|(output, settled)| (Ok(output), settled)),
            Err(error) => {
                *map = None;
                self.reset();
                Some((Err(error), false))
            }
        }
    }

    fn update(&mut self, output: Option<FrameOutput>, settled: bool) -> Option<(FrameOutput, bool)> {
        let became_settled = settled && !self.settled;
        self.settled = settled;
        if let Some(output) = output {
            self.latest = Some(output.clone());
            return Some((output, settled));
        }
        if became_settled {
            return self.latest.clone().map(|image| (image, true));
        }
        None
    }
}

fn receive_render_work(signals: &mpsc::Receiver<RenderSignal>, timeout: Option<Duration>) -> Result<(Option<RenderRequest>, bool), mpsc::RecvTimeoutError> {
    let incoming = match timeout {
        Some(timeout) => signals.recv_timeout(timeout),
        None => signals.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
    };
    let first = match incoming {
        Ok(signal) => Some(signal),
        Err(mpsc::RecvTimeoutError::Timeout) => None,
        Err(error) => return Err(error),
    };
    let (mut request, mut presented) = (None, false);
    for signal in first.into_iter().chain(signals.try_iter()) {
        match signal {
            Some(latest) => request = Some(latest),
            None => presented = true,
        }
    }
    Ok((request, presented))
}

fn poll_map_frame(
    map: &mut Option<RustMap>,
    request: &mut RenderRequest,
    request_changed: &mut bool,
    next_frame: Instant,
    style_json: Option<&str>,
) -> Result<Option<FrameOutput>> {
    if !request.target.ready_to_render(*request_changed, map.as_ref().map(|_| next_frame))? {
        return Ok(None);
    }
    request.resume_playback(map.as_ref().and_then(RustMap::playback_frame));
    if map.as_ref().is_none_or(|map| map.needs_new_target(request)) {
        drop(map.take());
        *map = Some(initialize_map(request, style_json)?);
        *request_changed = true;
    }
    let map = map.as_mut().context("Map renderer unavailable")?;
    if std::mem::take(request_changed) {
        map.apply_render_request(request)?;
    }
    map.poll_frame()
}

fn initialize_map(request: &RenderRequest, style_json: Option<&str>) -> Result<RustMap> {
    let started = request.enqueued_at.map(|_| Instant::now());
    let map = RustMap::new(request, style_json)?;
    if let (Some(source), Some(started)) = (&request.vector, started) {
        log::info!(target: "map::vector_load", "source={} renderer initialization and basemap style load: elapsed={:?}",
            source.id(), started.elapsed());
    }
    Ok(map)
}

#[cfg(test)]
#[path = "map_renderer_globe_tests.rs"]
mod globe_tests;

#[cfg(test)]
#[path = "map_renderer_playback_tests.rs"]
mod playback_tests;

#[cfg(test)]
#[path = "map_renderer_progress_tests.rs"]
mod progress_tests;

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) const DARK_STYLE: &str =
        r##"{"version":8,"sources":{},"layers":[{"id":"background","type":"background","paint":{"background-color":"#202020"}}]}"##;

    #[test]
    fn dropping_renderer_joins_the_idle_worker_and_closes_its_output_channels() {
        let renderer = MapRenderer::for_extent_preview().unwrap();
        let frames = renderer.frames();
        let features = renderer.feature_results();
        drop(renderer);
        assert!(frames.is_closed(), "The worker must exit before drop returns");
        assert!(features.is_closed(), "The worker must close its feature results channel");
    }

    #[test]
    fn viewport_renderer_rejects_a_request_without_shared_textures() {
        let renderer = MapRenderer::for_viewport().unwrap();
        let request = MapRequest {
            viewport: Viewport {
                width: NonZeroU32::MIN,
                height: NonZeroU32::MIN,
                scale: 1.0,
            },
            camera: MapCamera::default(),
        };
        let error = renderer.render(request).unwrap_err();
        assert!(error.to_string().contains("no shared GPU texture"));
    }

    #[test]
    fn hover_requests_keep_only_the_newest_cursor_and_can_be_cancelled() {
        let (sender, _requests) = mpsc::channel();
        let (_frames, frames) = async_channel::bounded(1);
        let (queries, pending_query) = async_channel::bounded(1);
        let (_results, feature_results) = async_channel::bounded(1);
        let renderer = MapRenderer {
            sender: Some(sender),
            worker: None,
            frames,
            queries,
            pending_query,
            feature_results,
            unconstrained_camera: false,
            globe: false,
            texture: None,
            requires_texture: false,
        };
        let map = MapRequest {
            viewport: Viewport {
                width: NonZeroU32::new(256).unwrap(),
                height: NonZeroU32::new(256).unwrap(),
                scale: 2.0,
            },
            camera: MapCamera::default(),
        };
        for revision in 0..1000 {
            renderer.query_features(revision, map, 7, (revision as f64, 100.0));
        }
        assert_eq!(renderer.pending_query.len(), 1);
        let latest = renderer.pending_query.try_recv().unwrap().unwrap();
        assert_eq!(latest.revision, 999);
        assert_eq!(latest.point, (999.0, 100.0));
        renderer.query_features(1000, map, 7, (42.0, 100.0));
        renderer.clear_feature_query();
        assert!(renderer.pending_query.try_recv().unwrap().is_none());
    }
}
