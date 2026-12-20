//! The app's own downloaders inside the queue: Epic (Legendary) and Steam
//! (hydra-steam). The transfer itself is the app's [`ExternalTransfers`]
//! (hydra-epic's DownloadService, or the app's Steam installs); the queue
//! only starts, polls and stops it.

use std::sync::{Arc, Weak};

use hydra_core::repacks::Downloader;
use serde_json::{Value, json};

use super::{Event, Manager, Progress, downloader_of, is_external};
use crate::errors::DlError;
use crate::layout::{self, Download};

/// A prepared removal of an install, run on a worker with the database.
pub type Removal = Box<dyn FnOnce(&hydra_db::Db) -> Result<(), String> + Send>;

/// The live state of an external transfer.
#[derive(Clone, Debug)]
pub struct ExternalProgress {
    pub download: Download,
    pub progress: f64,
    pub download_speed: f64,
    pub time_remaining: f64,
    pub is_downloading_metadata: bool,
    pub is_checking_files: bool,
}

/// An app-side downloader as the queue sees it: hydra-epic's
/// DownloadService, or the app's Steam installs.
pub trait ExternalTransfers: Send + Sync {
    /// Prepares and starts. `Err(code)` is a preflight failure; later failures
    /// reach `on_failure`.
    fn start(
        &self,
        download: &Download,
        on_failure: Box<dyn Fn(String) + Send + Sync>,
        is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<(), String>;
    /// None while nothing of it runs.
    fn progress(&self, download: &Download) -> Option<ExternalProgress>;
    /// Removing the record's install, prepared on the caller's thread (the
    /// UI thread: it may read state only that thread has) and run on a
    /// worker: the files, the downloader's own records, then the download
    /// record. With `keep_update_files` (the Downloads page's cancel of an
    /// update) the installed game stays. None: nothing this downloader can
    /// remove now (the plain folder removal doesn't apply either).
    fn removal(&self, download: &Download, keep_update_files: bool) -> Option<Removal>;
    /// Cancels and waits until the transfer has stopped (Legendary's
    /// process tree, the Steam install's worker). Ignores an id it doesn't
    /// run.
    fn stop(&self, id: &str);
    /// The queue's speed limit in bytes per second (None: unlimited), set
    /// when the downloader is installed and whenever the setting changes;
    /// a running transfer follows it.
    fn set_speed_limit(&self, bytes_per_second: Option<u64>);
}

/// The record's own object ("epic" or "steam"), which carries the error.
fn own_key(download: &Download) -> &'static str {
    if downloader_of(download) == Some(Downloader::Steam) {
        "steam"
    } else {
        "epic"
    }
}

fn set_external_error(download: &mut Download, code: &str) {
    let key = own_key(download);
    if let Some(own) = download.get_mut(key).and_then(Value::as_object_mut) {
        own.insert("error".into(), json!(code));
    }
}

/// The error a start fails with when the app installed no downloader.
fn unavailable(download: &Download) -> &'static str {
    if downloader_of(download) == Some(Downloader::Steam) {
        "steam-unavailable"
    } else {
        "legendary-unavailable"
    }
}

impl Manager {
    /// Install the app's Epic downloader (once, at startup).
    pub fn set_epic_transfers(&self, transfers: Arc<dyn ExternalTransfers>) {
        transfers.set_speed_limit(self.core().speed_limit);
        *self.epic.lock().unwrap_or_else(|e| e.into_inner()) = Some(transfers);
    }

