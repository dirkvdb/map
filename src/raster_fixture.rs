use std::path::Path;

use anyhow::{Context, Result};
use terrio::{BandMetadata, DataType, Raster, RasterConfig, RasterDataset, RasterWriteOptions, formats::RasterDriver, raster::RasterData};

pub(crate) const NODATA: f32 = -9999.0;

pub(crate) fn square(
    side: usize,
    bands: usize,
    epsg: u32,
    [west, south, east, north]: [f64; 4],
    has_nodata: bool,
    pixel: impl Fn(usize, usize, usize) -> f32,
) -> Result<RasterDataset> {
    let mut values = Vec::with_capacity(side * side * bands);
    for band in 1..=bands {
        for row in 0..side {
            values.extend((0..side).map(|col| pixel(band, col, row)));
        }
    }
    let config = RasterConfig {
        rows: side,
        cols: side,
        bands,
        data_type: DataType::F32,
        nodata: f64::from(NODATA),
        ..Default::default()
    };
    let mut raster = Raster::from_data_native(config, RasterData::F32(values)).map_err(terrio::Error::from)?;
    raster.assign_crs_epsg(epsg);
    let mut dataset = RasterDataset::new(raster, has_nodata);
    dataset.set_geo_transform([west, (east - west) / side as f64, 0.0, north, 0.0, (south - north) / side as f64]);
    Ok(dataset)
}

pub(crate) fn write(path: &Path, dataset: &RasterDataset) -> Result<()> {
    terrio::write_raster_dataset(dataset, path.to_str().context("Non-UTF-8 fixture path")?, &RasterWriteOptions::default())?;
    Ok(())
}

fn sample(band: usize, col: usize, row: usize) -> f32 {
    if col < 8 { NODATA } else { (col + row + band * 10) as f32 }
}

pub(crate) fn geographic(bounds: [f64; 4], bands: usize) -> Result<RasterDataset> {
    square(64, bands, 4326, bounds, true, sample)
}

pub(crate) fn write_playback(path: &Path, bands: usize, coefficients: impl Fn(usize) -> Option<(f64, f64)>) -> Result<()> {
    // The source straddles the origin, so it occupies four 256-pixel tiles at zoom 3.
    let extent = geo::constants::EARTH_CIRCUMFERENCE_M / 8.0;
    let step = extent / 256.0;
    let mut dataset = square(512, bands, 3857, [-extent, -extent, extent, extent], true, |band, x, y| {
        let source = |i: usize| ((i as f64 + 0.5 - 256.0) * step / 31_250.0 + 32.0).floor();
        let (col, row) = (source(x), source(y));
        if (0.0..64.0).contains(&col) && (0.0..64.0).contains(&row) {
            sample(band, col as usize, row as usize)
        } else {
            NODATA
        }
    })?;
    dataset.band_metadata = (1..=bands)
        .map(|band| {
            let (scale, offset) = coefficients(band).unzip();
            BandMetadata {
                description: Some(format!("Frame {band}")),
                scale,
                offset,
                ..Default::default()
            }
        })
        .collect();
    let options = RasterWriteOptions {
        driver: Some(RasterDriver::Cog),
        tile_size: Some(256),
        compression: Some("DEFLATE".into()),
        creation_options: vec![("INTERLEAVE".into(), "BAND".into()), ("OVERVIEWS".into(), "NONE".into())],
        ..Default::default()
    };
    terrio::write_raster_dataset(&dataset, path.to_str().context("Non-UTF-8 fixture path")?, &options)?;
    // The native COG probe reads a full 16-KiB header even for tiny fixtures.
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    file.set_len(file.metadata()?.len().max(16 * 1024))?;
    Ok(())
}
