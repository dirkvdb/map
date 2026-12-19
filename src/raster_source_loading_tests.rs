use std::collections::HashSet;

use super::*;
use test_support::{GridCase, coordinate_grids, raster};

#[test]
fn ascii_grid_with_projection_uses_a_vrt_and_reads_tiles() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("grid.asc");
    let dataset = test_support::test_dataset(4326, 1)?;
    terrio::write_raster_dataset(&dataset, path_str(&path)?, &Default::default())?;

    let sources = RasterSource::open(&path)?;
    let [source] = sources.as_slice() else {
        panic!("expected one ASCII grid band")
    };
    assert_eq!(source.metadata().source_format, LayerSourceType::ArcAscii);
    let tile = source.numeric_tile(Tile::for_coordinate(geo::Coordinate::latlon(-1., 1.), source.metadata().max_zoom), 1)?;
    assert!(tile.is_some_and(|tile| tile.values.iter().any(|value| value.is_finite())));
    Ok(())
}

#[test]
fn grouped_coordinate_grids_use_declared_epsg_and_preserve_pixel_locations() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("copenhagen.nc");
    super::test_support::write_netcdf_coordinate_grids(&path, Some(32633))?;
    let original = std::fs::read(&path)?;
    let sources = RasterSource::open_with_epsg(&path, Some(4326))?;
    assert_eq!(sources.len(), 3, "Coordinate arrays must not appear as data layers");
    for source in &sources {
        assert_eq!(source.metadata().epsg, Some(geo::crs::Epsg::new(32633)));
        assert!(source.range().0.is_finite() && source.range().1.is_finite());
    }
    let source = &sources[0];
    assert!(source.metadata().name.contains("/Surface/T2M"));
    let mut dataset = raster(&source.metadata().path)?;
    assert!(dataset.geotransform_present());
    for row in 0..3 {
        for column in 0..4 {
            let x = 339699.0 + column as f64 * 200.0;
            let y = 6166080.0 + row as f64 * 200.0;
            assert_eq!(value_at_projected_coordinate(&mut dataset, 1, x, y)?, (10 + row * 4 + column) as f32);
        }
    }
    let [west, south, east, north] = source.metadata().bounds;
    assert!((12.0..13.0).contains(&west) && (55.0..56.0).contains(&south));
    assert!(west < east && south < north);
    assert_tile_contains_band_values(source)?;
    assert_eq!(std::fs::read(&path)?, original, "Opening must not modify the source file");
    Ok(())
}

fn value_at_projected_coordinate(dataset: &mut LazyRaster, band: usize, x: f64, y: f64) -> Result<f32> {
    let [left, dx, _, top, _, dy] = dataset.geo_transform();
    let origin = (((x - left) / dx).floor() as usize, ((y - top) / dy).floor() as usize);
    Ok(test_support::values(dataset, band, origin, (1, 1))?[0])
}

#[test]
fn cf_geolocation_discovered_by_terrio_needs_no_named_xy_fallback() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("cf.nc");
    coordinate_grids(&path, Some(32633), GridCase::Cf)?;
    let dataset = terrio::multidim::open(path_str(&path)?)?;
    let variable = dataset.array("/Surface/T2M")?;
    let raw = LazyRaster::open(&format!("NETCDF:\"{}\":/Surface/T2M", path.display()))?;
    assert!(!raw.geotransform_present());
    assert!(raw.header().geolocation.is_some());
    let grid = netcdf::Grid {
        dataset: &dataset,
        path: &path,
        options: &TileProviderOptions::default(),
        epsg: None,
    };
    let layers = grid.layers(&variable, &directory.path().join("cf.vrt"))?;
    assert_eq!(layers.len(), 1);
    let mut warped = raster(&layers[0].path)?;
    assert_projected_grid_values(&mut warped, [12.0; 3], [55.0, 56.0, 57.0], 1.0)
}

#[test]
fn grouped_coordinate_grids_with_non_affine_eastings_preserve_pixel_locations() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("curved.nc");
    coordinate_grids(&path, Some(32633), GridCase::Curved)?;
    let sources = RasterSource::open(&path)?;
    let source = sources
        .iter()
        .find(|source| source.metadata().name.contains("/Surface/T2M"))
        .context("Missing T2M layer")?;
    let mut dataset = raster(&source.metadata().path)?;
    assert_projected_grid_values(&mut dataset, [339699.0, 339739.0, 339699.0], [6166080.0, 6166280.0, 6166480.0], 200.0)?;
    Ok(())
}

