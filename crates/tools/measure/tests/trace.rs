//! `read --trace` with `--roi`: each traced frame's row has its time, the receiver's stamp, the
//! exposure in force and the region's mean byte. On a native camera whose tuning names the
//! sensor's timing, the frame's time is its exposure's middle, so the row shows the step from the
//! receiver's stamp (the board proof of the exposure middle reads these columns).

use crate::support;

use std::process::Command;

use support::{daemon, socket_of, start_service_keys, test_dir, wait_publishing};

#[test]
fn a_trace_row_has_the_receiver_stamp_the_exposure_and_the_region_mean() {
    let dir = test_dir("trace");
    let tuning = dir.path().join("tuning");
    std::fs::create_dir(&tuning).expect("a tuning folder");
    std::fs::write(
        tuning.join("timed.toml"),
        "[timing]\nshutter = \"global\"\nstamp_delay_ns = 2000\n",
    )
    .expect("a tuning file");
    let lemnos = dir.path().join("lemnos.sock");
    let _daemon = daemon(&lemnos);
    let service = start_service_keys(
        dir.path(),
        &lemnos,
        &format!("tuning_dirs = [\"{}\"]\n", tuning.display()),
        "tuning = \"timed.toml\"\n",
    );
    wait_publishing(&service);
    let csv = dir.path().join("trace.csv");
    let out = Command::new(env!("CARGO_BIN_EXE_styx-measure"))
        .args([
            "read",
            "--socket",
            &socket_of(dir.path()).display().to_string(),
            "--frames",
            "20",
            "--trace",
            &csv.display().to_string(),
            "--roi",
            "0,0,16,4",
        ])
        .output()
        .expect("run styx-measure");
    service.shutdown();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = std::fs::read_to_string(&csv).expect("the trace");
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some("id,capture_ns,reader_ns,sensor_ns,exposure_us,roi_mean_milli")
    );
    let rows: Vec<Vec<&str>> = lines.map(|l| l.split(',').collect()).collect();
    assert_eq!(rows.len(), 20, "{text}");
    for row in &rows {
        let n = |k: usize| row[k].parse::<i64>().unwrap_or_else(|_| panic!("{row:?}"));
        let (capture, reader, sensor, exposure) = (n(1), n(2), n(3), n(4));
        assert!(sensor > 0 && exposure > 0, "{row:?}");
        assert!(capture < reader, "{row:?}");
        let want = exposure * 500 + 2_000;
        assert!(
            (sensor - capture - want).abs() <= 500,
            "the frame's time is its exposure's middle: {row:?}"
        );
        let mean = n(5);
        assert!((0..=255_000).contains(&mean), "{row:?}");
    }
}

#[test]
fn a_region_needs_a_trace_and_four_numbers() {
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_styx-measure"))
            .args(args)
            .output()
            .expect("run styx-measure")
    };
    let out = run(&[
        "read", "--socket", "/nowhere", "--frames", "1", "--roi", "0,0,4,4",
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--roi needs --trace"));
    let out = run(&[
        "read",
        "--socket",
        "/nowhere",
        "--frames",
        "1",
        "--trace",
        "/nowhere.csv",
        "--roi",
        "0,0,4",
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("expected x,y,width,height"));
}
