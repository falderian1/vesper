use std::process::Command;

fn wisp() -> Command {
    Command::new(env!("CARGO_BIN_EXE_wisp"))
}

#[test]
fn help_and_version_work() {
    let help = wisp().arg("--help").output().unwrap();
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("--check-config"));
    assert!(stdout.contains("--geometry"));

    let ver = wisp().arg("--version").output().unwrap();
    assert!(ver.status.success());
    assert_eq!(
        String::from_utf8_lossy(&ver.stdout).trim(),
        format!("wisp {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn check_config_accepts_example_and_rejects_bad_key() {
    let example = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example");
    let ok = wisp()
        .args(["--check-config", "--config"])
        .arg(&example)
        .output()
        .unwrap();
    assert!(ok.status.success(), "stderr: {}", String::from_utf8_lossy(&ok.stderr));
    assert!(String::from_utf8_lossy(&ok.stdout).contains("config OK"));

    let path = std::env::temp_dir().join(format!("wisp-cli-test-{}.conf", std::process::id()));
    std::fs::write(&path, "margin = 12\npane_gap = 4\nbogus_key = 1\n").unwrap();
    let bad = wisp()
        .args(["--check-config", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("unknown key `bogus_key`"), "stderr: {}", stderr);
    assert_eq!(stderr.matches("unknown key `bogus_key`").count(), 1, "diagnostics duplicated: {}", stderr);
}

#[test]
fn unknown_argument_and_bad_geometry_exit_2() {
    let unknown = wisp().arg("--nope").output().unwrap();
    assert_eq!(unknown.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown argument"));

    let geom = wisp().args(["--geometry", "10x10"]).output().unwrap();
    assert_eq!(geom.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&geom.stderr).contains("invalid geometry"));
}
