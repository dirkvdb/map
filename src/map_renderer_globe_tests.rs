//! Offline GPU regressions for the map worker's globe raster paths.
//!
//! Run explicitly with `cargo test --bin map map_renderer::globe_tests:: -- --ignored --test-threads=1`.
//! All requests use a local background-only style and temporary GeoTIFFs.

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use image::{Rgba, RgbaImage};
use inf::colormap::{ColorMapDirection, ColorMapPreset};

use super::{BasemapStyle, MapFrame, MapRenderer, MapRequest, MapSource, Viewport, tests::DARK_STYLE};
use crate::map_camera::MapCamera;
use crate::raster_playback::{PlaybackRequest, PlaybackStyle};
use crate::raster_source::RasterSource;

const SIDE: u32 = 512;
const BACKGROUND: u8 = 32;
const BROAD_BOUNDS: [f64; 4] = [-55.0, -35.0, 55.0, 45.0];
const EDGE_MARGIN: u32 = 8;

struct Fixture {
    _directory: tempfile::TempDir,
    bands: Vec<Arc<RasterSource>>,
}

impl Fixture {
    fn new(bounds: [f64; 4], band_count: usize) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("globe.tif");
        write_fixture(&path, bounds, band_count)?;
        let bands = RasterSource::open(&path)?
            .iter()
            .map(|band| band.restyled(ColorMapPreset::Gray, (0.0, 255.0)))
            .collect::<Result<Vec<_>>>()?;
        ensure!(bands.len() == band_count, "Fixture must expose every numeric band");
        ensure!(bands.iter().all(|band| band.is_numeric()), "Must exercise custom numeric rendering");
        Ok(Self { _directory: directory, bands })
    }

    fn raster(&self) -> MapSource {
        MapSource::Raster(self.bands[0].clone())
    }

    fn playback(&self, position: f64, revision: u64, style: PlaybackStyle) -> MapSource {
        let command = PlaybackRequest::new(self.bands.clone(), position, revision, false, 1.0, true).with_style(style);
        MapSource::Multiband(self.bands[0].clone(), command)
    }

    fn gray(&self, value: f64) -> u8 {
        self.bands[0].legend().color_for_value(value, None).r
    }
}

fn write_fixture(path: &Path, bounds: [f64; 4], band_count: usize) -> Result<()> {
    crate::raster_source::test_support::write_raster(path, 4326, band_count)?;
    let mut dataset = gdal::Dataset::open_ex(
        path,
        gdal::DatasetOptions {
            open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE,
            ..Default::default()
        },
    )?;
    let [west, south, east, north] = bounds;
    dataset.set_geo_transform(&[west, (east - west) / 64.0, 0.0, north, 0.0, (south - north) / 64.0])?;
    for band in 1..=band_count {
        dataset.rasterband(band)?.fill(128.0 + 96.0 * (band - 1) as f64, None)?;
    }
    dataset.close()?;
    Ok(())
}

fn request(longitude: f64, latitude: f64, zoom: f64, pitch: f64, bearing: f64) -> MapRequest {
    let side = NonZeroU32::new(SIDE).unwrap();
    let viewport = Viewport {
        width: side,
        height: side,
        scale: 1.0,
    };
    let pixels = f64::from(SIDE);
    // Point bounds give a known zoom of 18 and an exact geographic center.
    let mut camera = MapCamera::fit_bounds([longitude, latitude, longitude, latitude], pixels, pixels);
    camera.zoom_at(zoom - 18.0, (0.0, 0.0));
    camera.tilt(-2.0 * pitch);
    camera.rotate(2.0 * bearing);
    MapRequest { viewport, camera }
}

fn render(renderer: &mut MapRenderer, view: MapRequest, source: Option<MapSource>, globe: bool, opacity: f32) -> Result<RgbaImage> {
    let frames = renderer.frames();
    while frames.try_recv().is_ok() {}
    renderer.set_globe(globe);
    // Reduced motion would turn a fractional playback position into a single band.
    let reduce_motion = !matches!(&source, Some(MapSource::Multiband(..)));
    renderer.render_layer(view, source.clone(), opacity, reduce_motion, BasemapStyle::Empty, false)?;
    let deadline = Instant::now() + Duration::from_secs(35);
    loop {
        let frame =
            receive_frame(&frames, deadline).with_context(|| format!("Waiting for settled frame: globe={globe}, opacity={opacity}, {:?}", view.camera))?;
        let matches = frame.viewport == view.viewport && frame.globe == globe && matches_source(&frame, source.as_ref());
        let image = frame.output.and_then(super::FrameOutput::into_image).context("Local globe renderer failed")?;
        if matches && frame.settled {
            let size = image.size(0);
            assert_eq!((size.width.0 as u32, size.height.0 as u32), (SIDE, SIDE));
            // Readback is BGRA, but all fixtures and the background are grayscale.
            let pixels = image.as_bytes(0).context("Missing rendered pixels")?;
            return RgbaImage::from_raw(SIDE, SIDE, pixels.to_vec()).context("Invalid globe frame dimensions");
        }
    }
}

