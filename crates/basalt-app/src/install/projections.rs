use super::*;
use basalt_minecraft::AssetObject;
use std::collections::HashSet;

fn safe_segment(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !part.ends_with([' ', '.'])
        && !part.contains(['<', '>', '"', '|', '?', '*'])
        && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|n| {
                matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        })
}

impl InstallPlan {
    pub(super) fn validate_paths(&self) -> Result<(), Error> {
        if !safe_segment(&self.assets.id) {
            return Err(basalt_minecraft::Error::Assets.into());
        }
        if !self.assets.virtual_assets && !self.assets.map_to_resources {
            return Ok(());
        }
        let mut files = HashSet::new();
        let mut dirs = HashSet::new();
        for name in self.assets.objects.iter().flat_map(|o| &o.names) {
            let key = name.to_lowercase();
            if !name.split('/').all(safe_segment)
                || dirs.contains(&key)
                || !files.insert(key.clone())
            {
                return Err(basalt_minecraft::Error::Assets.into());
            }
            for (i, _) in key.match_indices('/') {
                if files.contains(&key[..i]) {
                    return Err(basalt_minecraft::Error::Assets.into());
                }
                dirs.insert(key[..i].to_owned());
            }
        }
        Ok(())
    }

    pub(super) async fn project(&self, apply: bool) -> Result<u64, Error> {
        let mut targets = Vec::new();
        if self.assets.virtual_assets {
            targets.push((self.view()?.join("virtual").join(&self.assets.id), false));
        }
        if self.assets.map_to_resources {
            targets.push((self.instance.game_directory().join("resources"), true));
        }
        let mut bytes = 0u64;
        for (base, user_owned) in targets {
            for object in &self.assets.objects {
                let hash = object.sha1();
                let source = self.root.join("assets/objects").join(&hash[..2]).join(hash);
                for name in &object.names {
                    tokio::task::yield_now().await;
                    let path = base.join(name);
                    check_path(&self.root, &path).map_err(Error::CacheFile)?;
                    if matches_object(&path, object).map_err(Error::CacheFile)? {
                        continue;
                    }
                    if user_owned && path.try_exists().map_err(Error::Instance)? {
                        return Err(Error::Instance(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!("Resource conflict at {}", path.display()),
                        )));
                    }
                    bytes = bytes
                        .checked_add(object.size)
                        .ok_or(basalt_minecraft::Error::Assets)?;
                    if apply {
                        check_path(&self.root, &source).map_err(Error::CacheFile)?;
                        copy_object(&source, &path, user_owned, object)
                            .map_err(Error::CacheFile)?;
                    }
                }
            }
        }
        Ok(bytes)
    }
}

fn matches_object(path: &Path, object: &AssetObject) -> io::Result<bool> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if file.metadata()?.len() != object.size {
        return Ok(false);
    }
    let mut digest = Sha1::new();
    io::copy(&mut file, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()) == object.sha1())
}

fn copy_object(
    source: &Path,
    path: &Path,
    user_owned: bool,
    object: &AssetObject,
) -> io::Result<()> {
    let folder = path.parent().unwrap();
    fs::create_dir_all(folder)?;
    let mut temp = tempfile::NamedTempFile::new_in(folder)?;
    io::copy(&mut fs::File::open(source)?, &mut temp)?;
    temp.as_file().sync_all()?;
    if !matches_object(temp.path(), object)? {
        return Err(io::Error::other("Asset changed during copy"));
    }
    if user_owned {
        temp.persist_noclobber(path)?;
    } else {
        temp.persist(path)?;
    }
    Ok(())
}
