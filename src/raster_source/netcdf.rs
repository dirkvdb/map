use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use terrio::multidim::{self, Array as Variable, Dataset, Dimension};
use terrio::ops::{
    geolocation::GeolocationTransformer,
    vrt::VirtualRaster,
    warp::{WarpOptions, warp_lazy},
};
use terrio::{BandMetadata, Geolocation, LazyRaster, crs::SpatialRef};
use tiler::{LayerMetadata, LayerSourceType, TileProvider, WarpingTileProvider, tileproviderfactory::TileProviderOptions};

use super::{MissingProjection, RasterMetadata, path_str, restore_band_metadata, write_vrt};

pub(super) fn metadata(path: &Path, options: &TileProviderOptions, epsg: Option<u32>) -> Result<RasterMetadata> {
    let absolute = path.canonicalize()?;
    let dataset = multidim::open(path_str(&absolute)?)?;
    let directory = Arc::new(tempfile::tempdir()?);
    let arrays = dataset.root.arrays_recursive();
    let auxiliary = auxiliary_references(&arrays);
    let candidates: Vec<_> = arrays.into_iter().filter(|variable| !is_auxiliary(variable, &auxiliary)).collect();
    let grid = Grid {
        dataset: &dataset,
        path: &absolute,
        epsg,
        options,
    };
    let mut layers = grid.collect_layers(&candidates, directory.path())?;
    // Top-level PAM band numbers are unambiguous only for a single data variable.
    if candidates.len() == 1 {
        restore_cached_ranges(&mut layers, path_str(&absolute)?);
    }
    Ok(RasterMetadata {
        layers,
        source_files: Some(directory),
    })
}

fn auxiliary_references(arrays: &[&Variable]) -> HashSet<String> {
    let mut auxiliary = HashSet::new();
    for array in arrays {
        for key in ["coordinates", "bounds", "climatology", "grid_mapping"] {
            if let Some(value) = array.info.attributes[key].as_str() {
                auxiliary.extend(value.split_whitespace().map(|name| reference(&array.info.path, name.trim_end_matches(':'))));
            }
        }
    }
    auxiliary
}

pub(super) fn reference(variable: &str, name: &str) -> String {
    if !name.starts_with('/')
        && let Some((group, _)) = variable.rsplit_once('/')
    {
        format!("{group}/{name}").trim_start_matches('/').to_owned()
    } else {
        name.trim_start_matches('/').to_owned()
    }
}

fn is_auxiliary(variable: &Variable, auxiliary: &HashSet<String>) -> bool {
    let info = &variable.info;
    let attrs = &info.attributes;
    let name = info.name.to_ascii_lowercase();
    let units = attrs["units"].as_str().unwrap_or_default().to_ascii_lowercase();
    info.dimensions.len() < 2
        || auxiliary.contains(info.path.trim_start_matches('/'))
        || matches!(attrs["axis"].as_str(), Some("X" | "Y" | "Z" | "T"))
        || matches!(
            attrs["standard_name"].as_str(),
            Some("latitude" | "longitude" | "projection_x_coordinate" | "projection_y_coordinate" | "time")
        )
        || matches!(
            (name.as_str(), units.as_str()),
            ("x" | "y", "m" | "meter" | "meters") | ("lat" | "lon", "degrees" | "degrees_north" | "degrees_east")
        )
}

pub(super) struct Grid<'a> {
    pub dataset: &'a Dataset,
    pub path: &'a Path,
    pub epsg: Option<u32>,
    pub options: &'a TileProviderOptions,
}

fn variable_name(variable: &Variable) -> &str {
    if variable.info.path.matches('/').count() > 1 {
        &variable.info.path
    } else {
        &variable.info.name
    }
}

