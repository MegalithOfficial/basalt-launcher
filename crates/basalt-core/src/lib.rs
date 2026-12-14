//! Service addresses shared by the application and provider crates.

use serde::{Deserialize, Serialize};
pub use url::Url;

const FORGE_MAVEN: &str = "https://maven.minecraftforge.net/";
const NEOFORGE_MAVEN: &str = "https://maven.neoforged.net/releases/";
const FABRIC_META: &str = "https://meta.fabricmc.net/v2/versions/loader/";
const QUILT_META: &str = "https://meta.quiltmc.org/v3/versions/loader/";
const FABRIC_MAVEN: &str = "https://maven.fabricmc.net/";
const QUILT_MAVEN: &str = "https://maven.quiltmc.org/repository/release/";
const FORGE_PROMOTIONS: &str =
    "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json";
const NEOFORGE_VERSIONS: &str =
    "https://maven.neoforged.net/api/maven/versions/releases/net/neoforged/neoforge";
const METADATA: &str = "https://piston-meta.mojang.com/";
const CURSEFORGE_WEB: &str = "https://www.curseforge.com/";
const CURSEFORGE: &str = "https://api.curseforge.com/v1/";
const MODRINTH_CDN: &str = "https://cdn.modrinth.com/";
const CURSEFORGE_CDN: &str = "https://mediafilez.forgecdn.net/";
const CURSEFORGE_EDGE: &str = "https://edge.forgecdn.net/";
const ADOPTIUM: &str = "https://api.adoptium.net/v3/";
const TEMURIN: &str = "https://github.com/adoptium/";
const RELEASE_ASSETS: &str = "https://release-assets.githubusercontent.com/";
const LIBRARIES: &str = "https://libraries.minecraft.net/";
const CLIENT: &str = "https://piston-data.mojang.com/";
const MANIFEST: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Endpoints {
    pub fabric_meta: Url,
    pub quilt_meta: Url,
    pub forge_maven: Url,
    pub neoforge_maven: Url,
    pub fabric_maven: Url,
    pub quilt_maven: Url,
    pub forge_promotions: Url,
    pub neoforge_versions: Url,
    pub manifest: Url,
    pub metadata: Url,
    pub adoptium: Url,
    pub temurin: Url,
    pub release_assets: Url,
    pub libraries: Url,
    pub client: Url,
    pub resources: Url,
    pub modrinth: Url,
    pub curseforge: Url,
    pub curseforge_web: Url,
    pub modrinth_cdn: Url,
    pub curseforge_cdn: Url,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            modrinth_cdn: Url::parse(MODRINTH_CDN).unwrap(),
            curseforge_cdn: Url::parse(CURSEFORGE_CDN).unwrap(),
            fabric_meta: Url::parse(FABRIC_META).unwrap(),
            quilt_meta: Url::parse(QUILT_META).unwrap(),
            forge_maven: Url::parse(FORGE_MAVEN).unwrap(),
            neoforge_maven: Url::parse(NEOFORGE_MAVEN).unwrap(),
            fabric_maven: Url::parse(FABRIC_MAVEN).unwrap(),
            quilt_maven: Url::parse(QUILT_MAVEN).unwrap(),
            forge_promotions: Url::parse(FORGE_PROMOTIONS).unwrap(),
            neoforge_versions: Url::parse(NEOFORGE_VERSIONS).unwrap(),
            manifest: Url::parse(MANIFEST).unwrap(),
            metadata: Url::parse(METADATA).unwrap(),
            adoptium: Url::parse(ADOPTIUM).unwrap(),
            temurin: Url::parse(TEMURIN).unwrap(),
            release_assets: Url::parse(RELEASE_ASSETS).unwrap(),
            libraries: Url::parse(LIBRARIES).unwrap(),
            client: Url::parse(CLIENT).unwrap(),
            resources: Url::parse("https://resources.download.minecraft.net/").unwrap(),
            curseforge_web: Url::parse(CURSEFORGE_WEB).unwrap(),
            curseforge: Url::parse(CURSEFORGE).unwrap(),
            modrinth: Url::parse("https://api.modrinth.com/v2/").unwrap(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "Invalid {0} URL. Use HTTPS or an HTTP loopback address without credentials, query or fragment."
)]
pub struct InvalidEndpoint(pub &'static str);

pub fn local_http(url: &Url) -> bool {
    url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
}

fn safe(url: &Url) -> bool {
    (url.scheme() == "https" || local_http(url))
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.query().is_none()
}

fn append(base: &Url, path: &str) -> Url {
    let mut url = base.clone();
    url.set_path(&format!(
        "{}/{}",
        base.path().trim_end_matches('/'),
        path.trim_start_matches('/')
    ));
    url
}

fn route(raw: &str, base: &Url, default: &str, legacy: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    if !safe(&url) || url.path() == "/" {
        return None;
    }
    let prefix = format!("{}/", base.path().trim_end_matches('/'));
    if url.origin() == base.origin() && url.path().starts_with(&prefix) && url.path() != prefix {
        return Some(url.into());
    }
    if !url.as_str().starts_with(default) && !url.as_str().starts_with(legacy) {
        return None;
    }
    Some(if base.as_str() == default {
        url.into()
    } else {
        append(
            base,
            url.as_str().strip_prefix(default).unwrap_or(url.path()),
        )
        .into()
    })
}

impl Endpoints {
    pub fn validate(&self) -> Result<(), InvalidEndpoint> {
        for (key, url) in [
            ("fabric-meta", &self.fabric_meta),
            ("quilt-meta", &self.quilt_meta),
            ("forge-maven", &self.forge_maven),
            ("neoforge-maven", &self.neoforge_maven),
            ("fabric-maven", &self.fabric_maven),
            ("quilt-maven", &self.quilt_maven),
            ("forge-promotions", &self.forge_promotions),
            ("neoforge-versions", &self.neoforge_versions),
            ("manifest", &self.manifest),
            ("metadata", &self.metadata),
            ("adoptium", &self.adoptium),
            ("temurin", &self.temurin),
            ("release-assets", &self.release_assets),
            ("libraries", &self.libraries),
            ("client", &self.client),
            ("resources", &self.resources),
            ("modrinth", &self.modrinth),
            ("curseforge", &self.curseforge),
            ("curseforge-web", &self.curseforge_web),
            ("modrinth-cdn", &self.modrinth_cdn),
            ("curseforge-cdn", &self.curseforge_cdn),
        ] {
            if !safe(url) {
                return Err(InvalidEndpoint(key));
            }
        }
        Ok(())
    }

    pub fn default_manifest(&self) -> bool {
        self.manifest.as_str() == MANIFEST
    }

    pub fn packwiz_source(raw: &str) -> Result<Url, InvalidEndpoint> {
        Url::parse(raw)
            .ok()
            .filter(safe)
            .ok_or(InvalidEndpoint("packwiz"))
    }

    pub fn metadata_url(&self, raw: &str) -> Option<String> {
        route(
            raw,
            &self.metadata,
            METADATA,
            "https://launchermeta.mojang.com/",
        )
    }

    pub fn java_releases(&self, major: u32, os: &str, arch: &str, image: &str) -> Url {
        let mut url = append(
            &self.adoptium,
            &format!("assets/feature_releases/{major}/ga"),
        );
        url.query_pairs_mut().extend_pairs([
            ("architecture", arch),
            ("heap_size", "normal"),
            ("image_type", image),
            ("jvm_impl", "hotspot"),
            ("os", os),
            ("page", "0"),
            ("page_size", "1"),
            ("project", "jdk"),
            ("sort_method", "DEFAULT"),
            ("sort_order", "DESC"),
            ("vendor", "eclipse"),
        ]);
        url
    }

    pub fn java_archive(&self, raw: &str, major: u32, filename: &str) -> Option<Url> {
        let url = Url::parse(raw).ok()?;
        if !safe(&url) {
            return None;
        }
        let prefix = format!("{}/", self.temurin.as_str().trim_end_matches('/'));
        let path = url
            .as_str()
            .strip_prefix(TEMURIN)
            .or_else(|| url.as_str().strip_prefix(&prefix))?;
        let suffix = path.strip_prefix(&format!("temurin{major}-binaries/releases/download/"))?;
        let (tag, name) = suffix.split_once('/')?;
        if tag.is_empty() || name != filename || name.contains('/') {
            return None;
        }
        Some(append(&self.temurin, path))
    }

    // A signed release URL is used as-is, never forwarded to another host.
    pub fn java_redirect(&self, from: &str, location: &str) -> Option<Url> {
        let url = Url::parse(location).ok()?;
        let prefix = format!("{}/", self.release_assets.path().trim_end_matches('/'));
        let base = format!("{}/", self.temurin.as_str().trim_end_matches('/'));
        (from.starts_with(&base)
            && (url.scheme() == "https" || (local_http(&url) && self.temurin.as_str() != TEMURIN))
            && url.origin() == self.release_assets.origin()
            && url.path().starts_with(&prefix)
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none())
        .then_some(url)
    }

    pub fn loader_repository(&self, raw: &str) -> Option<&Url> {
        let url = Url::parse(raw).ok()?;
        if !safe(&url) {
            return None;
        }
        [
            (FABRIC_MAVEN, &self.fabric_maven),
            (QUILT_MAVEN, &self.quilt_maven),
            (LIBRARIES, &self.libraries),
        ]
        .into_iter()
        .find_map(|(official, configured)| {
            let value = url.as_str().trim_end_matches('/');
            (value == official.trim_end_matches('/')
                || value == configured.as_str().trim_end_matches('/'))
            .then_some(configured)
        })
    }

    pub fn installer_dependency(&self, raw: &str) -> Option<String> {
        route(raw, &self.forge_maven, FORGE_MAVEN, FORGE_MAVEN)
            .or_else(|| route(raw, &self.neoforge_maven, NEOFORGE_MAVEN, NEOFORGE_MAVEN))
            .or_else(|| self.library_url(raw))
    }

    pub fn library_url(&self, raw: &str) -> Option<String> {
        route(raw, &self.libraries, LIBRARIES, LIBRARIES)
    }

    pub fn client_url(&self, raw: &str) -> Option<String> {
        route(raw, &self.client, CLIENT, "https://launcher.mojang.com/")
    }

    pub fn asset_url(&self, prefix: &str, hash: &str) -> String {
        append(&self.resources, &format!("{prefix}/{hash}")).into()
    }

    /// Project links come from the API, potentially through a mirror. Only
    /// map official Minecraft project paths onto the configured web origin.
    pub fn curseforge_page(&self, website: &str, file_id: u64) -> Result<Url, InvalidEndpoint> {
        let invalid = InvalidEndpoint("CurseForge project page");
        let url = Url::parse(website).map_err(|_| InvalidEndpoint("CurseForge project page"))?;
        let parts: Vec<_> = url.path().trim_end_matches('/').split('/').collect();
        if !safe(&url)
            || url.scheme() != "https"
            || url.port().is_some()
            || !matches!(
                url.host_str(),
                Some("www.curseforge.com" | "curseforge.com")
            )
            || !matches!(parts.as_slice(), ["", "minecraft", _, _])
            || !parts[2..].iter().all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
            || file_id == 0
        {
            return Err(invalid);
        }
        Ok(append(
            &self.curseforge_web,
            &format!("{}/download/{file_id}", url.path().trim_end_matches('/')),
        ))
    }

    pub fn curseforge_files_url(&self) -> String {
        append(&self.curseforge, "mods/files").into()
    }

    /// Keep signed query strings on artifact URLs without persisting them.
    pub fn packwiz_download(
        &self,
        raw: &str,
        allow_loopback: bool,
    ) -> Result<Url, InvalidEndpoint> {
        let url = Url::parse(raw).map_err(|_| InvalidEndpoint("packwiz download"))?;
        if (url.scheme() != "https" && !(allow_loopback && local_http(&url)))
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || (!allow_loopback
                && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
        {
            return Err(InvalidEndpoint("packwiz download"));
        }
        // Signed requests are tied to their original authority.
        if url.query().is_none() {
            for (base, default, legacy) in [
                (&self.modrinth_cdn, MODRINTH_CDN, MODRINTH_CDN),
                (&self.curseforge_cdn, CURSEFORGE_CDN, CURSEFORGE_EDGE),
            ] {
                if base.as_str() != default
                    && (url.as_str().starts_with(default) || url.as_str().starts_with(legacy))
                {
                    return Ok(append(base, url.path()));
                }
            }
        }
        Ok(url)
    }

    pub fn curseforge_fallback(&self, url: &Url) -> Option<Url> {
        (url.as_str().starts_with(CURSEFORGE_EDGE) && url.query().is_none())
            .then(|| append(&self.curseforge_cdn, url.path()))
    }

    pub fn curseforge_projects_url(&self) -> String {
        append(&self.curseforge, "mods").into()
    }

    pub fn official_curseforge(&self) -> bool {
        self.curseforge.as_str().trim_end_matches('/') == CURSEFORGE.trim_end_matches('/')
    }

    pub fn projects_url(&self, ids_json: &str) -> String {
        let mut url = append(&self.modrinth, "projects");
        url.query_pairs_mut().append_pair("ids", ids_json);
        url.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routing_preserves_prefix_and_escaping_and_rejects_foreign_origins() {
        let endpoints = Endpoints {
            metadata: "https://piston-meta.mojang.com/mirror/".parse().unwrap(),
            client: "https://proxy.example.org:8443/files".parse().unwrap(),
            ..Default::default()
        };
        let expected = "https://piston-meta.mojang.com/mirror/a%20b";
        for raw in ["https://PISTON-META.MOJANG.COM:443/a%20b", expected] {
            assert_eq!(endpoints.metadata_url(raw).as_deref(), Some(expected));
        }
        assert_eq!(
            endpoints
                .client_url("https://launcher.mojang.com//dir/test.jar")
                .as_deref(),
            Some("https://proxy.example.org:8443/files/dir/test.jar")
        );
        for raw in [
            "https://proxy.example.org:8443/files2/test",
            "https://launcher.mojang.com.evil.example/file",
            "https://user@launcher.mojang.com/file",
            "http://127.0.0.1/file",
        ] {
            assert!(endpoints.client_url(raw).is_none());
        }
    }
}

#[cfg(test)]
mod java_tests {
    use super::*;
    #[test]
    fn temurin_archive_and_signed_redirects_reject_foreign_origins() {
        let endpoints = Endpoints::default();
        let url = "https://github.com/adoptium/temurin17-binaries/releases/download/tag/file.zip";
        assert!(endpoints.java_archive(url, 17, "file.zip").is_some());
        assert!(endpoints.java_archive(url, 21, "file.zip").is_none());
        assert!(
            endpoints
                .java_archive(&url.replace("adoptium", "other"), 17, "file.zip")
                .is_none()
        );
        for location in [
            "https://release-assets.githubusercontent.com.evil.example/file",
            "https://release-assets.githubusercontent.com:444/file",
            "http://release-assets.githubusercontent.com/file",
            "https://user@release-assets.githubusercontent.com/file",
        ] {
            assert!(endpoints.java_redirect(url, location).is_none());
        }
    }
}
