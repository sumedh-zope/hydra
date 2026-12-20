//! The queue runs a Steam record on the app's Steam downloader, never on
//! the Epic one, and completes it from the downloader's progress.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Event, ExternalProgress, ExternalTransfers, Manager, Removal};
use crate::layout::{self, Download};

#[derive(Default)]
struct Fake {
    starts: AtomicUsize,
    stops: AtomicUsize,
    removals: Arc<AtomicUsize>,
    complete: AtomicBool,
    running: Mutex<Option<String>>,
    speed_limit: Mutex<Option<Option<u64>>>,
}

impl ExternalTransfers for Fake {
    fn start(
        &self,
        download: &Download,
        _on_failure: Box<dyn Fn(String) + Send + Sync>,
        _is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<(), String> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        *self.running.lock().unwrap() = Some(layout::id(download));
        Ok(())
    }

    fn progress(&self, download: &Download) -> Option<ExternalProgress> {
        if self.running.lock().unwrap().as_deref() != Some(layout::id(download).as_str()) {
            return None;
        }
        let complete = self.complete.load(Ordering::SeqCst);
        let mut current = download.clone();
        current.insert(
            "status".into(),
            json!(if complete { "complete" } else { "active" }),
        );
        current.insert("progress".into(), json!(if complete { 1.0 } else { 0.5 }));
        Some(ExternalProgress {
            download: current,
            progress: if complete { 1.0 } else { 0.5 },
            download_speed: 10.0,
            time_remaining: 1000.0,
            is_downloading_metadata: false,
            is_checking_files: false,
        })
    }

    fn set_speed_limit(&self, bytes_per_second: Option<u64>) {
        *self.speed_limit.lock().unwrap() = Some(bytes_per_second);
    }

    fn removal(&self, download: &Download, keep_update_files: bool) -> Option<Removal> {
        assert!(!keep_update_files);
        let id = layout::id(download);
        let removals = self.removals.clone();
        Some(Box::new(move |db| {
            removals.fetch_add(1, Ordering::SeqCst);
            crate::removal::forget_download(db, &id, None);
            Ok(())
        }))
    }

    fn stop(&self, id: &str) {
        let mut running = self.running.lock().unwrap();
        if running.as_deref() == Some(id) {
            self.stops.fetch_add(1, Ordering::SeqCst);
            *running = None;
        }
    }
}

