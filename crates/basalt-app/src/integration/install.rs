use super::*;

fn fixture(dir: &tempfile::TempDir, server: &Server) -> (Session, Instance, String) {
    let mut app = open(dir);
    app.save_endpoints(Endpoints {
        client: server.url("/data/"),
        resources: server.url("/assets/"),
        libraries: server.url("/libs/"),
        ..Default::default()
    })
    .unwrap();
    let index = json!({"virtual":true, "map_to_resources":true, "objects":{
        "music/a":{"hash":digest("sound"),"size":5},
        "music/b":{"hash":digest("sound"),"size":5}
    }})
    .to_string();
    let version = json!({"id":"test","mainClass":"A",
        "assetIndex":{"id":"legacy","size":index.len(),"sha1":digest(&index),"url":"https://piston-meta.mojang.com/index.json"},
        "downloads":{"client":{"sha1":digest("client"),"size":6,"url":"https://piston-data.mojang.com/client"}},
        "logging":{"client":{"argument":"-Dlog4j.configurationFile=${path}","file":{"sha1":digest("logs"),"size":4,"url":"https://piston-data.mojang.com/log"}}},
        "libraries":[{"name":"example:lib:1","downloads":{"artifact":{"sha1":digest("lib"),"size":3,"url":"https://libraries.minecraft.net/lib"}}}]
    }).to_string();
    for (key, data) in [
        (
            "mojang/manifest-v2".to_owned(),
            manifest(&[("test", &version)]),
        ),
        ("mojang/version/test".into(), version),
        (format!("mojang/assets/{}", digest(&index)), index.clone()),
    ] {
        app.storage.cache_metadata(&key, data.as_bytes()).unwrap();
    }
    let staged = basalt_instances::Import::plan(
        app.root(),
        "sample",
        [("minecraft".into(), "test".into())].into(),
    )
    .unwrap();
    staged.create().unwrap();
    staged.prepare_game().unwrap();
    staged.publish().unwrap();
    let instance = app.instances().unwrap().pop().unwrap();
    (app, instance, index)
}

