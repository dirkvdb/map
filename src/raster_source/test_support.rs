use super::*;
use terrio::{
    DataType, Raster, RasterConfig, RasterDataset, RasterWriteOptions,
    multidim::{Array as Variable, ArrayInfo, Dataset, Dimension, Group},
    raster::{CrsInfo, RasterData},
};

pub(super) fn raster(path: &Path) -> Result<LazyRaster> {
    Ok(LazyRaster::open(path_str(path)?)?)
}

pub(super) fn values(dataset: &mut LazyRaster, band: usize, origin: (usize, usize), size: (usize, usize)) -> Result<Vec<f32>> {
    let window = terrio::Window::new(origin.0, origin.1, size.0, size.1);
    let data = dataset.read_window(
        window,
        &terrio::WindowOptions {
            bands: vec![band],
            overview: None,
        },
    )?;
    Ok(data.raster.data.iter_f64().map(|v| v as f32).collect())
}

fn samples(band: usize) -> Vec<f32> {
    (0..4096)
        .map(|ix| if ix % 64 < 8 { -9999. } else { (ix % 64 + ix / 64 + band * 10) as f32 })
        .collect()
}

pub(crate) fn test_dataset(epsg: u32, bands: usize) -> Result<RasterDataset> {
    let extent = if matches!(epsg, 0 | 4326) { 10. } else { 1_000_000. };
    let config = RasterConfig {
        cols: 64,
        rows: 64,
        bands,
        x_min: -extent,
        y_min: -extent,
        cell_size: extent / 32.,
        nodata: -9999.,
        data_type: DataType::F32,
        crs: if epsg == 0 { CrsInfo::new() } else { CrsInfo::from_epsg(epsg) },
        ..Default::default()
    };
    let data = RasterData::F32((1..=bands).flat_map(samples).collect());
    Ok(RasterDataset::new(Raster::from_data_native(config, data)?, true))
}

pub(crate) fn save(path: &Path, dataset: &RasterDataset) -> Result<()> {
    let options = RasterWriteOptions {
        driver: Some(terrio::formats::RasterDriver::GTiff),
        ..Default::default()
    };
    Ok(terrio::write_raster_dataset(dataset, path_str(path)?, &options)?)
}

pub fn write_raster(path: &Path, epsg: u32, bands: usize) -> Result<()> {
    save(path, &test_dataset(epsg, bands)?)
}

pub fn write_byte_raster(path: &Path) -> Result<()> {
    let extent = 20_037_508.342_789_244;
    let config = RasterConfig {
        cols: 256,
        rows: 256,
        bands: 1,
        x_min: -extent,
        y_min: -extent,
        cell_size: extent / 128.,
        nodata: 255.,
        data_type: DataType::U8,
        crs: CrsInfo::from_epsg(3857),
        ..Default::default()
    };
    let data = RasterData::U8((0..256 * 256).map(|i| i as u8).collect());
    save(path, &RasterDataset::new(Raster::from_data_native(config, data)?, true))
}

pub fn cog_fixture(bands: usize) -> Result<(tempfile::TempDir, Vec<Arc<RasterSource>>)> {
    let directory = tempfile::tempdir()?;
    let input = directory.path().join("input.tif");
    write_raster(&input, 3857, bands)?;
    let path = directory.path().join("playback.tif");
    write_aligned_cog(&input, &path)?;
    let sources = RasterSource::open(&path)?;
    ensure!(sources.len() == bands, "COG fixture did not preserve band count");
    Ok((directory, sources))
}

