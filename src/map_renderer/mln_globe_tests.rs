//! Offline GPU tests for globe raster projection and extrusion.
//!
//! Run with `cargo test --locked --release --bin map mln_worker_globe -- --ignored --test-threads=1`.

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use gdal::raster::Buffer;
use gpui_kit::RenderImage;
use inf::colormap::ColorMapPreset;
use serde_json::json;

use super::super::{BasemapStyle, MapFrame, MapRenderer, MapRequest, RasterSource, Viewport};
use crate::map_camera::MapCamera;

const SIDE: usize = 512;
const BOUNDS: [f64; 4] = [-55.0, -35.0, 55.0, 45.0];
const SURFACE_VALUE: f64 = 128.0;
const EDGE_MARGIN: usize = 8;
const DARK_STYLE: &str = r##"{"version":8,"sources":{},"layers":[{"id":"background","type":"background","paint":{"background-color":"#202020"}}]}"##;

#[test]
#[ignore = "requires a native graphics device; local fixtures only"]
fn mln_worker_globe_projects_numeric_raster() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let source = open_fixture(&directory.path().join("surface.tif"), false)?;
    let view = request(25.0, 20.0, 1.0, 25.0, 37.0);
    let mut reference = MapRenderer::with_test_style(&reference_style())?;
    let geometry = render(&mut reference, view, None, true).context("GeoJSON globe reference")?;
    drop(reference);

    let mut worker = MapRenderer::with_test_style(DARK_STYLE)?;
    let globe = render(&mut worker, view, Some(&source), true).context("numeric globe surface")?;
    let mercator = render(&mut worker, view, Some(&source), false).context("numeric Mercator control")?;
    let gray = source.legend().color_for_value(SURFACE_VALUE, None).r;
    assert_projected_samples(pixels(&geometry), pixels(&globe), pixels(&mercator), gray)
}

#[test]
#[ignore = "requires a native graphics device; local fixtures only"]
fn mln_worker_globe_extrudes_and_hides_backside() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let flat = open_fixture(&directory.path().join("bar.tif"), true)?;
    let raised = flat.with_extrusion(true, 1.0)?;
    let near = request(0.0, 5.0, 1.3, 20.0, 37.0);
    let far = request(180.0, 0.0, 1.0, 0.0, 37.0);
    let mut worker = MapRenderer::with_test_style(DARK_STYLE)?;

    let ground = render(&mut worker, near, Some(&flat), true).context("flat bar footprint")?;
    let volume = render(&mut worker, near, Some(&raised), true).context("near-side extrusion")?;
    assert_visible_extrusion(pixels(&ground), pixels(&volume))?;

    let backside = render(&mut worker, far, Some(&raised), true).context("far-side extrusion")?;
    let background = render(&mut worker, far, None, true).context("far-side background control")?;
    let leaked = pixels(&backside)
        .iter()
        .zip(pixels(&background))
        .filter(|(actual, blank)| !close(actual, blank))
        .count();
    ensure!(leaked == 0, "Far-side extrusion changed {leaked} pixels against the bare globe");
    Ok(())
}

fn assert_visible_extrusion(ground: &[[u8; 4]], volume: &[[u8; 4]]) -> Result<()> {
    let flat_count = ground.iter().filter(|pixel| lit(pixel)).count();
    ensure!(flat_count > 10, "Isolated patch must have a visible flat footprint, got {flat_count} pixels");
    // Ignore the immediate flat edge; a slightly different resampling footprint isn't height.
    let margin = 3;
    let axis = margin..SIDE - margin;
    let new_pixels = axis
        .clone()
        .flat_map(|y| axis.clone().map(move |x| (x, y)))
        .filter(|&(x, y)| lit(&volume[y * SIDE + x]) && uniform_neighborhood(ground, x, y, margin, false))
        .count();
    ensure!(
        new_pixels > 10,
        "Extrusion must extend outside its ground footprint, got {new_pixels} new pixels"
    );
    Ok(())
}

fn open_fixture(path: &Path, isolated_bar: bool) -> Result<Arc<RasterSource>> {
    write_fixture(path, isolated_bar)?;
    let source = RasterSource::open(path)?.into_iter().next().context("No band in test GeoTIFF")?;
    ensure!(source.is_numeric(), "Fixture must use the custom numeric layer");
    source.restyled(ColorMapPreset::Gray, (0.0, 255.0))
}

fn write_fixture(path: &Path, isolated_bar: bool) -> Result<()> {
    crate::raster_source::test_support::write_raster(path, 4326, 1)?;
    let mut dataset = gdal::Dataset::open_ex(
        path,
        gdal::DatasetOptions {
            open_flags: gdal::GdalOpenFlags::GDAL_OF_UPDATE,
            ..Default::default()
        },
    )?;
    let [west, south, east, north] = BOUNDS;
    dataset.set_geo_transform(&[west, (east - west) / 64.0, 0.0, north, 0.0, (south - north) / 64.0])?;
    let mut band = dataset.rasterband(1)?;
    if isolated_bar {
        // The small off-center patch makes radial height visible without covering the globe in bars.
        band.fill(-9999.0, None)?;
        band.write((44, 28), (4, 4), &mut Buffer::new((4, 4), vec![224.0_f32; 16]))?;
    } else {
        band.fill(SURFACE_VALUE, None)?;
    }
    dataset.close().context("Close test GeoTIFF")
}

