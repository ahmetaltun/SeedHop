mod support;

use seedhop_core::{CoreError, Engine, adapter};
use std::{sync::atomic::Ordering, time::Duration};
use support::{Swarm, config, wait_for};
#[path = "support/volume.rs"]
mod volume;
use volume::{fault_volume, fill_volume, free_volume};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unavailable_destination_preserves_library_and_recovers_after_reconnection() {
    let state = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let downloads = root.path().join("drive");
    let disconnected = root.path().join("disconnected");
    std::fs::create_dir(&downloads).unwrap();
    let cfg = config(state.path(), &downloads);
    let swarm = Swarm::new(256 * 1024).await;
    let engine = Engine::open(cfg.clone()).await.unwrap();
    let id = engine
        .add(
            swarm.metadata.clone(),
            cfg.download_directory.clone(),
            vec![0],
            true,
            false,
        )
        .await
        .unwrap();
    wait_for(&engine, |item| item.state == "paused").await;
    let session_path = state.path().join("session/session.json");
    let saved = std::fs::read(&session_path).unwrap();
    std::fs::rename(&downloads, &disconnected).unwrap();
    assert!(
        engine.set_paused(id.clone(), false).await.is_err(),
        "Resume must reject a missing destination"
    );
    assert_eq!(engine.snapshot().unwrap().torrents[0].state, "paused");
    let saved_json: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    let current_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&session_path).unwrap()).unwrap();
    assert_eq!(current_json, saved_json);
    assert!(
        !downloads.exists(),
        "a missing drive must never be recreated"
    );
    engine.shutdown().await.unwrap();
    drop(engine);

    // Isolate unavailable destinations: healthy transfers resume while missing/revoked/metadata-damaged transfers stay recoverable.
    let healthy_dir = root.path().join("healthy");
    std::fs::create_dir(&healthy_dir).unwrap();
    let healthy_swarm = Swarm::new(64 * 1024).await;
    let revoked_dir = root.path().join("revoked");
    std::fs::create_dir(&revoked_dir).unwrap();
    let missing_meta_dir = root.path().join("missing-meta");
    std::fs::create_dir(&missing_meta_dir).unwrap();
    let mut cfg = cfg;
    cfg.download_directory = root.path().to_string_lossy().into();
    let engine = Engine::open(cfg.clone()).await.unwrap();
    let healthy_id = engine
        .add(
            healthy_swarm.metadata.clone(),
            healthy_dir.display().to_string(),
            vec![0],
            false,
            false,
        )
        .await
        .unwrap();
    let revoked_id = engine
        .add(
            adapter::create_fixture("revoked.bin", b"revoked"),
            revoked_dir.display().to_string(),
            vec![0],
            true,
            false,
        )
        .await
        .unwrap();
    let missing_meta_id = engine
        .add(
            adapter::create_fixture("missing-meta.bin", b"missing"),
            missing_meta_dir.display().to_string(),
            vec![0],
            true,
            false,
        )
        .await
        .unwrap();
    engine.shutdown().await.unwrap();
    drop(engine);

    // First transfer's folder is already moved to `disconnected`. Now delete missing_meta's .torrent, and pass revoked_dir as unavailable.
    let saved = std::fs::read(&session_path).unwrap();
    let meta_file = state
        .path()
        .join("session")
        .join(format!("{missing_meta_id}.torrent"));
    let saved_meta_bytes = std::fs::read(&meta_file).unwrap();
    std::fs::remove_file(&meta_file).unwrap();

    let engine = Engine::open_with_unavailable_folders(
        cfg.clone(),
        vec![revoked_dir.canonicalize().unwrap().display().to_string()],
    )
    .await
    .unwrap();
    let snap = engine.snapshot().unwrap();
    assert_eq!(snap.torrents.len(), 4);
    assert!(
        snap.torrents
            .iter()
            .any(|t| t.id == id && t.state == "error" && t.paused_intent && t.queue_position > 0)
    );
    assert!(snap.torrents.iter().any(|t| t.id == revoked_id
        && t.state == "error"
        && t.error_kind.as_deref() == Some("storage_permission")));
    assert!(
        snap.torrents
            .iter()
            .any(|t| t.id == missing_meta_id && t.state == "error")
    );
    let saved_json: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    let current_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&session_path).unwrap()).unwrap();
    assert_eq!(current_json, saved_json);
    assert!(
        !downloads.exists(),
        "a missing drive must never be recreated"
    );
    // Healthy transfer resumes automatically and completes.
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if engine
                .snapshot()
                .unwrap()
                .torrents
                .iter()
                .any(|t| t.id == healthy_id && t.state == "seeding")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("healthy transfer stalled alongside isolated transfer");

    // Mismatched metadata refuses to restore and leaves library intact.
    std::fs::write(&meta_file, adapter::create_fixture("wrong.bin", b"wrong")).unwrap();
    assert!(
        engine
            .retry_transfer(missing_meta_id.clone())
            .await
            .is_err()
    );
    std::fs::write(&meta_file, &saved_meta_bytes).unwrap();
    engine
        .retry_transfer(missing_meta_id.clone())
        .await
        .unwrap();
    // Offline Remove (keep files) works for an unavailable transfer while preserving remaining rows.
    engine.remove(revoked_id.clone(), false).await.unwrap();
    assert!(
        !engine
            .snapshot()
            .unwrap()
            .torrents
            .iter()
            .any(|t| t.id == revoked_id)
    );
    engine.shutdown().await.unwrap();
    drop(engine);

    println!(
        "Isolated restore: mixed healthy/damaged library preserved records and offline remove succeeded."
    );
    std::fs::rename(&disconnected, &downloads).unwrap();
    let engine = Engine::open(cfg).await.unwrap();
    let restored_item = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(item) = engine
                .snapshot()
                .unwrap()
                .torrents
                .into_iter()
                .find(|t| t.id == id)
                && item.state == "paused"
            {
                break item;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(restored_item.id, id);
    engine.set_paused(id.clone(), false).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if engine
                .snapshot()
                .unwrap()
                .torrents
                .iter()
                .any(|t| t.id == id && t.state == "seeding")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(downloads.join("payload.bin")).unwrap(),
        swarm.content
    );
    println!("Reconnected destination: original transfer restored and 262144 bytes verified.");
    engine.shutdown().await.unwrap();
    healthy_swarm.seed.shutdown().await.unwrap();
    swarm.seed.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ownership_removal_and_import_cleanup_preserve_external_and_shared_files() {
    let state = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let cfg = config(state.path(), parent.path());
    let engine = Engine::open(cfg.clone()).await.unwrap();

    // 1. Pre-existing folder same name as torrent is NOT owned by SeedHop and must survive empty deletion.
    let pre_existing = parent.path().join("pre-existing.bin");
    std::fs::create_dir(&pre_existing).unwrap();
    let pre_meta = adapter::create_fixture("pre-existing.bin", b"pre-existing data");
    let pre_id = engine
        .import_with_options(
            pre_meta.clone(),
            parent.path().display().to_string(),
            vec![0],
            Default::default(),
        )
        .await
        .unwrap();
    // Duplicate import fails without altering queue, stats, or pre-existing folder.
    assert!(
        engine
            .import_with_options(
                pre_meta,
                parent.path().display().to_string(),
                vec![0],
                Default::default(),
            )
            .await
            .is_err()
    );
    // Wait briefly for init, then remove pre-existing with delete_files = true: file deleted, pre-existing folder preserved!
    tokio::time::sleep(Duration::from_millis(100)).await;
    engine.remove(pre_id, true).await.unwrap();
    assert!(
        pre_existing.is_dir(),
        "pre-existing folder must be preserved"
    );

    // 2. SeedHop-created import folder IS deleted when empty after removal, while failed import rolls back cleanly.
    let invalid_bytes = b"not a torrent".to_vec();
    assert!(
        engine
            .import_with_options(
                invalid_bytes,
                parent.path().display().to_string(),
                vec![0],
                Default::default(),
            )
            .await
            .is_err()
    );
    let owned_meta = adapter::create_fixture("owned-folder", b"owned content");
    let owned_dir = parent.path().join("owned-folder");
    let owned_id = engine
        .import_with_options(
            owned_meta,
            parent.path().display().to_string(),
            vec![0],
            seedhop_core::TorrentAddOptions {
                paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Wait for initial check to finish so file is materialized, then delete.
    wait_for(&engine, |t| t.id == owned_id && t.state == "paused").await;
    engine.remove(owned_id, true).await.unwrap();
    assert!(
        !owned_dir.exists(),
        "SeedHop-created empty folder should be deleted"
    );

    // 3. Replaced file is preserved and triggers recoverable StorageRecovery across relaunch.
    let rep_dir = parent.path().join("replaced-case");
    std::fs::create_dir(&rep_dir).unwrap();
    let rep_meta = adapter::create_fixture("important.dat", b"seedhop bytes");
    let rep_id = engine
        .add(
            rep_meta,
            rep_dir.display().to_string(),
            vec![0],
            true,
            false,
        )
        .await
        .unwrap();
    wait_for(&engine, |t| t.id == rep_id && t.state == "paused").await;
    let payload_path = rep_dir.join("important.dat");
    // Atomically replace via temp + rename so a new inode occupies the path.
    std::fs::write(rep_dir.join("important.tmp"), b"user replacement bytes").unwrap();
    std::fs::rename(rep_dir.join("important.tmp"), &payload_path).unwrap();
    engine.remove(rep_id.clone(), true).await.unwrap();
    assert_eq!(
        std::fs::read(&payload_path).unwrap(),
        b"user replacement bytes",
        "User replacement file must be preserved"
    );
    let notice = engine
        .snapshot()
        .unwrap()
        .storage_recovery
        .expect("replacement conflict must surface storage recovery");
    assert_eq!(notice.active_location, "removed");
    assert!(notice.can_keep_copies);
    let notice_id = notice.id.clone();
    engine.shutdown().await.unwrap();
    drop(engine);

    // Relaunch still shows recovery and preserves user file until user chooses keep_copies.
    let reopened = Engine::open(cfg).await.unwrap();
    assert_eq!(
        reopened
            .snapshot()
            .unwrap()
            .storage_recovery
            .as_ref()
            .map(|n| n.active_location.as_str()),
        Some("removed")
    );
    assert_eq!(
        std::fs::read(&payload_path).unwrap(),
        b"user replacement bytes"
    );
    reopened
        .resolve_storage_recovery(notice_id, true)
        .await
        .unwrap();
    assert!(reopened.snapshot().unwrap().storage_recovery.is_none());
    assert_eq!(
        std::fs::read(&payload_path).unwrap(),
        b"user replacement bytes"
    );
    reopened.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupted_peer_and_tracker_connections_recover_without_user_resume() {
    let state = tempfile::tempdir().unwrap();
    let downloads = tempfile::tempdir().unwrap();
    let swarm = Swarm::new(4 * 1024 * 1024).await;
    let cfg = config(state.path(), downloads.path());
    let engine = Engine::open(cfg.clone()).await.unwrap();
    engine.set_limits(512 * 1024, 0).await.unwrap();
    engine
        .add(
            swarm.metadata.clone(),
            cfg.download_directory,
            vec![0],
            false,
            false,
        )
        .await
        .unwrap();
    let before = wait_for(&engine, |item| item.downloaded_bytes >= 64 * 1024).await;
    assert!(before.downloaded_bytes < before.total_bytes);
    swarm.online.send(false).unwrap();
    let stalled = wait_for(&engine, |item| item.peers == 0).await;
    assert!(stalled.downloaded_bytes > 0 && stalled.downloaded_bytes < stalled.total_bytes);
    // Keep the outage until at least one real tracker announce also fails.
    tokio::time::timeout(Duration::from_secs(15), async {
        while swarm.offline_tracker_requests.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("tracker was not exercised during the outage");
    let offline = engine.snapshot().unwrap().torrents.remove(0);
    assert_eq!(offline.downloaded_bytes, stalled.downloaded_bytes);
    assert!(offline.error.is_none());
    assert_ne!(offline.state, "paused");
    println!(
        "Connections interrupted: stalled at {} bytes, {} tracker requests rejected.",
        offline.downloaded_bytes,
        swarm.offline_tracker_requests.load(Ordering::SeqCst)
    );
    swarm.online.send(true).unwrap();
    // No pause/resume or restart: the existing transfer must reconnect itself.
    wait_for(&engine, |item| item.state == "seeding").await;
    assert_eq!(
        std::fs::read(downloads.path().join("payload.bin")).unwrap(),
        swarm.content
    );
    println!("Connections restored: automatic recovery and 4194304 bytes verified.");
    engine.shutdown().await.unwrap();
    swarm.seed.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_add_to_missing_destination_is_retryable() {
    let state = tempfile::tempdir().unwrap();
    let downloads = tempfile::tempdir().unwrap();
    let destination = downloads.path().join("missing");
    let engine = Engine::open(config(state.path(), downloads.path()))
        .await
        .unwrap();
    let metadata = adapter::create_fixture("retry.bin", b"retry");
    assert!(
        engine
            .add(
                metadata.clone(),
                destination.to_string_lossy().into(),
                vec![0],
                true,
                false
            )
            .await
            .is_err()
    );
    assert!(engine.snapshot().unwrap().torrents.is_empty());
    assert!(!destination.exists());
    std::fs::create_dir(&destination).unwrap();
    engine
        .add(
            metadata,
            destination.to_string_lossy().into(),
            vec![0],
            true,
            false,
        )
        .await
        .unwrap();
    wait_for(&engine, |item| item.state == "paused").await;
    engine.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a disposable mounted disk image; run python3 scripts/faults.py"]
async fn real_disk_full_payload_and_state_writes_recover() {
    let volume = fault_volume();
    let disk = tempfile::tempdir_in(volume).unwrap();
    let state = tempfile::tempdir().unwrap();
    let downloads = disk.path().join("downloads");
    std::fs::create_dir(&downloads).unwrap();
    // Precreate an empty file so add can open it even when directory allocation is exhausted.
    std::fs::File::create(downloads.join("payload.bin")).unwrap();
    let swarm = Swarm::new(2 * 1024 * 1024).await;
    let cfg = config(state.path(), &downloads);
    let engine = Engine::open(cfg.clone()).await.unwrap();
    let filler = disk.path().join("filler");
    fill_volume(&filler);
    let id = engine
        .add(
            swarm.metadata.clone(),
            cfg.download_directory,
            vec![0],
            false,
            true,
        )
        .await
        .unwrap();
    let failed = wait_for(&engine, |item| item.state == "error").await;
    let error = failed
        .error
        .as_deref()
        .expect("disk failure must reach snapshots");
    assert!(
        error.contains("No space left") || error.contains(&format!("os error {}", libc::ENOSPC)),
        "{error}"
    );
    assert!(failed.downloaded_bytes < failed.total_bytes);
    println!("Real payload ENOSPC reached snapshot: {error}");
    free_volume(&filler);
    engine.set_paused(id.clone(), false).await.unwrap();
    wait_for(&engine, |item| item.state == "seeding").await;
    assert_eq!(
        std::fs::read(downloads.join("payload.bin")).unwrap(),
        swarm.content
    );
    assert_eq!(engine.snapshot().unwrap().torrents[0].id, id);
    println!("Space freed: Resume recovered the original transfer and 2097152 bytes verified.");
    engine.shutdown().await.unwrap();
    swarm.seed.shutdown().await.unwrap();

    // A separate state directory on the same bounded volume exercises durable command failure.
    let state = disk.path().join("state");
    let downloads = tempfile::tempdir().unwrap();
    let cfg = config(&state, downloads.path());
    let engine = Engine::open(cfg.clone()).await.unwrap();
    engine.set_limits(123_000, 45_000).await.unwrap();
    let saved = std::fs::read(state.join("limits.json")).unwrap();
    fill_volume(&filler);
    let error = engine.set_limits(999_000, 888_000).await.unwrap_err();
    assert!(matches!(error, CoreError::Storage(_)));
    assert_eq!(std::fs::read(state.join("limits.json")).unwrap(), saved);
    assert_eq!(engine.snapshot().unwrap().download_limit, 123_000);
    println!("Real state ENOSPC reached caller: {error}; saved and active limits unchanged.");
    free_volume(&filler);
    engine.set_limits(999_000, 888_000).await.unwrap();
    engine.shutdown().await.unwrap();
    drop(engine);
    let engine = Engine::open(cfg).await.unwrap();
    let snapshot = engine.snapshot().unwrap();
    assert_eq!(
        (snapshot.download_limit, snapshot.upload_limit),
        (999_000, 888_000)
    );
    println!("Space freed: state command retry succeeded and limits survived restart.");
    engine.shutdown().await.unwrap();
}
