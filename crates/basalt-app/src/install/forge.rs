use super::*;
use crate::installer::Archive;
use basalt_minecraft::installer::{Installer, Processor, maven_path};
use std::{collections::BTreeMap, io::Read, process::Stdio, time::Duration};
use zip::ZipArchive;

use basalt_minecraft::installer::CLIENT_OUTPUTS as KEYS;

fn digest(path: &Path) -> Result<String, Error> {
    check_local_path(path).map_err(Error::CacheFile)?;
    let mut file = fs::File::open(path).map_err(Error::CacheFile)?;
    let size = file.metadata().map_err(Error::CacheFile)?.len();
    if size == 0 || size > 512 << 20 {
        return Err(Error::InstallerArchive);
    }
    let mut hash = Sha1::new();
    io::copy(&mut file, &mut hash).map_err(Error::CacheFile)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn output_name(plan: &Installer, key: &str) -> Result<String, Error> {
    let value = plan
        .data
        .get(key)
        .and_then(|s| s.strip_prefix('['))
        .and_then(|s| s.strip_suffix(']'))
        .ok_or(Error::InstallerArchive)?;
    Ok(maven_path(value)?.rsplit('/').next().unwrap().to_owned())
}

fn check_output(plan: &Installer, key: &str, path: &Path) -> Result<String, Error> {
    let hash = digest(path)?;
    if let Some(expected) = plan.data.get(&format!("{key}_SHA"))
        && !expected.trim_matches('\'').eq_ignore_ascii_case(&hash)
    {
        return Err(Error::InvalidChecksum(key.into()));
    }
    if !matches!(key, "MAPPINGS" | "MERGED_MAPPINGS") {
        validate_jar(path, key == "PATCHED")?;
    }
    Ok(hash)
}

fn validate_jar(path: &Path, require_classes: bool) -> Result<(), Error> {
    let mut jar = ZipArchive::new(fs::File::open(path).map_err(Error::CacheFile)?)
        .map_err(|_| Error::InstallerArchive)?;
    if jar.is_empty() || jar.len() > 100_000 {
        return Err(Error::InstallerArchive);
    }
    let mut remaining = 1024u64 << 20;
    let mut class = false;
    for i in 0..jar.len() {
        let mut entry = jar.by_index(i).map_err(|_| Error::InstallerArchive)?;
        if entry.is_symlink() || entry.enclosed_name().is_none() || entry.size() > remaining {
            return Err(Error::InstallerArchive);
        }
        let mut expected = entry.size();
        remaining -= expected;
        if entry
            .name()
            .map_err(|_| Error::InstallerArchive)?
            .ends_with(".class")
        {
            let mut header = [0; 4];
            entry
                .read_exact(&mut header)
                .map_err(|_| Error::InstallerArchive)?;
            if header != [0xca, 0xfe, 0xba, 0xbe] || expected < 10 {
                return Err(Error::InstallerArchive);
            }
            expected -= 4;
            class = true;
        }
        if io::copy(&mut entry.take(expected + 1), &mut io::sink())
            .map_err(|_| Error::InstallerArchive)?
            != expected
        {
            return Err(Error::InstallerArchive);
        }
    }
    if require_classes && !class {
        return Err(Error::InstallerArchive);
    }
    Ok(())
}

fn main_class(path: &Path) -> Result<String, Error> {
    let mut jar = ZipArchive::new(fs::File::open(path).map_err(Error::CacheFile)?)
        .map_err(|_| Error::InstallerArchive)?;
    let mut manifest = String::new();
    jar.by_name("META-INF/MANIFEST.MF")
        .map_err(|_| Error::InstallerArchive)?
        .take(65536)
        .read_to_string(&mut manifest)
        .map_err(Error::CacheFile)?;
    manifest
        .lines()
        .take_while(|s| !s.is_empty())
        .find_map(|s| s.strip_prefix("Main-Class: "))
        .filter(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._$".contains(&c))
        })
        .map(str::to_owned)
        .ok_or(Error::InstallerArchive)
}

