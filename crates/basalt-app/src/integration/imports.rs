use super::*;
use basalt_instances::Import;
use basalt_modpacks::Error as PackError;

fn write_pack(dir: &tempfile::TempDir, index: &str) -> String {
    let path = dir.path().join("pack.toml");
    let index = format!("hash-format = 'sha1'\n{index}");
    fs::write(dir.path().join("index.toml"), &index).unwrap();
    fs::write(
        &path,
        format!(
            r#"
name = 'Demo'
[versions]
minecraft = '1.20.1'
fabric = '0.16.0'
[index]
file = 'index.toml'
hash-format = 'sha1'
hash = '{}'
"#,
            digest(&index)
        ),
    )
    .unwrap();
    path.to_str().unwrap().to_owned()
}

fn curse_entry(dir: &tempfile::TempDir, name: &str, extra: &str) -> String {
    let meta = format!(
        r#"
name = 'Test'
filename = 'test.jar'
{extra}
[download]
mode = 'metadata:curseforge'
hash-format = 'sha1'
hash = '{}'
[update.curseforge]
project-id = 123
file-id = 456
"#,
        digest("payload")
    );
    fs::write(dir.path().join(name), &meta).unwrap();
    format!(
        r#"
[[files]]
file = '{name}'
alias = 'mods/demo.jar'
metafile = true
hash = '{}'
"#,
        digest(&meta)
    )
}

#[tokio::test]
async fn imports_defaults_and_aliases_offline_and_keeps_previous_instance_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let server = curse_entry(&dir, "server.pw.toml", "side = 'server'");
    let disabled = curse_entry(
        &dir,
        "off.pw.toml",
        "[option]\noptional = true\ndefault = false",
    );
    let index = format!(
        r#"{server}{disabled}
[[files]]
file = 'settings.txt'
alias = 'config/user.txt'
hash = '{}'
preserve = true
"#,
        digest("original")
    );
    let source = write_pack(&dir, &index);
    fs::write(dir.path().join("settings.txt"), "original").unwrap();
    let instance = session
        .import_packwiz(&source, None, None, pending())
        .await
        .unwrap();
    assert!(instance.launch_version.is_none());
    assert!(session.network.get().is_none());
    let library = session.root().join("instances");
    let installed = library.join(&instance.id);
    let settings = installed.join("game/config/user.txt");
    assert_eq!(fs::read(&settings).unwrap(), b"original");
    assert!(!installed.join("game/mods").exists());
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(installed.join("packwiz.json")).unwrap()).unwrap();
    assert_eq!(record["files"][0]["preserve"], true);
    fs::write(&settings, "user data").unwrap();
    fs::write(dir.path().join("settings.txt"), "tampered").unwrap();
    assert!(matches!(
        session.import_packwiz(&source, None, None, pending()).await,
        Err(Error::Pack(PackError::Checksum(_)))
    ));
    assert_eq!(fs::read_dir(&library).unwrap().count(), 1);
    assert!(session.storage.pending().unwrap().is_empty());
    drop(session);
    let mut session = open(&dir);
    assert_eq!(session.instances().unwrap()[0].versions["fabric"], "0.16.0");
    fs::write(dir.path().join("settings.txt"), "original").unwrap();
    let second = session
        .import_packwiz(&source, None, None, pending())
        .await
        .unwrap();
    assert_ne!(instance.id, second.id);
    assert_eq!(second.name, "Demo (2)");
    assert_eq!(fs::read(&settings).unwrap(), b"user data");
}

#[tokio::test]
async fn selected_alias_collisions_fail_before_provider_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let a = curse_entry(&dir, "client.pw.toml", "side = 'client'");
    let b = curse_entry(&dir, "both.pw.toml", "side = 'both'");
    for target in ["mods/DEMO.jar", "mods", "mods/demo.jar/child"] {
        let index = format!("{a}{}", b.replace("mods/demo.jar", target));
        let source = write_pack(&dir, &index);
        assert!(matches!(
            session.import_packwiz(&source, None, None, pending()).await,
            Err(Error::Pack(PackError::Path))
        ));
    }
    assert!(session.network.get().is_none());
    assert!(!session.root().join("instances").exists());
}

#[tokio::test]
async fn curseforge_payload_cancel_retry_and_publish_without_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let server = Server::bind().await;
    session
        .save_endpoints(Endpoints {
            curseforge: server.url("/cf"),
            ..Default::default()
        })
        .unwrap();
    let index = curse_entry(
        &dir,
        "demo.pw.toml",
        "[option]\noptional = true\ndefault = true",
    );
    let source = write_pack(&dir, &index);
    let library = session.root().join("instances");
    for cancel in [true, false] {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let result = run(
            session.import_packwiz(&source, None, Some("official"), async {
                if rx.await.is_err() {
                    pending::<()>().await;
                }
            }),
            async {
                let (socket, request) = server.accept().await;
                assert!(request.starts_with("POST /cf/mods/files "));
                assert!(request.ends_with(r#"{"fileIds":[456]}"#));
                assert!(!request.contains("official"));
                let url = format!("{}?token=transient", server.url("/demo"));
                let body = json!({"data":[{"id":456,"modId":123,"downloadUrl":url}]});
                respond(socket, &body.to_string()).await;
                let (mut socket, request) = server.accept().await;
                assert!(request.starts_with("GET /demo?token=transient "));
                assert!(!request.contains("official"));
                assert!(fs::read_dir(&library).unwrap().all(|e| {
                    e.unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".import-")
                }));
                if cancel {
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\npay")
                        .await
                        .unwrap();
                    tx.send(()).unwrap();
                    let _ = socket.read_u8().await;
                } else {
                    respond(socket, "payload").await;
                }
            },
        )
        .await;
        assert!(session.storage.pending().unwrap().is_empty());
        if cancel {
            assert!(matches!(result, Err(Error::Cancelled)));
            assert_eq!(fs::read_dir(&library).unwrap().count(), 0);
        } else {
            let installed = library.join(result.unwrap().id);
            assert_eq!(
                fs::read(installed.join("game/mods/demo.jar")).unwrap(),
                b"payload"
            );
            let record = fs::read_to_string(installed.join("packwiz.json")).unwrap();
            assert!(!record.contains("transient"));
            assert!(record.contains("curseforge"));
        }
    }
}