#[test]
fn grouped_coordinate_grids_with_descending_northings_preserve_pixel_locations() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("descending.nc");
    coordinate_grids(&path, Some(32633), GridCase::Descending)?;
    let sources = RasterSource::open(&path)?;
    let source = sources
        .iter()
        .find(|source| source.metadata().name.contains("/Surface/T2M"))
        .context("Missing T2M layer")?;
    let mut dataset = raster(&source.metadata().path)?;
    assert_projected_grid_values(&mut dataset, [339699.0; 3], [6166480.0, 6166280.0, 6166080.0], 200.0)?;
    Ok(())
}

#[test]
fn grouped_coordinate_grids_with_mismatched_shapes_report_georeferencing_not_missing_projection() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("mismatched.nc");
    coordinate_grids(&path, Some(32633), GridCase::Mismatched)?;
    let error = RasterSource::open(&path).err().context("Mismatched coordinate dimensions should be rejected")?;
    assert!(
        !error.is::<MissingProjection>(),
        "A declared EPSG must not hide a coordinate shape error: {error:#}"
    );
    let message = format!("{error:#}");
    assert!(message.contains("No georeferenced 2D grids"), "Unexpected error: {message}");
    assert!(
        message.contains("spatial axes"),
        "The coordinate shape failure should remain actionable: {message}"
    );
    Ok(())
}

#[test]
fn geolocation_warp_preserves_raw_samples_scale_offset_and_nodata() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("scaled.nc");
    coordinate_grids(&path, Some(32633), GridCase::Scaled)?;
    let sources = RasterSource::open(&path)?;
    let source = sources
        .iter()
        .find(|source| source.metadata().name.contains("/Surface/T2M"))
        .context("Missing T2M layer")?;
    assert!(source.unscaling_enabled());
    assert_eq!(source.range(), (-2.0, 3.0));
    let mut dataset = raster(&source.metadata().path)?;
    let band = &dataset.band_metadata()[0];
    assert_eq!(band.scale, Some(0.5));
    assert_eq!(band.offset, Some(-7.));
    assert_eq!(dataset.band_nodata(1), Some(21.));
    assert_eq!(value_at_projected_coordinate(&mut dataset, 1, 339699., 6166080.)?, 10.);
    assert_eq!(value_at_projected_coordinate(&mut dataset, 1, 340299.0, 6166480.0)?, 21.0);
    Ok(())
}

#[test]
fn grouped_coordinate_grids_restyled_sources_retain_temporary_geolocation_raster() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("restyled.nc");
    super::test_support::write_netcdf_coordinate_grids(&path, Some(32633))?;
    let sources = RasterSource::open(&path)?;
    let source = sources
        .iter()
        .find(|source| source.metadata().name.contains("/Surface/T2M"))
        .context("Missing T2M layer")?;
    let restyled = source.restyled(ColorMapPreset::Gray, (10.0, 21.0))?;
    let raster_path = restyled.metadata().path.clone();
    drop(sources);
    let mut dataset = raster(&raster_path)?;
    assert_projected_grid_values(&mut dataset, [339699.0; 3], [6166080.0, 6166280.0, 6166480.0], 200.0)?;
    assert_tile_contains_band_values(&restyled)?;
    drop(dataset);
    drop(restyled);
    assert!(!raster_path.exists(), "Temporary rasters must be released with the last source snapshot");
    Ok(())
}

fn assert_projected_grid_values(dataset: &mut LazyRaster, eastings: [f64; 3], northings: [f64; 3], step: f64) -> Result<()> {
    for (row, (x, y)) in eastings.into_iter().zip(northings).enumerate() {
        for column in 0..4 {
            assert_eq!(
                value_at_projected_coordinate(dataset, 1, x + column as f64 * step, y)?,
                (10 + row * 4 + column) as f32,
                "Wrong raw value at source row {row}, column {column}"
            );
        }
    }
    Ok(())
}