#[tokio::test]
async fn installs_one_snapshot_repairs_one_object_and_rebuilds_aliases_offline() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::bind().await;
    let (mut app, instance, index) = fixture(&dir, &server);
    let id = &instance.id;
    let plan = app.plan_install(id, false).await.unwrap().value;
    let preview = plan.preview().await.unwrap();
    assert_eq!(
        (
            preview.missing.len(),
            preview.missing_bytes,
            preview.copy_bytes
        ),
        (4, 18, 20)
    );
    assert!(!instance.game_directory().join("resources").exists());
    let hash = digest("sound");
    let asset = format!("/assets/{}/{hash}", &hash[..2]);
    let root = app.root().to_owned();
    let client = root
        .join("clients")
        .join(format!("{}.jar", digest("client")));
    fs::create_dir_all(client.parent().unwrap()).unwrap();
    fs::write(client.with_extension("jar.part"), b"cli").unwrap();
    // A refresh between preview and execution must not alter the chosen snapshot.
    app.storage
        .cache_metadata("mojang/version/test", b"bad")
        .unwrap();
    let result = run(app.install_instance(plan,pending(), |_|{}), async {
        for _ in 0..4 {
            let (mut socket,request) = server.accept().await;
            match request.split_whitespace().nth(1).unwrap() {
                "/data/client" => {
                    assert!(request.to_lowercase().contains("range: bytes=3-"));
                    socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 3-5/6\r\nConnection: close\r\n\r\nent").await.unwrap();
                }
                "/data/log" => respond(socket,"logs").await,
                "/libs/lib" => respond(socket,"lib").await,
                path if path==asset => respond(socket,"sound").await,
                other => panic!("unexpected request {other}"),
            }
        }
    }).await.unwrap();
    assert_eq!((result.verified_bytes, result.reused_bytes), (18, 3));
    let installed = app.instance(id).unwrap();
    assert_eq!(
        installed.installed_versions.as_ref(),
        Some(&instance.versions)
    );
    assert_eq!(installed.launch_version.as_deref(), Some("test"));
    let view = root.join("assets/views").join(digest(&index));
    let index_path = view.join("indexes/legacy.json");
    assert_eq!(fs::read_to_string(&index_path).unwrap(), index);
    let resources = instance.game_directory().join("resources/music");
    let virtual_dir = view.join("virtual/legacy/music");
    for base in [&resources, &virtual_dir] {
        for name in ["a", "b"] {
            assert_eq!(fs::read(base.join(name)).unwrap(), b"sound");
        }
    }
    fs::remove_file(&index_path).unwrap();
    fs::remove_file(resources.join("a")).unwrap();
    fs::write(virtual_dir.join("b"), b"wrong").unwrap();
    drop(app);
    let mut app = open(&dir);
    let plan = app.plan_install(id, true).await.unwrap().value;
    let preview = plan.preview().await.unwrap();
    assert_eq!(
        (
            preview.missing_bytes,
            preview.copy_bytes,
            preview.index_bytes
        ),
        (0, 10, index.len() as u64)
    );
    assert_eq!(
        app.install_instance(plan, pending(), |_| {})
            .await
            .unwrap()
            .reused,
        4
    );
    assert!(app.network.get().is_none());
    assert_eq!(fs::read(resources.join("a")).unwrap(), b"sound");
    let object = root.join("assets/objects").join(&hash[..2]).join(&hash);
    fs::write(&object, b"wrong").unwrap();
    let plan = app.plan_install(id, true).await.unwrap().value;
    assert_eq!(plan.preview().await.unwrap().missing, vec![object.clone()]);
    assert!(matches!(
        app.install_instance(plan, pending(), |_| {}).await,
        Err(Error::NotCached(_))
    ));
    assert!(app.network.get().is_none());
    assert_eq!(app.instance(id).unwrap(), installed);
    let version = app
        .storage
        .metadata(&format!(
            "mojang/installed/{}",
            installed.installed_metadata_sha1.unwrap()
        ))
        .unwrap()
        .unwrap();
    app.storage
        .cache_metadata("mojang/version/test", &version)
        .unwrap();
    let plan = app.plan_install(id, false).await.unwrap().value;
    let result = run(
        app.install_instance(plan, pending(), |_| {}),
        server.serve(&asset, "sound"),
    )
    .await
    .unwrap();
    assert_eq!((result.reused, result.reused_bytes), (3, 13));
    assert_eq!(fs::read(object).unwrap(), b"sound");
}

#[tokio::test]
async fn conflict_does_not_write_aliases_or_block_edits_and_stale_plans_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::bind().await;
    let (mut app, instance, _) = fixture(&dir, &server);
    let id = &instance.id;
    let plan = app.plan_install(id, true).await.unwrap().value;
    let resources = instance.game_directory().join("resources/music");
    fs::create_dir_all(&resources).unwrap();
    fs::write(resources.join("b"), b"owned").unwrap();
    assert!(matches!(
        app.install_instance(plan, pending(), |_| {}).await,
        Err(Error::Instance(_))
    ));
    assert_eq!(app.instance(id).unwrap(), instance);
    assert_eq!(fs::read(resources.join("b")).unwrap(), b"owned");
    assert!(!resources.join("a").exists());
    let stale = app.plan_install(id, true).await.unwrap().value;
    app.edit_instance(
        id,
        InstanceEdit {
            loader: Some(Loader::Modded {
                kind: "forge".into(),
                version: "1".into(),
            }),
            ..Default::default()
        },
        true,
    )
    .await
    .unwrap();
    assert!(matches!(
        app.install_instance(stale, pending(), |_| {}).await,
        Err(Error::InvalidInstallPlan)
    ));
    assert!(matches!(
        app.plan_install(id, true).await,
        Err(Error::NotCached(_))
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn redirected_resource_directory_cannot_write_outside_the_game() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::bind().await;
    let (mut app, instance, _) = fixture(&dir, &server);
    let plan = app.plan_install(&instance.id, true).await.unwrap().value;
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), instance.game_directory().join("resources"))
        .unwrap();
    assert!(matches!(
        app.install_instance(plan, pending(), |_| {}).await,
        Err(Error::CacheFile(_))
    ));
    assert!(!outside.path().join("music").exists());
    assert_eq!(app.instance(&instance.id).unwrap(), instance);
}

