use crate::parse_major;
use std::{
    collections::HashSet,
    env, fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, task::JoinSet, time::timeout};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runtime {
    pub path: PathBuf,
    pub major: u32,
}

pub(super) async fn probe(path: &Path) -> io::Result<Option<u32>> {
    let mut command = Command::new(path);
    command
        // Probes also execute binaries found outside the managed runtime directory.
        // Do not pass provider tokens, proxy credentials or JVM injection options.
        .env_clear();
    #[cfg(windows)]
    {
        for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = env::var_os(key) {
                command.env(key, value);
            }
        }
        command.creation_flags(0x08000000);
    }
    if let Some(parent) = path.parent() {
        command.current_dir(parent);
    }
    probe_command(command).await
}

async fn probe_command(mut command: Command) -> io::Result<Option<u32>> {
    let mut child = command
        .kill_on_drop(true)
        .arg("-version")
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stderr = child.stderr.take().unwrap().take(65536);
    let mut stdout = child.stdout.take().unwrap().take(65536);
    let mut err = Vec::new();
    let mut out = Vec::new();
    let (status, _, _) = timeout(Duration::from_secs(10), async {
        tokio::try_join!(
            child.wait(),
            stderr.read_to_end(&mut err),
            stdout.read_to_end(&mut out)
        )
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    if !status.success() {
        return Ok(None);
    }
    Ok([err, out]
        .iter()
        .find_map(|bytes| parse_major(&String::from_utf8_lossy(bytes))))
}

fn managed_path(managed: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(managed) else {
        return true;
    };
    let Some(name) = relative.iter().next().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(target) = name
        .strip_prefix("temurin-")
        .and_then(|s| s.split('-').next())
        .and_then(|s| s.parse().ok())
        .and_then(|major| crate::Target::current(major).ok())
    else {
        return false;
    };
    target.key() == name
        && path
            .ancestors()
            .take_while(|p| *p != managed)
            .all(|p| basalt_platform::check_local_path(p).is_ok())
}

fn candidates(managed: &Path) -> Vec<PathBuf> {
    let binary = if cfg!(windows) { "java.exe" } else { "java" };
    let mut files = Vec::new();
    if let Some(home) = env::var_os("JAVA_HOME") {
        files.push(PathBuf::from(home).join("bin").join(binary));
    }
    if let Some(path) = env::var_os("PATH") {
        files.extend(
            env::split_paths(&path)
                .filter(|p| p.is_absolute())
                .map(|dir| dir.join(binary)),
        );
    }
    let mut roots = vec![managed.to_owned()];
    if cfg!(windows) {
        for base in ["ProgramFiles", "ProgramFiles(x86)"]
            .into_iter()
            .filter_map(env::var_os)
        {
            for vendor in [
                "Java",
                "Eclipse Adoptium",
                "Microsoft",
                "Zulu",
                "Amazon Corretto",
            ] {
                roots.push(Path::new(&base).join(vendor));
            }
        }
    } else {
        roots.extend(
            [
                "/usr/lib/jvm",
                "/usr/lib64/jvm",
                "/usr/java",
                "/opt/java",
                "/Library/Java/JavaVirtualMachines",
                "/System/Library/Java/JavaVirtualMachines",
            ]
            .map(PathBuf::from),
        );
    }
    if let Some(home) = dirs::home_dir() {
        files.push(home.join(".nix-profile/bin").join(binary));
        for folder in [
            ".sdkman/candidates/java",
            ".asdf/installs/java",
            ".jdks",
            ".gradle/jdks",
            ".jenv/versions",
            ".local/share/mise/installs/java",
            "Library/Java/JavaVirtualMachines",
            "scoop/apps",
        ] {
            roots.push(home.join(folder));
        }
    }
    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut bases = entries.flatten().map(|e| e.path()).collect::<Vec<_>>();
        bases.sort();
        for base in bases {
            for layout in ["bin", "Contents/Home/bin", "jre/bin", "current/bin"] {
                files.push(base.join(layout).join(binary));
            }
        }
    }
    let mut seen = HashSet::new();
    files
        .into_iter()
        .filter(|p| p.is_absolute() && managed_path(managed, p) && p.is_file())
        .filter_map(|p| p.canonicalize().ok())
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

pub async fn discover(profile: &Path) -> Result<Vec<Runtime>, crate::Error> {
    discover_with(profile, false).await
}

/// Never execute a processor runtime outside its installation sandbox, even
/// when only checking the Java major.
pub async fn discover_installer(profile: &Path) -> Result<Vec<Runtime>, crate::Error> {
    discover_with(profile, true).await
}

async fn discover_with(profile: &Path, isolated: bool) -> Result<Vec<Runtime>, crate::Error> {
    let managed = profile.join("runtimes");
    basalt_platform::check_local_path(&managed)?;
    let mut paths = tokio::task::spawn_blocking(move || candidates(&managed))
        .await?
        .into_iter()
        .enumerate();
    let mut workers = JoinSet::new();
    let mut found = Vec::new();
    loop {
        while workers.len() < 4 {
            let Some((index, path)) = paths.next() else {
                break;
            };
            workers.spawn(async move {
                let major = if isolated {
                    let input = tempfile::tempdir().ok()?;
                    let output = tempfile::tempdir().ok()?;
                    let command =
                        basalt_platform::installer::command(&path, input.path(), output.path())
                            .ok()?;
                    probe_command(Command::from(command)).await.ok()??
                } else {
                    probe(&path).await.ok()??
                };
                Some((index, Runtime { path, major }))
            });
        }
        let Some(result) = workers.join_next().await else {
            break;
        };
        if let Some(runtime) = result? {
            found.push(runtime);
        }
    }
    found.sort_by_key(|(index, runtime)| (std::cmp::Reverse(runtime.major), *index));
    Ok(found.into_iter().map(|(_, runtime)| runtime).collect())
}

/// Prefer the nearest suitable major. If none qualify, expose the newest
/// detected runtime so callers can explain what is missing.
pub fn select(runtimes: &[Runtime], required: u32) -> Option<&Runtime> {
    runtimes
        .iter()
        .filter(|r| r.major >= required)
        .min_by_key(|r| r.major)
        .or_else(|| runtimes.iter().max_by_key(|r| r.major))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn version_probe_does_not_inherit_the_launchers_environment() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let java = dir.path().join("java");
        // Cargo sets CARGO_MANIFEST_DIR for the test process.
        assert!(env::var_os("CARGO_MANIFEST_DIR").is_some());
        fs::write(
            &java,
            r#"#!/bin/sh
test -z "$CARGO_MANIFEST_DIR" || exit 1
echo 'openjdk version "21.0.1"' >&2
"#,
        )
        .unwrap();
        fs::set_permissions(&java, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(probe(&java).await.unwrap(), Some(21));
    }

    #[test]
    fn managed_symlink_is_not_a_valid_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let managed = dir.path().join("runtimes");
        let java = managed
            .join(crate::Target::current(17).unwrap().key())
            .join("bin/java");
        fs::create_dir_all(java.parent().unwrap()).unwrap();
        let outside = dir.path().join("other");
        fs::write(&outside, b"other").unwrap();
        std::os::unix::fs::symlink(&outside, &java).unwrap();
        assert!(!candidates(&managed).contains(&outside.canonicalize().unwrap()));
    }
}
