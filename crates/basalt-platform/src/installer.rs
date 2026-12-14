//! Linux installer workers receive a private root, selected read-only inputs
//! and a single writable scratch directory. Failure never launches Java directly.
use std::{io, path::Path, process::Command};

#[cfg(target_os = "linux")]
pub fn command(java: &Path, inputs: &Path, output: &Path) -> io::Result<Command> {
    let binary = java.canonicalize()?;
    let home = binary
        .parent()
        .and_then(Path::parent)
        .filter(|h| {
            h.join("bin/java") == binary
                && h.join("lib/server/libjvm.so").is_file()
                && h.join("lib/modules").is_file()
        })
        .ok_or_else(|| io::Error::other("Invalid Java runtime layout"))?;
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.env_clear().args([
        "--unshare-all",
        "--new-session",
        "--die-with-parent",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--setenv",
        "HOME",
        "/tmp",
        "--setenv",
        "LANG",
        "C",
    ]);
    for path in [
        "/usr/lib",
        "/usr/lib64",
        "/lib",
        "/lib64",
        "/etc/ld.so.cache",
    ] {
        if Path::new(path).exists() {
            cmd.args(["--ro-bind", path, path]);
        }
    }
    let lib = home.join("lib").canonicalize()?;
    let conf = home.join("conf").canonicalize()?;
    let system_conf = conf.parent() == Some(Path::new("/etc"))
        && conf
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.starts_with("java") && s.ends_with("-openjdk"));
    if lib != home.join("lib") || (conf != home.join("conf") && !system_conf) {
        return Err(io::Error::other("Unexpected Java runtime redirect"));
    }
    cmd.arg("--ro-bind")
        .arg(binary)
        .arg("/runtime/bin/java")
        .arg("--ro-bind")
        .arg(lib)
        .arg("/runtime/lib")
        .arg("--ro-bind")
        .arg(conf)
        .arg("/runtime/conf")
        .arg("--ro-bind")
        .arg(inputs)
        .arg("/input")
        .arg("--bind")
        .arg(output)
        .arg("/output")
        .args([
            "--chdir",
            "/output",
            "--",
            "/runtime/bin/java",
            "-Duser.home=/tmp",
            "-Djava.io.tmpdir=/tmp",
            "-XX:ActiveProcessorCount=4",
        ]);
    Ok(cmd)
}

#[cfg(not(target_os = "linux"))]
pub fn command(_: &Path, _: &Path, _: &Path) -> io::Result<Command> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "No supported installer sandbox on this platform",
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_home_directory_with_bin_java_and_lib_is_not_a_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::create_dir(home.join("bin")).unwrap();
        fs::create_dir(home.join("lib")).unwrap();
        fs::write(home.join("bin/java"), "shim").unwrap();
        assert!(command(&home.join("bin/java"), home, home).is_err());
    }

    #[test]
    #[ignore = "requires Bubblewrap, user namespaces and a system JDK 17+"]
    fn worker_cannot_read_host_or_write_inputs_or_connect_to_host() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("in");
        let output = root.path().join("out");
        fs::create_dir(&input).unwrap();
        fs::create_dir(&output).unwrap();
        let secret = root.path().join("secret");
        fs::write(&secret, "host").unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let source = input.join("Probe.java");
        fs::write(
            &source,
            r#"
import java.nio.file.*;
import java.net.*;
class Probe {
  public static void main(String[] args) throws Exception {
    if (Files.exists(Path.of(args[0])) || System.getenv("CARGO_MANIFEST_DIR") != null)
      throw new Error("host data visible");
    try {
      Files.writeString(Path.of("/input/test"),"changed");
      throw new Error("input writable");
    } catch (java.io.IOException expected) {}
    try (Socket s = new Socket()) {
      s.connect(new InetSocketAddress("127.0.0.1",Integer.parseInt(args[1])),1000);
      throw new Error("host network visible");
    } catch (java.io.IOException expected) {}
    Files.writeString(Path.of("/output/result"),"ok");
  }
}
"#,
        )
        .unwrap();
        assert!(
            Command::new("javac")
                .arg(&source)
                .status()
                .unwrap()
                .success()
        );
        let status = command(Path::new("/usr/bin/java"), &input, &output)
            .unwrap()
            .args(["-cp", "/input", "Probe"])
            .arg(secret)
            .arg(listener.local_addr().unwrap().port().to_string())
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(fs::read(output.join("result")).unwrap(), b"ok");
    }
}