#[tokio::test]
async fn cancellation_preserves_last_installed_version_and_full_part_is_usable_offline() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::bind().await;
    let (mut app, instance, _) = fixture(&dir, &server);
    let mut previous = instance.clone();
    previous.launch_version = Some("previous".into());
    previous.installed_versions = Some([("minecraft".into(), "previous".into())].into());
    basalt_instances::save(app.root(), &instance, &previous).unwrap();
    let plan = app.plan_install(&instance.id, true).await.unwrap().value;
    let preview = plan.preview().await.unwrap();
    for path in preview.missing {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let name = path.file_stem().unwrap().to_str().unwrap();
        let body = ["client", "logs", "lib", "sound"]
            .into_iter()
            .find(|data| digest(data) == name)
            .unwrap();
        if body == "client" {
            fs::write(path.with_extension("jar.part"), body).unwrap();
        } else {
            fs::write(path, body).unwrap();
        }
    }
    assert_eq!(plan.preview().await.unwrap().missing_bytes, 0);
    let cancel = tokio_util::sync::CancellationToken::new();
    let result = app
        .install_instance(plan, cancel.cancelled(), |p| {
            if p.verified == p.total {
                cancel.cancel();
            }
        })
        .await;
    assert!(matches!(result, Err(Error::Cancelled)));
    assert_eq!(app.instance(&instance.id).unwrap(), previous);
    assert!(app.storage.pending().unwrap().is_empty());
    assert!(!instance.game_directory().join("resources").exists());
    let plan = app.plan_install(&instance.id, true).await.unwrap().value;
    assert_eq!(
        app.install_instance(plan, pending(), |_| {})
            .await
            .unwrap()
            .reused_bytes,
        18
    );
    assert!(app.network.get().is_none());
    assert_eq!(
        app.instance(&instance.id)
            .unwrap()
            .launch_version
            .as_deref(),
        Some("test")
    );
}

const PROFILE: &str = "/fabric/test/0.16/profile/json";
const MAVEN: &str = "/maven/net/fabricmc/fabric-loader/0.16/fabric-loader-0.16.jar";

async fn modded(dir: &tempfile::TempDir, server: &Server) -> (Session, String) {
    let (mut app, instance, _) = fixture(dir, server);
    let mut endpoints = app.endpoints().clone();
    endpoints.fabric_meta = server.url("/fabric/");
    endpoints.fabric_maven = server.url("/maven");
    app.save_endpoints(endpoints).unwrap();
    let vanilla = app.plan_install(&instance.id, true).await.unwrap().value;
    for path in vanilla.preview().await.unwrap().missing {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let name = path.file_stem().unwrap().to_str().unwrap();
        let body = ["client", "logs", "lib", "sound"]
            .into_iter()
            .find(|data| digest(data) == name)
            .unwrap();
        fs::write(path, body).unwrap();
    }
    app.install_instance(vanilla, pending(), |_| {})
        .await
        .unwrap();
    app.edit_instance(
        &instance.id,
        InstanceEdit {
            loader: Some(Loader::Modded {
                kind: "fabric".into(),
                version: "0.16".into(),
            }),
            ..Default::default()
        },
        true,
    )
    .await
    .unwrap();
    (app, instance.id)
}

async fn loader_reply(server: &Server, status: u16, checksum: &str) {
    let profile=json!({"id":"fabric-loader-0.16-test","inheritsFrom":"test","mainClass":"example.Main",
        "libraries":[{"name":"net.fabricmc:fabric-loader:0.16","url":"https://maven.fabricmc.net/","size":6}]}).to_string();
    server.serve(PROFILE, &profile).await;
    for suffix in ["sha1", "sha256", "sha512"] {
        let (mut socket, headers) = server.accept().await;
        assert!(headers.starts_with(&format!("GET {MAVEN}.{suffix} HTTP/")));
        socket.write_all(format!("HTTP/1.1 {status} Response\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{checksum}",checksum.len()).as_bytes()).await.unwrap();
        if status != 404 {
            break;
        }
    }
}

