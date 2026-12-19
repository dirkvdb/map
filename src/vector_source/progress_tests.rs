use super::*;

use terrio::{FieldDef, FieldType, FieldValue, Geometry, GeometryType};

fn write_projected_gpkg(path: &Path, names: &[&str]) -> Result<()> {
    let mut layers = Vec::new();
    for &name in names {
        let mut layer = Layer::new(name).with_epsg(3857).with_geom_type(GeometryType::Point);
        layer.add_field(FieldDef::new("ratio", FieldType::Float));
        layer.add_field(FieldDef::new("code", FieldType::Text));
        for index in 0..128 {
            layer.add_feature(
                Some(Geometry::point(445277.96317309426, 6621293.722740169)),
                &[
                    ("ratio", FieldValue::Float(f64::from(index) + 0.125)),
                    ("code", FieldValue::Text("00123".into())),
                ],
            )?;
        }
        layers.push(layer);
    }
    write_layers(path, &layers)
}

#[test]
fn progress_reports_real_conversion_and_stays_monotonic_across_layers() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("projected.gpkg");
    write_projected_gpkg(&path, &["first", "second"])?;
    let mut samples = Vec::new();
    let sources = VectorSource::open_with_progress(&path, &mut |fraction| samples.push(fraction))?.context("Expected vector layers")?;
    assert!(samples.iter().all(|fraction| fraction.is_finite() && (0.0..=1.0).contains(fraction)));
    assert!(samples.windows(2).all(|pair| pair[0] <= pair[1]), "Progress regressed: {samples:?}");
    assert!(
        samples.iter().any(|fraction| *fraction > 0.0 && *fraction < 0.5),
        "Missing first-layer progress: {samples:?}"
    );
    assert!(
        samples.iter().any(|fraction| *fraction > 0.5 && *fraction < 1.0),
        "Missing second-layer progress: {samples:?}"
    );
    assert_eq!(samples.last(), Some(&1.0));
    assert_eq!(sources.len(), 2);
    for source in sources {
        let [west, south, east, north] = source.bounds();
        assert!((west - 4.0).abs() < 1e-9 && (south - 51.0).abs() < 1e-9);
        assert_eq!([west, south], [east, north]);
        assert_eq!(source.numeric_properties()[0].name(), "ratio");
        assert_eq!(source.numeric_properties()[0].range(), (0.125, 127.125));
    }
    Ok(())
}

#[test]
fn load_progress_reports_intermediate_conversion_for_a_single_small_layer() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("single-batch.gpkg");
    write_projected_gpkg(&path, &["points"])?;
    let mut events = Vec::new();
    VectorSource::open_with_load_progress(&path, &mut |event| {
        events.push(event);
    })?
    .context("Expected vector layer")?;

    assert_eq!(events.first(), Some(&VectorLoadProgress::Converting(0.0)));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, VectorLoadProgress::Converting(fraction) if *fraction > 0.0 && *fraction < 1.0)),
        "Missing per-feature conversion callbacks: {events:?}"
    );
    assert_eq!(
        &events[events.len() - 2..],
        &[VectorLoadProgress::Converting(1.0), VectorLoadProgress::Preparing]
    );
    assert_eq!(events.iter().filter(|event| **event == VectorLoadProgress::Preparing).count(), 1);
    Ok(())
}

#[test]
fn load_progress_prepares_each_layer_before_resuming_aggregate_conversion() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("layers.gpkg");
    write_projected_gpkg(&path, &["first", "second"])?;
    let mut events = Vec::new();
    let sources = VectorSource::open_with_load_progress(&path, &mut |event| events.push(event))?.context("Expected vector layers")?;
    let preparation_positions: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(ix, event)| (*event == VectorLoadProgress::Preparing).then_some(ix))
        .collect();
    assert_eq!(sources.len(), 2);
    assert_eq!(preparation_positions.len(), 2, "Expected one preparation phase per layer: {events:?}");
    assert_eq!(events[preparation_positions[0] - 1], VectorLoadProgress::Converting(0.5));
    assert_eq!(events[preparation_positions[0] + 1], VectorLoadProgress::Converting(0.5));
    assert_eq!(events[preparation_positions[1] - 1], VectorLoadProgress::Converting(1.0));
    assert_eq!(events.last(), Some(&VectorLoadProgress::Preparing));
    for (start, end) in [(0, preparation_positions[0]), (preparation_positions[0] + 1, preparation_positions[1])] {
        let fractions: Vec<f64> = events[start..end]
            .iter()
            .map(|event| match event {
                VectorLoadProgress::Converting(fraction) => *fraction,
                VectorLoadProgress::Preparing => panic!("Unexpected preparation inside conversion"),
            })
            .collect();
        assert!(fractions.iter().all(|fraction| fraction.is_finite() && (0.0..=1.0).contains(fraction)));
        assert!(fractions.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(
            fractions
                .iter()
                .any(|fraction| *fraction > fractions[0] && *fraction < *fractions.last().unwrap())
        );
    }
    Ok(())
}