fn receive_frame(frames: &async_channel::Receiver<MapFrame>, deadline: Instant) -> Result<MapFrame> {
    while Instant::now() < deadline {
        match frames.try_recv() {
            Ok(frame) => return Ok(frame),
            Err(async_channel::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(2)),
            Err(async_channel::TryRecvError::Closed) => bail!("Map worker disconnected"),
        }
    }
    bail!("Map worker timed out")
}

fn matches_source(frame: &MapFrame, source: Option<&MapSource>) -> bool {
    match source {
        Some(MapSource::Raster(source)) => frame.raster_layer_id == Some(source.metadata().id) && frame.playback.is_none(),
        Some(MapSource::Multiband(_, request)) => frame.playback.is_some_and(|playback| {
            Some(playback.dataset_id()) == request.dataset_id()
                && playback.revision() == request.revision()
                && !playback.is_buffering()
                && playback.position() == request.position()
        }),
        None => frame.raster_layer_id.is_none() && frame.playback.is_none(),
        Some(MapSource::Vector(..)) => unreachable!("Globe raster tests do not use vector overlays"),
    }
}

fn near_gray(pixel: &Rgba<u8>, gray: u8) -> bool {
    pixel.0[..3].iter().all(|channel| channel.abs_diff(gray) <= 6)
}

fn interior(image: &RgbaImage, x: u32, y: u32, gray: u8) -> bool {
    let r = EDGE_MARGIN;
    // Use only the reference to define the interior, so holes cannot mask themselves.
    [(x, y), (x - r, y), (x + r, y), (x, y - r), (x, y + r)]
        .into_iter()
        .all(|(x, y)| near_gray(image.get_pixel(x, y), gray))
}

fn interior_samples(image: &RgbaImage, gray: u8, stride: usize) -> impl Iterator<Item = (u32, u32)> + '_ {
    let axis = (EDGE_MARGIN..SIDE - EDGE_MARGIN).step_by(stride);
    axis.clone()
        .flat_map(move |y| axis.clone().map(move |x| (x, y)))
        .filter(move |&(x, y)| interior(image, x, y, gray))
}

fn assert_footprint(reference: &RgbaImage, actual: &RgbaImage, gray: u8, context: &str) {
    for expected in [gray, BACKGROUND] {
        let mut samples = 0;
        let mut mismatches = 0;
        for (x, y) in interior_samples(reference, expected, 4) {
            samples += 1;
            mismatches += usize::from(!near_gray(actual.get_pixel(x, y), expected));
        }
        assert!(
            samples > 100,
            "Mercator control needs a substantial region at gray {expected}, got {samples} samples"
        );
        // Compare bulk registration, not exact outlines or shared tile edges.
        assert!(
            mismatches * 10 <= samples,
            "{context}: {mismatches}/{samples} samples differ from gray {expected}"
        );
    }
}