impl Grid<'_> {
    fn collect_layers(&self, variables: &[&Variable], directory: &Path) -> Result<Vec<LayerMetadata>> {
        let mut layers = Vec::new();
        let mut errors = Vec::new();
        for (index, variable) in variables.iter().enumerate() {
            let output = directory.join(format!("grid-{index}.vrt"));
            match self.layers(variable, &output) {
                Ok(bands) => layers.extend(bands),
                Err(error) if error.is::<MissingProjection>() => return Err(error),
                Err(error) => {
                    let message = format!("{}: {error:#}", variable.info.path);
                    log::warn!("Skipping NetCDF variable {message}");
                    errors.push(message);
                }
            }
        }
        ensure!(
            !layers.is_empty(),
            "No georeferenced 2D grids found in {}: {}",
            self.path.display(),
            errors.join("; ")
        );
        Ok(layers)
    }

    fn selector(&self, variable: &Variable) -> String {
        format!("NETCDF:\"{}\":{}", self.path.display(), variable_name(variable))
    }

    pub(super) fn layers(&self, variable: &Variable, output: &Path) -> Result<Vec<LayerMetadata>> {
        let source = self.selector(variable);
        let mut raster = LazyRaster::open(&source)?;
        ensure!(!raster.is_complex(), "Complex NetCDF raster bands are not supported");
        let band_info = netcdf_band_metadata(variable, &raster);
        let output = self.prepare_grid(variable, &source, &mut raster, output, &band_info)?;
        let mut layers = WarpingTileProvider::new(&output, self.options)?.layers();
        restore_band_metadata(&mut layers, &band_info);
        self.label(variable, &mut layers)?;
        Ok(layers)
    }

    fn prepare_grid(&self, variable: &Variable, source: &str, raster: &mut LazyRaster, output: &Path, band_info: &[BandMetadata]) -> Result<PathBuf> {
        if raster.geotransform_present() {
            write_vrt(source, raster, output, &self.crs(raster)?, raster.geo_transform(), band_info)?;
            return Ok(output.to_owned());
        }
        if let Some(attribute) = variable.info.attributes["GeoTransform"].as_str() {
            self.explicit_grid(variable, raster, output, explicit_transform(attribute)?, band_info)?;
            return Ok(output.to_owned());
        }
        let location = match raster.header().geolocation {
            Some(location) => location,
            None => self.location(variable, raster)?,
        };
        let path = output.with_extension("tif");
        warp_grid(raster, location, &path, band_info)?;
        Ok(path)
    }

    fn crs(&self, raster: &LazyRaster) -> Result<SpatialRef> {
        if !raster.crs().is_unknown() {
            return Ok(raster.crs());
        }
        let attrs = &self.dataset.root.attributes;
        if let Some(crs) = attrs["crs"].as_str() {
            return Ok(SpatialRef::parse(crs)?);
        }
        let code = attrs["EPSG"]
            .as_u64()
            .and_then(|code| code.try_into().ok())
            .or_else(|| attrs["EPSG"].as_str()?.trim().parse().ok())
            .or(self.epsg)
            .context(MissingProjection)?;
        Ok(SpatialRef::from_epsg(code)?)
    }

    fn explicit_grid(&self, variable: &Variable, raster: &LazyRaster, output: &Path, gt: [f64; 6], band_info: &[BandMetadata]) -> Result<()> {
        let crs = self.crs(raster)?;
        let source = self.selector(variable);
        // Without recognized CF axes Terrio reads bottom-up. An ascending Y axis
        // already agrees with that row reversal; otherwise restore stored order.
        if raster.height() == 1 || self.ascending_y(variable)? {
            return write_vrt(&source, raster, output, &crs, gt, band_info);
        }
        let [x, a, b, y, d, e] = gt;
        let rows = raster.height() as f64;
        let options = WarpOptions {
            src_srs: Some(crs.clone()),
            dst_srs: Some(crs.clone()),
            src_transform: Some([x + rows * b, a, -b, y + rows * e, d, -e]),
            dst_transform: Some(gt),
            size: Some((raster.width(), raster.height())),
            ..Default::default()
        };
        let rows = output.with_extension("rows.vrt");
        std::fs::write(&rows, VirtualRaster::warped(&source, &options)?.to_xml())?;
        // The warped VRT serializer only writes nodata; wrap it to retain CF packing.
        let rows = path_str(&rows)?;
        write_vrt(rows, &LazyRaster::open(rows)?, output, &crs, gt, band_info)
    }

    fn ascending_y(&self, variable: &Variable) -> Result<bool> {
        let y = &dimensions(variable).0[0];
        let Ok(axis) = self.dataset.array(&y.path) else {
            return Ok(false);
        };
        if axis.shape() != [y.size] || y.size < 2 {
            return Ok(false);
        }
        let values = axis.read()?.data()?;
        Ok(values.get_f64(0) < values.get_f64(y.size - 1))
    }

    fn location(&self, variable: &Variable, raster: &LazyRaster) -> Result<Geolocation> {
        let arrays = self.dataset.root.arrays_recursive();
        let x = unique_axis(&arrays, "x")?;
        let y = unique_axis(&arrays, "y")?;
        ensure!(
            x.info.path.rsplit_once('/').map(|p| p.0) == y.info.path.rsplit_once('/').map(|p| p.0),
            "NetCDF X and Y coordinates must belong to the same group"
        );
        let (dims, _) = dimensions(variable);
        for axis in [x, y] {
            ensure!(
                axis.info.dimensions.iter().map(|dim| &dim.path).eq(dims.iter().map(|dim| &dim.path)),
                "Coordinate dimensions must match spatial axes"
            );
        }
        Ok(Geolocation {
            srs: self.crs(raster)?.to_wkt().context("No coordinate WKT")?,
            x_dataset: self.selector(x),
            y_dataset: self.selector(y),
            x_band: 1,
            y_band: 1,
            pixel_offset: 0.,
            line_offset: 0.,
            pixel_step: 1.,
            line_step: 1.,
            pixel_center: true,
        })
    }

    fn label(&self, variable: &Variable, layers: &mut [LayerMetadata]) -> Result<()> {
        let name = self.path.file_stem().unwrap_or_default().to_string_lossy();
        let mut axes = Vec::new();
        for dim in dimensions(variable).1 {
            let values = self
                .dataset
                .array(&dim.path)
                .ok()
                .filter(|axis| axis.shape() == [dim.size])
                .map(|axis| axis.read()?.data())
                .transpose()?;
            axes.push((dim, values));
        }
        for layer in layers {
            let band = layer.band_nr.context("Missing NetCDF band")?;
            let mut index = band - 1;
            let mut labels = Vec::new();
            for (dim, values) in axes.iter().rev() {
                let slot = index % dim.size;
                index /= dim.size;
                let value = values.as_ref().map_or(slot as f64, |v| v.get_f64(slot));
                labels.push(format!("{}={value}", dim.name));
            }
            labels.sort();
            layer.name = format!("{name} - {}", variable_name(variable));
            if !labels.is_empty() {
                layer.name.push_str(&format!(" [{}]", labels.join(", ")));
            }
            layer.source_format = LayerSourceType::Netcdf;
        }
        Ok(())
    }
}

