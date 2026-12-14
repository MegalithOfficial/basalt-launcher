use super::*;
use serde_json::json;
use sha1::{Digest, Sha1};
use std::{fs, future::pending, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

fn open(dir: &tempfile::TempDir) -> Session {
    Session::from_profile(Profile::for_test(dir.path()).unwrap()).unwrap()
}

struct Server(TcpListener);

impl Server {
    async fn bind() -> Self {
        Self(TcpListener::bind("127.0.0.1:0").await.unwrap())
    }
    fn url(&self, path: &str) -> basalt_core::Url {
        format!("http://{}{path}", self.0.local_addr().unwrap())
            .parse()
            .unwrap()
    }
    async fn accept(&self) -> (TcpStream, String) {
        let (mut socket, _) = self.0.accept().await.unwrap();
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            bytes.push(socket.read_u8().await.unwrap());
        }
        let headers = String::from_utf8(bytes).unwrap();
        let size = headers
            .to_lowercase()
            .lines()
            .find_map(|l| {
                l.strip_prefix("content-length: ")
                    .map(|s| s.parse::<usize>().unwrap())
            })
            .unwrap_or_default();
        let mut body = vec![0; size];
        socket.read_exact(&mut body).await.unwrap();
        (socket, headers + &String::from_utf8(body).unwrap())
    }
    async fn serve(&self, path: &str, body: &str) {
        let (socket, request) = self.accept().await;
        assert_eq!(
            request.lines().next().unwrap(),
            format!("GET {path} HTTP/1.1")
        );
        respond(socket, body).await;
    }
}

async fn respond(mut socket: TcpStream, body: &str) {
    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

async fn run<T>(client: impl Future<Output = T>, server: impl Future<Output = ()>) -> T {
    timeout(Duration::from_secs(8), async {
        tokio::join!(client, server).0
    })
    .await
    .expect("client/server stalled")
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha1::digest(text))
}

fn manifest(entries: &[(&str, &str)]) -> String {
    let date = "2026-01-01T00:00:00Z";
    let versions: Vec<_> = entries
        .iter()
        .map(|(id, data)| {
            json!({
                "id":id,"type":"release","time":date,"releaseTime":date,"sha1":digest(data),
                "url":format!("https://piston-meta.mojang.com/{id}.json")
            })
        })
        .collect();
    json!({"latest":{"release":entries[0].0,"snapshot":entries[0].0},"versions":versions})
        .to_string()
}

#[tokio::test]
async fn bulk_queries_deduplicate_preserve_missing_ids_and_keep_keys_off_mirrors() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let server = Server::bind().await;
    assert!(matches!(
        session.curseforge_projects(&[1], None).await,
        Err(Error::MissingKey)
    ));
    let urls = Endpoints {
        modrinth: server.url("/mr/v2"),
        curseforge: server.url("/cf/v1/"),
        ..Default::default()
    };
    session.save_endpoints(urls.clone()).unwrap();
    let mut invalid = urls.clone();
    invalid.resources = "http://mirror.example.org/".parse().unwrap();
    assert!(session.save_endpoints(invalid).is_err());
    assert_eq!(session.endpoints(), &urls);
    drop(session);
    let session = open(&dir);
    assert_eq!(session.endpoints(), &urls);
    let projects = run(session.modrinth_projects(&["A", "B", "A", "C"]), async {
        let (socket, request) = server.accept().await;
        let url = server.url(request.split_whitespace().nth(1).unwrap());
        assert_eq!(url.path(), "/mr/v2/projects");
        assert_eq!(url.query_pairs().next().unwrap().1, r#"["A","B","C"]"#);
        let rows = json!([
            {"id":"C","title":"Third","slug":"third","downloads":3,"description":""},
            {"id":"A","title":"First","slug":"first","downloads":1,"description":""}
        ]);
        respond(socket, &rows.to_string()).await;
    })
    .await
    .unwrap();
    assert_eq!(
        projects
            .iter()
            .map(|p| p.as_ref().map(|v| v.id.as_str()))
            .collect::<Vec<_>>(),
        [Some("A"), None, Some("A"), Some("C")]
    );
    let projects = run(
        session.curseforge_projects(&[2, 1, 2], Some("official-secret")),
        async {
            let (socket, request) = server.accept().await;
            assert!(request.starts_with("POST /cf/v1/mods HTTP/1.1"));
            assert!(!request.to_lowercase().contains("x-api-key"));
            assert!(!request.contains("official-secret"));
            assert_eq!(
                request.split_once("\r\n\r\n").unwrap().1,
                r#"{"modIds":[2,1]}"#
            );
            let rows = json!({"data":[{"id":2,"name":"Second","slug":null}]});
            respond(socket, &rows.to_string()).await;
        },
    )
    .await
    .unwrap();
    assert!(projects[1].is_none());
    assert_eq!(projects[2].as_ref().unwrap().title, "Second");
}