async fn run(
    java: &Path,
    input: &Path,
    output: &Path,
    args: &[String],
    label: &str,
) -> Result<(), Error> {
    let mut cmd = basalt_platform::installer::command(java, input, output)
        .map_err(|e| Error::Sandbox(e.to_string()))?;
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut cmd = tokio::process::Command::from(cmd);
    let mut child = cmd
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| Error::Sandbox(e.to_string()))?;
    let mut stderr = child.stderr.take().ok_or(Error::InstallerArchive)?;
    let mut tail = Vec::new();
    let read = async {
        let mut buffer = [0u8; 4096];
        loop {
            let n = tokio::io::AsyncReadExt::read(&mut stderr, &mut buffer).await?;
            if n == 0 {
                return Ok::<_, io::Error>(());
            }
            tail.extend_from_slice(&buffer[..n]);
            tail.drain(..tail.len().saturating_sub(2048));
        }
    };
    let (status, ()) = tokio::time::timeout(Duration::from_secs(300), async {
        tokio::try_join!(child.wait(), read)
    })
    .await
    .map_err(|_| Error::Processor(format!("{label} timed out")))?
    .map_err(|e| Error::Sandbox(e.to_string()))?;
    let detail: String = String::from_utf8_lossy(&tail)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if !status.success() {
        return Err(Error::Processor(format!(
            "{label} exited with {status} ({detail})"
        )));
    }
    Ok(())
}

struct Inputs<'a> {
    plan: &'a Installer,
    directory: &'a Path,
    root: &'a Path,
}

impl Inputs<'_> {
    fn library(&self, name: &str) -> Result<String, Error> {
        let dep = self
            .plan
            .dependencies
            .get(name)
            .ok_or(Error::InstallerArchive)?;
        let source = crate::assets::library_path(&self.root.join("libraries"), &dep.sha1);
        let extension = dep.path.rsplit_once('.').ok_or(Error::InstallerArchive)?.1;
        let filename = format!("{}.{extension}", dep.sha1);
        let target = self.directory.join(&filename);
        if !target.exists() {
            check_path(self.root, &source).map_err(Error::CacheFile)?;
            fs::copy(source, &target).map_err(Error::CacheFile)?;
            if digest(&target)? != dep.sha1 {
                return Err(Error::InvalidChecksum(name.into()));
            }
        }
        Ok(format!("/input/{filename}"))
    }

    fn command(&self, step: &Processor) -> Result<(Vec<String>, Vec<String>), Error> {
        let main = self.library(&step.jar)?;
        let entry = main_class(&self.directory.join(main.trim_start_matches("/input/")))?;
        let mut cp = vec![main];
        for name in &step.classpath {
            cp.push(self.library(name)?);
        }
        let mut args = vec!["-cp".into(), cp.join(":"), entry];
        let mut outputs = Vec::new();
        for (i, arg) in step.args.iter().enumerate() {
            if let Some(name) = arg.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                args.push(self.library(name)?);
            } else if let Some(key) = arg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                let file = match key {
                    "MINECRAFT_JAR" => "client.jar".into(),
                    "BINPATCH" => "client.lzma".into(),
                    "MOJMAPS" => "mojmaps.txt".into(),
                    k if KEYS.contains(&k) => output_name(self.plan, k)?,
                    _ => return Err(Error::InstallerArchive),
                };
                if step.output_at(i) {
                    if !KEYS.contains(&key) {
                        return Err(Error::InstallerArchive);
                    }
                    outputs.push(key.to_owned());
                    args.push(format!("/output/{file}"));
                } else {
                    if !self.directory.join(&file).is_file() {
                        return Err(Error::InstallerArchive);
                    }
                    args.push(format!("/input/{file}"));
                }
            } else {
                args.push(arg.clone());
            }
        }
        if outputs.is_empty() {
            return Err(Error::InstallerArchive);
        }
        Ok((args, outputs))
    }
}

impl InstallPlan {
    pub(super) fn result_dir(&self, archive: &Archive) -> Result<PathBuf, Error> {
        let client = self.version.client()?;
        let maps = self.version.client_mappings()?;
        let key = format!(
            "{:x}",
            Sha1::digest(
                [&archive.hash, &client.sha1, &maps.sha1]
                    .map(String::as_str)
                    .join("/")
            )
        );
        let base = self.root.join("processor-results").join(&self.instance.id);
        let dest = base.join(&key);
        check_path(&self.root, &dest).map_err(Error::CacheFile)?;
        Ok(dest)
    }