// Match the raster driver's layout for both leading time/level dimensions
// and NetCDF imagery with one trailing band dimension.
fn dimensions(variable: &Variable) -> (&[Dimension], &[Dimension]) {
    let dims = variable.info.dimensions.as_slice();
    if let [_, _, band] = dims
        && matches!(band.name.as_str(), "band" | "bands")
    {
        (&dims[..2], &dims[2..])
    } else {
        let (bands, spatial) = dims.split_at(dims.len() - 2);
        (spatial, bands)
    }
}

fn netcdf_band_metadata(variable: &Variable, raster: &LazyRaster) -> Vec<BandMetadata> {
    let attrs = &variable.info.attributes;
    let (scale, offset) = (attrs["scale_factor"].as_f64(), attrs["add_offset"].as_f64());
    (0..raster.band_count())
        .map(|index| {
            let mut info = raster.band_metadata().get(index).cloned().unwrap_or_default();
            // The native NetCDF reader doesn't always expose packing as BandMetadata.
            info.scale = info.scale.or(scale);
            info.offset = info.offset.or(offset);
            info
        })
        .collect()
}

fn restore_cached_ranges(layers: &mut [LayerMetadata], source: &str) {
    let Ok(pam) = std::fs::read_to_string(format!("{source}.aux.xml")) else {
        return;
    };
    for block in pam.split("<PAMRasterBand band=\"").skip(1) {
        if let Some((band, range)) = cached_pam_range(block)
            && let Some(layer) = layers.get_mut(band - 1).filter(|layer| layer.band_nr == Some(band))
        {
            (layer.min_value, layer.max_value) = range;
        }
    }
}

fn cached_pam_range(block: &str) -> Option<(usize, (f32, f32))> {
    let (band, xml) = block.split_once('"')?;
    let band = band.parse::<usize>().ok().filter(|&band| band > 0)?;
    let (xml, _) = xml.split_once("</PAMRasterBand>")?;
    let item = |key: &str| -> Option<f32> { xml.split_once(&format!("<MDI key=\"{key}\">"))?.1.split_once('<')?.0.trim().parse().ok() };
    Some((band, (item("STATISTICS_MINIMUM")?, item("STATISTICS_MAXIMUM")?)))
}

fn unique_axis<'a>(arrays: &[&'a Variable], name: &str) -> Result<&'a Variable> {
    let mut matches = arrays
        .iter()
        .copied()
        .filter(|a| a.info.name.eq_ignore_ascii_case(name) && a.info.dimensions.len() == 2);
    let axis = matches.next().with_context(|| format!("Missing {name} coordinate grid"))?;
    ensure!(matches.next().is_none(), "Ambiguous {name} coordinate grid");
    Ok(axis)
}

fn explicit_transform(attribute: &str) -> Result<[f64; 6]> {
    let values = attribute
        .split_whitespace()
        .map(str::parse::<f64>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let gt: [f64; 6] = values.try_into().map_err(|_| anyhow::anyhow!("GeoTransform must contain six numbers"))?;
    ensure!(
        gt.iter().all(|v| v.is_finite()) && gt[1] * gt[5] != gt[2] * gt[4],
        "GeoTransform must be finite and invertible"
    );
    Ok(gt)
}

fn warp_grid(raster: &mut LazyRaster, location: Geolocation, output: &Path, band_info: &[BandMetadata]) -> Result<()> {
    // Terrio cannot serialize a geolocation transformer into a warped VRT.
    // Only these non-affine grids need a temporary, materialized GeoTIFF.
    let crs = SpatialRef::parse(&location.srs)?;
    let transformer = GeolocationTransformer::open(&location, raster.width(), raster.height())?;
    let options = WarpOptions {
        geolocation: Some(transformer),
        src_srs: Some(crs.clone()),
        dst_srs: Some(crs),
        error_threshold: 0.,
        ..Default::default()
    };
    let mut warped = warp_lazy(raster, &options)?;
    warped.band_metadata = band_info.to_vec();
    terrio::write_raster_dataset(&warped, path_str(output)?, &Default::default())?;
    Ok(())
}
