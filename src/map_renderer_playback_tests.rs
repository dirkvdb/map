//! Worker playback regressions. GPU cases use local data and no style URLs.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use gdal::Metadata as _;
use gpui_kit::RenderImage;
use inf::colormap::ColorMapPreset;

use super::{BasemapStyle, MapFrame, MapRenderer, MapRequest, MapSource, RenderRequest, Viewport, tests};
use crate::map_camera::MapCamera;
use crate::raster_playback::{PlaybackFrame, PlaybackRequest, PlaybackStyle};
use crate::raster_source::RasterSource;

struct Fixture {
    _directory: tempfile::TempDir,
    bands: Vec<Arc<RasterSource>>,
}

impl Fixture {
    fn new() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let input = directory.path().join("input.tif");
        let output = directory.path().join("playback.tif");
        crate::raster_source::test_support::write_raster(&input, 3857, 43)?;
        write_cog(&input, &output)?;
        pad_header(&output)?;
        let bands = RasterSource::open(&output)?
            .iter()
            .map(|band| band.restyled(ColorMapPreset::Gray, (0.0, 600.0)))
            .collect::<Result<Vec<_>>>()?;
        ensure!(bands.len() == 43, "Fixture must expose every COG band");
        ensure!(
            bands[0].metadata().source_format == tiler::LayerSourceType::CloudOptimizedGeoTiff,
            "Fixture must use the COG tile reader"
        );
        Ok(Self { _directory: directory, bands })
    }

    fn command(&self, position: f64, revision: u64, playing: bool) -> PlaybackRequest {
        PlaybackRequest::new(self.bands.clone(), position, revision, playing, 2.0, true)
    }

    fn map_request(&self) -> MapRequest {
        let viewport = Viewport {
            width: NonZeroU32::new(96).unwrap(),
            height: NonZeroU32::new(96).unwrap(),
            scale: 1.0,
        };
        MapRequest {
            viewport,
            camera: MapCamera::fit_bounds(self.bands[0].metadata().bounds, 96.0, 96.0),
        }
    }

    fn render_request(&self, command: PlaybackRequest) -> RenderRequest {
        RenderRequest {
            map: self.map_request(),
            unconstrained_camera: false,
            raster: Some(self.bands[0].clone()),
            playback: Some(command),
            vector: None,
            vector_color: String::new(),
            opacity: 1.0,
            reduce_motion: false,
            basemap: BasemapStyle::Dark,
            tile_boundaries: false,
            globe: false,
            enqueued_at: None,
            target: super::MapRenderTarget::ExtentPreview,
        }
    }
}

fn write_cog(input: &std::path::Path, output: &std::path::Path) -> Result<()> {
    let dataset = gdal::Dataset::open(input)?;
    for band in 1..=43 {
        dataset.rasterband(band)?.set_description(&format!("Frame {band}"))?;
    }
    let options = gdal::raster::RasterCreationOptions::from_iter([
        "TILING_SCHEME=GoogleMapsCompatible",
        "ZOOM_LEVEL=3",
        "BLOCKSIZE=256",
        "OVERVIEWS=NONE",
        "COMPRESS=DEFLATE",
        "INTERLEAVE=BAND",
        "ADD_ALPHA=NO",
    ]);
    dataset
        .create_copy(&gdal::DriverManager::get_driver_by_name("COG")?, output, &options)?
        .close()?;
    Ok(())
}

fn pad_header(output: &std::path::Path) -> Result<()> {
    let file = std::fs::OpenOptions::new().write(true).open(output)?;
    file.set_len(file.metadata()?.len().max(16 * 1024))?;
    Ok(())
}

fn send(renderer: &MapRenderer, map: MapRequest, command: PlaybackRequest) -> Result<()> {
    let anchor = command.bands()[0].clone();
    renderer.render_layer(map, Some(MapSource::Multiband(anchor, command)), 1.0, false, BasemapStyle::Dark, false)
}