#[tokio::test]
async fn missing_checksum_exception_is_per_install_and_never_promotes_private_jars() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::bind().await;
    let (mut app, id) = modded(&dir, &server).await;
    for (status, body) in [(404, ""), (200, "bad digest"), (403, "")] {
        let policy = if status == 404 {
            MavenPolicy::RequireChecksum
        } else {
            MavenPolicy::AllowMissingOnce
        };
        let err = run(
            app.plan_install_with_policy(&id, false, policy),
            loader_reply(&server, status, body),
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(
            (status, err),
            (404, Error::MissingChecksum(_))
                | (200, Error::InvalidChecksum(_))
                | (403, Error::Network(_))
        ));
        assert_eq!(
            app.instance(&id).unwrap().launch_version.as_deref(),
            Some("test")
        );
    }
    let plan = run(
        app.plan_install_with_policy(&id, false, MavenPolicy::AllowMissingOnce),
        loader_reply(&server, 404, ""),
    )
    .await
    .unwrap();
    assert_eq!(plan.warnings.len(), 1);
    assert_eq!(plan.value.preview().await.unwrap().unverified_bytes, 6);
    run(
        app.install_instance(plan.value, pending(), |_| {}),
        server.serve(MAVEN, "loader"),
    )
    .await
    .unwrap();
    let hash = digest("loader");
    assert_eq!(
        fs::read(
            app.root()
                .join("private-libraries")
                .join(&id)
                .join(format!("{hash}.jar"))
        )
        .unwrap(),
        b"loader"
    );
    assert!(!crate::assets::library_path(&app.root().join("libraries"), &hash).exists());
    assert_eq!(
        app.instance(&id).unwrap().launch_version.as_deref(),
        Some("fabric-loader-0.16-test")
    );
    drop(app);
    let app = open(&dir);
    assert!(matches!(
        app.plan_install(&id, true).await,
        Err(Error::MissingChecksum(_))
    ));
    assert!(matches!(
        run(app.plan_install(&id, false), loader_reply(&server, 404, "")).await,
        Err(Error::MissingChecksum(_))
    ));
}

#[tokio::test]
async fn maven_checksum_remains_mandatory_when_exception_is_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::bind().await;
    let (mut app, id) = modded(&dir, &server).await;
    let hash = digest("loader");
    let plan = run(
        app.plan_install_with_policy(&id, false, MavenPolicy::AllowMissingOnce),
        loader_reply(&server, 200, &hash),
    )
    .await
    .unwrap();
    assert!(plan.warnings.is_empty());
    let dest = crate::assets::library_path(&app.root().join("libraries"), &hash);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(&dest, "broken").unwrap();
    assert_eq!(
        plan.value.preview().await.unwrap().missing,
        vec![dest.clone()]
    );
    run(
        app.install_instance(plan.value, pending(), |_| {}),
        server.serve(MAVEN, "loader"),
    )
    .await
    .unwrap();
    assert_eq!(fs::read(dest).unwrap(), b"loader");
    let plan = app.plan_install(&id, true).await.unwrap().value;
    assert_eq!(
        app.install_instance(plan, pending(), |_| {})
            .await
            .unwrap()
            .reused,
        5
    );
    assert!(!app.root().join("private-libraries").exists());
}

