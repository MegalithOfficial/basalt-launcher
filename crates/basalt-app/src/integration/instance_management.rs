use super::*;
use basalt_instances::Import;

fn fixture(dir: &tempfile::TempDir) -> Session {
    let session = open(dir);
    session
        .storage
        .cache_metadata(
            "mojang/manifest-v2",
            manifest(&[("1.20.1", "one"), ("1.5.2", "two")]).as_bytes(),
        )
        .unwrap();
    session
}

#[tokio::test]
async fn validates_before_creation_and_preserves_identity_across_restarts_and_moves() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = fixture(&dir);
    let library = session.root().join("instances");
    for (name, version, loader) in [
        (" ", "1.20.1", Loader::Vanilla),
        ("Demo", "unknown", Loader::Vanilla),
        (
            "Demo",
            "1.20.1",
            Loader::Modded {
                kind: "forge".into(),
                version: " ".into(),
            },
        ),
    ] {
        assert!(
            session
                .create_instance(name, version, loader, true)
                .await
                .is_err()
        );
    }
    assert!(!library.exists());
    assert!(session.storage.pending().unwrap().is_empty());
    let first = session
        .create_instance(" Demo ", "1.20.1", Loader::Vanilla, true)
        .await
        .unwrap()
        .value;
    let second = session
        .create_instance("demo", "1.20.1", Loader::Vanilla, true)
        .await
        .unwrap()
        .value;
    assert_eq!(second.name, "demo (2)");
    assert_ne!(first.id, second.id);
    let moved = library.join("renamed");
    fs::rename(library.join(&first.id), &moved).unwrap();
    assert!(!moved.join("packwiz.json").exists());
    assert_eq!(moved.join("game").read_dir().unwrap().count(), 0);
    assert!(session.network.get().is_none());
    drop(session);
    let mut session = open(&dir);
    let status = session.instance_status(&first.id).unwrap();
    assert_eq!(status.installation, Installation::Pending);
    assert!(status.game_present);
    assert_eq!(status.packwiz, PackwizState::Absent);
    assert_eq!(status.running, None);
    let edit = InstanceEdit {
        name: Some("Demo".into()),
        notes: Some("note".into()),
        ..Default::default()
    };
    let first = session
        .edit_instance(&first.id, edit, false)
        .await
        .unwrap()
        .value;
    assert_eq!(first.name, "Demo");
    assert_eq!(
        session.instance(&first.id).unwrap().notes.as_deref(),
        Some("note")
    );
    assert_eq!(session.instance(&second.id).unwrap().notes, None);
    assert!(session.network.get().is_none());
    fs::rename(moved.join("game"), moved.join("elsewhere")).unwrap();
    assert!(!session.instance_status(&first.id).unwrap().game_present);
    let duplicate = library.join("duplicate");
    fs::create_dir(&duplicate).unwrap();
    fs::copy(moved.join("instance.json"), duplicate.join("instance.json")).unwrap();
    assert!(session.instance(&first.id).is_err());
}