    pub(super) async fn run_processors(
        &self,
        archive: &Archive,
        java: Option<&Path>,
    ) -> Result<(), Error> {
        let plan = &archive.plan;
        let dest = self.result_dir(archive)?;
        let Some(java) = java else {
            return if cached(plan, &dest) {
                Ok(())
            } else {
                Err(Error::InvalidInstallPlan)
            };
        };
        let client = self.version.client()?;
        let maps = self.version.client_mappings()?;
        let base = dest.parent().ok_or(Error::InstallerArchive)?;
        fs::create_dir_all(base).map_err(Error::CacheFile)?;
        let work = tempfile::tempdir_in(base).map_err(Error::CacheFile)?;
        let input = work.path().join("inputs");
        fs::create_dir(&input).map_err(Error::CacheFile)?;

        for (name, source, expected) in [
            (
                "client.jar",
                self.root
                    .join("clients")
                    .join(format!("{}.jar", client.sha1)),
                &client.sha1,
            ),
            (
                "mojmaps.txt",
                self.root
                    .join("mappings")
                    .join(format!("{}.txt", maps.sha1)),
                &maps.sha1,
            ),
        ] {
            check_path(&self.root, &source).map_err(Error::CacheFile)?;
            let target = input.join(name);
            fs::copy(source, &target).map_err(Error::CacheFile)?;
            if digest(&target)? != *expected {
                return Err(Error::InvalidChecksum(name.into()));
            }
        }
        fs::write(input.join("client.lzma"), archive.patch()?).map_err(Error::CacheFile)?;
        let inputs = Inputs {
            plan,
            directory: &input,
            root: &self.root,
        };
        let mut hashes = BTreeMap::new();
        for step in &plan.processors {
            if step.is_mapping_download() {
                continue;
            }
            let out = tempfile::tempdir_in(work.path()).map_err(Error::CacheFile)?;
            let (args, outputs) = inputs.command(step)?;
            run(java, &input, out.path(), &args, &step.jar).await?;
            for key in outputs {
                let file = output_name(plan, &key)?;
                let source = out.path().join(&file);
                let hash = check_output(plan, &key, &source)?;
                let target = input.join(&file);
                if target.exists() || hashes.insert(key, hash).is_some() {
                    return Err(Error::InstallerArchive);
                }
                fs::rename(source, target).map_err(Error::CacheFile)?;
            }
        }
        if !KEYS.iter().all(|k| hashes.contains_key(*k)) {
            return Err(Error::InstallerArchive);
        }
        let results = work.path().join("results");
        fs::create_dir(&results).map_err(Error::CacheFile)?;
        for k in KEYS {
            let name = output_name(plan, k)?;
            fs::rename(input.join(&name), results.join(&name)).map_err(Error::CacheFile)?;
        }
        fs::write(
            results.join("receipt.json"),
            serde_json::to_vec(&hashes).map_err(basalt_minecraft::Error::Json)?,
        )
        .map_err(Error::CacheFile)?;
        let old = work.path().join("invalid");
        check_path(&self.root, &old).map_err(Error::CacheFile)?;
        if dest.exists() {
            fs::rename(&dest, &old).map_err(Error::CacheFile)?;
        }
        if let Err(e) = fs::rename(results, &dest) {
            if old.exists() {
                fs::rename(old, dest).map_err(Error::CacheFile)?;
            }
            return Err(Error::CacheFile(e));
        }

        Ok(())
    }
}

pub(super) fn cached(plan: &Installer, dest: &Path) -> bool {
    let receipt = dest.join("receipt.json");
    if check_local_path(&receipt).is_err() || !receipt.is_file() {
        return false;
    }
    let Some(map) = fs::read(receipt)
        .ok()
        .and_then(|v| serde_json::from_slice::<BTreeMap<String, String>>(&v).ok())
    else {
        return false;
    };
    KEYS.iter().all(|key| {
        let Some(hash) = map.get(*key) else {
            return false;
        };
        output_name(plan, key)
            .and_then(|name| check_output(plan, key, &dest.join(name)))
            .is_ok_and(|current| current == *hash)
    })
}

