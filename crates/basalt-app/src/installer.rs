use crate::{Error, Installer, InstallerSide, LoaderKind, Session};
use sha1::{Digest, Sha1};
use std::io::{Cursor, Read};
use zip::ZipArchive;

fn entry(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    limit: u64,
) -> Result<Vec<u8>, Error> {
    let file = archive.by_name(name).map_err(|_| Error::InstallerArchive)?;
    if !file.is_file() || file.is_symlink() || file.size() > limit {
        return Err(Error::InstallerArchive);
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Error::InstallerArchive)?;
    if bytes.len() as u64 > limit {
        return Err(Error::InstallerArchive);
    }
    Ok(bytes)
}

pub(super) struct Archive {
    pub plan: Installer,
    pub hash: String,
    pub bytes: Vec<u8>,
}

impl Archive {
    pub fn patch(&self) -> Result<Vec<u8>, Error> {
        let mut archive = ZipArchive::new(Cursor::new(self.bytes.as_slice()))
            .map_err(|_| Error::InstallerArchive)?;
        entry(&mut archive, "data/client.lzma", 32 << 20)
    }
}

impl Session {
    pub async fn inspect_installer(
        &self,
        kind: LoaderKind,
        game: &str,
        version: &str,
        side: InstallerSide,
        offline: bool,
    ) -> Result<Installer, Error> {
        Ok(self
            .installer_archive(kind, game, version, side, offline, None)
            .await?
            .plan)
    }

    pub(super) async fn installer_archive(
        &self,
        kind: LoaderKind,
        game: &str,
        version: &str,
        side: InstallerSide,
        offline: bool,
        pinned: Option<&str>,
    ) -> Result<Archive, Error> {
        let url = kind.installer_url(&self.endpoints, game, version)?;
        let key = match side {
            InstallerSide::Client => format!("installer/client/{url}"),
            InstallerSide::Server => format!("installer/server/{url}"),
        };
        let (hash, bytes) = if offline {
            let hash = if let Some(pin) = pinned {
                pin.as_bytes().to_vec()
            } else {
                self.storage
                    .metadata(&key)?
                    .ok_or_else(|| Error::NotCached(url.to_string()))?
            };
            let hash = String::from_utf8(hash).map_err(|_| Error::InstallerArchive)?;
            let bytes = self
                .storage
                .metadata(&format!("installer/archive/{hash}"))?
                .ok_or_else(|| Error::NotCached(url.to_string()))?;
            (hash, bytes)
        } else {
            let hash = self.fetch(&format!("{url}.sha1"), 45).await?;
            let hash = std::str::from_utf8(&hash)
                .map_err(|_| Error::InstallerArchive)?
                .trim()
                .to_ascii_lowercase();
            if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(Error::InstallerArchive);
            }
            let bytes = match self
                .storage
                .metadata(&format!("installer/archive/{hash}"))?
            {
                Some(bytes) if format!("{:x}", Sha1::digest(&bytes)) == hash => bytes,
                _ => self.fetch(url.as_str(), 120).await?,
            };
            (hash, bytes)
        };
        if format!("{:x}", Sha1::digest(&bytes)) != hash {
            return Err(Error::InstallerArchive);
        }
        let mut archive =
            ZipArchive::new(Cursor::new(bytes.as_slice())).map_err(|_| Error::InstallerArchive)?;
        let profile = entry(&mut archive, "install_profile.json", 4 << 20)?;
        let launch = entry(&mut archive, "version.json", 4 << 20)?;
        let plan = Installer::parse(
            kind,
            game,
            version,
            side,
            &self.endpoints,
            &profile,
            &launch,
        )?;
        if side == InstallerSide::Client
            && entry(&mut archive, "data/client.lzma", 32 << 20)?.is_empty()
        {
            return Err(Error::InstallerArchive);
        }
        if !offline {
            self.storage
                .cache_metadata(&format!("installer/archive/{hash}"), &bytes)?;
            self.storage.cache_metadata(&key, hash.as_bytes())?;
        }
        Ok(Archive { plan, hash, bytes })
    }
}
