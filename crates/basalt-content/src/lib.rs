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
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Invalid project ID")]
    Id,
    #[error("Invalid project response: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Unexpected or duplicate project")]
    Unexpected,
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
    id: u64,
    name: String,
    slug: Option<String>,
    #[serde(default)]
    summary: String,
    #[serde(default, rename = "downloadCount")]
    downloads: f64,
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
            },
        );
    }
    Ok(results)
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