#[test]
fn restart_recovers_unpublished_import_and_preserves_published_and_unrelated_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let library = session.root().join("instances");
    let blocked = session
        .tasks
        .start("../foreign", "packwiz-import", 0)
        .unwrap()
        .id();
    let mut imported = None;
    for publish in [false, true] {
        let import = Import::plan(session.root(), "Example", Default::default()).unwrap();
        let id = session
            .tasks
            .start(&import.instance.id, "packwiz-import", 0)
            .unwrap()
            .id();
        import.create().unwrap();
        import.prepare(b"{}").unwrap();
        session.tasks.begin_commit(id).unwrap();
        if publish {
            import.publish().unwrap();
            imported = Some(import.instance.id);
        }
    }
    let bad = library.join("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
    fs::create_dir(&bad).unwrap();
    fs::write(bad.join("instance.json"), "corrupt").unwrap();
    drop(session);
    let session = open(&dir);
    assert_eq!(session.tasks.interrupted().len(), 1);
    assert_eq!(session.tasks.interrupted()[0].id, blocked);
    assert_eq!(fs::read_dir(library).unwrap().count(), 2);
    assert_eq!(session.instances().unwrap()[0].id, imported.unwrap());
}

#[tokio::test]
async fn curseforge_file_batches_enforce_membership_and_distribution_rules() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let server = Server::bind().await;
    session
        .save_endpoints(Endpoints {
            curseforge: server.url("/api"),
            ..Default::default()
        })
        .unwrap();
    let ids: Vec<_> = (1..=201).map(|id| (id, 9)).collect();
    let files=run(session.curseforge_files(&ids,None),async{
        let mut batches=Vec::new();
        for _ in 0..2 {
            let (socket,request)=server.accept().await;
            assert!(request.starts_with("POST /api/mods/files "));
            let body:serde_json::Value=serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            let ids=body["fileIds"].as_array().unwrap();
            batches.push(ids.len());
            let files:Vec<_>=ids.iter().rev().map(|id|json!({"id":id,"modId":9,"downloadUrl":format!("https://example.org/{id}")})).collect();
            respond(socket,&json!({"data":files}).to_string()).await;
        }
        batches.sort();
        assert_eq!(batches,[1,200]);
    }).await.unwrap();
    assert_eq!(files[&201], "https://example.org/201");
    for data in [
        json!([]),
        json!([{"id":1,"modId":8,"downloadUrl":"https://example.org/bad"}]),
        json!([{"id":1,"modId":9,"downloadUrl":null}]),
        json!([{"id":1,"modId":9,"downloadUrl":"a"},{"id":1,"modId":9,"downloadUrl":"b"}]),
    ] {
        let result = run(session.curseforge_files(&ids[..1], None), async {
            let (socket, _) = server.accept().await;
            respond(socket, &json!({"data":data}).to_string()).await;
        })
        .await;
        assert!(matches!(result, Err(Error::Content(_))));
    }
}

#[tokio::test]
async fn remote_modrinth_pack_uses_cdn_override_and_verifies_retry_without_stale_tail() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let server = Server::bind().await;
    session
        .save_endpoints(Endpoints {
            modrinth_cdn: server.url("/mirror"),
            ..Default::default()
        })
        .unwrap();
    let meta = format!(
        r#"
name = 'Example'
filename = 'example.jar'
[download]
url = 'https://cdn.modrinth.com/data/id/file.jar'
hash-format = 'sha1'
hash = '{}'
[update.modrinth]
mod-id = 'id'
version = 'release'
"#,
        digest("abc")
    );
    let index = format!(
        "hash-format = 'sha1'\n[[files]]\nfile = 'mods/example.pw.toml'\nmetafile = true\nhash = '{}'",
        digest(&meta)
    );
    let pack = format!(
        "name = 'Remote'\n[versions]\nminecraft = '1.20.1'\n[index]\nfile = 'index.toml'\nhash-format = 'sha1'\nhash = '{}'",
        digest(&index)
    );
    let instance = run(
        session.import_packwiz(server.url("/pack.toml").as_str(), None, None, pending()),
        async {
            server.serve("/pack.toml", &pack).await;
            server.serve("/index.toml", &index).await;
            server.serve("/mods/example.pw.toml", &meta).await;
            let (mut first, request) = server.accept().await;
            assert!(request.starts_with("GET /mirror/data/id/file.jar "));
            first
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\ntruncated")
                .await
                .unwrap();
            drop(first);
            let (mut retry, request) = server.accept().await;
            assert!(request.starts_with("GET /mirror/data/id/file.jar "));
            assert!(!request.to_lowercase().contains("range:"));
            retry
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
                )
                .await
                .unwrap();
        },
    )
    .await
    .unwrap();
    let installed = session.root().join("instances").join(instance.id);
    assert_eq!(
        fs::read(installed.join("game/mods/example.jar")).unwrap(),
        b"abc"
    );
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(installed.join("packwiz.json")).unwrap()).unwrap();
    assert_eq!(record["files"][0]["provider"]["project"], "id");
}
