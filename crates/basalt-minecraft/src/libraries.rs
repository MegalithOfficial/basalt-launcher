use super::{Endpoints, Error, Version, valid_sha1};
use regex::Regex;
use serde::Deserialize;
use std::collections::BTreeMap;

pub struct LibraryTarget<'a> {
    pub os: &'a str,
    pub arch: &'a str,
    pub version: Option<&'a str>,
}

fn arch(name: &str) -> &str {
    match name {
        "amd64" | "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct Library {
    name: String,
    downloads: Option<Downloads>,
    #[serde(default)]
    rules: Vec<Rule>,
    #[serde(default)]
    natives: BTreeMap<String, String>,
    #[serde(default)]
    extract: Extract,
}

#[derive(Debug, Default, Deserialize)]
struct Extract {
    #[serde(default)]
    exclude: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Downloads {
    artifact: Option<LibraryFile>,
    #[serde(default)]
    classifiers: BTreeMap<String, LibraryFile>,
}

#[derive(Debug, Deserialize)]
pub struct LibraryFile {
    pub url: String,
    pub sha1: String,
    pub size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Allow,
    Disallow,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    action: Action,
    #[serde(default)]
    os: Os,
    #[serde(default)]
    features: BTreeMap<String, bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Os {
    name: Option<String>,
    arch: Option<String>,
    version: Option<String>,
}

impl Library {
    fn invalid(&self) -> Error {
        Error::Library(self.name.clone())
    }

    pub(crate) fn validate(&mut self, endpoints: &Endpoints) -> Result<(), Error> {
        if self.name.trim().is_empty() {
            return Err(self.invalid());
        }
        // Coordinate-only entries can still describe a usable client or asset index.
        let Some(downloads) = &mut self.downloads else {
            return Ok(());
        };
        if downloads.artifact.is_none()
            && (self.natives.is_empty() || downloads.classifiers.is_empty())
        {
            return Err(self.invalid());
        }
        for file in downloads
            .artifact
            .iter_mut()
            .chain(downloads.classifiers.values_mut())
        {
            if !valid_sha1(&file.sha1) || file.size == 0 {
                return Err(self.invalid());
            }
            file.sha1.make_ascii_lowercase();
            file.url = endpoints
                .library_url(&file.url)
                .ok_or_else(|| Error::Library(self.name.clone()))?;
        }
        Ok(())
    }

    fn allowed(&self, target: &LibraryTarget<'_>) -> Result<bool, Error> {
        let mut allow = self.rules.is_empty();
        for rule in &self.rules {
            // Vanilla installs use the default (disabled) launcher features.
            if rule.features.values().any(|enabled| *enabled)
                || rule
                    .os
                    .name
                    .as_deref()
                    .is_some_and(|name| name != target.os)
                || rule
                    .os
                    .arch
                    .as_deref()
                    .is_some_and(|name| arch(name) != arch(target.arch))
            {
                continue;
            }
            if let Some(pattern) = &rule.os.version {
                let version = target.version.ok_or_else(|| self.invalid())?;
                if !Regex::new(pattern)
                    .map_err(|_| self.invalid())?
                    .is_match(version)
                {
                    continue;
                }
            }
            allow = matches!(rule.action, Action::Allow);
        }
        Ok(allow)
    }
}

#[derive(Debug, Default)]
pub struct LibraryPlan<'a> {
    pub classpath: Vec<&'a LibraryFile>,
    pub natives: Vec<(&'a LibraryFile, &'a [String])>,
    pub files: BTreeMap<&'a str, &'a LibraryFile>,
    pub total_bytes: u64,
}

impl<'a> LibraryPlan<'a> {
    fn include(&mut self, file: &'a LibraryFile) -> Result<(), Error> {
        if let Some(previous) = self.files.get(file.sha1.as_str()) {
            if previous.size != file.size {
                return Err(Error::Library(file.sha1.clone()));
            }
        } else {
            self.total_bytes = self
                .total_bytes
                .checked_add(file.size)
                .ok_or_else(|| Error::Library(file.sha1.clone()))?;
            self.files.insert(&file.sha1, file);
        }
        Ok(())
    }
}

impl Version {
    pub fn libraries(&self, target: LibraryTarget<'_>) -> Result<LibraryPlan<'_>, Error> {
        self.parent_libraries(target, None)
    }

    /// Loader artifacts precede vanilla on the classpath. Keep native classifiers
    /// even if the loader replaces the ordinary artifact of the same library.
    pub fn parent_libraries(
        &self,
        mut target: LibraryTarget<'_>,
        profile: Option<&crate::loaders::Profile>,
    ) -> Result<LibraryPlan<'_>, Error> {
        let mut overrides = std::collections::HashSet::new();
        if let Some(profile) = profile {
            if profile.inherits_from != self.id {
                return Err(Error::Loader);
            }
            for lib in &profile.libraries {
                overrides.insert(crate::loaders::identity(&lib.name)?);
            }
        }
        if target.os == "macos" {
            target.os = "osx";
        }
        let mut plan = LibraryPlan::default();
        for library in self
            .libraries
            .as_ref()
            .ok_or_else(|| Error::Library(self.id.clone()))?
        {
            if !library.allowed(&target)? {
                continue;
            }
            let downloads = library
                .downloads
                .as_ref()
                .ok_or_else(|| library.invalid())?;
            // Modern LWJGL native JARs are ordinary classpath entries.
            if let Some(file) = &downloads.artifact
                && (overrides.is_empty()
                    || !overrides.contains(&crate::loaders::identity(&library.name)?))
            {
                plan.include(file)?;
                plan.classpath.push(file);
            }
            if let Some(template) = library.natives.get(target.os) {
                let key = if template.contains("${arch}") {
                    let bits = match arch(target.arch) {
                        "x64" | "arm64" => "64",
                        "x86" | "arm" => "32",
                        _ => return Err(library.invalid()),
                    };
                    template.replace("${arch}", bits)
                } else {
                    template.clone()
                };
                let file = downloads
                    .classifiers
                    .get(&key)
                    .ok_or_else(|| library.invalid())?;
                plan.include(file)?;
                plan.natives.push((file, &library.extract.exclude));
            }
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn file(id: &str) -> Value {
        json!({"url":format!("https://libraries.minecraft.net/{id}.jar"), "sha1":id.repeat(40), "size":3})
    }

    fn version(rows: Value) -> Result<Version, Error> {
        let mut version: Version =
            serde_json::from_value(json!({"id":"test","mainClass":"Main","libraries":rows}))?;
        for entry in version.libraries.iter_mut().flatten() {
            entry.validate(&Endpoints::default())?;
        }
        Ok(version)
    }

    fn windows(arch: &str) -> LibraryTarget<'_> {
        LibraryTarget {
            os: "windows",
            arch,
            version: Some("10.0"),
        }
    }

    #[test]
    fn native_only_archives_select_bitness_without_inventing_a_base_jar() {
        let v = version(json!([{
            "name":"net.java.jinput:jinput-platform:2.0.5",
            "downloads":{"classifiers":{"win-32":file("a"), "win-64":file("b")}},
            "natives":{"windows":"win-${arch}", "linux":"linux"},
            "extract":{"exclude":["META-INF/"]}
        }]))
        .unwrap();
        for (arch, hash) in [("x86", "a"), ("x86_64", "b")] {
            let plan = v.libraries(windows(arch)).unwrap();
            assert!(plan.classpath.is_empty());
            assert_eq!(plan.natives.len(), 1);
            assert_eq!(plan.natives[0].0.sha1, hash.repeat(40));
            assert_eq!(plan.natives[0].1, ["META-INF/"]);
        }
        let target = |os| LibraryTarget {
            os,
            arch: "arm64",
            version: None,
        };
        assert!(v.libraries(target("linux")).is_err());
        assert!(v.libraries(target("macos")).unwrap().files.is_empty());
    }

    #[test]
    fn ordered_rules_preserve_modern_native_jars_and_classpath_order() {
        let v = version(json!([{
            "name":"org.lwjgl:lwjgl:3.3.1:natives-macos-arm64",
            "rules":[{"action":"allow"},{"action":"disallow","os":{"name":"osx"}},
                     {"action":"allow","os":{"name":"osx","arch":"arm64","version":"^14\\."}}],
            "downloads":{"artifact":file("c")}
        },{
            "name":"other","downloads":{"artifact":file("a"),"classifiers":{"mac":file("b")}},
            "natives":{"osx":"mac"}
        },{
            "name":"extra","rules":[{"action":"allow","features":{"is_demo_user":true}}],
            "downloads":{"artifact":file("d")}
        }]))
        .unwrap();
        let mac = |version| LibraryTarget {
            os: "macos",
            arch: "aarch64",
            version: Some(version),
        };
        let plan = v.libraries(mac("14.1")).unwrap();
        assert_eq!(
            plan.classpath
                .iter()
                .map(|f| &f.sha1[..1])
                .collect::<Vec<_>>(),
            ["c", "a"]
        );
        assert_eq!(plan.natives[0].0.sha1, "b".repeat(40));
        assert_eq!(plan.total_bytes, 9);
        assert_eq!(v.libraries(mac("13.2")).unwrap().classpath.len(), 1);
    }

    #[test]
    fn rejects_unverified_selected_libraries_and_conflicting_cache_sizes() {
        let v =
            version(json!([{"name":"legacy","rules":[{"action":"allow","os":{"arch":"amd64"}}]}]))
                .unwrap();
        assert!(v.libraries(windows("x64")).is_err());
        assert!(v.libraries(windows("x86")).unwrap().files.is_empty());
        let mut other = file("a");
        other["size"] = json!(7);
        let v = version(json!([{"name":"first","downloads":{"artifact":file("a")}},
            {"name":"second","downloads":{"artifact":other}}]))
        .unwrap();
        assert!(v.libraries(windows("x64")).is_err());
        other["url"] = json!("https://libraries.minecraft.net.evil.example/a.jar");
        assert!(version(json!([{"name":"unexpected","downloads":{"artifact":other}}])).is_err());
    }
}