#[test]
fn cached_repair_rejects_changed_outputs_even_with_a_matching_local_receipt() {
    use std::io::Write;
    use zip::{ZipWriter, write::SimpleFileOptions};

    let dir = tempfile::tempdir().unwrap();
    let mut plan = Installer {
        id: "fixture".into(),
        main_class: "Main".into(),
        arguments: Default::default(),
        runtime_libraries: vec![],
        processors: vec![],
        dependencies: BTreeMap::new(),
        data: KEYS
            .into_iter()
            .map(|key| (key.to_owned(), format!("[test:game:1:{key}]")))
            .collect(),
        patched: None,
        patched_sha1: None,
    };
    let mut hashes = BTreeMap::new();
    let output = |key| dir.path().join(output_name(&plan, key).unwrap());
    for key in KEYS {
        let path = output(key);
        if matches!(key, "MAPPINGS" | "MERGED_MAPPINGS") {
            fs::write(&path, b"original").unwrap();
        } else {
            let mut jar = ZipWriter::new(fs::File::create(&path).unwrap());
            jar.start_file("Game.class", SimpleFileOptions::default())
                .unwrap();
            jar.write_all(b"\xca\xfe\xba\xbe\0\0\0\x34\0\x01").unwrap();
            jar.finish().unwrap();
        }
        hashes.insert(key, digest(&path).unwrap());
    }
    let mappings = output("MAPPINGS");
    let patched = output("PATCHED");
    let receipt = dir.path().join("receipt.json");
    fs::write(&receipt, serde_json::to_vec(&hashes).unwrap()).unwrap();
    assert!(cached(&plan, dir.path()));

    fs::write(&mappings, b"modified").unwrap();
    assert!(!cached(&plan, dir.path()));
    plan.data
        .insert("MAPPINGS_SHA".into(), hashes["MAPPINGS"].clone());
    hashes.insert("MAPPINGS", digest(&mappings).unwrap());
    fs::write(&receipt, serde_json::to_vec(&hashes).unwrap()).unwrap();
    assert!(!cached(&plan, dir.path()));

    plan.data.remove("MAPPINGS_SHA");
    assert!(cached(&plan, dir.path()));
    fs::write(&patched, b"invalid jar").unwrap();
    hashes.insert("PATCHED", digest(&patched).unwrap());
    fs::write(&receipt, serde_json::to_vec(&hashes).unwrap()).unwrap();
    assert!(!cached(&plan, dir.path()));
}

#[cfg(all(test, target_os = "linux"))]
mod live {
    use super::*;

    // Exercise real processor pipelines without downloading unrelated game assets.
    #[tokio::test]
    #[ignore = "requires live repositories, Bubblewrap, user namespaces and JDKs 17 and 21"]
    async fn real_client_processors_and_cached_repair() {
        let temp = tempfile::tempdir().unwrap();
        let mut session =
            Session::from_profile(basalt_platform::Profile::for_test(temp.path()).unwrap())
                .unwrap();
        for (kind, game, version) in [
            ("forge", "1.20.1", "47.3.0"),
            ("neoforge", "1.21.1", "21.1.172"),
        ] {
            let instance = session
                .create_instance(
                    kind,
                    game,
                    crate::Loader::Modded {
                        kind: kind.into(),
                        version: version.into(),
                    },
                    false,
                )
                .await
                .unwrap()
                .value;
            let plan = session
                .plan_install(&instance.id, false)
                .await
                .unwrap()
                .value;
            let archive = plan.loader.installer().unwrap();
            let deps = &archive.plan.dependencies;
            let objects: Vec<_> = plan
                .objects()
                .unwrap()
                .into_iter()
                .filter(|o| match o.cache {
                    Cache::Client | Cache::Mappings => true,
                    Cache::Libraries => deps.values().any(|dep| dep.sha1 == o.sha1),
                    _ => false,
                })
                .collect();
            let batch = Batch {
                resource: &instance.id,
                kind: "installer-test",
                total_bytes: objects.iter().map(|o| o.size).sum(),
                offline: false,
            };
            session
                .fetch_objects(
                    batch,
                    objects.into_iter(),
                    std::future::pending(),
                    |_| {},
                    async { Ok(|| Ok(())) },
                )
                .await
                .unwrap();
            let runtimes = basalt_java::discover_installer(session.root())
                .await
                .unwrap();
            let runtime = basalt_java::select(&runtimes, plan.version.java_major()).unwrap();
            plan.run_processors(archive, Some(&runtime.path))
                .await
                .unwrap();
            plan.run_processors(archive, None).await.unwrap();
            eprintln!("Verified {} and its cached repair", archive.plan.id);
        }
    }
}
