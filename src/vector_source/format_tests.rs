use super::*;

use terrio::{FieldDef, FieldType, FieldValue, Geometry, GeometryType};

struct ProjectedPoint {
    projected: [f64; 2],
    longitude_latitude: [f64; 2],
    name: &'static str,
    count: i64,
    ratio: f64,
}

// Fixed coordinates keep the expected result independent of Terrio's transform API.
const MERCATOR_POINTS: [ProjectedPoint; 2] = [
    ProjectedPoint {
        projected: [445277.96317309426, 6621293.722740169],
        longitude_latitude: [4.0, 51.0],
        name: "café 東京",
        count: 9_007_199_254_740_993,
        ratio: 1.25,
    },
    ProjectedPoint {
        projected: [-445277.96317309426, -6621293.722740169],
        longitude_latitude: [-4.0, -51.0],
        name: "München — rivière",
        count: -1_234_567_890_123,
        ratio: -2.5,
    },
];

const UTM_POINTS: [ProjectedPoint; 1] = [ProjectedPoint {
    projected: [500_000.0, 0.0],
    longitude_latitude: [3.0, 0.0],
    name: "別の層",
    count: 4_294_967_297,
    ratio: 0.125,
}];

fn projected_points(name: &str, epsg: u32, points: &[ProjectedPoint]) -> Result<Layer> {
    let mut layer = Layer::new(name).with_epsg(epsg).with_geom_type(GeometryType::Point);
    for (name, ty, width, precision) in [
        ("name", FieldType::Text, 80, 0),
        ("count", FieldType::Integer, 18, 0),
        ("ratio", FieldType::Float, 18, 6),
        ("missing", FieldType::Float, 18, 6),
    ] {
        let mut field = FieldDef::new(name, ty);
        field.width = width;
        field.precision = precision;
        layer.add_field(field);
    }
    for point in points {
        let [x, y] = point.projected;
        layer.add_feature(
            Some(Geometry::point(x, y)),
            &[
                ("name", FieldValue::Text(point.name.into())),
                ("count", FieldValue::Integer(point.count)),
                ("ratio", FieldValue::Float(point.ratio)),
                ("missing", FieldValue::Null),
            ],
        )?;
    }
    Ok(layer)
}

fn assert_coordinate(actual: f64, expected: f64, context: &str) {
    assert!((actual - expected).abs() < 1e-8, "{context}: expected {expected}, got {actual}");
}

fn assert_projected_points(source: &VectorSource, points: &[ProjectedPoint]) {
    let exported = source.source_json();
    assert_eq!(exported["type"], "geojson");
    assert_eq!(exported["data"]["type"], "FeatureCollection");
    let features = exported["data"]["features"].as_array().expect("Expected GeoJSON features");
    assert_eq!(features.len(), points.len(), "Feature count for {}", source.name());

    let mut expected_bounds = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for point in points {
        let feature = features
            .iter()
            .find(|feature| feature["properties"]["name"] == point.name)
            .unwrap_or_else(|| panic!("Missing feature {:?} in {}", point.name, source.name()));
        assert_eq!(feature["type"], "Feature");
        assert_eq!(feature["geometry"]["type"], "Point");
        let coordinates = feature["geometry"]["coordinates"].as_array().expect("Expected point coordinates");
        assert_eq!(coordinates.len(), 2);
        for (actual, expected) in coordinates.iter().zip(point.longitude_latitude) {
            assert_coordinate(actual.as_f64().expect("Expected numeric coordinate"), expected, point.name);
        }
        let properties = feature["properties"].as_object().expect("Expected feature properties");
        // Indexing a Value returns null for absent keys, which would hide field loss.
        assert_eq!(properties.get("missing"), Some(&Value::Null), "Null field for {:?}", point.name);
        assert_eq!(
            feature["properties"],
            json!({"name": point.name, "count": point.count, "ratio": point.ratio, "missing": null}),
            "Attributes for {:?}",
            point.name
        );
        assert_eq!(properties["count"].as_i64(), Some(point.count));
        let [longitude, latitude] = point.longitude_latitude;
        expected_bounds[0] = expected_bounds[0].min(longitude);
        expected_bounds[1] = expected_bounds[1].min(latitude);
        expected_bounds[2] = expected_bounds[2].max(longitude);
        expected_bounds[3] = expected_bounds[3].max(latitude);
    }
    for (actual, expected) in source.bounds().into_iter().zip(expected_bounds) {
        assert_coordinate(actual, expected, source.name());
    }
}

fn assert_projected_layers(sources: &[Arc<VectorSource>]) {
    assert_eq!(sources.len(), 2);
    for (name, points) in [("mercator", MERCATOR_POINTS.as_slice()), ("utm", UTM_POINTS.as_slice())] {
        let source = sources
            .iter()
            .find(|source| source.name() == name)
            .unwrap_or_else(|| panic!("Missing layer {name:?}"));
        assert_projected_points(source, points);
    }
    assert_ne!(sources[0].id(), sources[1].id());
}

#[test]
fn open_projected_geopackage_preserves_every_layer_and_typed_attributes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("projected.gpkg");
    write_layers(
        &path,
        &[
            projected_points("mercator", 3857, &MERCATOR_POINTS)?,
            projected_points("utm", 32631, &UTM_POINTS)?,
        ],
    )?;

    let sources = VectorSource::open(&path)?.context("Expected projected GeoPackage layers")?;
    assert_projected_layers(&sources);
    Ok(())
}

#[test]
fn open_geocentric_geopackage_uses_all_three_ordinates_for_projection() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("geocentric.gpkg");
    let mut layer = Layer::new("geocentric").with_epsg(4978).with_geom_type(GeometryType::Point);
    // WGS84 XYZ for 45°N, 0°E at sea level. Treating Z as zero yields 0°N.
    let geometry = Geometry::from_wkt("POINT Z (4517590.878848932 0 4487348.408865919)")?;
    layer.add_feature(Some(geometry), &[])?;
    write_layers(&path, &[layer])?;

    let sources = VectorSource::open(&path)?.context("Expected a geocentric GeoPackage")?;
    let [west, south, east, north] = sources[0].bounds();
    assert_coordinate(west, 0.0, "west");
    assert_coordinate(east, 0.0, "east");
    assert_coordinate(south, 45.0, "south");
    assert_coordinate(north, 45.0, "north");
    Ok(())
}

#[test]
fn open_projected_shapefile_reprojects_and_preserves_utf8_and_typed_attributes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("mercator.shp");
    write_layers(&path, &[projected_points("mercator", 3857, &MERCATOR_POINTS)?])?;

    let sources = VectorSource::open(&path)?.context("Expected a projected shapefile")?;
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].name(), "mercator");
    assert_projected_points(&sources[0], &MERCATOR_POINTS);
    Ok(())
}

#[test]
fn gridded_netcdf_with_a_time_axis_is_left_to_the_raster_reader() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("time.nc");
    crate::raster_source::test_support::write_netcdf(&path, true, false)?;
    assert!(VectorSource::open(&path)?.is_none());
    Ok(())
}

#[test]
fn open_shapefile_directory_preserves_every_layer_with_its_own_projection() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("shapefiles");
    std::fs::create_dir(&path)?;
    write_layers(&path.join("mercator.shp"), &[projected_points("mercator", 3857, &MERCATOR_POINTS)?])?;
    write_layers(&path.join("utm.shp"), &[projected_points("utm", 32631, &UTM_POINTS)?])?;

    let sources = VectorSource::open(&path)?.context("Expected layers from a shapefile directory")?;
    assert_projected_layers(&sources);
    Ok(())
}