#[tokio::test]
async fn shared_manifest_parallel_versions_and_source_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let server = Server::bind().await;
    let urls = Endpoints {
        manifest: server.url("/list"),
        metadata: server.url("/meta"),
        ..Default::default()
    };
    session.save_endpoints(urls.clone()).unwrap();
    let a = r#"{"id":"a","mainClass":"A"}"#;
    let b = r#"{"id":"b","mainClass":"B"}"#;
    let batch = run(session.version_details(&["b", "a", "b"], false), async {
        server
            .serve("/list", &manifest(&[("a", a), ("b", b)]))
            .await;
        // Neither response is released until both distinct requests are in flight.
        let first = server.accept().await;
        let second = server.accept().await;
        for (socket, request) in [second, first] {
            let body = match request.lines().next().unwrap() {
                "GET /meta/a.json HTTP/1.1" => a,
                "GET /meta/b.json HTTP/1.1" => b,
                other => panic!("unexpected request: {other}"),
            };
            respond(socket, body).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        batch
            .value
            .iter()
            .map(|v| v.id.as_str())
            .collect::<Vec<_>>(),
        ["b", "a"]
    );
    session.save_endpoints(Endpoints::default()).unwrap();
    assert!(matches!(
        session.version("a", true).await,
        Err(Error::NotCached(_))
    ));
    session.save_endpoints(urls).unwrap();
    assert_eq!(
        session.version("a", true).await.unwrap().value.main_class,
        "A"
    );
}

#[tokio::test]
async fn interrupted_asset_resumes_after_restart_and_repairs_same_length_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let server = Server::bind().await;
    session
        .save_endpoints(Endpoints {
            manifest: server.url("/manifest"),
            metadata: server.url("/meta/"),
            resources: server.url("/assets"),
            ..Default::default()
        })
        .unwrap();
    let hash = digest("abcdef");
    let other = digest("done");
    let index = json!({"objects":{
        "a":{"hash":hash,"size":6},"alias":{"hash":hash,"size":6},"b":{"hash":other,"size":4}
    }})
    .to_string();
    let version = json!({"id":"v","mainClass":"A","assetIndex":{"id":"1.8","size":index.len(),
        "sha1":digest(&index),"url":"https://piston-meta.mojang.com/index.json"}})
    .to_string();
    let object = |hash: &str| {
        session
            .root()
            .join("assets/objects")
            .join(&hash[..2])
            .join(hash)
    };
    let dest = object(&hash);
    let complete = object(&other);
    let partial = dest.with_extension("part");
    let request_path = format!("/assets/{}/{hash}", &hash[..2]);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut reports = Vec::new();
    let result = run(
        session.fetch_assets("v", async { rx.await.unwrap() }, |p| reports.push(p)),
        async {
            server
                .serve("/manifest", &manifest(&[("v", &version)]))
                .await;
            server.serve("/meta/v.json", &version).await;
            server.serve("/meta/index.json", &index).await;
            let mut first = server.accept().await;
            let mut second = server.accept().await;
            if !first.1.contains(&request_path) {
                std::mem::swap(&mut first, &mut second);
            }
            assert!(first.1.starts_with(&format!("GET {request_path} ")));
            assert!(
                second
                    .1
                    .starts_with(&format!("GET /assets/{}/{other} ", &other[..2]))
            );
            first
                .0
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc")
                .await
                .unwrap();
            respond(second.0, "done").await;
            while !complete.exists() || fs::metadata(&partial).map(|m| m.len()).unwrap_or(0) != 3 {
                tokio::task::yield_now().await;
            }
            tx.send(()).unwrap();
            let _ = first.0.read_u8().await;
        },
    )
    .await;
    assert!(matches!(result, Err(Error::Cancelled)));
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].verified_bytes, 4);
    assert!(!dest.exists());
    assert_eq!(fs::read(&partial).unwrap(), b"abc");
    assert!(session.storage.pending().unwrap().is_empty());
    drop(session);
    let mut session = open(&dir);
    let progress = run(session.fetch_assets("v", pending(), |_| {}), async {
        let (mut socket, request) = server.accept().await;
        assert!(request.starts_with(&format!("GET {request_path} ")));
        assert!(request.to_lowercase().contains("range: bytes=3-\r\n"));
        let response = concat!(
            "HTTP/1.1 206 Partial Content\r\n",
            "Content-Range: bytes 3-5/6\r\n",
            "Content-Length: 3\r\n\r\ndef"
        );
        socket.write_all(response.as_bytes()).await.unwrap();
    })
    .await
    .unwrap()
    .value;
    assert_eq!(
        (progress.reused, progress.verified, progress.verified_bytes),
        (1, 2, 10)
    );
    assert!(!partial.exists());
    assert_eq!(fs::read(&dest).unwrap(), b"abcdef");
    fs::write(&dest, b"broken").unwrap();
    let repaired = run(
        async {
            let result = session.fetch_assets("v", pending(), |_| {}).await.unwrap();
            assert_eq!(
                fs::read(&dest).unwrap(),
                b"abcdef",
                "same-sized corrupt asset was accepted"
            );
            result
        },
        server.serve(&request_path, "abcdef"),
    )
    .await;
    assert_eq!(repaired.value.reused, 1);
    assert_eq!(fs::read(dest).unwrap(), b"abcdef");
    drop(session);
    let mut session = open(&dir);
    assert_eq!(
        session
            .fetch_assets("v", pending(), |_| {})
            .await
            .unwrap()
            .value
            .reused,
        2
    );
    assert!(session.network.get().is_none());
}