#[test]
fn preparing_precedes_final_coordinate_validation() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("bad.csv");
    std::fs::write(&path, "lon,lat\n4,91\n")?;
    let mut events = Vec::new();
    let error = VectorSource::open_with_load_progress(&path, &mut |event| events.push(event)).unwrap_err();
    assert!(error.to_string().contains("coordinates"));
    assert_eq!(events.last(), Some(&VectorLoadProgress::Preparing));
    Ok(())
}

#[test]
fn load_progress_preserves_normal_output_properties_and_reprojected_crs() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("properties.gpkg");
    write_projected_gpkg(&path, &["points"])?;
    let normal = VectorSource::open(&path)?.context("Expected normal vector source")?;
    let phased = VectorSource::open_with_load_progress(&path, &mut |_| {})?.context("Expected phased vector source")?;
    assert_eq!(normal.len(), phased.len());
    let normal = &normal[0];
    let phased = &phased[0];
    let normal_json: Value = serde_json::from_str(normal.geojson().unwrap())?;
    let phased_json: Value = serde_json::from_str(phased.geojson().unwrap())?;
    assert_eq!(normal_json, phased_json);
    assert_eq!(normal.name(), phased.name());
    assert_eq!(normal.bounds(), phased.bounds());
    assert_eq!(normal.points_or_lines_only(), phased.points_or_lines_only());
    assert_eq!(phased.numeric_properties()[0].name(), "ratio");
    assert_eq!(phased.numeric_properties()[0].range(), (0.125, 127.125));
    assert_eq!(phased_json["features"][0]["properties"], json!({"ratio": 0.125, "code": "00123"}));
    let [west, south, east, north] = phased.bounds();
    assert!((west - 4.0).abs() < 1e-9 && (south - 51.0).abs() < 1e-9);
    assert_eq!([west, south], [east, north]);
    Ok(())
}

#[test]
fn nested_loads_keep_callbacks_independent() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("nested.gpkg");
    write_projected_gpkg(&path, &["points"])?;
    let mut outer = Vec::new();
    let mut inner = Vec::new();
    VectorSource::open_with_load_progress(&path, &mut |event| {
        outer.push(event);
        if outer.len() == 2 {
            VectorSource::open_with_load_progress(&path, &mut |e| inner.push(e)).unwrap().unwrap();
        }
    })?
    .context("Expected layer")?;
    assert_eq!(outer, inner);
    assert_eq!(outer.last(), Some(&VectorLoadProgress::Preparing));
    Ok(())
}

#[test]
fn conversion_failure_does_not_affect_a_subsequent_load() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("points.csv");
    std::fs::write(&path, "lon,lat\ninvalid,51\n")?;
    assert!(VectorSource::open_with_load_progress(&path, &mut |_| {}).is_err());
    std::fs::write(&path, "lon,lat\n4,51\n")?;
    let mut events = Vec::new();
    VectorSource::open_with_load_progress(&path, &mut |event| events.push(event))?.context("Expected layer")?;
    assert_eq!(events.first(), Some(&VectorLoadProgress::Converting(0.0)));
    assert_eq!(events.last(), Some(&VectorLoadProgress::Preparing));
    Ok(())
}

#[test]
fn callback_panics_become_errors_and_leave_the_next_load_unaffected() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("callback-panic.gpkg");
    write_projected_gpkg(&path, &["points"])?;
    for panic_on_preparing in [false, true] {
        assert_callback_panic(&path, panic_on_preparing);
        VectorSource::open(&path)?.context("Expected layer after callback panic")?;
    }
    Ok(())
}