fn request(lon: f64, lat: f64, zoom: f64, pitch: f64, bearing: f64) -> MapRequest {
    let side = NonZeroU32::new(SIDE as u32).unwrap();
    let viewport = Viewport {
        width: side,
        height: side,
        scale: 1.0,
    };
    let mut camera = MapCamera::fit_bounds([lon, lat, lon, lat], SIDE as f64, SIDE as f64);
    // Point bounds fit to zoom 18; these cases stay far below the transition to Mercator.
    camera.zoom_at(zoom - 18.0, (0.0, 0.0));
    camera.tilt(-2.0 * pitch);
    camera.rotate(2.0 * bearing);
    MapRequest { viewport, camera }
}

fn reference_style() -> String {
    let [west, south, east, north] = BOUNDS;
    let dx = (east - west) / 16.0;
    let dy = (north - south) / 16.0;
    // Short edges let the engine's built-in fill reproduce the curved raster boundary.
    let polygons: Vec<_> = (0..16)
        .flat_map(|row| (0..16).map(move |col| (west + dx * f64::from(col), south + dy * f64::from(row))))
        .map(|(x, y)| [[[x, y], [x + dx, y], [x + dx, y + dy], [x, y + dy], [x, y]]])
        .collect();
    json!({
        "version": 8,
        "sources": {"footprint": {"type": "geojson", "tolerance": 0, "data": {
            "type": "Feature", "properties": {},
            "geometry": {"type": "MultiPolygon", "coordinates": polygons}
        }}},
        "layers": [
            {"id": "background", "type": "background", "paint": {"background-color": "#202020"}},
            {"id": "footprint", "type": "fill", "source": "footprint", "paint": {"fill-color": "#ffffff", "fill-antialias": false}}
        ]
    })
    .to_string()
}

fn assert_projected_samples(reference: &[[u8; 4]], globe: &[[u8; 4]], mercator: &[[u8; 4]], gray: u8) -> Result<()> {
    let mut samples = [0; 2];
    let mut mismatches = [0; 2];
    let mut mercator_mismatches = 0;
    let axis = (EDGE_MARGIN..SIDE - EDGE_MARGIN).step_by(7);
    for (x, y) in axis.clone().flat_map(|y| axis.clone().map(move |x| (x, y))) {
        let index = y * SIDE + x;
        let inside = lit(&reference[index]);
        // Exclude the fill edge, where triangulation and raster resampling need not agree.
        if !uniform_neighborhood(reference, x, y, EDGE_MARGIN, inside) {
            continue;
        }
        let expected = if inside { [gray, gray, gray, 255] } else { reference[index] };
        let region = usize::from(inside);
        samples[region] += 1;
        mismatches[region] += usize::from(!close(&globe[index], &expected));
        mercator_mismatches += usize::from(!close(&mercator[index], &expected));
    }
    ensure!(samples.iter().all(|&count| count > 80), "Need substantial exterior and interior: {samples:?}");
    ensure!(
        mercator.iter().filter(|pixel| lit(pixel)).count() > 100,
        "Mercator control must draw the numeric fixture"
    );
    ensure!(
        mercator_mismatches > 100,
        "Mercator control must distinguish projections: {mercator_mismatches} mismatches"
    );
    ensure!(
        mismatches.iter().zip(samples).all(|(&bad, total)| bad * 100 <= total * 2),
        "Numeric globe vs GeoJSON: {mismatches:?} mismatches out of {samples:?} [exterior, interior] samples"
    );
    Ok(())
}

fn render(worker: &mut MapRenderer, view: MapRequest, source: Option<&Arc<RasterSource>>, globe: bool) -> Result<Arc<RenderImage>> {
    let frames = worker.frames();
    while frames.try_recv().is_ok() {}
    worker.set_globe(globe);
    worker.render_raster(view, source.cloned(), 1.0, true, BasemapStyle::Empty, false)?;
    let layer_id = source.map(|source| source.metadata().id);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let frame = receive_frame(&frames, deadline).with_context(|| format!("Waiting for settled frame: globe={globe}, camera={:?}", view.camera))?;
        if frame.viewport != view.viewport || frame.globe != globe || frame.raster_layer_id != layer_id {
            continue;
        }
        let image = frame.output?.into_image()?;
        if frame.settled {
            return Ok(image);
        }
    }
}

fn receive_frame(frames: &async_channel::Receiver<MapFrame>, deadline: Instant) -> Result<MapFrame> {
    while Instant::now() < deadline {
        match frames.try_recv() {
            Ok(frame) => return Ok(frame),
            Err(async_channel::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(1)),
            Err(async_channel::TryRecvError::Closed) => anyhow::bail!("Map worker disconnected"),
        }
    }
    anyhow::bail!("Map worker timed out")
}

fn pixels(image: &RenderImage) -> &[[u8; 4]] {
    let size = image.size(0);
    assert_eq!((size.width.0 as usize, size.height.0 as usize), (SIDE, SIDE));
    let bytes = image.as_bytes(0).expect("Missing rendered pixels");
    assert_eq!(bytes.len(), SIDE * SIDE * 4, "Unexpected frame byte length");
    bytes.as_chunks::<4>().0
}

fn uniform_neighborhood(image: &[[u8; 4]], x: usize, y: usize, margin: usize, inside: bool) -> bool {
    (y - margin..=y + margin).all(|row| (x - margin..=x + margin).all(|col| lit(&image[row * SIDE + col]) == inside))
}

fn lit(pixel: &[u8; 4]) -> bool {
    // Fixtures are gray, so BGRA readback channel order does not affect the mask.
    pixel[..3].iter().all(|&channel| channel > 80)
}

fn close(actual: &[u8; 4], expected: &[u8; 4]) -> bool {
    actual.iter().zip(expected).all(|(&a, &b)| a.abs_diff(b) <= 4)
}