pub(super) fn write_aligned_cog(input: &Path, path: &Path) -> Result<()> {
    let dataset = terrio::open_raster(path_str(input)?)?;
    let edge = 20_037_508.342_789_244 / 4.;
    let warp = terrio::ops::warp::WarpOptions {
        extent: Some((-edge, -edge, edge, edge)),
        size: Some((512, 512)),
        ..Default::default()
    };
    let warped = terrio::ops::warp::warp(&[&dataset], &warp)?;
    let options = RasterWriteOptions {
        driver: Some(terrio::formats::RasterDriver::Cog),
        tile_size: Some(256),
        compression: Some("DEFLATE".into()),
        creation_options: vec![("OVERVIEWS".into(), "NONE".into()), ("INTERLEAVE".into(), "BAND".into())],
        metadata: dataset.raster.metadata.clone(),
        ..Default::default()
    };
    terrio::write_raster_dataset(&warped, path_str(path)?, &options)?;
    check_native_cog(path)
}

fn check_native_cog(path: &Path) -> Result<()> {
    // The native reader probes the first 16 KiB even for these tiny fixtures.
    let file = std::fs::OpenOptions::new().write(true).open(path)?;
    file.set_len(file.metadata()?.len().max(16 * 1024))?;
    let metadata = geo::geotiff::GeoTiffMetadata::from_file(path)?;
    geo::cog::WebTilesReader::new(metadata).context("COG fixture is not readable by the native tile reader")?;
    Ok(())
}

fn group(path: &str, dims: &[(&str, usize)]) -> Group {
    let mut group = Group::new(path);
    group.dimensions = dims
        .iter()
        .map(|&(name, size)| Dimension {
            name: name.into(),
            path: format!("{}/{name}", path.trim_end_matches('/')),
            size,
            unlimited: false,
            indexing_variable: None,
        })
        .collect();
    group
}

fn array(path: &str, dims: &[Dimension], attributes: Value, values: Vec<f32>) -> Result<Variable> {
    let info = ArrayInfo {
        name: path.rsplit('/').next().unwrap().into(),
        path: path.into(),
        data_type: DataType::F32,
        dimensions: dims.to_vec(),
        chunks: None,
        attributes,
        coordinates: vec![],
    };
    Ok(Variable::from_bytes(info, values.into_iter().flat_map(f32::to_le_bytes).collect())?)
}

fn save_nc(path: &Path, root: Group) -> Result<()> {
    let dataset = Dataset { driver: "Memory".into(), root };
    Ok(std::fs::write(path, dataset.to_netcdf_bytes()?)?)
}

pub(super) fn unreferenced(path: &Path) -> Result<()> {
    let mut root = group("/", &[("y", 4), ("x", 4)]);
    root.arrays.push(array("/data", &root.dimensions, json!({}), vec![0.; 16])?);
    save_nc(path, root)
}

fn time_axis(root: &mut Group) -> Result<()> {
    let time = &mut root.dimensions[0];
    time.indexing_variable = Some("/time".into());
    root.arrays.push(array(
        "/time",
        std::slice::from_ref(time),
        json!({"units":"hours since 2020-01-01 00:00:00"}),
        (0..time.size).map(|i| i as f32).collect(),
    )?);
    Ok(())
}

pub(super) fn series(path: &Path, bands: usize) -> Result<()> {
    let mut root = group("/", &[("time", bands), ("y", 16), ("x", 16)]);
    time_axis(&mut root)?;
    let data = (1..=bands).flat_map(|band| (0..256).map(move |i| band as f32 + (i % 2) as f32 * 0.5)).collect();
    root.arrays
        .push(array("/LST", &root.dimensions, json!({"GeoTransform":"2635554 300 0 1997575 0 -300"}), data)?);
    save_nc(path, root)
}

pub fn write_multivariable_netcdf(path: &Path, epsg: u32, bands: usize) -> Result<()> {
    let mut root = group("/", &[("y", 64), ("x", 64)]);
    if epsg != 0 {
        root.attributes = json!({"EPSG":epsg});
    }
    let transform = if matches!(epsg, 0 | 4326) {
        "-10 0.3125 0 10 0 -0.3125"
    } else {
        "-1000000 31250 0 1000000 0 -31250"
    };
    for band in 1..=bands {
        root.arrays.push(array(
            &format!("/Band{band}"),
            &root.dimensions,
            json!({"GeoTransform":transform,"_FillValue":-9999.}),
            samples(band),
        )?);
    }
    save_nc(path, root)
}