fn receive_matching(frames: &async_channel::Receiver<MapFrame>, mut matches: impl FnMut(&MapFrame) -> bool) -> Result<MapFrame> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        ensure!(Instant::now() < deadline, "Local playback worker did not deliver the expected frame");
        match frames.try_recv() {
            Ok(frame) => {
                if let Err(error) = &frame.output {
                    anyhow::bail!("Local playback worker failed: {error:#}");
                }
                if matches(&frame) {
                    return Ok(frame);
                }
            }
            Err(async_channel::TryRecvError::Closed) => anyhow::bail!("Playback worker stopped unexpectedly"),
            Err(async_channel::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
}

fn ready_revision(frame: &MapFrame, revision: u64) -> bool {
    frame
        .playback
        .is_some_and(|playback| playback.revision() == revision && !playback.is_buffering())
}

fn settled_revision(frame: &MapFrame, revision: u64) -> bool {
    frame.settled && ready_revision(frame, revision)
}

fn settled_frame(frames: &async_channel::Receiver<MapFrame>, revision: u64) -> Result<MapFrame> {
    receive_matching(frames, |frame| settled_revision(frame, revision))
}

fn reference_image(fixture: &Fixture, command: PlaybackRequest) -> Result<Arc<RenderImage>> {
    let renderer = MapRenderer::with_test_style(tests::DARK_STYLE)?;
    let revision = command.revision();
    send(&renderer, fixture.map_request(), command)?;
    settled_frame(&renderer.frames(), revision)?.output.and_then(super::FrameOutput::into_image)
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local COG and style, no network"]
fn worker_manual_band_changes_publish_intermediate_fades_and_settle_at_the_selected_band() -> Result<()> {
    let fixture = Fixture::new()?;
    let incoming = reference_image(&fixture, fixture.command(42.0, 2, false))?;
    let incoming = incoming.as_bytes(0).context("Missing selected band readback")?;
    for position in [0.0, 0.25, 19.25] {
        assert_worker_band_fade(&fixture, position, incoming)?;
    }
    Ok(())
}

fn assert_worker_band_fade(fixture: &Fixture, position: f64, incoming: &[u8]) -> Result<()> {
    let renderer = MapRenderer::with_test_style(tests::DARK_STYLE)?;
    let frames = renderer.frames();
    send(&renderer, fixture.map_request(), fixture.command(position, 1, false))?;
    let outgoing = settled_frame(&frames, 1)?.output?.into_image()?;
    let outgoing = outgoing.as_bytes(0).context("Missing outgoing band readback")?;
    assert_ne!(outgoing, incoming);

    send(&renderer, fixture.map_request(), fixture.command(42.0, 2, false))?;
    let settled = receive_band_fade(&frames, outgoing, incoming)?;
    assert_eq!(settled.playback.unwrap().position(), 42.0);
    assert_eq!(settled.output?.into_image()?.as_bytes(0), Some(incoming));
    Ok(())
}

fn receive_band_fade(frames: &async_channel::Receiver<MapFrame>, outgoing: &[u8], incoming: &[u8]) -> Result<MapFrame> {
    let mut blended = false;
    let settled = receive_matching(frames, |frame| {
        if !frame.playback.is_some_and(|playback| playback.revision() == 2) {
            return false;
        }
        let image = frame.output.as_ref().unwrap().image().unwrap().as_bytes(0).unwrap();
        assert_fade_pixel_bounds(image, outgoing, incoming);
        blended |= image != outgoing && image != incoming;
        settled_revision(frame, 2)
    })?;
    assert!(blended, "The worker must publish the fade, not just its final band");
    Ok(settled)
}

fn assert_fade_pixel_bounds(image: &[u8], outgoing: &[u8], incoming: &[u8]) {
    assert_eq!(image.len(), outgoing.len());
    assert_eq!(image.len(), incoming.len());
    for ((&channel, &from), &to) in image.iter().zip(outgoing).zip(incoming) {
        let lower = from.min(to).saturating_sub(1);
        let upper = from.max(to).saturating_add(1);
        assert!((lower..=upper).contains(&channel), "Fade channel {channel} must stay between {from} and {to}");
    }
}

#[test]
fn renderer_failure_fallback_preserves_command_identity_position_and_buffering() -> Result<()> {
    let fixture = Fixture::new()?;
    let request = fixture.render_request(fixture.command(25.5, 9, true));
    assert_eq!(
        request.playback_frame(None),
        Some(PlaybackFrame::new(fixture.bands[0].metadata().id, 9, 25.5, true))
    );
    let mut cleared = request;
    cleared.playback = None;
    assert!(cleared.playback_frame(None).is_none());
    Ok(())
}

#[test]
fn replacement_command_only_resumes_matching_dataset_and_revision() -> Result<()> {
    let fixture = Fixture::new()?;
    let command = fixture.command(0.0, 7, true);
    let dataset = command.dataset_id().unwrap();
    for feedback in [
        None,
        Some(PlaybackFrame::new(dataset, 6, 12.5, false)),
        Some(PlaybackFrame::new(fixture.bands[1].metadata().id, 7, 12.5, false)),
    ] {
        assert_eq!(command.resumed_from(feedback).position(), 0.0);
    }
    let resumed = command.resumed_from(Some(PlaybackFrame::new(dataset, 7, 12.5, false)));
    assert_eq!(resumed.position(), 12.5);
    assert_eq!(resumed.revision(), command.revision());
    assert!(resumed.is_playing());
    assert_eq!(resumed.bands_per_second(), command.bands_per_second());
    assert_eq!(resumed.interpolation(), command.interpolation());
    assert!(Arc::ptr_eq(&resumed.bands()[0], &command.bands()[0]));
    Ok(())
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local COG and style, no network"]
fn worker_playback_advances_readbacks_pauses_stably_and_seeks_across_windows() -> Result<()> {
    let fixture = Fixture::new()?;
    let renderer = MapRenderer::with_test_style(tests::DARK_STYLE)?;
    let frames = renderer.frames();
    let map = fixture.map_request();
    let position = advance_worker(&renderer, &frames, &fixture)?;
    let paused_pixels = assert_paused_worker(&renderer, &frames, &fixture, position)?;

    send(&renderer, map, fixture.command(25.5, 3, false))?;
    let seek = receive_matching(&frames, |frame| ready_revision(frame, 3) && frame.settled)?;
    assert_eq!(seek.playback.unwrap().position(), 25.5);
    assert_ne!(seek.output?.into_image()?.as_bytes(0), paused_pixels.as_bytes(0));
    Ok(())
}

fn advance_worker(renderer: &MapRenderer, frames: &async_channel::Receiver<MapFrame>, fixture: &Fixture) -> Result<f64> {
    send(renderer, fixture.map_request(), fixture.command(0.0, 1, true))?;
    let initial = receive_matching(frames, |frame| ready_revision(frame, 1))?;
    let initial_position = initial.playback.unwrap().position();
    let advanced = receive_matching(frames, |frame| {
        ready_revision(frame, 1) && frame.playback.unwrap().position() >= initial_position + 0.75
    })?;
    let position = advanced.playback.unwrap().position();
    assert_ne!(
        initial.output?.into_image()?.as_bytes(0),
        advanced.output?.into_image()?.as_bytes(0),
        "Advancing time must change actual raster pixels"
    );
    Ok(position)
}

fn assert_paused_worker(renderer: &MapRenderer, frames: &async_channel::Receiver<MapFrame>, fixture: &Fixture, position: f64) -> Result<Arc<RenderImage>> {
    send(renderer, fixture.map_request(), fixture.command(position, 2, false))?;
    let paused = receive_matching(frames, |frame| ready_revision(frame, 2) && frame.settled)?;
    assert_eq!(paused.playback.unwrap().position(), position);
    let paused_pixels = paused.output?.into_image()?;
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(40));
        send(renderer, fixture.map_request(), fixture.command(position, 2, false))?;
        let frame = receive_matching(frames, |frame| ready_revision(frame, 2) && frame.settled)?;
        assert_eq!(frame.playback.unwrap().position(), position);
        assert_eq!(frame.output?.into_image()?.as_bytes(0), paused_pixels.as_bytes(0));
    }
    Ok(paused_pixels)
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local COG and style, no network"]
fn worker_dpi_recreation_resumes_the_accepted_position_not_the_original_command() -> Result<()> {
    let fixture = Fixture::new()?;
    let renderer = MapRenderer::with_test_style(tests::DARK_STYLE)?;
    let frames = renderer.frames();
    let original = fixture.command(0.0, 7, true);
    let mut map = fixture.map_request();
    send(&renderer, map, original.clone())?;
    let accepted = receive_matching(&frames, |frame| ready_revision(frame, 7) && frame.playback.unwrap().position() >= 1.5)?;
    let position = accepted.playback.unwrap().position();
    map.viewport.scale = 2.0;
    send(&renderer, map, original)?;
    let recreated = receive_matching(&frames, |frame| frame.viewport.scale == 2.0 && ready_revision(frame, 7))?;
    assert!(
        recreated.playback.unwrap().position() >= position,
        "DPI recreation must not rewind to the command's initial zero"
    );
    assert_eq!(recreated.output?.into_image()?.as_bytes(0).unwrap().len(), 192 * 192 * 4);
    Ok(())
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local COG and style, no network"]
fn worker_source_switches_and_clear_stop_both_paused_and_playing_feedback() -> Result<()> {
    let first = Fixture::new()?;
    let second = Fixture::new()?;
    let renderer = MapRenderer::with_test_style(tests::DARK_STYLE)?;
    let frames = renderer.frames();
    for (ix, playing) in [false, true].into_iter().enumerate() {
        let revision = 10 + ix as u64 * 2;
        send(&renderer, first.map_request(), first.command(0.0, revision, playing))?;
        receive_matching(&frames, |frame| ready_revision(frame, revision))?;
        assert_switched_worker(&renderer, &frames, &second, revision + 1)?;
        assert_static_worker(&renderer, &frames, &second)?;
        assert_cleared_worker(&renderer, &frames, second.map_request())?;
    }
    Ok(())
}

fn assert_switched_worker(renderer: &MapRenderer, frames: &async_channel::Receiver<MapFrame>, fixture: &Fixture, revision: u64) -> Result<()> {
    send(renderer, fixture.map_request(), fixture.command(2.5, revision, false))?;
    let switched = receive_matching(frames, |frame| ready_revision(frame, revision) && frame.settled)?;
    assert_eq!(switched.playback.unwrap().dataset_id(), fixture.bands[0].metadata().id);
    assert_eq!(switched.playback.unwrap().position(), 2.5);
    Ok(())
}

fn assert_static_worker(renderer: &MapRenderer, frames: &async_channel::Receiver<MapFrame>, fixture: &Fixture) -> Result<()> {
    let source = fixture.bands[2].clone();
    let id = source.metadata().id;
    renderer.render_layer(fixture.map_request(), Some(MapSource::Raster(source)), 1.0, false, BasemapStyle::Dark, false)?;
    receive_matching(frames, |frame| frame.raster_layer_id == Some(id) && frame.playback.is_none() && frame.settled)?;
    Ok(())
}

fn assert_cleared_worker(renderer: &MapRenderer, frames: &async_channel::Receiver<MapFrame>, map: MapRequest) -> Result<()> {
    renderer.render(map)?;
    receive_matching(frames, |frame| frame.raster_layer_id.is_none() && frame.playback.is_none() && frame.settled)?;
    std::thread::sleep(Duration::from_millis(80));
    while let Ok(late) = frames.try_recv() {
        assert!(
            late.raster_layer_id.is_none() && late.playback.is_none(),
            "Cleared playback cannot publish a late source frame"
        );
        late.output?.into_image()?;
    }
    Ok(())
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local COG and style, no network"]
fn worker_shared_band_range_drag_renders_latest_colors_without_changing_dataset_or_clock() -> Result<()> {
    let fixture = Fixture::new()?;
    let command = fixture.command(3.25, 7, false);
    let expected = reference_image(&fixture, command.clone().with_style(range_style(700.0)?))?;
    let renderer = MapRenderer::with_test_style(tests::DARK_STYLE)?;
    let frames = renderer.frames();
    send(&renderer, fixture.map_request(), command.clone())?;
    assert_ne!(settled_frame(&frames, 7)?.output?.into_image()?.as_bytes(0), expected.as_bytes(0));

    send_range_drag(&renderer, &fixture, command)?;
    // The final request is tagged by its selected-band anchor, not a new revision.
    let tag = fixture.bands[3].metadata().id;
    let after = receive_matching(&frames, |frame| frame.raster_layer_id == Some(tag) && settled_revision(frame, 7))?;
    assert_eq!(after.playback, Some(PlaybackFrame::new(fixture.bands[0].metadata().id, 7, 3.25, false)));
    assert_eq!(after.output?.into_image()?.as_bytes(0), expected.as_bytes(0));
    Ok(())
}

fn range_style(maximum: f32) -> Result<PlaybackStyle> {
    PlaybackStyle::default().with_range((0.0, maximum))
}

fn send_range_drag(renderer: &MapRenderer, fixture: &Fixture, command: PlaybackRequest) -> Result<()> {
    for maximum in 601..700 {
        send(renderer, fixture.map_request(), command.clone().with_style(range_style(maximum as f32)?))?;
    }
    // Mimic the UI sending a selected-band anchor; pixels must still follow playback.
    let source = MapSource::Multiband(fixture.bands[3].clone(), command.with_style(range_style(700.0)?));
    renderer.render_layer(fixture.map_request(), Some(source), 1.0, false, BasemapStyle::Dark, false)
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local COG and style, no network"]
fn worker_same_revision_restyle_changes_pixels_without_rewinding() -> Result<()> {
    let fixture = Fixture::new()?;
    let styled = fixture
        .bands
        .iter()
        .map(|band| band.restyled(ColorMapPreset::Turbo, (0.0, 600.0)))
        .collect::<Result<Vec<_>>>()?;
    let renderer = MapRenderer::with_test_style(tests::DARK_STYLE)?;
    let frames = renderer.frames();
    send(&renderer, fixture.map_request(), fixture.command(3.25, 7, false))?;
    let before = settled_frame(&frames, 7)?;
    let pixels = before.output.and_then(super::FrameOutput::into_image)?;

    // A stale position in a same-revision style snapshot must not become a seek.
    send(&renderer, fixture.map_request(), PlaybackRequest::new(styled, 0.0, 7, false, 2.0, true))?;
    let after = receive_matching(&frames, |frame| {
        settled_revision(frame, 7) && frame.output.as_ref().unwrap().image().unwrap().as_bytes(0) != pixels.as_bytes(0)
    })?;
    assert_eq!(after.playback, before.playback);
    Ok(())
}
