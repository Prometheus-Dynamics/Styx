//! The search order, the override, the fallback and what the result says.

use std::fs;
use std::path::{Path, PathBuf};

use styx_aaa::Cfa;
use styx_tuning::{GENERIC_NAME, Origin, Source, TuningSearch, sensor_model_from_identity};

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data")
}

/// The bundled install directory of this checkout (`data/tuning`).
fn bundled_install() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../data/tuning")
}

/// A scratch directory of this test binary, unique per test.
fn scratch(tag: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("tuning-{tag}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let p = dir.join(name);
    fs::write(&p, text).unwrap();
    p
}

#[test]
fn a_named_file_in_the_bundled_directory_is_used_and_says_so() {
    let root = scratch("bundled");
    let bundled = root.join("bundled");
    write(&bundled, "cam.toml", "description = \"bundled\"\n");
    let found = TuningSearch::new([], Some(bundled.clone())).find(Some("cam.toml"));
    assert_eq!(found.tuning.description.as_deref(), Some("bundled"));
    assert_eq!(
        found.source,
        Source::File {
            path: bundled.join("cam.toml"),
            origin: Origin::Bundled
        }
    );
    assert!(!found.is_fallback());
    assert!(found.skipped.is_empty());
    assert!(
        found.describe().contains("cam.toml (bundled)"),
        "{}",
        found.describe()
    );
}

#[test]
fn an_added_file_overrides_a_bundled_one_of_the_same_name() {
    let root = scratch("override");
    let added = root.join("added");
    let bundled = root.join("bundled");
    write(&bundled, "cam.toml", "description = \"bundled\"\n");
    write(&added, "cam.toml", "description = \"added\"\n");
    let found = TuningSearch::new([added.clone()], Some(bundled)).find(Some("cam.toml"));
    assert_eq!(found.tuning.description.as_deref(), Some("added"));
    assert_eq!(
        found.source,
        Source::File {
            path: added.join("cam.toml"),
            origin: Origin::Added
        }
    );
}

#[test]
fn added_directories_are_searched_in_order() {
    let root = scratch("order");
    let first = root.join("first");
    let second = root.join("second");
    write(&first, "cam.toml", "description = \"first\"\n");
    write(&second, "cam.toml", "description = \"second\"\n");
    let found = TuningSearch::new([second.clone(), first], None).find(Some("cam.toml"));
    assert_eq!(found.tuning.description.as_deref(), Some("second"));
}

#[test]
fn a_file_that_does_not_load_is_skipped_with_its_reason_and_the_next_one_wins() {
    let root = scratch("broken");
    let added = root.join("added");
    let bundled = root.join("bundled");
    write(&added, "cam.toml", "this is = = not toml\n");
    write(&bundled, "cam.toml", "description = \"bundled\"\n");
    let found = TuningSearch::new([added.clone()], Some(bundled.clone())).find(Some("cam.toml"));
    assert_eq!(found.tuning.description.as_deref(), Some("bundled"));
    assert_eq!(found.skipped.len(), 1);
    assert_eq!(found.skipped[0].path, added.join("cam.toml"));
    assert!(
        found.skipped[0].reason.contains("not styx-aaa TOML"),
        "{:?}",
        found.skipped
    );
    assert!(found.describe().contains("skipped"), "{}", found.describe());
}

#[test]
fn an_unknown_key_is_refused_as_not_styx_aaa_toml() {
    let found = TuningSearch::new([data()], None).find(Some("fixturecam-unknown-key.toml"));
    assert!(found.is_fallback());
    assert!(
        found.skipped[0].reason.contains("not styx-aaa TOML"),
        "{:?}",
        found.skipped
    );
}

#[test]
fn a_missing_tuning_falls_back_to_the_generic_one_and_says_so() {
    let found = TuningSearch::new([data()], Some(bundled_install())).find(Some("nosuchcam.toml"));
    assert_eq!(
        found.source,
        Source::Generic {
            path: bundled_install().join(GENERIC_NAME),
            origin: Origin::Bundled
        }
    );
    assert!(found.is_fallback());
    assert_eq!(found.requested.as_deref(), Some("nosuchcam.toml"));
    let line = found.describe();
    assert!(
        line.contains("no tuning named nosuchcam.toml found"),
        "{line}"
    );
    assert!(line.contains(GENERIC_NAME), "{line}");
}

#[test]
fn no_name_gives_the_generic_tuning() {
    let found = TuningSearch::new([], Some(bundled_install())).find(None);
    assert!(matches!(found.source, Source::Generic { .. }));
    assert_eq!(found.requested, None);
    assert!(
        found.describe().contains("(none named)"),
        "{}",
        found.describe()
    );
}

#[test]
fn with_no_generic_file_the_defaults_are_used_and_the_result_says_so() {
    let root = scratch("defaults");
    let empty = root.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let found = TuningSearch::new([empty], None).find(Some("nosuchcam.toml"));
    assert_eq!(found.source, Source::Defaults);
    assert_eq!(found.tuning, styx_aaa::Tuning::default());
    assert!(
        found.describe().contains("defaults"),
        "{}",
        found.describe()
    );
}

#[test]
fn a_name_with_a_directory_part_is_refused() {
    let found =
        TuningSearch::new([data()], Some(bundled_install())).find(Some("../fixturecam.toml"));
    assert!(matches!(found.source, Source::Generic { .. }));
    assert_eq!(found.skipped.len(), 1);
    assert!(found.skipped[0].reason.contains("not a plain file name"));
    let found = TuningSearch::new([data()], None).find(Some("sub/fixturecam.toml"));
    assert!(found.is_fallback());
}

#[test]
fn a_json_name_looks_for_the_toml_of_the_same_stem_first() {
    let root = scratch("json-stem");
    let added = root.join("added");
    write(&added, "cam.toml", "description = \"styx toml\"\n");
    write(
        &added,
        "cam.json",
        "{\"version\": 2.0, \"algorithms\": []}\n",
    );
    let found = TuningSearch::new([added.clone()], None).find(Some("cam.json"));
    assert_eq!(found.tuning.description.as_deref(), Some("styx toml"));
    assert!(
        matches!(found.source, Source::File { ref path, .. } if path == &added.join("cam.toml"))
    );
}

#[test]
fn a_json_tuning_alone_is_skipped_with_the_reason_not_read() {
    let root = scratch("json-only");
    let added = root.join("added");
    write(
        &added,
        "cam.json",
        "{\"version\": 2.0, \"algorithms\": []}\n",
    );
    let found = TuningSearch::new([added], Some(bundled_install())).find(Some("cam.json"));
    assert!(matches!(found.source, Source::Generic { .. }));
    assert_eq!(found.skipped.len(), 1);
    assert!(
        found.skipped[0].reason.contains("Raspberry Pi JSON"),
        "{:?}",
        found.skipped
    );
}

#[test]
fn the_installed_data_loads_its_generic_tuning() {
    let found = TuningSearch::new([], Some(bundled_install())).find(None);
    let denoise = found
        .tuning
        .denoise
        .as_ref()
        .expect("generic has a denoise section");
    assert!(denoise.validate().is_ok());
    assert!(matches!(
        found.source,
        Source::Generic {
            origin: Origin::Bundled,
            ..
        }
    ));
}

#[test]
fn the_module_tuning_in_the_install_is_its_converted_toml() {
    // A `.json` name finds the `.toml` of the same stem first: the bundled conversion.
    for name in ["ov9782.json", "ov9782.toml"] {
        let found = TuningSearch::new([], Some(bundled_install())).find(Some(name));
        assert!(
            matches!(
                found.source,
                Source::File { ref path, origin: Origin::Bundled } if path.ends_with("ov9782.toml")
            ),
            "{name}: {}",
            found.describe()
        );
        assert!(found.skipped.is_empty(), "{}", found.describe());
        // Calibrated OV9782 NoIR black level, lux, AWB warm end, and noise/GEQ profile.
        let black = found.tuning.black_level.as_ref().expect("a black level");
        assert!((black.r - 0.06294720395406087).abs() < 1e-9, "{}", black.r);
        assert!((black.g - 0.06265737915039063).abs() < 1e-9, "{}", black.g);
        assert!((black.b - 0.06236672083536784).abs() < 1e-9, "{}", black.b);
        assert!(black.by_gain.is_empty());
        let lux = found.tuning.lux.as_ref().expect("lux calibration");
        assert!(
            (lux.reference_lux - 21.45).abs() < 1e-9,
            "{}",
            lux.reference_lux
        );
        let awb = found.tuning.awb.as_ref().expect("awb tuning");
        assert!((awb.ct_curve[0][0] - 1712.1).abs() < 1e-6);
        assert!((awb.modes["auto"].lo - 1700.0).abs() < 1e-6);
        let denoise = found.tuning.denoise.as_ref().expect("denoise tuning");
        assert!((denoise.noise.reference_constant - 15.42).abs() < 1e-9);
        assert!((denoise.noise.reference_slope - 3.002).abs() < 1e-9);
        let geq = denoise.geq.as_ref().expect("geq tuning");
        assert!((geq.offset - 143.0).abs() < 1e-9);
        assert!((geq.slope - 0.03137).abs() < 1e-9);
        assert!(
            found.tuning.agc.is_some() && found.tuning.ccm.is_some() && found.tuning.alsc.is_some()
        );
        assert_eq!(
            found.tuning.test_patterns,
            vec![
                "Off",
                "Color Bars",
                "Color Bars (Fade Down)",
                "Color Bars (Fade Left)",
                "Color Bars (Fade Up)",
                "Random Data",
                "Squares",
                "Black",
            ]
        );
        let mut pipeline = styx_aaa::Pipeline::from_tuning(&found.tuning).expect("builds");
        pipeline
            .prepare(&styx_aaa::CameraConfig::default())
            .expect("prepares");
    }
}

#[test]
fn the_bundled_ov9282_mono_and_ov4688_bggr10_baseline_tunings_load_and_build() {
    for name in ["ov9282.toml", "ov9282.json"] {
        let found = TuningSearch::new([], Some(bundled_install())).find(Some(name));
        assert!(
            matches!(
                found.source,
                Source::File { ref path, origin: Origin::Bundled } if path.ends_with("ov9282.toml")
            ),
            "{name}: {}",
            found.describe()
        );
        assert!(found.skipped.is_empty(), "{}", found.describe());
        assert_eq!(found.tuning.bayer, Some(Cfa::Mono));
        assert!(found.tuning.monochrome);
        assert!(found.tuning.awb.is_none());
        assert_eq!(found.tuning.test_patterns.len(), 8);
        assert_eq!(found.tuning.test_patterns[0], "Off");
        assert_eq!(found.tuning.test_patterns[1], "Bars");
        let denoise = found.tuning.denoise.as_ref().expect("denoise");
        assert!(denoise.sdn.is_some() && denoise.sharpen.is_some());
        assert!(denoise.cdn.is_none() && denoise.geq.is_none());
        let mut pipeline = styx_aaa::Pipeline::from_tuning(&found.tuning).expect("builds");
        let init = pipeline
            .prepare(&styx_aaa::CameraConfig::default())
            .expect("prepares");
        assert_eq!(init.colour_gains, [1.0, 1.0, 1.0]);
    }

    for name in ["ov4688.toml", "ov4688.json"] {
        let found = TuningSearch::new([], Some(bundled_install())).find(Some(name));
        assert!(
            matches!(
                found.source,
                Source::File { ref path, origin: Origin::Bundled } if path.ends_with("ov4688.toml")
            ),
            "{name}: {}",
            found.describe()
        );
        assert!(found.skipped.is_empty(), "{}", found.describe());
        assert_eq!(found.tuning.bayer, Some(Cfa::Bggr));
        assert!(!found.tuning.monochrome);
        assert!(!found.tuning.awb.as_ref().expect("awb").bayes);
        assert!(found.tuning.ccm.is_some());
        assert_eq!(
            found.tuning.test_patterns,
            vec![
                "Off",
                "Color Bars (Type 1)",
                "Color Bars (Type 2)",
                "Color Bars (Type 3)",
                "Color Bars (Type 4)",
            ]
        );
        let mut pipeline = styx_aaa::Pipeline::from_tuning(&found.tuning).expect("builds");
        pipeline
            .prepare(&styx_aaa::CameraConfig::default())
            .expect("prepares");
    }
}

#[test]
fn a_fixture_tuning_of_a_sensor_is_found_by_name() {
    let found = TuningSearch::new([data()], None).find(Some("fixturecam.toml"));
    assert_eq!(
        found.tuning.description.as_deref(),
        Some("fixture tuning (test data)")
    );
    assert_eq!(found.tuning.denoise.unwrap().dpc, 2);
}

#[test]
fn system_searches_the_board_directory_then_the_bundled_install() {
    let s = TuningSearch::system();
    assert_eq!(
        s.added.last().map(PathBuf::as_path),
        Some(Path::new("/etc/styx/tuning"))
    );
    assert_eq!(
        s.bundled.as_deref(),
        Some(Path::new("/usr/share/styx/tuning"))
    );
}

#[test]
fn the_bundled_imx214_imx415_imx219_ov5647_and_ov5640_tunings_load_and_build() {
    let cases = [
        ("imx214", Cfa::Rggb, 0.0625),
        ("imx415", Cfa::Gbrg, 0.048828125),
        ("imx219", Cfa::Rggb, 0.0625),
        ("ov5647", Cfa::Bggr, 0.015625),
        ("ov5640", Cfa::Bggr, 0.015625),
    ];
    for (model, expected_bayer, expected_blc) in cases {
        let file = format!("{model}.toml");
        let found = TuningSearch::new([], Some(bundled_install())).find(Some(&file));
        assert!(
            matches!(
                found.source,
                Source::File { ref path, origin: Origin::Bundled }
                    if path.file_name().and_then(|n| n.to_str()) == Some(file.as_str())
            ),
            "{model}: {}",
            found.describe()
        );
        assert!(found.skipped.is_empty(), "{model}: {}", found.describe());
        assert_eq!(found.tuning.bayer, Some(expected_bayer), "{model}");
        assert!(!found.tuning.monochrome, "{model}");
        let black = found.tuning.black_level.as_ref().expect("black level");
        assert!(
            (black.r - expected_blc).abs() < 1e-9,
            "{model}: {}",
            black.r
        );
        let agc = found.tuning.agc.as_ref().expect("agc");
        assert!(agc.exposure_modes.contains_key("normal"), "{model}");
        let awb = found.tuning.awb.as_ref().expect("awb");
        assert!(!awb.bayes, "{model}");
        let ccm = found.tuning.ccm.as_ref().expect("ccm");
        assert!(!ccm.ccms.is_empty(), "{model}");
        assert!(found.tuning.timing.is_some(), "{model}");
        let mut pipeline = styx_aaa::Pipeline::from_tuning(&found.tuning).expect("builds");
        pipeline
            .prepare(&styx_aaa::CameraConfig::default())
            .expect("prepares");
        match model {
            "imx214" | "imx219" => {
                assert_eq!(
                    found.tuning.test_patterns,
                    vec!["Off", "Solid Color", "Color Bars", "Grey Color Bars", "PN9"],
                    "{model}"
                );
            }
            "imx415" => {
                assert_eq!(found.tuning.test_patterns.len(), 12, "{model}");
                assert_eq!(found.tuning.test_patterns[0], "Off");
                assert_eq!(found.tuning.test_patterns[1], "All Zero");
                assert_eq!(found.tuning.test_patterns[2], "All Full");
                assert_eq!(found.tuning.test_patterns[5], "Toggle 555/AAA");
                assert_eq!(found.tuning.test_patterns[9], "Toggle Black/White");
                assert_eq!(found.tuning.test_patterns[11], "Horizontal Color Bars");
            }
            _ => {}
        }
    }
}

#[test]
fn sensor_identities_resolve_by_hardware_model_and_never_brand_name() {
    let search = TuningSearch::new([], Some(bundled_install()));

    for (identity, want) in [
        ("imx214 10-001a", "imx214"),
        ("sony,imx214", "imx214"),
        ("imx415 2-001a", "imx415"),
        ("imx415_4lane", "imx415"),
        ("IMX219 10-0010", "imx219"),
        ("arducam-imx219 10-0010", "imx219"),
        ("ov5647 10-0036", "ov5647"),
        ("ovti,ov5647", "ov5647"),
        ("ov5640_mipi 1-003c", "ov5640"),
    ] {
        assert_eq!(
            sensor_model_from_identity(identity).as_deref(),
            Some(want),
            "{identity}"
        );
        let found = search.find_for_sensor(None, Some(identity), None);
        let want_file = format!("{want}.toml");
        assert!(
            matches!(
                found.source,
                Source::File { ref path, origin: Origin::Bundled }
                    if path.file_name().and_then(|n| n.to_str()) == Some(want_file.as_str())
            ),
            "{identity}: {}",
            found.describe()
        );
    }

    // Driver fallback when sensor identity() is absent (NOT_SUPPORTED).
    let found = search.find_for_sensor(None, None, Some("imx415"));
    assert!(
        matches!(
            found.source,
            Source::File { ref path, origin: Origin::Bundled } if path.ends_with("imx415.toml")
        ),
        "{}",
        found.describe()
    );

    // Brand-only or generic names never match a sensor tuning and fall back to generic.toml.
    for brand_only in ["raspicam", "arducam-v2", "cam0-sensor", "picamera"] {
        assert_eq!(sensor_model_from_identity(brand_only), None, "{brand_only}");
        let found = search.find_for_sensor(None, Some(brand_only), None);
        assert!(
            matches!(found.source, Source::Generic { .. }),
            "{brand_only}: {}",
            found.describe()
        );
    }
}