#[tokio::test]
async fn sha256_only_library_must_match_even_with_one_time_permission() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::bind().await;
    let (mut app, id) = modded(&dir, &server).await;
    let profile=json!({"id":"fabric-loader-0.16-test","inheritsFrom":"test","mainClass":"example.Main",
        "libraries":[{"name":"net.fabricmc:fabric-loader:0.16","url":"https://maven.fabricmc.net/","size":6,
            "sha256":"d47712cceb4c780603026e6325221c1bcff90679ebc076baa51c71ebe796717c"}]}).to_string();
    for body in ["broken", "loader"] {
        let plan = run(
            app.plan_install_with_policy(&id, false, MavenPolicy::AllowMissingOnce),
            server.serve(PROFILE, &profile),
        )
        .await
        .unwrap();
        assert!(plan.warnings.is_empty());
        let result = run(
            app.install_instance(plan.value, pending(), |_| {}),
            server.serve(MAVEN, body),
        )
        .await;
        if body == "broken" {
            assert!(matches!(result, Err(Error::InvalidChecksum(_))));
            assert_eq!(
                app.instance(&id).unwrap().launch_version.as_deref(),
                Some("test")
            );
            assert!(
                !crate::assets::library_path(&app.root().join("libraries"), &digest(body)).exists()
            );
        } else {
            assert_eq!(result.unwrap().verified, 5);
            assert_eq!(
                app.plan_install(&id, true)
                    .await
                    .unwrap()
                    .value
                    .preview()
                    .await
                    .unwrap()
                    .missing_bytes,
                0
            );
        }
    }
}

#[tokio::test]
async fn one_failed_provider_preserves_other_results_and_catalog_cache_is_source_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::bind().await;
    let mut app = open(&dir);
    let mut urls = app.endpoints().clone();
    urls.fabric_meta = server.url("/fabric");
    urls.quilt_meta = server.url("/quilt");
    app.save_endpoints(urls.clone()).unwrap();
    let providers = [LoaderKind::Fabric, LoaderKind::Quilt, LoaderKind::Fabric];
    let lists = run(app.loader_versions("1.20.1", &providers, false), async {
        for _ in 0..2 {
            let (socket, headers) = server.accept().await;
            if headers.starts_with("GET /fabric/1.20.1 ") {
                respond(socket, r#"[{"loader":{"version":"1","stable":true}}]"#).await;
            } else {
                assert!(headers.starts_with("GET /quilt/1.20.1 "));
                respond(socket, "bad").await;
            }
        }
    })
    .await;
    assert_eq!(lists.len(), 2);
    assert_eq!(
        lists[0].1.as_ref().unwrap().value.versions[0].channel,
        LoaderChannel::Stable
    );
    assert!(lists[1].1.is_err());
    let fallback = run(
        app.loader_versions("1.20.1", &providers[..1], false),
        server.serve("/fabric/1.20.1", "invalid"),
    )
    .await;
    assert_eq!(fallback[0].1.as_ref().unwrap().warnings.len(), 1);
    urls.fabric_meta = server.url("/mirror");
    app.save_endpoints(urls).unwrap();
    assert!(matches!(
        app.loader_versions("1.20.1", &providers[..1], true).await[0].1,
        Err(Error::NotCached(_))
    ));
}

#[tokio::test]
async fn matching_sha1_never_publishes_a_library_with_a_conflicting_sha256() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::bind().await;
    let (mut app, id) = modded(&dir, &server).await;
    let hash = digest("loader");
    let profile=json!({"id":"fabric-loader-0.16-test","inheritsFrom":"test","mainClass":"example.Main",
        "libraries":[{"name":"net.fabricmc:fabric-loader:0.16","url":"https://maven.fabricmc.net/","size":6,
            "sha1":hash,"sha256":"0".repeat(64)}]}).to_string();
    let installed = app.instance(&id).unwrap();
    let dest = crate::assets::library_path(&app.root().join("libraries"), &hash);
    let plan = run(
        app.plan_install_with_policy(&id, false, MavenPolicy::AllowMissingOnce),
        server.serve(PROFILE, &profile),
    )
    .await
    .unwrap();
    let result = run(
        app.install_instance(plan.value, pending(), |_| {}),
        server.serve(MAVEN, "loader"),
    )
    .await;
    assert!(matches!(result, Err(Error::InvalidChecksum(_))));
    assert!(!dest.exists());
    assert_eq!(app.instance(&id).unwrap(), installed);
    let plan = run(
        app.plan_install(&id, false),
        server.serve(PROFILE, &profile),
    )
    .await
    .unwrap();
    assert!(matches!(
        plan.value.preview().await,
        Err(Error::InvalidChecksum(_))
    ));
    fs::write(&dest, "loader").unwrap();
    assert!(matches!(
        plan.value.preview().await,
        Err(Error::InvalidChecksum(_))
    ));
    assert!(matches!(
        app.install_instance(plan.value, pending(), |_| {}).await,
        Err(Error::InvalidChecksum(_))
    ));
    assert_eq!(app.instance(&id).unwrap(), installed);
}

