use crate::{Error, Metadata, Session};
use basalt_minecraft::loaders::{Catalog, LoaderKind, MavenLibrary, Profile};
use futures_util::{StreamExt, TryStreamExt, stream};
use sha1::{Digest, Sha1};
use std::collections::HashSet;

impl Session {
    pub async fn loader_versions(
        &self,
        game: &str,
        kinds: &[LoaderKind],
        offline: bool,
    ) -> Vec<(LoaderKind, Result<Metadata<Catalog>, Error>)> {
        let kinds = if kinds.is_empty() {
            &LoaderKind::ALL
        } else {
            kinds
        };
        let mut seen = HashSet::new();
        stream::iter(kinds.iter().copied().filter(|k| seen.insert(*k)))
            .map(|kind| async move {
                let result = async {
                    let source = kind.catalog_url(&self.endpoints, game)?;
                    self.loader_metadata(
                        &format!("catalog/{}", kind.name()),
                        source.as_str(),
                        offline,
                        |bytes| Ok(kind.catalog(&self.endpoints, game, bytes)?),
                    )
                    .await
                }
                .await;
                (kind, result)
            })
            .buffered(basalt_network::MAX_CONCURRENT_REQUESTS)
            .collect()
            .await
    }

    async fn loader_metadata<T>(
        &self,
        kind: &str,
        url: &str,
        offline: bool,
        parse: impl Fn(&[u8]) -> Result<T, Error>,
    ) -> Result<Metadata<T>, Error> {
        let key = format!("loader/{kind}/{url}");
        let cached = || -> Result<T, Error> {
            let bytes = self
                .storage
                .metadata(&key)?
                .ok_or_else(|| Error::NotCached(url.into()))?;
            parse(&bytes)
        };
        if offline {
            return Ok(Metadata {
                value: cached()?,
                warnings: vec![],
            });
        }
        let result = self
            .fetch(url, 45)
            .await
            .and_then(|bytes| Ok((parse(&bytes)?, bytes)));
        match result {
            Ok((value, bytes)) => {
                let mut warnings = vec![];
                if let Err(e) = self.storage.cache_metadata(&key, &bytes) {
                    warnings.push(format!("Could not cache {kind} ({e})."));
                }
                Ok(Metadata { value, warnings })
            }
            Err(error) => {
                let Ok(value) = cached() else {
                    return Err(error);
                };
                Ok(Metadata {
                    value,
                    warnings: vec![format!(
                        "Using cached {kind} after refresh failed ({error})."
                    )],
                })
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MavenPolicy {
    RequireChecksum,
    AllowMissingOnce,
}

pub(super) enum LoaderPlan {
    Vanilla,
    Profile(Profile),
    Installer(crate::installer::Archive),
}

impl LoaderPlan {
    pub fn profile(&self) -> Option<&Profile> {
        if let Self::Profile(profile) = self {
            Some(profile)
        } else {
            None
        }
    }
    pub fn installer(&self) -> Option<&crate::installer::Archive> {
        if let Self::Installer(archive) = self {
            Some(archive)
        } else {
            None
        }
    }
}

impl Session {
    pub(super) async fn resolve_loader(
        &self,
        instance: &crate::Instance,
        offline: bool,
        policy: MavenPolicy,
    ) -> Result<Metadata<LoaderPlan>, Error> {
        let mut extra = instance
            .versions
            .iter()
            .filter(|(name, _)| *name != "minecraft");
        let Some((name, version)) = extra.next() else {
            return Ok(Metadata {
                value: LoaderPlan::Vanilla,
                warnings: vec![],
            });
        };
        let kind: LoaderKind = name.parse()?;
        if extra.next().is_some() {
            return Err(Error::UnsupportedLoader);
        }
        let game = &instance.versions["minecraft"];
        let pinned = instance
            .installed_loader_sha1
            .as_deref()
            .filter(|_| instance.installed_versions.as_ref() == Some(&instance.versions));
        if matches!(kind, LoaderKind::Forge | LoaderKind::Neoforge) {
            let archive = self
                .installer_archive(
                    kind,
                    game,
                    version,
                    crate::InstallerSide::Client,
                    offline,
                    pinned,
                )
                .await?;
            let mut warnings = Vec::new();
            if archive.plan.patched_sha1.is_none() {
                warnings.push("No published patched client digest. Outputs are validated locally and kept private to this instance.".into());
            }
            return Ok(Metadata {
                value: LoaderPlan::Installer(archive),
                warnings,
            });
        }
        let url = kind.profile_url(&self.endpoints, game, version)?;
        let parse = |bytes: &[u8]| {
            Profile::parse(bytes, kind, game, version, &self.endpoints).map_err(Error::from)
        };
        let mut profile = if offline {
            let digest = pinned.ok_or_else(|| Error::NotCached(url.to_string()))?;
            let bytes = self
                .storage
                .metadata(&format!("loader/installed/{digest}"))?
                .ok_or_else(|| Error::NotCached(url.to_string()))?;
            if format!("{:x}", Sha1::digest(&bytes)) != *digest {
                return Err(basalt_minecraft::Error::Checksum.into());
            }
            parse(&bytes)?
        } else {
            parse(&self.fetch(url.as_str(), 45).await?)?
        };
        let mut warnings = Vec::new();
        if offline {
            for lib in &profile.libraries {
                if lib.sha1.is_none() || lib.size.is_none() {
                    return Err(Error::MissingChecksum(lib.name.clone()));
                }
            }
        } else {
            stream::iter(profile.libraries.iter_mut())
                .map(|lib| self.resolve_maven(lib, policy))
                .buffered(basalt_network::MAX_CONCURRENT_REQUESTS)
                .try_collect::<Vec<_>>()
                .await?;
            for lib in profile
                .libraries
                .iter()
                .filter(|lib| lib.sha1.is_none() && !lib.has_sha2())
            {
                warnings.push(format!("No published checksum for {}. This installation will use an unverified instance-private copy.",lib.name));
            }
        }
        Ok(Metadata {
            value: LoaderPlan::Profile(profile),
            warnings,
        })
    }

    async fn resolve_maven(
        &self,
        lib: &mut MavenLibrary,
        policy: MavenPolicy,
    ) -> Result<(), Error> {
        let url = lib.artifact_url(&self.endpoints)?;
        if lib.sha1.is_none() && !lib.has_sha2() {
            for (extension, len, slot) in [
                ("sha1", 40, &mut lib.sha1),
                ("sha256", 64, &mut lib.sha256),
                ("sha512", 128, &mut lib.sha512),
            ] {
                match self.fetch(&format!("{url}.{extension}"), 45).await {
                    Ok(bytes) => {
                        let value = std::str::from_utf8(&bytes)
                            .ok()
                            .map(str::trim)
                            .filter(|s| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit()))
                            .ok_or_else(|| Error::InvalidChecksum(lib.name.clone()))?;
                        *slot = Some(value.to_ascii_lowercase());
                        break;
                    }
                    Err(Error::Network(basalt_network::Error::Status(s)))
                        if matches!(s.as_u16(), 404 | 410) =>
                    {
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            if lib.sha1.is_none() && !lib.has_sha2() {
                if lib.md5.is_some() {
                    return Err(Error::InvalidChecksum(lib.name.clone()));
                }
                if policy != MavenPolicy::AllowMissingOnce {
                    return Err(Error::MissingChecksum(lib.name.clone()));
                }
            }
        }
        if lib.size.is_none() {
            let net = self
                .network
                .get_or_try_init(|| async { basalt_network::Network::new() })
                .await?;
            lib.size = Some(net.artifact_size(url.as_str()).await?);
        }
        Ok(())
    }
}
