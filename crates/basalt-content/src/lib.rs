//! Modrinth and CurseForge project lookups. Preserve the caller's order even for partial responses.
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Deserialize, Clone)]
pub struct Project {
    pub id: String,
    pub title: String,
    pub slug: String,
    pub description: String,
    pub downloads: u64,
    #[serde(skip)]
    pub website: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Invalid project ID")]
    Id,
    #[error("Invalid project response: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Unexpected or duplicate project")]
    Unexpected,
    #[error("Missing, duplicate or mismatched CurseForge file {0}")]
    File(u64),
    #[error("Missing CurseForge project page for project {0}")]
    MissingPage(u64),
}

pub fn project_query(ids: &[&str]) -> Result<String, Error> {
    if ids
        .iter()
        .any(|id| id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Err(Error::Id);
    }
    Ok(serde_json::to_string(ids)?)
}

pub fn projects(ids: &[&str], response: &[u8]) -> Result<HashMap<String, Project>, Error> {
    let projects: Vec<Project> = serde_json::from_slice(response)?;
    let mut results = HashMap::new();
    for project in projects {
        if project.title.contains(char::is_control)
            || project.slug.contains(char::is_control)
            || !ids.contains(&project.id.as_str())
            || results.insert(project.id.clone(), project).is_some()
        {
            return Err(Error::Unexpected);
        }
    }
    Ok(results)
}

#[derive(Deserialize)]
struct CurseResponse {
    data: Vec<CurseProject>,
}

#[derive(Deserialize)]
struct CurseProject {
    links: Option<Links>,
    id: u64,
    name: String,
    slug: Option<String>,
    #[serde(default)]
    summary: String,
    #[serde(default, rename = "downloadCount")]
    downloads: f64,
}

#[derive(Deserialize)]
struct Links {
    #[serde(rename = "websiteUrl")]
    website: Option<String>,
}

pub fn curse_query(ids: &[u64]) -> Result<String, Error> {
    if ids.contains(&0) {
        return Err(Error::Id);
    }
    Ok(serde_json::json!({"modIds": ids}).to_string())
}

pub fn curse_projects(ids: &[u64], bytes: &[u8]) -> Result<HashMap<u64, Project>, Error> {
    let response: CurseResponse = serde_json::from_slice(bytes)?;
    let mut results = HashMap::new();
    for item in response.data {
        if item.name.contains(char::is_control)
            || item
                .slug
                .as_ref()
                .is_some_and(|slug| slug.contains(char::is_control))
            || !ids.contains(&item.id)
            || results.contains_key(&item.id)
            || item.downloads < 0.0
        {
            return Err(Error::Unexpected);
        }
        results.insert(
            item.id,
            Project {
                id: item.id.to_string(),
                title: item.name,
                slug: item.slug.unwrap_or_default(),
                description: item.summary,
                downloads: item.downloads as u64,
                website: item.links.and_then(|links| links.website),
            },
        );
    }
    Ok(results)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CurseFile {
    id: u64,
    mod_id: u64,
    download_url: Option<String>,
    file_name: Option<String>,
    file_length: Option<u64>,
    #[serde(default)]
    hashes: Vec<FileHash>,
}

#[derive(Deserialize)]
struct FileHash {
    algo: u8,
    value: String,
}

#[derive(Debug, Clone)]
pub struct ManualFile {
    pub project_id: u64,
    pub file_id: u64,
    pub filename: String,
    pub size: Option<u64>,
    pub sha1: Option<String>,
}

#[derive(Debug)]
pub enum CurseDownload {
    Direct(String),
    Browser(ManualFile),
}

pub fn file_query(ids: &[u64]) -> String {
    serde_json::json!({"fileIds":ids}).to_string()
}

pub fn file_downloads(
    expected: &[(u64, u64)],
    bytes: &[u8],
) -> Result<HashMap<u64, CurseDownload>, Error> {
    #[derive(Deserialize)]
    struct Response {
        data: Vec<CurseFile>,
    }
    let response: Response = serde_json::from_slice(bytes)?;
    let mut urls = HashMap::new();
    for file in response.data {
        if !expected.contains(&(file.id, file.mod_id)) || urls.contains_key(&file.id) {
            return Err(Error::File(file.id));
        }
        let download = match file.download_url.filter(|url| !url.trim().is_empty()) {
            Some(url) => CurseDownload::Direct(url),
            None => {
                let filename = file
                    .file_name
                    .filter(|name| {
                        !name.trim().is_empty()
                            && !matches!(name.as_str(), "." | "..")
                            && !name.contains(['/', '\\', ':'])
                            && !name.contains(char::is_control)
                    })
                    .ok_or(Error::File(file.id))?;
                let sha1 = file
                    .hashes
                    .into_iter()
                    .find(|hash| hash.algo == 1)
                    .map(|hash| hash.value);
                if sha1
                    .as_ref()
                    .is_some_and(|s| s.len() != 40 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    return Err(Error::File(file.id));
                }
                CurseDownload::Browser(ManualFile {
                    project_id: file.mod_id,
                    file_id: file.id,
                    filename,
                    size: file.file_length,
                    sha1,
                })
            }
        };
        urls.insert(file.id, download);
    }
    for (id, _) in expected {
        if !urls.contains_key(id) {
            return Err(Error::File(*id));
        }
    }
    Ok(urls)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sparse_curseforge_rows_do_not_hide_other_results_or_allow_foreign_ids() {
        let data=br#"{"data":[{"id":1,"name":"A","slug":null},{"id":2,"name":"B","slug":"b","downloadCount":42}]}"#;
        let result = curse_projects(&[1, 2], data).unwrap();
        assert_eq!(result[&2].downloads, 42);
        assert_eq!(result[&1].slug, "");
        assert!(matches!(curse_projects(&[2], data), Err(Error::Unexpected)));
    }
}