#[tokio::test]
async fn server_inspection_cannot_replace_the_last_valid_offline_client_installer() {
    use std::io::{Cursor, Write};
    use zip::{ZipWriter, write::SimpleFileOptions};

    let dir = tempfile::tempdir().unwrap();
    let server = Server::bind().await;
    let mut app = open(&dir);
    app.save_endpoints(Endpoints {
        forge_maven: server.url("/repo/"),
        ..Default::default()
    })
    .unwrap();
    let mut profile = json!({
        "spec":1,"minecraft":"1.20.1","version":"1.20.1-forge-47","json":"/version.json",
        "libraries":[{"name":"a:worker:1","downloads":{"artifact":{
            "path":"a/worker/1/worker-1.jar","url":"https://maven.minecraftforge.net/a/worker/1/worker-1.jar",
            "sha1":"a".repeat(40),"size":4
        }}}],
        "processors":[{"jar":"a:worker:1","classpath":[],"args":["server"],"sides":["server"]}],
        "data":{"BINPATCH":{"client":"/data/client.lzma"}}
    });
    for key in basalt_minecraft::installer::CLIENT_OUTPUTS {
        let ext = if key.ends_with("MAPPINGS") {
            "txt"
        } else {
            "jar"
        };
        profile["data"][key] = json!({"client":format!("[a:result:1:{key}@{ext}]")});
        profile["processors"].as_array_mut().unwrap().push(json!({
            "jar":"a:worker:1","classpath":[],"args":["--output",format!("{{{key}}}")],"sides":["client"]
        }));
    }
    let launch = json!({"id":"1.20.1-forge-47","inheritsFrom":"1.20.1","mainClass":"launch.Main","libraries":[]});
    let archive = |patch: bool| {
        let mut jar = ZipWriter::new(Cursor::new(Vec::new()));
        for (file, data) in [
            ("install_profile.json", &profile),
            ("version.json", &launch),
        ] {
            jar.start_file(file, SimpleFileOptions::default()).unwrap();
            jar.write_all(data.to_string().as_bytes()).unwrap();
        }
        if patch {
            jar.start_file("data/client.lzma", SimpleFileOptions::default())
                .unwrap();
            jar.write_all(b"patch").unwrap();
        }
        let bytes = jar.finish().unwrap().into_inner();
        let hash = format!("{:x}", Sha1::digest(&bytes));
        app.storage
            .cache_metadata(&format!("installer/archive/{hash}"), &bytes)
            .unwrap();
        hash
    };
    let original = archive(true);
    let replacement = archive(false);
    let inspect =
        |side, offline| app.inspect_installer(LoaderKind::Forge, "1.20.1", "47", side, offline);
    let path = "/repo/net/minecraftforge/forge/1.20.1-47/forge-1.20.1-47-installer.jar.sha1";
    use InstallerSide::{Client, Server as ServerSide};
    run(inspect(Client, false), server.serve(path, &original))
        .await
        .unwrap();
    run(inspect(ServerSide, false), server.serve(path, &replacement))
        .await
        .unwrap();
    assert!(matches!(
        run(inspect(Client, false), server.serve(path, &replacement)).await,
        Err(Error::InstallerArchive)
    ));
    inspect(Client, true).await.unwrap();
    inspect(ServerSide, true).await.unwrap();
}