pub fn write_netcdf(path: &Path, time: bool, explicit: bool) -> Result<()> {
    let mut root = group(
        "/",
        if time {
            &[("time", 2), ("y", 64), ("x", 64)]
        } else {
            &[("y", 64), ("x", 64)]
        },
    );
    root.attributes = json!({"crs":"EPSG:3857"});
    if time {
        time_axis(&mut root)?;
    }
    let attrs = grid_attributes(&mut root, usize::from(time), explicit)?;
    let dims = &root.dimensions[usize::from(time)..];
    let data = |band: usize| (0..4096).map(move |i| band as f32 * 10. + (i / 2048) as f32);
    if time {
        root.arrays.push(array("/WBGT", &root.dimensions, attrs, (1..=2).flat_map(data).collect())?);
    } else {
        for band in 1..=2 {
            root.arrays.push(array(&format!("/Band{band}"), dims, attrs.clone(), data(band).collect())?);
        }
    }
    save_nc(path, root)
}

fn grid_attributes(root: &mut Group, first_spatial: usize, explicit: bool) -> Result<Value> {
    if explicit {
        return Ok(json!({"_FillValue":-9999., "GeoTransform":"-1000000 31250 0 1000000 0 -31250"}));
    }
    cf_coordinates(root, first_spatial)?;
    let wkt = SpatialRef::from_epsg(3857)?.to_wkt().context("Missing CRS WKT")?;
    root.arrays
        .push(array("/web_mercator", &[], json!({"crs_wkt":wkt,"grid_mapping_name":"mercator"}), vec![0.])?);
    Ok(json!({"_FillValue":-9999., "grid_mapping":"web_mercator"}))
}

fn cf_coordinates(root: &mut Group, first_spatial: usize) -> Result<()> {
    for (i, spacing) in [-31_250., 31_250.].into_iter().enumerate() {
        let values = (0..64).map(|n| (n as f32 - 31.5) * spacing).collect();
        let dim = &mut root.dimensions[first_spatial + i];
        dim.indexing_variable = Some(dim.path.clone());
        root.arrays.push(array(
            &dim.path,
            std::slice::from_ref(dim),
            json!({"axis":dim.name.to_uppercase(),"units":"m"}),
            values,
        )?);
    }
    for (name, standard) in [("lat", "latitude"), ("lon", "longitude")] {
        root.arrays.push(array(
            &format!("/{name}"),
            &root.dimensions[first_spatial..],
            json!({"standard_name":standard}),
            vec![0.; 4096],
        )?);
    }
    Ok(())
}

pub(super) fn write_netcdf_native_fixture(path: &Path, grouped: bool, validity: Value, y: Option<[f64; 2]>) -> Result<()> {
    let prefix = if grouped { "/forecast/day" } else { "" };
    let mut grid = group(prefix, &[("time", 2), ("y", 2), ("x", 4)]);
    if let Some(y) = y {
        for (dim, values) in grid.dimensions[1..]
            .iter_mut()
            .zip([y.map(|v| v as f32).to_vec(), vec![-750000., -250000., 250000., 750000.]])
        {
            dim.indexing_variable = Some(dim.path.clone());
            grid.arrays.push(array(&dim.path, std::slice::from_ref(dim), json!({}), values)?);
        }
    }
    let mut attrs = json!({"GeoTransform":"-1000000 500000 0 1000000 0 -1000000","_FillValue":-9999.,"scale_factor":0.5,"add_offset":-7.});
    attrs.as_object_mut().unwrap().extend(validity.as_object().unwrap().clone());
    grid.arrays.push(array(
        &format!("{prefix}/WBGT"),
        &grid.dimensions,
        attrs,
        vec![10., -1., 1000., -9999., 11., 0., 100., 12., 20., -1., 1000., -9999., 21., 0., 100., 22.],
    )?);
    let mut root = if grouped {
        let mut parent = Group::new("/forecast");
        parent.groups.push(grid);
        let mut root = Group::new("/");
        root.groups.push(parent);
        root
    } else {
        grid
    };
    root.attributes = json!({"crs":"EPSG:3857"});
    save_nc(path, root)
}

