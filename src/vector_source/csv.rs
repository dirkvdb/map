use std::path::Path;

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::Value;
use terrio::crs::SpatialRef;
use terrio::{CsvOptions, FieldDef, FieldValue, Geometry, Layer};

const LONGITUDE: &[&str] = &["lon", "long", "longitude"];
const LATITUDE: &[&str] = &["lat", "latitude"];

pub(super) fn open_options() -> CsvOptions {
    CsvOptions {
        x_possible_names: LONGITUDE.iter().map(ToString::to_string).collect(),
        y_possible_names: LATITUDE.iter().map(ToString::to_string).collect(),
        // Identifiers such as 00123 stay text unless the sidecar declares a type.
        autodetect_type: false,
        ..Default::default()
    }
}

fn column(fields: &[FieldDef], aliases: &[&str]) -> Result<usize> {
    let mut matches = fields
        .iter()
        .enumerate()
        .filter(|(_, field)| aliases.iter().any(|alias| field.name.eq_ignore_ascii_case(alias)));
    let (index, _) = matches
        .next()
        .context("CSV requires latitude (lat or latitude) and longitude (lon, long or longitude) columns")?;
    ensure!(matches.next().is_none(), "CSV coordinate columns are ambiguous");
    Ok(index)
}

pub(super) fn prepare(layer: &mut Layer, path: &Path) -> Result<()> {
    let fields = layer.schema.fields();
    let x = column(fields, LONGITUDE)?;
    let y = column(fields, LATITUDE)?;
    ensure!(
        !fields.iter().any(|f| f.name.eq_ignore_ascii_case("wkt")),
        "CSV has conflicting geometry columns"
    );
    let types = field_types(path, fields.len(), x, y)?;
    let crs = projection(path)?;
    crs.apply_to_layer(layer);
    for (i, feature) in layer.features.iter_mut().enumerate() {
        let attrs = &mut feature.attributes;
        let lon = coordinate(&attrs[x], i)?;
        let lat = coordinate(&attrs[y], i)?;
        feature.geometry = Some(Geometry::point(lon, lat));
        attrs[x] = FieldValue::Float(lon);
        attrs[y] = FieldValue::Float(lat);
        for (attr, ty) in attrs.iter_mut().zip(&types) {
            convert(attr, ty).with_context(|| format!("CSV record {} contains an invalid {ty} property", i + 1))?;
        }
    }
    Ok(())
}

fn projection(path: &Path) -> Result<SpatialRef> {
    let projection = path.with_extension("prj");
    let crs = if projection.try_exists()? {
        SpatialRef::parse_literal(&std::fs::read_to_string(projection)?).context("Invalid CSV coordinate reference system")?
    } else {
        SpatialRef::from_epsg(4326)?
    };
    ensure!(!crs.is_unknown(), "Invalid CSV coordinate reference system");
    Ok(crs)
}

fn field_types(path: &Path, count: usize, x: usize, y: usize) -> Result<Vec<String>> {
    let file = path.with_extension("csvt");
    if !file.try_exists()? {
        return Ok(vec![String::new(); count]);
    }
    let text = std::fs::read_to_string(file)?;
    let mut types = Vec::new();
    for (i, field) in text.trim().split(',').enumerate() {
        let ty = declared_type(field);
        ensure!(
            !matches!(ty.as_str(), "wkt" | "coordz") && (ty != "coordx" || i == x) && (ty != "coordy" || i == y),
            "CSV has conflicting geometry columns"
        );
        types.push(ty);
    }
    types.resize(count, String::new());
    Ok(types)
}

fn declared_type(field: &str) -> String {
    let field = field.trim().trim_matches('"').to_ascii_lowercase();
    if field == "integer(boolean)" {
        return "boolean".into();
    }
    // Optional width and precision do not affect the type of the value.
    field.split_once('(').map_or(field.as_str(), |(ty, _)| ty).to_owned()
}

fn coordinate(value: &FieldValue, row: usize) -> Result<f64> {
    let number = match value {
        FieldValue::Text(s) => s.parse::<f64>().ok(),
        _ => None,
    };
    number
        .filter(|v| v.is_finite())
        .with_context(|| format!("CSV record {} has invalid coordinates", row + 1))
}

fn convert(value: &mut FieldValue, ty: &str) -> Result<()> {
    match value {
        FieldValue::Null if ty.is_empty() || ty == "string" => *value = FieldValue::Text(String::new()),
        FieldValue::Text(s) => *value = typed_value(std::mem::take(s), ty)?,
        _ => (),
    }
    Ok(())
}

fn typed_value(s: String, ty: &str) -> Result<FieldValue> {
    Ok(match ty {
        "integer" => FieldValue::Integer(i64::from(s.parse::<i32>()?)),
        "integer64" => FieldValue::Integer(s.parse()?),
        "boolean" => FieldValue::Boolean(parse_boolean(&s)?),
        "real" => {
            let number: f64 = s.parse()?;
            ensure!(number.is_finite(), "Invalid CSV real number");
            FieldValue::Float(number)
        }
        _ => FieldValue::Text(s),
    })
}

fn parse_boolean(value: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => bail!("Invalid CSV boolean"),
    }
}

pub(super) fn validate(features: &[Value]) -> Result<()> {
    for (i, feature) in features.iter().enumerate() {
        let coords = &feature["geometry"]["coordinates"];
        ensure!(
            coords[0].as_f64().is_some_and(|x| (-180.0..=180.0).contains(&x)) && coords[1].as_f64().is_some_and(|y| (-90.0..=90.0).contains(&y)),
            "CSV record {} has invalid coordinates",
            i + 1
        );
    }
    Ok(())
}
