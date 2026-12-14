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
                kind: "fabric".into(),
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
        Err(Error::UnsupportedLoader)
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