    pub(crate) fn epic_transfers(&self) -> Option<Arc<dyn ExternalTransfers>> {
        self.epic.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Install the app's Steam downloader (once, at startup).
    pub fn set_steam_transfers(&self, transfers: Arc<dyn ExternalTransfers>) {
        transfers.set_speed_limit(self.core().speed_limit);
        *self.steam.lock().unwrap_or_else(|e| e.into_inner()) = Some(transfers);
    }

    fn steam_transfers(&self) -> Option<Arc<dyn ExternalTransfers>> {
        self.steam.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Passes the speed limit on to every installed downloader.
    pub(crate) fn apply_external_speed_limit(&self, limit: Option<u64>) {
        for transfers in [self.epic_transfers(), self.steam_transfers()]
            .into_iter()
            .flatten()
        {
            transfers.set_speed_limit(limit);
        }
    }

    /// The downloader that runs this record.
    fn transfers_for(&self, download: &Download) -> Option<Arc<dyn ExternalTransfers>> {
        match downloader_of(download) {
            Some(Downloader::Steam) => self.steam_transfers(),
            _ => self.epic_transfers(),
        }
    }

    /// The removal of `id`'s install by its downloader, when the record is
    /// an Epic or Steam one (None: not one, or its downloader can't remove
    /// it now). Prepare on the UI thread, run on a worker.
    pub fn external_removal(&self, id: &str, keep_update_files: bool) -> Option<Removal> {
        let download = layout::get(&self.db, id).filter(is_external)?;
        self.transfers_for(&download)?
            .removal(&download, keep_update_files)
    }

    /// Starts an Epic or Steam download on its downloader.
    pub(crate) fn start_external_download(
        self: &Arc<Self>,
        download: &Download,
        id: &str,
    ) -> Result<(), DlError> {
        let Some(transfers) = self.transfers_for(download) else {
            let code = unavailable(download);
            if let Some(mut current) = layout::get(&self.db, id)
                && current.get("timestamp") == download.get("timestamp")
            {
                set_external_error(&mut current, code);
                layout::put(&self.db, &current);
            }
            return Err(DlError::msg(code));
        };
        let generation = {
            let mut core = self.core();
            core.generation += 1;
            if let Some(previous) = core.preparation.take() {
                previous.cancel();
            }
            core.downloading_id = Some(id.to_string());
            core.preparing = true;
            core.external = true;
            core.torrent = false;
            core.http = None;
            core.batch = None;
            core.generation
        };
        let weak: Weak<Manager> = Arc::downgrade(self);
        let current_id = id.to_string();
        let is_current: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            weak.upgrade().is_some_and(|m| {
                let core = m.core();
                core.generation == generation
                    && core.downloading_id.as_deref() == Some(current_id.as_str())
            })
        });
        let weak: Weak<Manager> = Arc::downgrade(self);
        let failed_id = id.to_string();
        let on_failure: Box<dyn Fn(String) + Send + Sync> = Box::new(move |code: String| {
            let Some(manager) = weak.upgrade() else {
                return;
            };
            {
                let core = manager.core();
                if core.generation != generation
                    || core.downloading_id.as_deref() != Some(failed_id.as_str())
                {
                    return;
                }
            }
            let id = failed_id.clone();
            std::thread::spawn(move || {
                if let Some(mut record) = layout::get(&manager.db, &id) {
                    set_external_error(&mut record, &code);
                    layout::put(&manager.db, &record);
                }
                manager.stop_external(&id);
                manager.handle_runtime_error(&id, &code, generation);
            });
        });
        let result = transfers.start(download, on_failure, is_current);
        let mut core = self.core();
        if core.generation != generation {
            return Ok(());
        }
        match result {
            Ok(()) => {
                core.preparing = false;
                Ok(())
            }
            Err(code) => {
                core.downloading_id = None;
                core.preparing = false;
                core.external = false;
                drop(core);
                // A preflight failure has no progress callback to repair its record.
                transfers.stop(id);
                if let Some(mut current) = layout::get(&self.db, id)
                    && is_external(&current)
                    && current.get("timestamp") == download.get("timestamp")
                {
                    set_external_error(&mut current, &code);
                    layout::put(&self.db, &current);
                }
                Err(DlError::msg(code))
            }
        }
    }

    /// Polls the external transfer.
    pub(crate) fn watch_external(
        self: &Arc<Self>,
        id: &str,
        download: Download,
        game: Option<Value>,
        preparing: bool,
        generation: u64,
    ) {
        let Some(transfers) = self.transfers_for(&download) else {
            return;
        };
        let Some(status) = transfers.progress(&download) else {
            if !preparing {
                return;
            }
            let progress = download
                .get("progress")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            self.emit(Event::Progress(Some(Progress {
                download_speed: 0.0,
                time_remaining: -1.0,
                num_peers: 0,
                num_seeds: 0,
                is_downloading_metadata: true,
                is_checking_files: false,
                is_reconnecting: false,
                is_recovering: false,
                recovery_progress: 0.0,
                progress,
                game_id: id.to_string(),
                download,
                game,
            })));
            return;
        };
        {
            let core = self.core();
            if core.generation != generation || core.downloading_id.as_deref() != Some(id) {
                return;
            }
            layout::put(&self.db, &status.download);
        }
        if !status.is_checking_files
            && !status.is_downloading_metadata
            && self.halt_if_storage_full(&download, game.as_ref(), id, None)
        {
            return;
        }
        self.emit(Event::Progress(Some(Progress {
            download_speed: status.download_speed,
            time_remaining: status.time_remaining,
            num_peers: 0,
            num_seeds: 0,
            is_downloading_metadata: status.is_downloading_metadata,
            is_checking_files: status.is_checking_files,
            is_reconnecting: false,
            is_recovering: false,
            recovery_progress: 0.0,
            progress: status.progress,
            game_id: id.to_string(),
            download: status.download.clone(),
            game: game.clone(),
        })));
        // the record itself turns complete
        let complete = layout::status(&status.download) == "complete";
        if complete && !status.is_checking_files && !status.is_downloading_metadata {
            self.handle_external_completion(status.download, game);
        }
    }