#[test]
fn grouped_coordinate_grids_without_crs_request_projection_and_accept_supplied_epsg() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("copenhagen.nc");
    super::test_support::write_netcdf_coordinate_grids(&path, None)?;
    let error = RasterSource::open(&path).err().context("Expected a projection request")?;
    assert!(error.is::<MissingProjection>(), "Unexpected error: {error:#}");
    let sources = RasterSource::open_with_epsg(&path, Some(32633))?;
    assert_eq!(sources.len(), 3);
    assert_tile_contains_band_values(&sources[0])?;
    Ok(())
}

#[test]
fn supplied_epsg_3035_uses_easting_northing_order_for_plain_rasters() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("lisbon.tif");
    let mut dataset = test_support::test_dataset(0, 1)?;
    dataset.set_geo_transform([2_635_554., 300., 0., 1_997_575., 0., -300.]);
    test_support::save(&path, &dataset)?;
    let source = RasterSource::open_with_epsg(&path, Some(3035))?.remove(0);
    let [west, south, _, _] = source.metadata().bounds;
    assert_tile_contains_band_values(&source)?;
    assert!((-10.0..-8.0).contains(&west) && (38.0..40.0).contains(&south));
    Ok(())
}

#[test]
fn projected_netcdf_time_series_retains_all_bands_and_cached_or_sampled_ranges() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("lisbon-series.nc");
    write_netcdf_series(&path, 128)?;
    assert!(
        RasterSource::open(&path)
            .err()
            .context("Expected missing projection")?
            .is::<MissingProjection>()
    );
    let sources = RasterSource::open_with_epsg(&path, Some(3035))?;
    assert_eq!(sources.len(), 128);
    assert_eq!(sources.iter().map(|source| source.metadata().id).collect::<HashSet<_>>().len(), sources.len());
    assert!(crate::raster_playback::PlaybackRequest::for_dataset(&sources).is_some());
    assert!(sources[0].metadata().name.contains("time=0"));
    assert!(sources[127].metadata().name.contains("time=127"));
    assert_eq!(sources[0].range(), (1.0, 1.5));
    assert_eq!(sources[127].range(), (128.0, 128.5));
    assert_eq!(sources[63].range(), (64.0, 64.5), "Cached per-band statistics must remain independent");
    assert_eq!(sources[64].range(), (1.0, 128.5), "Unscanned frames use the sampled time-series range");
    assert!(raster(&path)?.crs().is_unknown(), "The source CRS must not be written to the file");
    Ok(())
}

#[test]
fn projected_netcdf_time_series_reads_both_endpoint_tiles_in_the_shared_geographic_extent() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("lisbon-series.nc");
    write_netcdf_series(&path, 128)?;
    let sources = RasterSource::open_with_epsg(&path, Some(3035))?;
    for source in [&sources[0], &sources[127]] {
        let metadata = source.metadata();
        assert_eq!(metadata.epsg, Some(geo::crs::Epsg::new(3035)));
        assert_eq!(metadata.bounds, sources[0].metadata().bounds);
        assert_eq!(metadata.path, sources[0].metadata().path);
        assert_tile_contains_band_values(source)?;
    }
    Ok(())
}

fn assert_tile_contains_band_values(source: &RasterSource) -> Result<()> {
    let metadata = source.metadata();
    let [west, south, east, north] = metadata.bounds;
    let coordinate = geo::Coordinate::latlon((south + north) / 2.0, (west + east) / 2.0);
    let tile = Tile::for_coordinate(coordinate, metadata.max_zoom);
    let data = source.numeric_tile(tile, 1)?.context("Missing raster tile")?;
    assert!(data.values.iter().any(|value| (source.range().0..=source.range().1).contains(value)));
    Ok(())
}

fn write_netcdf_series(path: &Path, bands: usize) -> Result<()> {
    test_support::series(path, bands)?;
    let cached = bands / 2;
    std::fs::write(
        path.with_extension("nc.aux.xml"),
        format!(
            "<PAMDataset><PAMRasterBand band=\"{cached}\"><Metadata>\
             <MDI key=\"STATISTICS_MINIMUM\">{cached}</MDI><MDI key=\"STATISTICS_MAXIMUM\">{cached}.5</MDI>\
             <MDI key=\"STATISTICS_MEAN\">{cached}.25</MDI><MDI key=\"STATISTICS_STDDEV\">0.25</MDI>\
             </Metadata></PAMRasterBand></PAMDataset>"
        ),
    )?;
    Ok(())
}