#[derive(Default)]
pub(super) enum GridCase {
    #[default]
    Normal,
    Cf,
    Curved,
    Descending,
    Mismatched,
    Scaled,
}

pub fn write_netcdf_coordinate_grids(path: &Path, epsg: Option<u32>) -> Result<()> {
    coordinate_grids(path, epsg, GridCase::Normal)
}

pub(super) fn coordinate_grids(path: &Path, epsg: Option<u32>, case: GridCase) -> Result<()> {
    let mut root = group("/", &[("nz", 2), ("nt", 1), ("nx", 3), ("ny", 4)]);
    if let Some(code) = epsg {
        root.attributes = json!({"EPSG":code});
    }
    let params = coordinate_grid_parameters(&root.dimensions[2..], &case)?;
    let surface = surface_grid(&root.dimensions[1..], &case)?;
    let mut atmosphere = Group::new("/Atmosphere");
    let mut data: Vec<_> = (30..42).map(|i| i as f32).collect();
    data.resize(24, -9999.);
    atmosphere
        .arrays
        .push(array("/Atmosphere/PT", &root.dimensions, json!({"_FillValue":-9999.}), data)?);
    root.groups = vec![params, surface, atmosphere];
    save_nc(path, root)
}

fn coordinate_grid_parameters(dims: &[Dimension], case: &GridCase) -> Result<Group> {
    let mut params = Group::new("/Parameters");
    let mut dims = dims.to_vec();
    if matches!(case, GridCase::Mismatched) {
        dims.reverse();
    }
    let cf = matches!(case, GridCase::Cf);
    let names = if cf {
        [
            ("unused_easting", "m"),
            ("unused_northing", "m"),
            ("LAT", "degrees_north"),
            ("LON", "degrees_east"),
        ]
    } else {
        [("X", "m"), ("Y", "m"), ("LAT", "Degrees"), ("LON", "Degrees")]
    };
    for ((name, units), data) in names.into_iter().zip(coordinate_grid_values(case)) {
        params.arrays.push(array(&format!("/Parameters/{name}"), &dims, json!({"units":units}), data)?);
    }
    Ok(params)
}

fn coordinate_grid_values(case: &GridCase) -> [Vec<f32>; 4] {
    let x = (0..12)
        .map(|i| 339699. + (i % 4) as f32 * 200. + if matches!(case, GridCase::Curved) && i / 4 == 1 { 40. } else { 0. })
        .collect();
    let y = (0..12)
        .map(|i| 6166080. + if matches!(case, GridCase::Descending) { 2 - i / 4 } else { i / 4 } as f32 * 200.)
        .collect();
    let lat = (0..12).map(|i| 55. + (i / 4) as f32).collect();
    let lon = (0..12).map(|i| 12. + (i % 4) as f32).collect();
    [x, y, lat, lon]
}

fn surface_grid(dims: &[Dimension], case: &GridCase) -> Result<Group> {
    let mut surface = Group::new("/Surface");
    let attrs = match case {
        GridCase::Scaled => json!({"scale_factor":0.5,"add_offset":-7.,"_FillValue":21.}),
        GridCase::Cf => json!({"coordinates":"/Parameters/LAT /Parameters/LON"}),
        _ => json!({}),
    };
    surface.arrays.push(array("/Surface/T2M", dims, attrs, (10..22).map(|i| i as f32).collect())?);
    Ok(surface)
}
