use crate::{
    CacheProgress, Endpoints, Error, Instance, Metadata, Session,
    assets::{Batch, Cache, Object},
};
use basalt_minecraft::{AssetPlan, LibraryTarget, Version};
use basalt_platform::check_local_path;
use sha1::{Digest, Sha1};
use std::{
    fs,
    io::{self, Write},
    path::{Component, Path, PathBuf},
};

mod projections;

pub struct InstallPlan {
    root: PathBuf,
    instance: Instance,
    endpoints: Endpoints,
    version: Version,
    assets: AssetPlan,
    index: Vec<u8>,
    offline: bool,
}

#[derive(Default, Debug)]
pub struct InstallPreview {
    pub files: usize,
    pub missing: Vec<PathBuf>,
    pub missing_bytes: u64,
    pub copy_bytes: u64,
    pub index_bytes: u64,
}

pub(super) fn check_path(root: &Path, path: &Path) -> io::Result<()> {
    let invalid = || io::Error::other("Invalid installation path");
    let mut current = root.to_owned();
    for part in path.strip_prefix(root).map_err(|_| invalid())?.components() {
        let Component::Normal(name) = part else {
            return Err(invalid());
        };
        current.push(name);
        check_local_path(&current)?;
    }
    Ok(())
}

fn write_verified(root: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    check_path(root, path)?;
    if fs::read(path).is_ok_and(|current| current == bytes) {
        return Ok(());
    }
    let folder = path.parent().unwrap();
    fs::create_dir_all(folder)?;
    let mut temp = tempfile::NamedTempFile::new_in(folder)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

impl Session {
    pub async fn plan_install(
        &self,
        id: &str,
        offline: bool,
    ) -> Result<Metadata<InstallPlan>, Error> {
        let instance = self.instance(id)?;
        let requested = instance
            .versions
            .get("minecraft")
            .ok_or_else(|| Error::MissingMinecraft(id.into()))?;
        if instance.versions.len() != 1 {
            return Err(Error::UnsupportedLoader);
        }
        if !basalt_instances::layout(self.root(), &instance)
            .map_err(Error::Instance)?
            .game_present
        {
            return Err(Error::InvalidInstallPlan);
        }
        let pinned = instance.installed_metadata_sha1.as_ref().filter(|_| {
            offline && instance.installed_versions.as_ref() == Some(&instance.versions)
        });
        let (version, mut warnings) = if let Some(hash) = pinned {
            let bytes = self
                .storage
                .metadata(&format!("mojang/installed/{hash}"))?
                .ok_or_else(|| Error::NotCached(requested.clone()))?;
            (
                Version::verify_snapshot(requested, hash, &bytes, &self.endpoints)?,
                Vec::new(),
            )
        } else {
            let result = self.version(requested, offline).await?;
            (result.value, result.warnings)
        };
        let snapshot = self.asset_snapshot(&version, offline).await?;
        warnings.extend(snapshot.warnings);
        let (assets, index) = snapshot.value;
        let plan = InstallPlan {
            root: self.root().into(),
            instance,
            endpoints: self.endpoints.clone(),
            version,
            assets,
            index,
            offline,
        };
        plan.validate_paths()?;
        Ok(Metadata {
            value: plan,
            warnings,
        })
    }

    pub async fn install_instance(
        &mut self,
        plan: InstallPlan,
        cancel: impl Future<Output = ()>,
        report: impl FnMut(CacheProgress),
    ) -> Result<CacheProgress, Error> {
        if plan.root != self.root() || plan.endpoints != self.endpoints {
            return Err(Error::InvalidInstallPlan);
        }
        plan.check_instance()?;
        tokio::pin!(cancel);
        tokio::select! {
            biased;
            _ = &mut cancel => return Err(Error::Cancelled),
            result = plan.project(false) => result?,
        };
        let objects = plan.objects()?;
        let total_bytes = objects
            .iter()
            .try_fold(0u64, |sum, obj| sum.checked_add(obj.size))
            .ok_or(basalt_minecraft::Error::Version)?;
        let batch = Batch {
            resource: &plan.instance.id,
            kind: "minecraft-install",
            total_bytes,
            offline: plan.offline,
        };
        let storage = self.storage.clone();
        self.fetch_objects(batch, objects.into_iter(), cancel, report, async {
            let hash = format!("{:x}", Sha1::digest(plan.version.source()));
            storage.cache_metadata(&format!("mojang/installed/{hash}"), plan.version.source())?;
            let index_hash = plan.version.asset_index()?.sha1();
            storage.cache_metadata(&format!("mojang/assets/{index_hash}"), &plan.index)?;
            plan.check_instance()?;
            write_verified(&plan.root, &plan.index_path()?, &plan.index)
                .map_err(Error::CacheFile)?;
            plan.project(true).await?;
            let mut updated = plan.instance.clone();
            updated.installed_versions = Some(updated.versions.clone());
            updated.launch_version = Some(plan.version.id.clone());
            updated.installed_metadata_sha1 = Some(hash);
            if !basalt_instances::layout(&plan.root, &updated)
                .map_err(Error::Instance)?
                .game_present
            {
                return Err(Error::InvalidInstallPlan);
            }
            let root = &plan.root;
            let instance = &plan.instance;
            Ok(move || basalt_instances::save(root, instance, &updated).map_err(Error::Instance))
        })
        .await
    }
}

impl InstallPlan {
    fn check_instance(&self) -> Result<(), Error> {
        if basalt_instances::get(&self.root, &self.instance.id)
            .map_err(Error::Instance)?
            .as_ref()
            != Some(&self.instance)
            || !basalt_instances::layout(&self.root, &self.instance)
                .map_err(Error::Instance)?
                .game_present
        {
            return Err(Error::InvalidInstallPlan);
        }
        Ok(())
    }

    fn index_path(&self) -> Result<PathBuf, Error> {
        Ok(self
            .view()?
            .join("indexes")
            .join(format!("{}.json", self.assets.id)))
    }

    fn view(&self) -> Result<PathBuf, Error> {
        Ok(self
            .root
            .join("assets/views")
            .join(self.version.asset_index()?.sha1()))
    }

    fn objects(&self) -> Result<Vec<Object<'_>>, Error> {
        let client = self.version.client()?;
        let mut objects = vec![Object {
            cache: Cache::Client,
            sha1: &client.sha1,
            size: client.size,
            url: client.url.clone(),
        }];
        if let Some(log) = self.version.logging() {
            objects.push(Object {
                cache: Cache::Logging,
                sha1: &log.file.sha1,
                size: log.file.size,
                url: log.file.url.clone(),
            });
        }
        let os = basalt_platform::os_version();
        let libs = self.version.libraries(LibraryTarget {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            version: os.as_deref(),
        })?;
        objects.extend(libs.files.values().map(|file| Object {
            cache: Cache::Libraries,
            sha1: &file.sha1,
            size: file.size,
            url: file.url.clone(),
        }));
        objects.extend(self.assets.objects.iter().map(|asset| Object {
            cache: Cache::Assets,
            sha1: asset.sha1(),
            size: asset.size,
            url: asset.url(&self.endpoints),
        }));
        Ok(objects)
    }

    pub async fn preview(&self) -> Result<InstallPreview, Error> {
        let objects = self.objects()?;
        let mut preview = InstallPreview {
            files: objects.len(),
            copy_bytes: self.project(false).await?,
            ..Default::default()
        };
        let index_path = self.index_path()?;
        check_path(&self.root, &index_path).map_err(Error::CacheFile)?;
        if !fs::read(&index_path).is_ok_and(|bytes| bytes == self.index) {
            preview.index_bytes = self.index.len() as u64;
        }
        for object in objects {
            let path = object.path(&self.root);
            check_path(&self.root, &path).map_err(Error::CacheFile)?;
            match tokio::fs::File::open(&path).await {
                Ok(mut file) => {
                    if object.artifact().matches(&mut file).await? {
                        continue;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::CacheFile(e)),
            }
            let partial = object.partial(&path);
            check_local_path(&partial).map_err(Error::CacheFile)?;
            if let Ok(mut file) = tokio::fs::File::open(&partial).await
                && object.artifact().matches(&mut file).await?
            {
                continue;
            }
            preview.missing_bytes = preview
                .missing_bytes
                .checked_add(object.size)
                .ok_or(basalt_minecraft::Error::Version)?;
            preview.missing.push(path);
        }
        Ok(preview)
    }
}