fn record() -> Download {
    json!({
        "shop": "steam",
        "objectId": "440",
        "uri": "",
        "folderName": "440",
        "downloadPath": "/games/steam/steamapps/common",
        "downloader": 17,
        "progress": 0,
        "bytesDownloaded": 0,
        "fileSize": 0,
        "shouldSeed": false,
        "status": "paused",
        "queued": false,
        "timestamp": 1,
        "extracting": false,
        "automaticallyExtract": false,
        "automaticallyDeleteArchiveFiles": false,
        "steam": {"appId": 440, "library": "/games/steam"},
    })
    .as_object()
    .cloned()
    .unwrap()
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_steam_record_runs_on_the_steam_downloader() {
    let dir = std::env::temp_dir().join(format!(
        "hydra-steam-queue-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(hydra_db::Db::open(dir.join("db")).unwrap());
    let completed = Arc::new(Mutex::new(Vec::<String>::new()));
    let events = completed.clone();
    let manager = Manager::new(
        db.clone(),
        None,
        &dir,
        Box::new(move |event| {
            if let Event::Completed { game_id, .. } = event {
                events.lock().unwrap().push(game_id);
            }
        }),
    );
    let epic = Arc::new(Fake::default());
    let steam = Arc::new(Fake::default());
    manager.set_epic_transfers(epic.clone());
    manager.set_steam_transfers(steam.clone());

    let download = record();
    layout::put(&db, &download);
    manager.accept_prepared_external(download);
    wait_for("the Steam start", || {
        steam.starts.load(Ordering::SeqCst) == 1
    });
    assert_eq!(epic.starts.load(Ordering::SeqCst), 0);

    // the record turns active from the downloader's progress
    manager.watch();
    let current = layout::get(&db, "steam:440").unwrap();
    assert_eq!(layout::status(&current), "active");

    // then complete, and the slot frees
    steam.complete.store(true, Ordering::SeqCst);
    manager.watch();
    let current = layout::get(&db, "steam:440").unwrap();
    assert_eq!(layout::status(&current), "complete");
    assert_eq!(current.get("queued"), Some(&Value::Bool(false)));
    assert_eq!(*completed.lock().unwrap(), vec!["steam:440".to_string()]);
    assert_eq!(steam.stops.load(Ordering::SeqCst), 1);
    assert_eq!(epic.stops.load(Ordering::SeqCst), 0);
    drop(manager);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_steam_record_without_the_downloader_fails_with_its_own_code() {
    let dir = std::env::temp_dir().join(format!("hydra-steam-queue-none-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(hydra_db::Db::open(dir.join("db")).unwrap());
    let manager = Manager::new(db.clone(), None, &dir, Box::new(|_| {}));
    manager.set_epic_transfers(Arc::new(Fake::default()));
    let download = record();
    layout::put(&db, &download);
    manager.accept_prepared_external(download);
    wait_for("the error", || {
        layout::get(&db, "steam:440").is_some_and(|d| {
            d.get("steam")
                .and_then(|s| s.get("error"))
                .and_then(Value::as_str)
                == Some("steam-unavailable")
        })
    });
    drop(manager);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_steam_install_is_removed_by_the_steam_downloader() {
    let dir = std::env::temp_dir().join(format!("hydra-steam-queue-remove-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(hydra_db::Db::open(dir.join("db")).unwrap());
    let manager = Manager::new(db.clone(), None, &dir, Box::new(|_| {}));
    let epic = Arc::new(Fake::default());
    let steam = Arc::new(Fake::default());
    manager.set_epic_transfers(epic.clone());
    manager.set_steam_transfers(steam.clone());

    let mut done = record();
    done.insert("status".into(), json!("complete"));
    layout::put(&db, &done);
    let removal = manager
        .external_removal("steam:440", false)
        .expect("the Steam downloader removes it");
    removal(&db).unwrap();
    assert_eq!(steam.removals.load(Ordering::SeqCst), 1);
    assert_eq!(epic.removals.load(Ordering::SeqCst), 0);
    assert!(layout::get(&db, "steam:440").is_none());

    // a plain download isn't theirs; neither is a missing one
    let mut plain = record();
    plain.insert("downloader".into(), json!(1));
    plain.insert("objectId".into(), json!("441"));
    layout::put(&db, &plain);
    assert!(manager.external_removal("steam:441", false).is_none());
    assert!(manager.external_removal("steam:999", false).is_none());
    // and the plain folder removal refuses an external record
    layout::put(&db, &done);
    assert_eq!(
        crate::removal::delete_game_folder(&db, "steam:440", false).unwrap_err(),
        "integration-unavailable"
    );
    drop(manager);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_speed_limit_reaches_every_downloader() {
    let dir = std::env::temp_dir().join(format!("hydra-steam-queue-limit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(hydra_db::Db::open(dir.join("db")).unwrap());
    let manager = Manager::new(db, None, &dir, Box::new(|_| {}));
    manager.set_speed_limit(Some(5_000_000));
    let epic = Arc::new(Fake::default());
    let steam = Arc::new(Fake::default());
    manager.set_epic_transfers(epic.clone());
    manager.set_steam_transfers(steam.clone());
    // installed after the limit was set: they get it at once
    assert_eq!(*steam.speed_limit.lock().unwrap(), Some(Some(5_000_000)));
    assert_eq!(*epic.speed_limit.lock().unwrap(), Some(Some(5_000_000)));

    manager.set_speed_limit(None);
    assert_eq!(*steam.speed_limit.lock().unwrap(), Some(None));
    assert_eq!(*epic.speed_limit.lock().unwrap(), Some(None));
    drop(manager);
    let _ = std::fs::remove_dir_all(&dir);
}
