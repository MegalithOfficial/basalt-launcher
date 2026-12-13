use crate::{Error, Session};
use basalt_content::{Project, project_query, projects};
use futures_util::{StreamExt, TryStreamExt, stream};
use std::collections::{HashMap, HashSet};

impl Session {
    /// One result per input ID. Missing projects retain their position.
    pub async fn modrinth_projects(&self, ids: &[&str]) -> Result<Vec<Option<Project>>, Error> {
        let mut seen = HashSet::new();
        let unique: Vec<_> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();
        // Keep encoded query strings small even through HTTP proxies.
        let batches: Vec<_> = unique
            .chunks(100)
            .map(|ids| {
                let url = self.endpoints.projects_url(&project_query(ids)?);
                Ok::<_, Error>((ids, url))
            })
            .collect::<Result<_, _>>()?;
        let results: Vec<_> = stream::iter(batches)
            .map(|(ids, url)| async move {
                let bytes = self.fetch(&url, 45).await?;
                Ok::<_, Error>(projects(ids, &bytes)?)
            })
            .buffered(basalt_network::MAX_CONCURRENT_REQUESTS)
            .try_collect()
            .await?;
        let projects: HashMap<_, _> = results.into_iter().flatten().collect();
        Ok(ids.iter().map(|id| projects.get(*id).cloned()).collect())
    }

    pub async fn curseforge_projects(
        &self,
        ids: &[u64],
        official_key: Option<&str>,
    ) -> Result<Vec<Option<Project>>, Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut seen = HashSet::new();
        let unique: Vec<_> = ids.iter().copied().filter(|id| seen.insert(*id)).collect();
        let url = self.endpoints.curseforge_projects_url();
        let batches: Vec<_> = unique
            .chunks(50)
            .map(|ids| Ok::<_, Error>((ids, basalt_content::curse_query(ids)?)))
            .collect::<Result<_, _>>()?;
        let results = self
            .curse_batches(&url, official_key, batches, basalt_content::curse_projects)
            .await?;
        let projects: HashMap<_, _> = results.into_iter().flatten().collect();
        Ok(ids.iter().map(|id| projects.get(id).cloned()).collect())
    }

    pub(super) async fn curseforge_files(
        &self,
        files: &[(u64, u64)],
        official_key: Option<&str>,
    ) -> Result<HashMap<u64, basalt_content::CurseDownload>, Error> {
        if files.is_empty() {
            return Ok(HashMap::new());
        }
        let url = self.endpoints.curseforge_files_url();
        let batches = files
            .chunks(200)
            .map(|chunk| {
                let ids: Vec<_> = chunk.iter().map(|(id, _)| *id).collect();
                (chunk, basalt_content::file_query(&ids))
            })
            .collect();
        let results = self
            .curse_batches(&url, official_key, batches, basalt_content::file_downloads)
            .await?;
        Ok(results.into_iter().flatten().collect())
    }

    async fn curse_batches<I, T>(
        &self,
        url: &str,
        official_key: Option<&str>,
        batches: Vec<(&[I], String)>,
        parse: fn(&[I], &[u8]) -> Result<T, basalt_content::Error>,
    ) -> Result<Vec<T>, Error> {
        let key = if self.endpoints.official_curseforge() {
            Some(
                official_key
                    .filter(|key| !key.trim().is_empty())
                    .ok_or(Error::MissingKey)?,
            )
        } else {
            None
        };
        let net = self
            .network
            .get_or_try_init(|| async { basalt_network::Network::new() })
            .await?;
        stream::iter(batches)
            .map(|(ids, body)| async move {
                let bytes = tokio::time::timeout(
                    std::time::Duration::from_secs(105),
                    net.query_json(url, &body, key),
                )
                .await
                .map_err(|_| Error::MetadataTimeout)??;
                Ok(parse(ids, &bytes)?)
            })
            .buffered(basalt_network::MAX_CONCURRENT_REQUESTS)
            .try_collect()
            .await
    }
}
