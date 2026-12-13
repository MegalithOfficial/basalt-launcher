use super::{Error, File, Metafile, resolve};
use std::{
    collections::{BTreeMap, HashSet},
    io::{Read, Seek},
};

pub struct ClientPlan<'a> {
    pub files: Vec<Payload<'a>>,
    pub curseforge: BTreeMap<u64, u64>,
    pub disabled: usize,
    pub server_only: usize,
}

pub enum Origin<'a> {
    Bundled(&'a str),
    Url(&'a str),
    CurseForge(u64),
}

pub struct Payload<'a> {
    pub destination: String,
    pub origin: Origin<'a>,
    pub algorithm: &'a str,
    pub hash: &'a str,
    pub preserve: bool,
    pub metadata: Option<&'a Metafile>,
}

impl<'a> ClientPlan<'a> {
    pub fn new(files: &'a [File], metadata: &'a [(usize, Metafile)]) -> Result<Self, Error> {
        let mut plan = Self {
            files: Vec::new(),
            curseforge: BTreeMap::new(),
            disabled: 0,
            server_only: 0,
        };
        let mut metadata = metadata.iter();
        let mut destinations = HashSet::new();
        for (position, file) in files.iter().enumerate() {
            let meta = if file.metafile {
                let (index, meta) = metadata.next().ok_or(Error::Meta)?;
                if position != *index {
                    return Err(Error::Meta);
                }
                if meta.side.as_deref() == Some("server") {
                    plan.server_only += 1;
                    continue;
                }
                if meta
                    .option
                    .as_ref()
                    .is_some_and(|o| o.optional && !o.default)
                {
                    plan.disabled += 1;
                    continue;
                }
                Some(meta)
            } else {
                None
            };
            let (origin, algorithm, hash) = match meta {
                Some(meta) => {
                    let origin = if let Some(url) = &meta.download.url {
                        Origin::Url(url)
                    } else {
                        if meta.download.mode.as_deref() != Some("metadata:curseforge") {
                            return Err(Error::Meta);
                        }
                        let cf = meta.update.curseforge.as_ref().ok_or(Error::Meta)?;
                        if cf.project_id == 0 || cf.file_id == 0 {
                            return Err(Error::Meta);
                        }
                        if plan
                            .curseforge
                            .insert(cf.file_id, cf.project_id)
                            .is_some_and(|old| old != cf.project_id)
                        {
                            return Err(Error::Conflict(cf.file_id));
                        }
                        Origin::CurseForge(cf.file_id)
                    };
                    (
                        origin,
                        meta.download.hash_format.as_str(),
                        meta.download.hash.as_str(),
                    )
                }
                None => (
                    Origin::Bundled(file.file.as_str()),
                    file.hash_format.as_deref().ok_or(Error::Format)?,
                    file.hash.as_str(),
                ),
            };
            let destination = match (&file.alias, meta) {
                (Some(alias), _) => alias.clone(),
                (_, Some(meta)) => resolve(&file.file, &meta.filename)?,
                _ => file.file.clone(),
            };
            if !destinations.insert(destination.to_lowercase()) {
                return Err(Error::Path);
            }
            let algorithm = algorithm.trim();
            let hash = hash.trim();
            let length = match algorithm.to_ascii_lowercase().as_str() {
                "sha1" => 40,
                "sha256" => 64,
                "sha512" => 128,
                "md5" => 32,
                "murmur2" if hash.parse::<u32>().is_ok() => hash.len(),
                other => return Err(Error::Algorithm(other.into())),
            };
            if hash.len() != length || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(Error::Checksum(destination));
            }
            plan.files.push(Payload {
                destination,
                origin,
                algorithm,
                hash,
                preserve: file.preserve,
                metadata: meta,
            });
        }
        for name in &destinations {
            if name
                .match_indices('/')
                .any(|(pos, _)| destinations.contains(&name[..pos]))
            {
                return Err(Error::Path);
            }
        }
        Ok(plan)
    }
}

// MurmurHash2 needs the filtered byte count before the first word.
fn fingerprint(mut reader: impl Read + Seek) -> std::io::Result<u32> {
    const M: u32 = 0x5bd1_e995;
    let mut buffer = [0u8; 32768];
    let significant = |b: &u8| !matches!(*b, 9 | 10 | 13 | 32);
    let mut length = 0u32;
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        length =
            length.wrapping_add(buffer[..n].iter().copied().filter(significant).count() as u32);
    }
    reader.rewind()?;
    let mut hash = length ^ 1;
    let mut word = 0;
    let mut shift = 0;
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        for byte in buffer[..n].iter().copied().filter(significant) {
            word |= u32::from(byte) << shift;
            shift += 8;
            if shift == 32 {
                let k = word.wrapping_mul(M);
                hash = hash.wrapping_mul(M) ^ (k ^ (k >> 24)).wrapping_mul(M);
                word = 0;
                shift = 0;
            }
        }
    }
    if shift != 0 {
        hash = (hash ^ word).wrapping_mul(M);
    }
    hash = (hash ^ (hash >> 13)).wrapping_mul(M);
    Ok(hash ^ (hash >> 15))
}

pub fn verify(
    name: &str,
    algorithm: &str,
    expected: &str,
    mut reader: impl Read + Seek,
) -> Result<(), Error> {
    use sha1::Digest as _;
    use sha2::Digest as _;
    macro_rules! digest {
        ($hasher:expr) => {{
            let mut hasher = $hasher;
            let mut buffer = [0; 32768];
            loop {
                let n = reader.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buffer[..n]);
            }
            hex::encode(hasher.finalize())
        }};
    }
    let actual = match algorithm.trim().to_ascii_lowercase().as_str() {
        "sha1" => digest!(sha1::Sha1::new()),
        "sha256" => digest!(sha2::Sha256::new()),
        "sha512" => digest!(sha2::Sha512::new()),
        "md5" => digest!(md5::Md5::new()),
        "murmur2" => fingerprint(reader)?.to_string(),
        other => return Err(Error::Algorithm(other.into())),
    };
    if !actual.eq_ignore_ascii_case(expected.trim()) {
        return Err(Error::Checksum(name.into()));
    }
    Ok(())
}