fn assert_callback_panic(path: &Path, panic_on_preparing: bool) {
    let mut panics = 0;
    let error = VectorSource::open_with_load_progress(path, &mut |event| {
        let should_panic = match event {
            VectorLoadProgress::Preparing => panic_on_preparing,
            VectorLoadProgress::Converting(fraction) => !panic_on_preparing && fraction > 0.0,
        };
        if should_panic {
            panics += 1;
            panic!("Callback panic during {event:?}");
        }
    })
    .expect_err("Progress callback panics must become errors");
    assert!(format!("{error:#}").contains("progress callback panicked"));
    assert_eq!(panics, 1);
}

#[test]
fn legacy_progress_only_reports_conversion_on_the_calling_thread() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("legacy.gpkg");
    write_projected_gpkg(&path, &["points"])?;
    let caller = std::thread::current().id();
    let mut samples = Vec::new();
    VectorSource::open_with_progress(&path, &mut |fraction| {
        assert_eq!(std::thread::current().id(), caller);
        samples.push(fraction);
    })?
    .context("Expected layer")?;
    assert_eq!(samples.last(), Some(&1.0));
    Ok(())
}

#[test]
fn tiled_sources_emit_no_load_progress_or_conversion_events() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("tiled.pmtiles");
    let metadata = serde_json::to_vec(&json!({"vector_layers": [{"id": "points", "fields": {}}]}))?;
    let mut header = [0_u8; 127];
    header[..8].copy_from_slice(b"PMTiles\x03");
    for (offset, value) in [
        (8, 127_u64),
        (16, 1),
        (24, 128),
        (32, metadata.len() as u64),
        (40, 128 + metadata.len() as u64),
        (56, 128 + metadata.len() as u64),
    ] {
        header[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    header[96..102].copy_from_slice(&[1, 1, 1, 1, 0, 14]);
    let mut bytes = header.to_vec();
    bytes.push(0); // Empty root directory; no tile reads are needed to open it.
    bytes.extend(metadata);
    std::fs::write(&path, bytes)?;
    let mut events = Vec::new();
    let sources = VectorSource::open_with_load_progress(&path, &mut |event| events.push(event))?.context("Expected tiled source")?;
    assert_eq!(sources.len(), 1);
    assert!(sources[0].geojson().is_none());
    assert!(events.is_empty(), "Tiled source emitted load progress: {events:?}");
    Ok(())
}

#[test]
fn load_progress_csv_preserves_typed_properties_and_missing_columns() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("typed.csv");
    std::fs::write(&path, "lon,lat,value,code\n4,51,1.25,00123\n5,52,,00007\n")?;
    std::fs::write(path.with_extension("csvt"), "Real,Real,Real,String\n")?;
    let mut events = Vec::new();
    let sources = VectorSource::open_with_load_progress(&path, &mut |event| events.push(event))?.context("Expected CSV points")?;
    let data: Value = serde_json::from_str(sources[0].geojson().context("Expected GeoJSON string")?)?;
    assert_eq!(
        data["features"][0]["properties"],
        json!({"lon": 4.0, "lat": 51.0, "value": 1.25, "code": "00123"})
    );
    assert_eq!(
        data["features"][1]["properties"],
        json!({"lon": 5.0, "lat": 52.0, "value": null, "code": "00007"})
    );
    assert_eq!(events.first(), Some(&VectorLoadProgress::Converting(0.0)));
    assert_eq!(events.last(), Some(&VectorLoadProgress::Preparing));
    Ok(())
}

#[test]
fn progress_enabled_csv_preserves_typed_properties_and_missing_columns() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("typed.csv");
    std::fs::write(&path, "lon,lat,value,code\n4,51,1.25,00123\n5,52,,00007\n")?;
    std::fs::write(path.with_extension("csvt"), "Real,Real,Real,String\n")?;
    let sources = VectorSource::open_with_progress(&path, &mut |_| {})?.context("Expected CSV points")?;
    let data: Value = serde_json::from_str(sources[0].geojson().context("Expected GeoJSON string")?)?;
    assert_eq!(
        data["features"][0]["properties"],
        json!({"lon": 4.0, "lat": 51.0, "value": 1.25, "code": "00123"})
    );
    assert_eq!(
        data["features"][1]["properties"],
        json!({"lon": 5.0, "lat": 52.0, "value": null, "code": "00007"})
    );
    Ok(())
}
