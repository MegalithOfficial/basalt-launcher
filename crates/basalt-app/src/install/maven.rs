use super::*;

#[derive(Default)]
pub(super) struct MavenStage {
    pub private: std::collections::BTreeMap<String, String>,
    pub verified: Vec<(usize, String)>,
    pub files: Vec<(tempfile::NamedTempFile, PathBuf)>,
}

impl InstallPlan {
    pub(super) fn extra_bytes(&self, verified: bool) -> Result<u64, Error> {
        self.loader
            .profile()
            .into_iter()
            .flat_map(|p| &p.libraries)
            .filter(|lib| lib.sha1.is_none() && lib.has_sha2() == verified)
            .try_fold(0u64, |n, lib| n.checked_add(lib.size?))
            .ok_or_else(|| basalt_minecraft::Error::Loader.into())
    }

    pub(crate) fn verify_sha2(
        lib: &basalt_minecraft::loaders::MavenLibrary,
        path: &Path,
    ) -> Result<(), Error> {
        use sha2::{Digest, Sha256, Sha512};
        fn matches(hex: &str, bytes: &[u8]) -> bool {
            hex.len() == bytes.len() * 2
                && bytes
                    .iter()
                    .enumerate()
                    .all(|(i, value)| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16) == Ok(*value))
        }
        let mut file = fs::File::open(path).map_err(Error::CacheFile)?;
        let mut buf = [0u8; 32768];
        let mut sha256 = Sha256::new();
        let mut sha512 = Sha512::new();
        loop {
            let n = io::Read::read(&mut file, &mut buf).map_err(Error::CacheFile)?;
            if n == 0 {
                break;
            }
            sha256.update(&buf[..n]);
            sha512.update(&buf[..n]);
        }
        if lib
            .sha256
            .as_ref()
            .is_some_and(|h| !matches(h, &sha256.finalize()))
            || lib
                .sha512
                .as_ref()
                .is_some_and(|h| !matches(h, &sha512.finalize()))
        {
            return Err(Error::InvalidChecksum(lib.name.clone()));
        }
        Ok(())
    }

    pub(super) async fn stage_maven(
        &self,
        network: &tokio::sync::OnceCell<basalt_network::Network>,
    ) -> Result<MavenStage, Error> {
        let mut stage = MavenStage::default();
        let folder = self.root.join("private-libraries").join(&self.instance.id);
        for (index, lib) in self
            .loader
            .profile()
            .into_iter()
            .flat_map(|p| &p.libraries)
            .enumerate()
            .filter(|(_, lib)| lib.sha1.is_none())
        {
            let size = lib
                .size
                .ok_or_else(|| Error::InvalidChecksum(lib.name.clone()))?;
            let url = lib.artifact_url(&self.endpoints)?;
            check_path(&self.root, &folder).map_err(Error::CacheFile)?;
            fs::create_dir_all(&folder).map_err(Error::CacheFile)?;
            let temp = tempfile::NamedTempFile::new_in(&folder).map_err(Error::CacheFile)?;
            let mut file = tokio::fs::File::from_std(temp.reopen().map_err(Error::CacheFile)?);
            let net = network
                .get_or_try_init(|| async { basalt_network::Network::new() })
                .await?;
            net.download_fresh(url.as_str(), &mut file, size).await?;
            file.sync_all().await.map_err(Error::CacheFile)?;
            drop(file);
            if temp.as_file().metadata().map_err(Error::CacheFile)?.len() != size {
                return Err(Error::InvalidChecksum(lib.name.clone()));
            }
            // Only a publisher-verified artifact can enter the shared store.
            if lib.has_sha2() {
                Self::verify_sha2(lib, temp.path())?;
            }
            let mut hasher = Sha1::new();
            io::copy(&mut temp.reopen().map_err(Error::CacheFile)?, &mut hasher)
                .map_err(Error::CacheFile)?;
            let digest = format!("{:x}", hasher.finalize());
            let path = if lib.has_sha2() {
                stage.verified.push((index, digest.clone()));
                crate::assets::library_path(&self.root.join("libraries"), &digest)
            } else {
                stage.private.insert(lib.name.clone(), digest.clone());
                folder.join(format!("{digest}.jar"))
            };
            check_path(&self.root, &path).map_err(Error::CacheFile)?;
            fs::create_dir_all(path.parent().unwrap()).map_err(Error::CacheFile)?;
            stage.files.push((temp, path));
        }
        Ok(stage)
    }
}