#[tokio::test]
async fn packwiz_local_and_remote_resolve_the_same_nested_index_and_reject_tampering() {
    let dir = tempfile::tempdir().unwrap();
    let session = open(&dir);
    let folder = dir.path().join("pack");
    fs::create_dir_all(folder.join("meta")).unwrap();
    fs::create_dir_all(folder.join("mods")).unwrap();
    let meta = r#"
name = "Example"
filename = "example.jar"
side = "client"
[download]
mode = "metadata:curseforge"
hash-format = "sha1"
hash = "a9993e364706816aba3e25717850c26c9cd0d89d"
[update.curseforge]
project-id = 123
file-id = 456
"#;
    let index = format!(
        r#"
hash-format = "sha1"
[[files]]
file = "../mods/a b.pw.toml"
metafile = true
hash = "{}"
[[files]]
file = "/config/test.txt"
hash = "{1}"
[[files]]
file = "/config/test.txt"
alias = "../config/alias.txt"
hash = "{1}"
"#,
        digest(meta),
        digest("test")
    );
    let pack = format!(
        r#"
name = "Nested"
[versions]
minecraft = "1.20.1"
fabric = "0.16.0"
[index]
file = "meta/index.toml"
hash-format = "sha1"
hash = "{}"
"#,
        digest(&index)
    );
    let path = folder.join("pack.toml");
    let source = path.to_str().unwrap();
    fs::write(&path, &pack).unwrap();
    fs::write(folder.join("meta/index.toml"), &index).unwrap();
    fs::write(folder.join("mods/a b.pw.toml"), meta).unwrap();
    let local = session.inspect_packwiz(source).await.unwrap();
    assert!(session.network.get().is_none());
    let server = Server::bind().await;
    let remote = run(
        session.inspect_packwiz(server.url("/p/pack.toml").as_str()),
        async {
            server.serve("/p/pack.toml", &pack).await;
            server.serve("/p/meta/index.toml", &index).await;
            server.serve("/p/mods/a%20b.pw.toml", meta).await;
        },
    )
    .await
    .unwrap();
    for preview in [local, remote] {
        assert_eq!(preview.files.len(), 3);
        assert_eq!(preview.files[2].alias.as_deref(), Some("config/alias.txt"));
        assert_eq!(
            preview.metadata[0]
                .1
                .update
                .curseforge
                .as_ref()
                .unwrap()
                .file_id,
            456
        );
    }
    fs::write(folder.join("mods/a b.pw.toml"), meta.replace("456", "789")).unwrap();
    assert!(
        matches!(session.inspect_packwiz(source).await,Err(Error::Pack(basalt_modpacks::Error::Checksum(name))) if name=="mods/a b.pw.toml")
    );
    fs::write(
        folder.join("meta/index.toml"),
        index.replace("alias.txt", "other.txt"),
    )
    .unwrap();
    assert!(
        matches!(session.inspect_packwiz(source).await,Err(Error::Pack(basalt_modpacks::Error::Checksum(name))) if name=="meta/index.toml")
    );
}