    /// The downloader finished its own checks (Legendary: the files,
    /// prerequisites and the executable; Steam: the files and the
    /// appmanifest) before the record turned complete.
    fn handle_external_completion(self: &Arc<Self>, download: Download, game: Option<Value>) {
        let id = layout::id(&download);
        {
            let mut core = self.core();
            if !core.external || core.downloading_id.as_deref() != Some(id.as_str()) {
                return;
            }
            core.downloading_id = None;
            core.preparing = false;
            core.external = false;
        }
        self.stop_external(&id);
        let mut done = download;
        done.insert("status".into(), json!("complete"));
        done.insert("shouldSeed".into(), json!(false));
        done.insert("queued".into(), json!(false));
        done.insert("pinnedToHero".into(), json!(false));
        done.insert("extracting".into(), json!(false));
        layout::put(&self.db, &done);
        self.emit(Event::Progress(None));
        self.emit(Event::Updated);
        let title = game
            .as_ref()
            .and_then(|g| g.get("title"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.emit(Event::Completed { title, game_id: id });
        let _activation = self.activation.lock().unwrap_or_else(|e| e.into_inner());
        self.activate_next_queued();
    }

    /// Stop the Epic or Steam transfer of `id` if it owns the slot
    /// (pause/cancel). Each downloader ignores an id it doesn't run.
    pub(crate) fn stop_external(&self, id: &str) {
        if let Some(transfers) = self.epic_transfers() {
            transfers.stop(id);
        }
        if let Some(transfers) = self.steam_transfers() {
            transfers.stop(id);
        }
    }

    /// Stopping Epic: the active Epic transfer pauses and every queued or
    /// active Epic record turns paused, off the queue and off the hero.
    pub fn pause_epic_downloads(&self) {
        if let Some(id) = self.active_download_id()
            && layout::get(&self.db, &id)
                .is_some_and(|d| downloader_of(&d) == Some(Downloader::Epic))
        {
            self.pause_runtime(&id);
            self.emit(Event::Progress(None));
        }
        for download in layout::all(&self.db) {
            if downloader_of(&download) != Some(Downloader::Epic)
                || (download.get("queued").and_then(Value::as_bool) != Some(true)
                    && layout::status(&download) != "active")
            {
                continue;
            }
            let mut paused = download;
            paused.insert("status".into(), json!("paused"));
            paused.insert("queued".into(), json!(false));
            paused.insert("pinnedToHero".into(), json!(false));
            layout::put(&self.db, &paused);
        }
        self.emit(Event::Updated);
    }

    /// Queues a prepared Epic or Steam record now; when nothing else is
    /// active, starts it (its preparation runs on a worker, not in the
    /// caller).
    pub fn accept_prepared_external(self: &Arc<Self>, download: Download) {
        let accepted = self.queue_download(download, None);
        self.emit(Event::Updated);
        let this = self.clone();
        std::thread::spawn(move || {
            let _activation = this.activation.lock().unwrap_or_else(|e| e.into_inner());
            let id = layout::id(&accepted);
            let Some(current) = layout::get(&this.db, &id) else {
                return;
            };
            if layout::status(&current) != "paused"
                || current.get("queued").and_then(Value::as_bool) != Some(true)
                || current.get("timestamp") != accepted.get("timestamp")
            {
                return;
            }
            let downloads = layout::all(&this.db);
            if this.has_active_transfer(&downloads) {
                return;
            }
            if this.activate_download(current).is_some() {
                layout::remove(&this.db, &id, &layout::all(&this.db));
            }
            this.emit(Event::Updated);
        });
    }
}
