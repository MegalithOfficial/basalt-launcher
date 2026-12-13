#![cfg(target_os = "linux")]

use std::{fs, path::Path, process::Command};

fn cli(base: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_basalt-cli"));
    cmd.env("XDG_DATA_HOME", base).env_remove("BASALT_LOG");
    cmd
}

fn run(base: &Path, args: &[&str]) -> String {
    let output = cli(base).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn separate_sections_survive_restart_and_invalid_changes() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path();
    let prod = base.join("com.megalithofficial.basalt-launcher");
    fs::create_dir(&prod).unwrap();
    fs::write(prod.join("basalt.db"), "untouched").unwrap();
    let root = base.join("com.megalithofficial.basalt-launcher.dev");
    assert_eq!(Path::new(run(base, &["--data-dir"]).trim()), root);
    assert!(!root.exists());
    assert!(run(base, &["settings"]).contains("Game memory: 1024–4096 MiB"));
    run(base, &["memory", "game", "768", "6144"]);
    run(base, &["memory", "server", "1536", "8192"]);
    run(base, &["log-level", "Warning"]);
    for args in [
        &["memory", "game", "7000", "6144"][..],
        &["memory", "server", "0", "8192"],
        &["log-level", "fine"],
    ] {
        assert!(!cli(base).args(args).output().unwrap().status.success());
    }
    let output = run(base, &["settings"]);
    assert!(output.contains("Game memory: 768–6144 MiB"));
    assert!(output.contains("Server memory: 1536–8192 MiB"));
    assert!(output.contains("Log level: WARN"));
    assert_eq!(fs::read(prod.join("basalt.db")).unwrap(), b"untouched");
    assert_eq!(prod.read_dir().unwrap().count(), 1);
    assert!(root.join("native.sqlite3").is_file());
    assert!(root.join("logs").read_dir().unwrap().any(|f| {
        fs::read_to_string(f.unwrap().path())
            .unwrap()
            .contains("Saved memory settings")
    }));
}

#[test]
fn logging_override_is_process_local() {
    let temp = tempfile::tempdir().unwrap();
    let output = cli(temp.path())
        .env("BASALT_LOG", "warn")
        .args(["log-level", "debug"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("DEBUG (overridden by BASALT_LOG)"));
    let next = run(temp.path(), &["settings"]);
    assert!(next.contains("Log level: DEBUG"));
    assert!(!next.contains("overridden"));
}