#[tokio::test]
async fn edits_validate_inherited_memory_and_keep_last_install_and_pack_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = fixture(&dir);
    let versions = [
        ("minecraft".to_owned(), "1.20.1".to_owned()),
        ("fabric".into(), "0.16".into()),
    ]
    .into();
    let import = Import::plan(session.root(), "Pack", versions).unwrap();
    import.create().unwrap();
    let pack = br#"{"source":"pack.toml","revision":"abc","files":[]}"#;
    import.prepare(pack).unwrap();
    import.publish().unwrap();
    let id = import.instance.id;
    let root = session.root().join("instances").join(&id);
    let descriptor = root.join("instance.json");
    // A pre-A1 record and an unknown future field must survive a local edit.
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&descriptor).unwrap()).unwrap();
    record["custom"] = json!({"preserve":true});
    record["launch_version"] = json!("fabric-old");
    fs::write(&descriptor, record.to_string()).unwrap();
    let status = session.instance_status(&id).unwrap();
    assert_eq!(status.installation, Installation::Unverified);
    assert_eq!(status.packwiz, PackwizState::Present);
    record["installed_versions"] = record["versions"].clone();
    fs::write(&descriptor, record.to_string()).unwrap();
    let result = session
        .edit_instance(
            &id,
            InstanceEdit {
                loader: Some(Loader::Vanilla),
                min_mb: Some(2048),
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
    assert!(result.warnings.iter().any(|w| w.contains("Packwiz")));
    let status = session.instance_status(&id).unwrap();
    assert_eq!(status.installation, Installation::VersionChanged);
    assert_eq!(
        status.instance.launch_version.as_deref(),
        Some("fabric-old")
    );
    assert_eq!(
        status.instance.installed_versions.unwrap()["fabric"],
        "0.16"
    );
    assert!(!status.instance.versions.contains_key("fabric"));
    assert_eq!(fs::read(root.join("packwiz.json")).unwrap(), pack);
    let prior = fs::read(&descriptor).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&prior).unwrap()["custom"],
        record["custom"]
    );
    assert!(
        session
            .edit_instance(
                &id,
                InstanceEdit {
                    name: Some("wrong".into()),
                    max_mb: Some(1024),
                    ..Default::default()
                },
                true
            )
            .await
            .is_err()
    );
    assert!(
        session
            .edit_instance(
                &id,
                InstanceEdit {
                    version: Some("missing".into()),
                    ..Default::default()
                },
                true
            )
            .await
            .is_err()
    );
    assert_eq!(fs::read(&descriptor).unwrap(), prior);
    let small = Memory {
        min_mb: 512,
        max_mb: 1024,
    };
    assert!(session.save_memory(Target::Game, small).is_err());
    session
        .edit_instance(
            &id,
            InstanceEdit {
                reset_memory: true,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
    session.save_memory(Target::Game, small).unwrap();
    fs::write(root.join("packwiz.json"), "{").unwrap();
    let status = session.instance_status(&id).unwrap();
    assert_eq!(status.packwiz, PackwizState::Invalid);
    assert_eq!(status.memory, small);
    assert!(session.network.get().is_none());
}

#[tokio::test]
async fn interrupted_creation_recovers_only_staging_and_never_removes_published_games() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = fixture(&dir);
    let item = session
        .create_instance("Keep", "1.20.1", Loader::Vanilla, true)
        .await
        .unwrap()
        .value;
    let library = session.root().join("instances");
    let kept = library.join(&item.id).join("game/world");
    fs::write(&kept, b"keep").unwrap();
    for publish in [false, true] {
        let import = Import::plan(session.root(), "Another", item.versions.clone()).unwrap();
        let task = session
            .tasks
            .start(&import.instance.id, "instance-create", 0)
            .unwrap()
            .id();
        import.create().unwrap();
        import.prepare_game().unwrap();
        assert!(
            session
                .instances()
                .unwrap()
                .iter()
                .all(|i| i.id != import.instance.id)
        );
        if publish {
            session.tasks.begin_commit(task).unwrap();
            import.publish().unwrap();
        }
    }
    let task = session
        .tasks
        .start(&item.id, "game-install", 1)
        .unwrap()
        .id();
    assert_eq!(
        session.instance_status(&item.id).unwrap().active_task,
        Some(task)
    );
    drop(session);
    let mut session = open(&dir);
    assert_eq!(session.instances().unwrap().len(), 2);
    assert_eq!(library.read_dir().unwrap().count(), 2);
    assert_eq!(fs::read(kept).unwrap(), b"keep");
    assert_eq!(
        session.instance_status(&item.id).unwrap().interrupted_task,
        Some(task)
    );
    assert!(matches!(
        session
            .edit_instance(&item.id, InstanceEdit::default(), true)
            .await,
        Err(Error::Tasks(basalt_tasks::Error::Busy))
    ));
    assert_eq!(session.storage.pending().unwrap().len(), 1);
}

#[tokio::test]
async fn refresh_fallback_warns_and_edit_does_not_clobber_external_changes_during_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = open(&dir);
    let server = Server::bind().await;
    session
        .save_endpoints(Endpoints {
            manifest: server.url("/list"),
            ..Default::default()
        })
        .unwrap();
    let catalog = manifest(&[("v1", "one"), ("v2", "two")]);
    run(session.catalog(false), server.serve("/list", &catalog))
        .await
        .unwrap();
    let created = run(
        session.create_instance("Demo", "v1", Loader::Vanilla, false),
        server.serve("/list", "not a catalog"),
    )
    .await
    .unwrap();
    assert_eq!(created.warnings.len(), 1);
    let id = created.value.id;
    let path = session
        .root()
        .join("instances")
        .join(&id)
        .join("instance.json");
    let result = run(
        session.edit_instance(
            &id,
            InstanceEdit {
                version: Some("v2".into()),
                ..Default::default()
            },
            false,
        ),
        async {
            let (socket, _) = server.accept().await;
            let mut record: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            record["notes"] = json!("external");
            fs::write(&path, record.to_string()).unwrap();
            respond(socket, &catalog).await;
        },
    )
    .await;
    assert!(matches!(result, Err(Error::Instance(_))));
    let preserved = session.instance(&id).unwrap();
    assert_eq!(preserved.notes.as_deref(), Some("external"));
    assert_eq!(preserved.versions["minecraft"], "v1");
    let updated = session
        .edit_instance(
            &id,
            InstanceEdit {
                version: Some("v2".into()),
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
    assert_eq!(updated.value.versions["minecraft"], "v2");
}
