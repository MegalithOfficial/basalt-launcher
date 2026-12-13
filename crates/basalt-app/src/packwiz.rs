use crate::{Endpoints, Error, Session};
use basalt_core::Url;
use basalt_modpacks::{Error as PackError, File, Metafile, Pack};
use basalt_network::MAX_METADATA_BYTES;
use futures_util::{StreamExt, TryStreamExt, stream};
use std::path::PathBuf;
use tokio::{fs, io::AsyncReadExt};

pub struct PackPreview {
    pub pack: Pack,
    pub files: Vec<File>,
    /// Each metafile retains its original position in the index.
    pub metadata: Vec<(usize, Metafile)>,
}

enum Source {
    Local(PathBuf),
    Remote(Url),
}

impl Source {
    async fn open(raw: &str) -> Result<Self, Error> {
        if raw.contains("://") {
            Ok(Self::Remote(Endpoints::packwiz_source(raw)?))
        } else {
            Ok(Self::Local(
                fs::canonicalize(raw).await.map_err(Error::PackFile)?,
            ))
        }
    }

    // Child paths have already passed packwiz component validation.
    fn child(&self, name: &str) -> Result<Self, Error> {
        match self {
            Self::Local(path) => Ok(Self::Local(
                path.parent().ok_or(PackError::Path)?.join(name),
            )),
            Self::Remote(url) => {
                let mut child = url.clone();
                child
                    .path_segments_mut()
                    .map_err(|_| PackError::Path)?
                    .pop()
                    .extend(name.split('/'));
                Ok(Self::Remote(child))
            }
        }
    }

    async fn read(&self, session: &Session) -> Result<Vec<u8>, Error> {
        match self {
            Self::Remote(url) => session.fetch(url.as_str(), 105).await,
            Self::Local(path) => {
                if fs::canonicalize(path).await.map_err(Error::PackFile)? != *path
                    || !fs::metadata(path).await.map_err(Error::PackFile)?.is_file()
                {
                    return Err(PackError::Path.into());
                }
                let file = fs::File::open(path).await.map_err(Error::PackFile)?;
                let mut bytes = Vec::new();
                file.take(MAX_METADATA_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
                    .await
                    .map_err(Error::PackFile)?;
                if bytes.len() > MAX_METADATA_BYTES {
                    return Err(basalt_network::Error::TooLarge.into());
                }
                Ok(bytes)
            }
        }
    }
}

impl Session {
    pub async fn inspect_packwiz(&self, raw: &str) -> Result<PackPreview, Error> {
        let source = Source::open(raw).await?;
        let pack = Pack::parse(&source.read(self).await?)?;
        let index = source.child(&pack.index.file)?;
        let files = pack.files(&index.read(self).await?)?;
        let metadata = stream::iter(files.iter().enumerate().filter(|(_, entry)| entry.metafile))
            .map(|(position, file)| {
                let source = &source;
                async move {
                    let bytes = source.child(&file.file)?.read(self).await?;
                    Ok::<_, Error>((position, file.metadata(&bytes)?))
                }
            })
            .buffered(basalt_network::MAX_CONCURRENT_REQUESTS)
            .try_collect()
            .await?;
        Ok(PackPreview {
            pack,
            files,
            metadata,
        })
    }
}