#[tokio::test]
async fn curseforge_splits_after_deduplication_and_matches_out_of_order_batches() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let server = Server::bind().await;
    session
        .save_endpoints(Endpoints {
            curseforge: server.url("/v1/"),
            ..Default::default()
        })
        .unwrap();
    let ids: Vec<_> = (1..=51).chain([1, 51]).collect();
    let results = run(session.curseforge_projects(&ids, None), async {
        let mut batches = Vec::new();
        for _ in 0..2 {
            let (socket, request) = server.accept().await;
            let body = request.split_once("\r\n\r\n").unwrap().1;
            let data: serde_json::Value = serde_json::from_str(body).unwrap();
            let ids: Vec<u64> = serde_json::from_value(data["modIds"].clone()).unwrap();
            batches.push((ids, socket));
        }
        batches.sort_by_key(|(ids, _)| ids.len());
        assert_eq!(batches[0].0, [51]);
        assert_eq!(batches[1].0, (1..=50).collect::<Vec<_>>());
        for (ids, socket) in batches {
            let response = json!({"data":[{"id":ids[0],"name":"Example"}]});
            respond(socket, &response.to_string()).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(results.len(), 53);
    assert_eq!(results[51].as_ref().unwrap().id, "1");
    assert_eq!(results[52].as_ref().unwrap().id, "51");
    assert!(results[1..50].iter().all(Option::is_none));
}

mod imports;
mod instance_management;

#[tokio::test]
async fn library_mirror_fetches_shared_content_once_and_repairs_corrupt_jar() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let server = Server::bind().await;
    session
        .save_endpoints(Endpoints {
            manifest: server.url("/manifest"),
            metadata: server.url("/meta"),
            libraries: server.url("/mirror/libs"),
            ..Default::default()
        })
        .unwrap();
    let hash = digest("jar");
    let artifact = json!({"sha1":hash,"size":3,"path":"../escape.jar",
        "url":"https://libraries.minecraft.net/pkg/example.jar"});
    let version = json!({"id":"v","mainClass":"Main","libraries":[
        {"name":"a","downloads":{"artifact":artifact}},
        {"name":"b","downloads":{"artifact":artifact}}
    ]})
    .to_string();
    let result = run(session.fetch_libraries("v", pending(), |_| {}), async {
        server
            .serve("/manifest", &manifest(&[("v", &version)]))
            .await;
        server.serve("/meta/v.json", &version).await;
        server.serve("/mirror/libs/pkg/example.jar", "jar").await;
    })
    .await
    .unwrap()
    .value;
    assert_eq!(
        (result.verified, result.reused, result.total_bytes),
        (1, 0, 3)
    );
    let path = session
        .root()
        .join("libraries")
        .join(&hash[..2])
        .join(format!("{hash}.jar"));
    assert_eq!(fs::read(&path).unwrap(), b"jar");
    drop(session);
    let mut session = open(&dir);
    let cached = run(session.fetch_libraries("v", pending(), |_| {}), async {})
        .await
        .unwrap();
    assert_eq!(cached.value.reused, 1);
    fs::write(&path, b"bad").unwrap();
    let repaired = run(
        session.fetch_libraries("v", pending(), |_| {}),
        server.serve("/mirror/libs/pkg/example.jar", "jar"),
    )
    .await
    .unwrap();
    assert_eq!(repaired.value.reused, 0);
    assert_eq!(fs::read(path).unwrap(), b"jar");
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn java_fallback_follows_one_signed_redirect_and_rejects_bad_digest() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let server = Server::bind().await;
    session
        .save_endpoints(Endpoints {
            adoptium: server.url("/api/"),
            temurin: server.url("/mirror"),
            release_assets: server.url("/assets/"),
            ..Default::default()
        })
        .unwrap();
    let body = json!([{"version_data":{"major":17},"binaries":[{
        "os":"linux","architecture":"x64","image_type":"jdk","jvm_impl":"hotspot",
        "package":{"name":"jdk.tar.gz","size":3,"checksum":"a".repeat(64),
            "link":"https://github.com/adoptium/temurin17-binaries/releases/download/jdk-17%2B1/jdk.tar.gz"}
    }]}]).to_string();
    let result = run(session.install_java(17,None,pending()),async {
        for (kind,reply) in [("jre","[]"),("jdk",body.as_str())] {
            let (socket,req)=server.accept().await;
            assert!(req.starts_with("GET /api/assets/feature_releases/17/ga?"));
            assert!(req.contains(&format!("image_type={kind}&")));
            respond(socket,reply).await;
        }
        let (mut socket,req)=server.accept().await;
        assert!(req.starts_with("GET /mirror/temurin17-binaries/releases/download/jdk-17%2B1/jdk.tar.gz "));
        let location=server.url("/assets/package?signature=abc%2B");
        socket.write_all(format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        server.serve("/assets/package?signature=abc%2B","bad").await;
    }).await;
    assert!(
        matches!(result, Err(Error::Java(basalt_java::Error::Integrity))),
        "{result:?}"
    );
    assert!(session.storage.pending().unwrap().is_empty());
    assert_eq!(
        session.root().join("runtimes").read_dir().unwrap().count(),
        0
    );
}

#[cfg(unix)]
fn cached_java_instance(session: &Session) -> String {
    let instance = basalt_instances::Import::plan(
        session.root(),
        "A",
        [
            ("minecraft".into(), "v".into()),
            ("fabric".into(), "0.16.0".into()),
        ]
        .into(),
    )
    .unwrap();
    let version =
        json!({"id":"v","mainClass":"Main","javaVersion":{"majorVersion":17}}).to_string();
    session
        .storage
        .cache_metadata(
            "mojang/manifest-v2",
            manifest(&[("v", &version)]).as_bytes(),
        )
        .unwrap();
    session
        .storage
        .cache_metadata("mojang/version/v", version.as_bytes())
        .unwrap();
    instance.create().unwrap();
    instance.prepare(b"{}").unwrap();
    instance.publish().unwrap();
    instance.instance.id
}

#[cfg(unix)]
#[tokio::test]
async fn installed_java_is_recovered_offline_and_pinned_only_to_the_selected_instance() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let id = cached_java_instance(&session);
    let target = basalt_java::Target::current(17).unwrap();
    let root = session.root().join("runtimes").join(target.key());
    let backup = root.with_extension("previous");
    fs::create_dir_all(backup.join("bin")).unwrap();
    let binary = backup.join("bin/java");
    fs::write(
        &binary,
        "#!/bin/sh\necho 'openjdk version \"17.0.1\"' >&2\n",
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let installed = session.install_java(17, None, pending()).await.unwrap();
    assert_eq!(installed, root.join("bin/java"));
    assert!(!backup.exists());
    assert_eq!(session.instance_java(&id).unwrap(), None);
    let runtime = session
        .install_instance_java(&id, pending())
        .await
        .unwrap()
        .value;
    assert_eq!(runtime.major, 17);
    assert_eq!(runtime.path, installed);
    assert!(session.network.get().is_none());
    drop(session);
    let mut session = open(&dir);
    assert_eq!(session.instance_java(&id).unwrap(), Some(installed.clone()));
    assert!(matches!(
        session.install_java(21, Some(&id), async {}).await,
        Err(Error::Cancelled)
    ));
    assert_eq!(session.instance_java(&id).unwrap(), Some(installed));
}

#[tokio::test]
async fn invalid_instance_java_requests_do_not_start_network_or_change_preferences() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    for versions in [
        Default::default(),
        [("minecraft".to_owned(), "v".to_owned())].into(),
    ] {
        let instance = basalt_instances::Import::plan(session.root(), "Test", versions).unwrap();
        instance.create().unwrap();
        instance.prepare(b"{}").unwrap();
        instance.publish().unwrap();
        let id = instance.instance.id;
        if instance.instance.versions.is_empty() {
            assert!(matches!(
                session.install_instance_java(&id, pending()).await,
                Err(Error::MissingMinecraft(_))
            ));
        } else {
            assert!(matches!(
                session.java_status(Some("other"), Some(&id), false).await,
                Err(Error::VersionMismatch { .. })
            ));
            assert!(matches!(
                session.java_status(None, Some(&id), true).await,
                Err(Error::NotCached(_))
            ));
        }
        assert!(session.instance_java(&id).unwrap().is_none());
    }
    assert!(matches!(
        session.install_instance_java("../unknown", pending()).await,
        Err(Error::UnknownInstance(_))
    ));
    assert!(session.network.get().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn java_choice_survives_failed_replacement_and_falls_back_without_overwriting_bad_rows() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let id = cached_java_instance(&session);
    let java = |major| {
        let root = dir
            .path()
            .join(basalt_platform::APP_ID)
            .join("runtimes")
            .join(basalt_java::Target::current(major).unwrap().key());
        fs::create_dir_all(root.join("bin")).unwrap();
        let path = root.join("bin/java");
        fs::write(
            &path,
            format!("#!/bin/sh\necho 'openjdk version \"{major}.0.1\"' >&2\n"),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.canonicalize().unwrap()
    };
    let global = java(21);
    let local = java(8);
    session.select_java(None, Some(&global)).await.unwrap();
    session.select_java(Some(&id), Some(&local)).await.unwrap();
    let unknown = dir.path().join("unknown");
    fs::write(&unknown, "#!/bin/sh\ntouch unexpected\n").unwrap();
    fs::set_permissions(&unknown, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        session.select_java(Some(&id), Some(&unknown)).await,
        Err(Error::UnknownJava)
    ));
    assert!(!dir.path().join("unexpected").exists());
    drop(session);
    let mut session = open(&dir);
    let status = session.java_status(None, Some(&id), true).await.unwrap();
    assert!(!status.value.compatible());
    assert_eq!(status.value.selected.unwrap().path, local);
    let key = format!("instance-java/{id}");
    session.storage.save_preference(&key, "{}").unwrap();
    let status = session.java_status(None, Some(&id), true).await.unwrap();
    assert_eq!(status.value.selected.unwrap().path, global);
    assert!(
        status
            .warnings
            .iter()
            .any(|s| s.contains("Invalid instance"))
    );
    assert_eq!(
        session.storage.preference(&key).unwrap().as_deref(),
        Some("{}")
    );
    session.select_java(Some(&id), None).await.unwrap();
    assert!(session.instance_java(&id).unwrap().is_none());
    let inherited = session.java_status(None, Some(&id), true).await.unwrap();
    assert_eq!(inherited.value.selected.unwrap().path, global);
    session.storage.save_preference("java-path", "{}").unwrap();
    let auto = session.java_status(None, Some(&id), true).await.unwrap();
    assert!(auto.value.compatible());
    assert!(auto.warnings.iter().any(|s| s.contains("Invalid global")));
    assert_eq!(
        session.storage.preference("java-path").unwrap().as_deref(),
        Some("{}")
    );
    assert!(session.network.get().is_none());
}
mod install;