fn assert_patch(image: &RgbaImage, [left, top, right, bottom]: [u32; 4], gray: u8, context: &str) {
    let matching = (top..bottom)
        .flat_map(|y| (left..right).map(move |x| (x, y)))
        .filter(|&(x, y)| near_gray(image.get_pixel(x, y), gray))
        .count();
    let area = ((right - left) * (bottom - top)) as usize;
    assert!(matching * 100 >= area * 95, "{context}: only {matching}/{area} pixels near gray {gray}");
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local GeoTIFF only, no network"]
fn numeric_globe_mercator_blend_at_zoom_11_5_keeps_the_raster_registered() -> Result<()> {
    let fixture = Fixture::new([29.97, 59.985, 30.03, 60.015], 1)?;
    let view = request(30.0, 60.0, 11.5, 45.0, 37.0);
    let mut renderer = MapRenderer::with_test_style(DARK_STYLE)?;
    let mercator = render(&mut renderer, view, Some(fixture.raster()), false, 1.0)?;
    let blend = render(&mut renderer, view, Some(fixture.raster()), true, 1.0)?;
    let restored = render(&mut renderer, view, Some(fixture.raster()), false, 1.0)?;
    let gray = fixture.gray(128.0);
    assert_footprint(&mercator, &blend, gray, "zoom 11.5 blend");
    assert_footprint(&mercator, &restored, gray, "return to Mercator");
    Ok(())
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local GeoTIFF only, no network"]
fn numeric_globe_blend_keeps_the_nearest_dateline_world_copy() -> Result<()> {
    let fixture = Fixture::new([-180.0, 59.985, -179.94, 60.015], 1)?;
    let view = request(179.99, 60.0, 11.5, 25.0, 0.0);
    let mut renderer = MapRenderer::with_test_style(DARK_STYLE)?;
    let actual = render(&mut renderer, view, Some(fixture.raster()), true, 1.0)?;
    // The west-hemisphere fixture starts just east of the camera across the seam.
    assert_patch(&actual, [340, 224, 420, 288], fixture.gray(128.0), "wrapped raster east of center");
    assert_patch(&actual, [100, 224, 200, 288], BACKGROUND, "uncovered west side");
    Ok(())
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local GeoTIFF only, no network"]
fn numeric_globe_half_opacity_has_no_overlapping_tile_seams() -> Result<()> {
    let fixture = Fixture::new(BROAD_BOUNDS, 1)?;
    let view = request(0.0, 10.0, 1.0, 25.0, 37.0);
    let mut renderer = MapRenderer::with_test_style(DARK_STYLE)?;
    let opaque = render(&mut renderer, view, Some(fixture.raster()), true, 1.0)?;
    // The empty request separates two otherwise indistinguishable frame keys.
    let blank = render(&mut renderer, view, None, true, 1.0)?;
    let half = render(&mut renderer, view, Some(fixture.raster()), true, 0.5)?;
    assert_half_opacity(&opaque, &blank, &half, fixture.gray(128.0));
    Ok(())
}

fn assert_half_opacity(opaque: &RgbaImage, blank: &RgbaImage, half: &RgbaImage, gray: u8) {
    let mut samples = 0;
    let mut wrong = 0;
    for (x, y) in interior_samples(opaque, gray, 1) {
        samples += 1;
        let once = (u16::from(opaque[(x, y)][0]) + u16::from(blank[(x, y)][0])).div_ceil(2) as u8;
        wrong += usize::from(!near_gray(half.get_pixel(x, y), once));
    }
    assert!(samples > 5_000, "Opaque control must have a large visible interior, got {samples} pixels");
    // Scan every interior pixel: subsampling can jump over a thin seam.
    assert_eq!(
        wrong, 0,
        "{wrong}/{samples} interior pixels were not blended exactly once (within color tolerance)"
    );
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local multiband GeoTIFF only, no network"]
fn multiband_globe_interpolation_survives_orbit_and_projection_toggle() -> Result<()> {
    let fixture = Fixture::new(BROAD_BOUNDS, 2)?;
    let near = request(25.0, 15.0, 1.0, 25.0, 37.0);
    let rotated = request(-25.0, 10.0, 1.3, 35.0, 123.0);
    let far = request(180.0, 0.0, 1.0, 0.0, 37.0);
    let style = PlaybackStyle::default().with_range((0.0, 255.0))?;
    let mut renderer = MapRenderer::with_test_style(DARK_STYLE)?;
    let blank = render(&mut renderer, far, None, true, 1.0)?;
    let center = [232, 232, 280, 280];
    for (revision, position, view, globe) in [
        (1, 0.0, near, true),
        (2, 0.5, rotated, true),
        (3, 1.0, rotated, false),
        (4, 0.5, far, true),
        (5, 0.5, near, true),
    ] {
        let actual = render(&mut renderer, view, Some(fixture.playback(position, revision, style)), globe, 1.0)?;
        if revision == 4 {
            let changed = actual
                .pixels()
                .zip(blank.pixels())
                .filter(|(pixel, bg)| pixel.0.iter().zip(bg.0).any(|(&a, b)| a.abs_diff(b) > 6))
                .count();
            assert!(changed < 16, "Far-side multiband raster changed {changed} pixels against the bare globe");
        } else {
            assert_patch(
                &actual,
                center,
                fixture.gray(128.0 + 96.0 * position),
                &format!("playback={position}, globe={globe}"),
            );
        }
    }
    Ok(())
}

fn ground_fixture(band_count: usize, normalized_height: f32) -> Result<Fixture> {
    let mut fixture = Fixture::new([52.0, 22.0, 55.0, 25.0], band_count)?;
    let value = if band_count > 1 { 176.0 } else { 128.0 };
    let minimum = value - 128.0 * normalized_height;
    fixture.bands = fixture
        .bands
        .iter()
        .map(|source| {
            source
                .restyled(ColorMapPreset::Gray, (minimum, minimum + 128.0))?
                .with_color_map_direction(ColorMapDirection::Reversed)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(fixture)
}

fn ground_source(fixture: &Fixture, extruded: bool) -> Result<MapSource> {
    if fixture.bands.len() == 1 {
        return Ok(MapSource::Raster(fixture.bands[0].with_extrusion(extruded, 1.0)?));
    }
    // Playback interpolates 128 and 224 before normalization. Override its automatic range.
    let style = PlaybackStyle::default().with_range(fixture.bands[0].range())?.with_extrusion(extruded, 1.0);
    Ok(fixture.playback(0.5, 1, style))
}

fn assert_ground_interior(flat: &RgbaImage, volume: &RgbaImage, opacity: f32, normalized_height: f32, context: &str) {
    let background = f32::from(BACKGROUND) * (1.0 - opacity);
    let gray = (255.0 * opacity + background).round() as u8;
    // Positive bars have real walls. Allow their shading, but never background-colored holes.
    let illumination = if normalized_height > 0.0 { 0.32 } else { 1.0 };
    let minimum = (255.0 * opacity * illumination + background).round() as u8;
    let mut samples = 0;
    let mut missing = 0;
    for (x, y) in interior_samples(flat, gray, 1) {
        samples += 1;
        missing += usize::from(volume[(x, y)].0[..3].iter().any(|&channel| channel < minimum.saturating_sub(6)));
    }
    assert!(
        samples > 10_000,
        "{context}: flat raster needs substantial visible interior, got {samples} pixels"
    );
    assert_eq!(missing, 0, "{context}: {missing}/{samples} interior pixels lost ground coverage");
}

fn assert_globe_ground_coverage(band_count: usize, normalized_height: f32) -> Result<()> {
    let fixture = ground_fixture(band_count, normalized_height)?;
    let mut renderer = MapRenderer::with_test_style(DARK_STYLE)?;
    let flat = ground_source(&fixture, false)?;
    let volume = ground_source(&fixture, true)?;
    for (zoom, pitch, bearing, opacity) in [(8.0, 0.0, 0.0, 1.0), (11.5, 55.0, 37.0, 0.5)] {
        let view = request(53.5, 23.5, zoom, pitch, bearing);
        let ground = render(&mut renderer, view, Some(flat.clone()), true, opacity)?;
        // Clear playback before changing styles so the check does not sample an extrusion animation.
        render(&mut renderer, view, None, true, 1.0)?;
        let extruded = render(&mut renderer, view, Some(volume.clone()), true, opacity)?;
        assert_ground_interior(
            &ground,
            &extruded,
            opacity,
            normalized_height,
            &format!("bands={band_count}, height={normalized_height}, zoom={zoom}"),
        );
        render(&mut renderer, view, None, true, 1.0)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local GeoTIFF only, no network"]
fn numeric_globe_zero_height_bars_preserve_surface_coverage() -> Result<()> {
    assert_globe_ground_coverage(1, 0.0)
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local GeoTIFF only, no network"]
fn numeric_globe_low_positive_bars_preserve_surface_coverage() -> Result<()> {
    assert_globe_ground_coverage(1, 1.0 / 1024.0)
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local multiband GeoTIFF only, no network"]
fn multiband_globe_zero_height_bars_preserve_surface_coverage() -> Result<()> {
    assert_globe_ground_coverage(2, 0.0)
}

#[test]
#[ignore = "requires a wgpu-compatible graphics device; local multiband GeoTIFF only, no network"]
fn multiband_globe_low_positive_bars_preserve_surface_coverage() -> Result<()> {
    assert_globe_ground_coverage(2, 1.0 / 1024.0)
}
