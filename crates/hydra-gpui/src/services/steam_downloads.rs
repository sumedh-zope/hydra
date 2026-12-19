//! Steam installs in the download queue: the queue's `Downloader::Steam`
//! records run here, on hydra-steam's own client, with the signed-in
//! account (Settings › Integrations › Steam (in app)). The files go
//! straight into a Steam library and an `appmanifest_<id>.acf` makes the
//! Steam client see the install as its own.
//!
//! A record (`steam:<appid>`, downloader 17) carries its own object:
//! `"steam": {appId, library, branch, language, verify, error}`. One
//! install runs at a time (the queue's single slot).
//!
//! Test switch: `HYDRA_STEAM_DRY_RUN=1` replaces the install with about
//! 12 seconds of made-up progress that writes nothing and talks to no one.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hydra_downloads::layout::Download;
use hydra_downloads::manager::{ExternalProgress, ExternalTransfers, Removal};
use hydra_steam::Cancel;
use hydra_steam::install::{self, Outcome, Progress, Snapshot, Stage};
use serde_json::{Value, json};

use super::steam_room;

/// The queue's number for Steam (`Downloader::Steam`).
pub const STEAM_DOWNLOADER: i64 = 17;

const DRY_RUN_BYTES: u64 = 3 << 30;
const DRY_RUN_TIME: Duration = Duration::from_secs(12);

/// Where the bytes come from.
enum Live {
    Real(Arc<Progress>),
    Fake(Instant),
}

impl Live {
    fn snapshot(&self) -> Snapshot {
        match self {
            Live::Real(progress) => progress.snapshot(),
            Live::Fake(started) => fake_snapshot(started.elapsed()),
        }
    }
}

/// Made-up progress: a second connecting, a second preparing, the bytes,
/// then a second finishing.
fn fake_snapshot(elapsed: Duration) -> Snapshot {
    let second = Duration::from_secs(1);
    let downloading = DRY_RUN_TIME - second * 3;
    let (stage, bytes) = if elapsed < second {
        (Stage::Connecting, 0)
    } else if elapsed < second * 2 {
        (Stage::Preparing, 0)
    } else if elapsed < second * 2 + downloading {
        let part = (elapsed - second * 2).as_secs_f64() / downloading.as_secs_f64();
        (Stage::Downloading, (DRY_RUN_BYTES as f64 * part) as u64)
    } else if elapsed < DRY_RUN_TIME {
        (Stage::Finishing, DRY_RUN_BYTES)
    } else {
        (Stage::Done, DRY_RUN_BYTES)
    };
    Snapshot {
        stage,
        bytes_done: bytes,
        bytes_total: if matches!(stage, Stage::Downloading | Stage::Finishing | Stage::Done) {
            DRY_RUN_BYTES
        } else {
            0
        },
        files_done: 0,
        files_total: 0,
    }
}

/// The speed over the last polls.
#[derive(Default)]
struct Rate {
    last: Option<(Instant, u64)>,
    speed: f64,
}

impl Rate {
    fn update(&mut self, now: Instant, bytes: u64) -> f64 {
        if let Some((then, before)) = self.last {
            let seconds = now.duration_since(then).as_secs_f64();
            if seconds >= 0.5 {
                let current = bytes.saturating_sub(before) as f64 / seconds;
                // smoothed, so one slow poll doesn't swing it
                self.speed = if self.speed == 0.0 {
                    current
                } else {
                    self.speed * 0.6 + current * 0.4
                };
                self.last = Some((now, bytes));
            }
        } else {
            self.last = Some((now, bytes));
        }
        self.speed
    }
}

struct Running {
    id: String,
    live: Live,
    cancel: Cancel,
    outcome: Arc<Mutex<Option<Outcome>>>,
    rate: Rate,
    worker: Option<JoinHandle<()>>,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

fn running() -> std::sync::MutexGuard<'static, Option<Running>> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// The record's Steam object.
fn own(download: &Download) -> Option<&serde_json::Map<String, Value>> {
    download.get("steam").and_then(Value::as_object)
}

/// The install the record asks for, with the signed-in account.
fn request(download: &Download) -> Result<install::Request, String> {
    let account = steam_room::device_account()
        .or_else(dry_run_account)
        .ok_or("steam-sign-in-required")?;
    let (app_id, library) = target(download)?;
    let steam = own(download).ok_or("steam-invalid-download")?;
    let text = |key: &str, default: &str| {
        steam
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default)
            .to_string()
    };
    Ok(install::Request {
        app_id,
        account_name: account.account_name,
        refresh_token: account.refresh_token,
        steam_id: account.steam_id,
        library,
        state_dir: state_dir(app_id),
        branch: text("branch", "public"),
        language: text("language", "english"),
        owned_dlc: Default::default(),
        find_owned_dlc: true,
        verify: steam.get("verify").and_then(Value::as_bool) == Some(true),
        // the Steam client's download region, so Steam offers the same
        // servers it gives the client
        cell_id: hydra_core::steam_apps::steam_location()
            .and_then(|steam| hydra_steam::region::download_region(&steam))
            .unwrap_or(0),
    })
}

/// Hydra's records of an app's Steam install (the installed manifests, for
/// the next update's delta).
pub fn state_dir(app_id: u32) -> PathBuf {
    hydra_db::paths::native_user_data()
        .unwrap_or_else(std::env::temp_dir)
        .join("steam")
        .join(app_id.to_string())
}

/// A dry run with the mock account (`HYDRA_DEV_STEAM_ROOM_ACCOUNT`) has no
/// token: it never reaches Steam.
fn dry_run_account() -> Option<hydra_steam::account::Account> {
    let signed = (dry_run() && steam_room::enabled_anywhere())
        .then(steam_room::signed)
        .flatten()?;
    Some(hydra_steam::account::Account {
        account_name: signed.account_name,
        steam_id: signed.steam_id,
        refresh_token: String::new(),
    })
}

fn dry_run() -> bool {
    matches!(
        std::env::var("HYDRA_STEAM_DRY_RUN").ok().as_deref(),
        Some("1" | "true" | "on")
    )
}

struct Transfers;

impl ExternalTransfers for Transfers {
    fn set_speed_limit(&self, bytes_per_second: Option<u64>) {
        hydra_steam::throttle::set_speed_limit(bytes_per_second);
    }

    fn start(
        &self,
        download: &Download,
        on_failure: Box<dyn Fn(String) + Send + Sync>,
        is_current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<(), String> {
        let id = hydra_downloads::layout::id(download);
        let request = request(download).inspect_err(|code| report_failure(&id, code))?;
        // one install at a time: whatever runs (this record's, or another
        // game's the queue moved on from) stops before this one takes the slot
        if let Some(stopped) = stop_running().filter(|stopped| *stopped != id) {
            mark_paused(&crate::app::db(), &stopped);
        }
        let cancel = Cancel::new();
        let outcome = Arc::new(Mutex::new(None));
        let (live, worker) = if dry_run() {
            let started = Instant::now();
            let cancel = cancel.clone();
            let outcome = outcome.clone();
            let request = request.clone();
            log::info!(
                "[steam] dry run: would install {} on branch {} (verify: {})",
                request.app_id,
                request.branch,
                request.verify
            );
            // HYDRA_STEAM_DRY_RUN_FAIL=<code>: the made-up install fails
            // with that code 5 seconds in
            let fail = std::env::var("HYDRA_STEAM_DRY_RUN_FAIL").ok();
            let worker = std::thread::Builder::new()
                .name("steam-install".into())
                .spawn(move || {
                    while started.elapsed() < DRY_RUN_TIME {
                        if cancel.is_cancelled() {
                            return;
                        }
                        if let Some(code) = fail.as_deref()
                            && started.elapsed() >= Duration::from_secs(5)
                        {
                            if is_current() {
                                report_failure(&format!("steam:{}", request.app_id), code);
                                on_failure(code.to_string());
                            }
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    *outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(Outcome {
                        install_dir: request
                            .library
                            .join("steamapps")
                            .join("common")
                            .join(request.app_id.to_string()),
                        appmanifest: request
                            .library
                            .join("steamapps")
                            .join(format!("appmanifest_{}.acf", request.app_id)),
                        build_id: 0,
                        size: DRY_RUN_BYTES,
                        depots: Vec::new(),
                    });
                })
                .map_err(|_| "steam-unavailable".to_string())?;
            (Live::Fake(started), worker)
        } else {
            let progress = Arc::new(Progress::default());
            let worker = {
                let progress = progress.clone();
                let cancel = cancel.clone();
                let outcome = outcome.clone();
                std::thread::Builder::new()
                    .name("steam-install".into())
                    .spawn(
                        move || match install::install(&request, &progress, &cancel) {
                            Ok(done) => {
                                log::info!(
                                    "[steam] app {} installed: build {}",
                                    request.app_id,
                                    done.build_id
                                );
                                *outcome.lock().unwrap_or_else(|e| e.into_inner()) = Some(done);
                            }
                            Err(hydra_steam::Error::Cancelled) => {}
                            Err(error) => {
                                log::error!(
                                    "[steam] app {} install failed: {error}",
                                    request.app_id
                                );
                                if is_current() {
                                    let code = error.code();
                                    report_failure(&format!("steam:{}", request.app_id), code);
                                    on_failure(code.to_string());
                                }
                            }
                        },
                    )
                    .map_err(|_| "steam-unavailable".to_string())?
            };
            (Live::Real(progress), worker)
        };
        *running() = Some(Running {
            id,
            live,
            cancel,
            outcome,
            rate: Rate::default(),
            worker: Some(worker),
        });
        Ok(())
    }

    fn progress(&self, download: &Download) -> Option<ExternalProgress> {
        let id = hydra_downloads::layout::id(download);
        let mut guard = running();
        let running = guard.as_mut().filter(|r| r.id == id)?;
        let snapshot = running.live.snapshot();
        let outcome = running
            .outcome
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let speed = running.rate.update(Instant::now(), snapshot.bytes_done);
        Some(record_progress(
            download,
            &snapshot,
            outcome.as_ref(),
            speed,
        ))
    }

    fn stop(&self, id: &str) {
        stop(id);
    }

    /// As the Steam client removes a game (see `hydra_steam::uninstall`),
    /// then the record. Cancelling an update or repair of an installed game
    /// (`keep_update_files`) only takes the record off the queue.
    fn removal(&self, download: &Download, keep_update_files: bool) -> Option<Removal> {
        let id = hydra_downloads::layout::id(download);
        let (app_id, library) = target(download).ok()?;
        let update = own(download)
            .and_then(|s| s.get("update"))
            .and_then(Value::as_bool)
            == Some(true);
        // read on the UI thread
        let running = super::games::is_running_now(&id);
        Some(Box::new(move |db: &hydra_db::Db| {
            if keep_update_files && update {
                let downloads = hydra_downloads::layout::all(db);
                hydra_downloads::layout::remove(db, &id, &downloads);
                return Ok(());
            }
            if running {
                return Err("game-running".into());
            }
            stop(&id);
            let folder =
                match hydra_steam::uninstall::uninstall(&library, app_id, &state_dir(app_id)) {
                    Ok(removed) => removed.folder,
                    // nothing on disk (Steam removed it, or a dry run)
                    Err(hydra_steam::Error::NotInstalled { .. }) => None,
                    Err(error) => return Err(error.code().to_string()),
                };
            hydra_downloads::removal::forget_download(db, &id, folder.as_deref());
            Ok(())
        }))
    }
}

/// The record's app and library.
fn target(download: &Download) -> Result<(u32, PathBuf), &'static str> {
    let steam = own(download).ok_or("steam-invalid-download")?;
    let app_id = steam
        .get("appId")
        .and_then(Value::as_u64)
        .and_then(|id| u32::try_from(id).ok())
        .or_else(|| {
            download
                .get("objectId")
                .and_then(Value::as_str)
                .and_then(|id| id.parse().ok())
        })
        .ok_or("steam-invalid-download")?;
    let library = steam
        .get("library")
        .and_then(Value::as_str)
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .ok_or("steam-not-installed")?;
    Ok((app_id, library))
}

/// Any thread: tells the user why the Steam install of `id` failed (a toast
/// with the reason). An expired sign-in forgets the dead token and opens the
/// sign-in window, so the install can be resumed once signed in again.
fn report_failure(id: &str, code: &str) {
    if code == "cancelled" {
        return;
    }
    let title = crate::app::db()
        .get_in::<serde_json::Map<String, Value>>(hydra_db::keys::GAMES, id)
        .and_then(|game| {
            game.get("title")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let code = code.to_string();
    crate::ui_thread::invoke(move |cx| show_failure(&title, &code, cx));
}

/// UI thread: the failure toast (and the sign-in for an expired one).
pub fn show_failure(title: &str, code: &str, cx: &mut gpui::App) {
    use crate::app::{tr, tr_with};
    let heading = if title.is_empty() {
        tr("settings.steam_room_install_failed")
    } else {
        tr_with(
            "settings.steam_room_install_failed_game",
            &[("game", title.to_string().into())],
        )
    };
    let reason = tr(&format!("settings.{}", steam_room::error_key(code)));
    // Big Picture draws its own toasts: the main window's aren't seen there
    if crate::big_picture::is_open() {
        crate::big_picture::components::toast::show_error(
            heading.to_string(),
            hydra_bp_data::toast::ToastOptions {
                message: Some(reason.to_string()),
                ..Default::default()
            },
            cx,
        );
    }
    crate::components::toast::error_with(heading, reason, 8000, cx);
    match code {
        "steam-sign-in-expired" => {
            steam_room::expire(cx);
            crate::steam_sign_in_window::open(cx);
        }
        "steam-sign-in-required" => crate::steam_sign_in_window::open(cx),
        _ => {}
    }
}

/// Cancels the install of `id` (if it runs) and waits for its worker.
fn stop(id: &str) {
    let taken = {
        let mut guard = running();
        if guard.as_ref().is_some_and(|r| r.id == id) {
            guard.take()
        } else {
            None
        }
    };
    cancel_and_join(taken);
}

/// Cancels whatever install runs and waits for its worker.
/// Stops whatever install runs; the id of the record it was for.
fn stop_running() -> Option<String> {
    let taken = running().take();
    let id = taken.as_ref().map(|running| running.id.clone());
    cancel_and_join(taken);
    id
}

/// A record whose install another one replaced, still saved as active
/// (the queue didn't pause it first): paused, first in the paused list, so
/// the Downloads page offers to resume it.
fn mark_paused(db: &hydra_db::Db, id: &str) {
    let Some(record) = hydra_downloads::layout::get(db, id) else {
        return;
    };
    if hydra_downloads::layout::status(&record) != "active" {
        return;
    }
    log::info!("[steam] {id} was replaced by another install: paused");
    hydra_downloads::layout::put(db, &hydra_downloads::layout::as_paused(record, "paused"));
    let downloads = hydra_downloads::layout::all(db);
    let state = hydra_downloads::layout::normalized(db, &downloads);
    let mut paused = vec![id.to_string()];
    paused.extend(state.paused_order.into_iter().filter(|e| e != id));
    hydra_downloads::layout::set_queues(
        db,
        &downloads,
        state.queue_order.into_iter().filter(|e| e != id).collect(),
        paused,
    );
}

fn cancel_and_join(taken: Option<Running>) {
    if let Some(mut running) = taken {
        running.cancel.cancel();
        if let Some(worker) = running.worker.take() {
            let _ = worker.join();
        }
    }
}

/// The record as the queue keeps it while the install runs, and what the
/// Downloads page shows.
fn record_progress(
    download: &Download,
    snapshot: &Snapshot,
    outcome: Option<&Outcome>,
    speed: f64,
) -> ExternalProgress {
    let mut current = download.clone();
    let complete = outcome.is_some();
    let total = outcome.map(|o| o.size).unwrap_or(snapshot.bytes_total);
    let done = if complete {
        total
    } else {
        snapshot.bytes_done.min(total)
    };
    let progress = if complete { 1.0 } else { snapshot.fraction() };
    current.insert(
        "status".into(),
        json!(if complete { "complete" } else { "active" }),
    );
    current.insert("bytesDownloaded".into(), json!(done));
    current.insert("fileSize".into(), json!(total));
    current.insert("progress".into(), json!(progress));
    // the folder, once the installer has noted it (a new install's record
    // starts without one)
    let no_folder = current
        .get("folderName")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty);
    if outcome.is_none()
        && no_folder
        && let Ok((app_id, library)) = target(download)
        && let Ok(folder) =
            hydra_steam::uninstall::install_folder(&library, app_id, &state_dir(app_id))
        && let Some(name) = folder.file_name()
    {
        current.insert("folderName".into(), json!(name.to_string_lossy()));
    }
    if let Some(outcome) = outcome {
        if let Some(name) = outcome.install_dir.file_name() {
            current.insert("folderName".into(), json!(name.to_string_lossy()));
        }
        if let Some(parent) = outcome.install_dir.parent() {
            current.insert("downloadPath".into(), json!(parent.to_string_lossy()));
        }
    }
    let time_remaining = if speed > 0.0 && total > done {
        (total - done) as f64 / speed * 1000.0
    } else {
        -1.0
    };
    ExternalProgress {
        download: current,
        progress,
        download_speed: if complete { 0.0 } else { speed },
        time_remaining,
        is_downloading_metadata: !complete
            && matches!(snapshot.stage, Stage::Connecting | Stage::Preparing),
        is_checking_files: !complete && snapshot.stage == Stage::Finishing,
    }
}

/// The Steam downloader the download queue installs at startup.
pub fn transfers() -> Arc<dyn ExternalTransfers> {
    Arc::new(Transfers)
}

/// The Steam library new installs go to: the first of Steam's library
/// folders, else Steam's own folder.
pub fn default_library() -> Option<PathBuf> {
    let steam = hydra_core::steam_apps::steam_location()?;
    Some(
        hydra_core::steam_apps::library_folders(&steam)
            .into_iter()
            .next()
            .unwrap_or(steam),
    )
}

/// A new queue record for installing `app_id` into `library`.
/// `update`: the game is installed there already (an update or repair).
/// `branch`, `language`: Steam's names ("public" or a beta; "english", ...).
/// The folder is the installed game's (an update), else empty until the
/// installer knows it ([`record_progress`]).
pub fn new_record(
    app_id: u32,
    library: &Path,
    verify: bool,
    update: bool,
    branch: &str,
    language: &str,
) -> Download {
    let common = library.join("steamapps").join("common");
    let folder = hydra_steam::appmanifest::read_field(library, app_id, "installdir")
        .filter(|_| update)
        .unwrap_or_default();
    let record = json!({
        "shop": "steam",
        "objectId": app_id.to_string(),
        "uri": "",
        "folderName": folder,
        "downloadPath": common.to_string_lossy(),
        "downloader": STEAM_DOWNLOADER,
        "progress": 0,
        "bytesDownloaded": 0,
        "fileSize": 0,
        "shouldSeed": false,
        "status": "paused",
        "queued": false,
        "timestamp": chrono::Utc::now().timestamp_millis(),
        "extracting": false,
        "automaticallyExtract": false,
        "automaticallyDeleteArchiveFiles": false,
        "steam": {
            "appId": app_id,
            "library": library.to_string_lossy(),
            "branch": branch,
            "language": language,
            "verify": verify,
            "update": update,
        },
    });
    record.as_object().cloned().unwrap_or_default()
}

/// Whether the Install buttons use the queue: the switch is on and an
/// account is signed in.
pub fn available() -> bool {
    steam_room::enabled_anywhere() && steam_room::signed().is_some()
}

/// Steam's library folders, then Steam's own folder, each once (the same
/// folder spelled twice counts once), existing folders only.
fn library_paths() -> Vec<PathBuf> {
    let Some(steam) = hydra_core::steam_apps::steam_location() else {
        return Vec::new();
    };
    let mut paths = hydra_core::steam_apps::library_folders(&steam);
    paths.push(steam);
    unique_folders(paths)
}

fn unique_folders(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(|path| path.is_dir())
        .filter(|path| seen.insert(std::fs::canonicalize(path).unwrap_or_else(|_| path.clone())))
        .collect()
}

/// The Steam library holding the app's appmanifest, if it is installed.
pub fn library_of(app_id: u32) -> Option<PathBuf> {
    library_paths()
        .into_iter()
        .find(|library| hydra_steam::appmanifest::path(library, app_id).is_file())
}

/// A Steam library a new install can go to.
#[derive(Clone, Debug, PartialEq)]
pub struct Library {
    pub path: PathBuf,
    /// Free bytes on its drive (None: unreadable).
    pub free: Option<u64>,
}

impl Library {
    /// "D:\SteamLibrary · 120 GB free"
    pub fn label(&self) -> String {
        match self.free {
            Some(free) => crate::app::tr_with(
                "settings.steam_room_library_free",
                &[
                    ("path", self.path.display().to_string().into()),
                    ("free", crate::data::format_bytes(free as f64).into()),
                ],
            )
            .to_string(),
            None => self.path.display().to_string(),
        }
    }
}

/// The libraries to choose from for installing `app_id`, Steam's default
/// first. None when there's no choice to make: the game is installed
/// already (it updates in place), or there is one library or none.
pub fn install_choices(app_id: &str) -> Option<Vec<Library>> {
    let app: u32 = app_id.parse().ok()?;
    if !available() || library_of(app).is_some() {
        return None;
    }
    let libraries: Vec<Library> = library_paths()
        .into_iter()
        .map(|path| Library {
            free: fs2::available_space(&path).ok(),
            path,
        })
        .collect();
    (libraries.len() > 1).then_some(libraries)
}

/// The last answer: the app, when, and its choices.
type CachedChoices = (String, Instant, Option<Vec<Library>>);

thread_local! {
    static CHOICES: std::cell::RefCell<Option<CachedChoices>> =
        const { std::cell::RefCell::new(None) };
}

/// UI thread: [`install_choices`] at most every 5 seconds per app, for views
/// that render it every frame (Big Picture's source list).
pub fn cached_install_choices(app_id: &str) -> Option<Vec<Library>> {
    const FRESH: Duration = Duration::from_secs(5);
    CHOICES.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((app, at, choices)) = cache.as_ref()
            && app == app_id
            && at.elapsed() < FRESH
        {
            return choices.clone();
        }
        let choices = install_choices(app_id);
        *cache = Some((app_id.to_string(), Instant::now(), choices.clone()));
        choices
    })
}

/// Queues an install of `app_id`: into the library that already has it
/// (an update, or with `verify` a repair), else `into`, else the default.
/// Refused while an install of the app is running (`steam-already-
/// downloading`). On `branch`, else on the branch the install is on already (the beta the
/// Steam client or an earlier switch chose), else `public`.
fn queue(
    app_id: &str,
    verify: bool,
    into: Option<PathBuf>,
    branch: Option<&str>,
) -> Result<(), &'static str> {
    let app_id: u32 = app_id.parse().map_err(|_| "steam-invalid-download")?;
    let manager = super::downloads::manager().ok_or("steam-unavailable")?;
    // a new record would replace the one its running install reports into,
    // and that install would mark it done: this request would never run
    if manager.active_download_id().as_deref() == Some(format!("steam:{app_id}").as_str()) {
        return Err("steam-already-downloading");
    }
    let installed = library_of(app_id);
    // the Steam client is updating it: say so now, not after a "started"
    // toast (the install itself checks again before it writes)
    if installed.as_deref().is_some_and(|library| {
        hydra_steam::appmanifest::read_state_flags(library, app_id)
            .is_some_and(|flags| flags & hydra_steam::appmanifest::STEAM_UPDATING != 0)
    }) {
        return Err("steam-busy");
    }
    let update = installed.is_some();
    let branch = match (branch, &installed) {
        (Some(branch), _) => branch.to_ascii_lowercase(),
        (None, Some(library)) => hydra_steam::appmanifest::read_branch(library, app_id),
        (None, None) => "public".to_string(),
    };
    let library = installed
        .clone()
        .or(into)
        .or_else(default_library)
        .ok_or("steam-not-installed")?;
    // the language the install is in (an update keeps the game's), else
    // the Steam client's
    let language = installed
        .as_deref()
        .and_then(|library| hydra_steam::appmanifest::read_language(library, app_id))
        .or_else(steam_client_language)
        .unwrap_or_else(|| "english".to_string());
    let record = new_record(app_id, &library, verify, update, &branch, &language);
    hydra_downloads::layout::put(&crate::app::db(), &record);
    manager.accept_prepared_external(record);
    Ok(())
}

/// The language set in the Steam client (Settings › Interface), Steam's
/// name for it ("french", "schinese", ...): the registry's `Language` on
/// Windows, `registry.vdf` elsewhere.
fn steam_client_language() -> Option<String> {
    #[cfg(windows)]
    let language = {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey("Software\\Valve\\Steam")
            .and_then(|k| k.get_value::<String, _>("Language"))
            .ok()
    };
    #[cfg(not(windows))]
    let language = dirs::home_dir()
        .and_then(|home| std::fs::read_to_string(home.join(".steam").join("registry.vdf")).ok())
        .and_then(|text| registry_language(&text));
    language
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty())
}

/// The `language` key's value (`"french"`) in a `registry.vdf`'s text.
#[cfg_attr(windows, allow(dead_code))]
fn registry_language(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let mut quoted = line.split('"').skip(1).step_by(2);
        quoted
            .next()
            .filter(|key| key.eq_ignore_ascii_case("language"))
            .and(quoted.next())
            .map(str::to_string)
    })
}

/// UI thread: the Install on Steam buttons. With the switch on and an
/// account signed in, the install joins the download queue; otherwise (or
/// with no Steam library) the Steam client installs it
/// (`steam://install/<appid>`).
pub fn install(app_id: &str, cx: &mut gpui::App) {
    install_into(app_id, None, cx);
}

/// [`install`] into a chosen library (see [`install_choices`]).
pub fn install_into(app_id: &str, library: Option<PathBuf>, cx: &mut gpui::App) {
    if app_id.is_empty() || !app_id.chars().all(|c| c.is_ascii_digit()) {
        return;
    }
    if available() {
        match queue(app_id, false, library, None) {
            Ok(()) => {
                crate::components::toast::success(
                    crate::app::tr("settings.steam_room_install_started"),
                    cx,
                );
                return;
            }
            Err(code) => log::warn!("[steam] in-app install of {app_id} unavailable: {code}"),
        }
    }
    super::checkout::open_external(&format!("steam://install/{app_id}"));
    super::steam_install_watch::watch_app_install(app_id);
}

/// The dropdown's item ids (its ids are static): one per library.
const LIBRARY_IDS: [&str; 12] = [
    "steam-library-0",
    "steam-library-1",
    "steam-library-2",
    "steam-library-3",
    "steam-library-4",
    "steam-library-5",
    "steam-library-6",
    "steam-library-7",
    "steam-library-8",
    "steam-library-9",
    "steam-library-10",
    "steam-library-11",
];

/// UI thread: Install on Steam from a button at `anchor`. With more than
/// one Steam library to choose from, a menu of them (with their free space)
/// opens there and the install starts on a pick, then `done` runs; else
/// the install starts now and `done` runs right after the caller's turn.
pub fn install_with_choice(
    app_id: &str,
    anchor: Option<gpui::Bounds<gpui::Pixels>>,
    done: impl Fn(&mut gpui::App) + 'static,
    cx: &mut gpui::App,
) {
    let (Some(libraries), Some(anchor)) = (install_choices(app_id), anchor) else {
        install(app_id, cx);
        // after the caller's own update (it may be the entity `done` updates)
        cx.defer(move |cx| done(cx));
        return;
    };
    use crate::components::dropdown::{self, Align, Item};
    let items = libraries
        .iter()
        .zip(LIBRARY_IDS)
        .enumerate()
        .map(|(index, (library, id))| {
            Item::new(id, library.label(), "file-directory").checked(index == 0)
        })
        .collect();
    let app_id = app_id.to_string();
    dropdown::show(
        items,
        anchor,
        Align::Start,
        move |id, _, cx| {
            let Some(index) = LIBRARY_IDS.iter().position(|l| *l == id) else {
                return;
            };
            if let Some(library) = libraries.get(index) {
                install_into(&app_id, Some(library.path.clone()), cx);
                done(cx);
            }
        },
        cx,
    );
}

/// UI thread: the game's "Update and repair": every file is checked
/// against Steam's latest build and what's missing, changed or out of date
/// downloads, through the queue.
pub fn verify(app_id: &str, cx: &mut gpui::App) {
    match queue_verify(app_id) {
        Ok(()) => crate::components::toast::success(
            crate::app::tr("settings.steam_room_verify_started"),
            cx,
        ),
        Err(code) => {
            log::warn!("[steam] verify of {app_id} unavailable: {code}");
            crate::components::toast::error(
                crate::app::tr(&format!("settings.{}", steam_room::error_key(code))),
                cx,
            );
        }
    }
}

/// UI thread: the hero's "Update": the installed game moves to Steam's
/// latest build through the queue (only what changed downloads).
pub fn update(app_id: &str, cx: &mut gpui::App) {
    match crate::game::steam_update::start_update(app_id) {
        Ok(()) => crate::components::toast::success(
            crate::app::tr("settings.steam_room_update_started"),
            cx,
        ),
        Err(code) => {
            log::warn!("[steam] update of {app_id} unavailable: {code}");
            crate::components::toast::error(
                crate::app::tr(&format!("settings.{}", steam_room::error_key(code))),
                cx,
            );
        }
    }
}

/// Queues the update of an installed `app_id` (a newer build, owned DLC
/// it lacks). Err(code), for the caller's own toast.
pub fn queue_update(app_id: &str) -> Result<(), &'static str> {
    queue(app_id, false, None, None)
}

/// Queues the move of an installed `app_id` to Steam `branch`: only the
/// files that differ download, and the appmanifest records the branch
/// (`BetaKey`), so the Steam client keeps it there too. Err(code).
pub fn queue_branch(app_id: &str, branch: &str) -> Result<(), &'static str> {
    if let Ok(app) = app_id.parse() {
        crate::game::steam_update::forget(app);
    }
    queue(app_id, false, None, Some(branch))
}

/// Queues the "Update and repair" of `app_id`. Err(code), for the caller's
/// own toast (Big Picture shows its own).
pub fn queue_verify(app_id: &str) -> Result<(), &'static str> {
    queue(app_id, true, None, None)
}

/// Blocking: uninstalls the app from the library that has it, as the Steam
/// client would (see `hydra_steam::uninstall`). Err(code).
pub fn uninstall_blocking(app_id: &str) -> Result<(), String> {
    let app: u32 = app_id.parse().map_err(|_| "steam-invalid-download")?;
    let library = library_of(app).ok_or("steam-not-installed")?;
    if dry_run() {
        log::info!(
            "[steam] dry run: would uninstall {app} from {}",
            library.display()
        );
        return Ok(());
    }
    hydra_steam::uninstall::uninstall(&library, app, &state_dir(app))
        .map(|removed| {
            log::info!(
                "[steam] uninstalled {app}: {}",
                removed
                    .folder
                    .as_deref()
                    .map(|f| f.display().to_string())
                    .unwrap_or_else(|| "no folder left".into())
            );
        })
        .map_err(|e| e.code().to_string())
}

/// `HYDRA_DEV_STEAM_INSTALL=<appid>`: presses Install on Steam for that app
/// 3 seconds after startup (with `HYDRA_STEAM_DRY_RUN=1` for a made-up
/// install).
pub fn dev_hook(cx: &mut gpui::App) {
    let Ok(app_id) = std::env::var("HYDRA_DEV_STEAM_INSTALL") else {
        return;
    };
    // the game in the library (the Downloads page lists library games)
    let now = hydra_core::library_actions::now_iso();
    let _ = crate::app::db().put_in(
        hydra_db::keys::GAMES,
        &hydra_db::keys::game("steam", &app_id),
        &json!({
            "title": format!("Steam app {app_id}"),
            "shop": "steam",
            "objectId": app_id,
            "remoteId": null,
            "isDeleted": false,
            "playTimeInMilliseconds": 0,
            "lastTimePlayed": null,
            // HYDRA_DEV_STEAM_EXECUTABLE: a playable game, for the hero's
            // Play-side buttons
            "executablePath": std::env::var("HYDRA_DEV_STEAM_EXECUTABLE").ok(),
            "iconUrl": null,
            "libraryHeroImageUrl": null,
            "logoImageUrl": null,
            "createdAt": now,
            "updatedAt": now,
        }),
    );
    cx.spawn(async move |cx| {
        cx.background_executor().timer(Duration::from_secs(3)).await;
        cx.update(|cx| install(&app_id, cx));
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steam_record(app: u32, status: &str) -> hydra_downloads::layout::Download {
        serde_json::json!({
            "shop": "steam",
            "objectId": app.to_string(),
            "uri": "",
            "folderName": app.to_string(),
            "downloadPath": "/games/steam/steamapps/common",
            "downloader": 17,
            "progress": 0.4,
            "bytesDownloaded": 0,
            "fileSize": 0,
            "shouldSeed": false,
            "status": status,
            "queued": false,
            "timestamp": 1,
            "extracting": false,
            "automaticallyExtract": false,
            "automaticallyDeleteArchiveFiles": false,
            "steam": {"appId": app, "library": "/games/steam"},
        })
        .as_object()
        .cloned()
        .unwrap()
    }

    #[test]
    fn a_replaced_install_is_paused_first_in_line() {
        use hydra_downloads::layout;
        let dir = std::env::temp_dir().join(format!("hydra-steam-replaced-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = hydra_db::Db::open(dir.join("db")).unwrap();
        // 440 was running and is still saved active; 620 was paused before
        layout::put(&db, &steam_record(440, "active"));
        layout::put(&db, &steam_record(620, "paused"));
        let downloads = layout::all(&db);
        layout::set_queues(&db, &downloads, vec![], vec!["steam:620".into()]);

        mark_paused(&db, "steam:440");
        let replaced = layout::get(&db, "steam:440").unwrap();
        assert_eq!(layout::status(&replaced), "paused");
        assert_eq!(replaced["progress"], serde_json::json!(0.4));
        let state = layout::normalized(&db, &layout::all(&db));
        assert_eq!(
            state.paused_order.first().map(String::as_str),
            Some("steam:440")
        );
        assert!(state.paused_order.contains(&"steam:620".to_string()));

        // a record the queue already paused (or finished) is left alone
        let mut done = steam_record(730, "complete");
        done.insert("progress".into(), serde_json::json!(1));
        layout::put(&db, &done);
        mark_paused(&db, "steam:730");
        assert_eq!(
            layout::status(&layout::get(&db, "steam:730").unwrap()),
            "complete"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fake_progress_runs_through_the_stages() {
        assert_eq!(fake_snapshot(Duration::ZERO).stage, Stage::Connecting);
        assert_eq!(
            fake_snapshot(Duration::from_millis(1500)).stage,
            Stage::Preparing
        );
        let middle = fake_snapshot(Duration::from_secs(6));
        assert_eq!(middle.stage, Stage::Downloading);
        assert!(middle.bytes_done > 0 && middle.bytes_done < DRY_RUN_BYTES);
        assert_eq!(
            fake_snapshot(DRY_RUN_TIME - Duration::from_millis(500)).stage,
            Stage::Finishing
        );
        assert_eq!(fake_snapshot(DRY_RUN_TIME).stage, Stage::Done);
    }

    #[test]
    fn the_steam_language_is_read_from_registry_vdf() {
        let text = "\"Registry\"\n{\n\t\"HKCU\"\n\t{\n\t\t\"Software\"\n\t\t{\n\t\t\t\"Valve\"\n\t\t\t{\n\t\t\t\t\"Steam\"\n\t\t\t\t{\n\t\t\t\t\t\"language\"\t\t\"french\"\n\t\t\t\t}\n\t\t\t}\n\t\t}\n\t}\n}\n";
        assert_eq!(registry_language(text).as_deref(), Some("french"));
        assert_eq!(registry_language("\"Registry\"\n{\n}\n"), None);
    }

    #[test]
    fn speed_is_measured_between_polls() {
        let mut rate = Rate::default();
        let start = Instant::now();
        assert_eq!(rate.update(start, 0), 0.0);
        let speed = rate.update(start + Duration::from_secs(2), 2_000_000);
        assert!((speed - 1_000_000.0).abs() < 1.0);
        // too soon: the same speed
        assert_eq!(
            rate.update(start + Duration::from_millis(2100), 9_000_000),
            speed
        );
    }

    #[test]
    fn the_record_follows_the_install() {
        let library = Path::new("/games/steam");
        let record = new_record(440, library, false, false, "public", "english");
        assert_eq!(record["downloader"], json!(STEAM_DOWNLOADER));
        assert_eq!(record["steam"]["appId"], json!(440));
        assert_eq!(hydra_downloads::layout::id(&record), "steam:440");

        let running = Snapshot {
            stage: Stage::Downloading,
            bytes_done: 250,
            bytes_total: 1000,
            files_done: 1,
            files_total: 4,
        };
        let status = record_progress(&record, &running, None, 100.0);
        assert_eq!(status.download["status"], json!("active"));
        assert_eq!(status.download["bytesDownloaded"], json!(250));
        assert_eq!(status.download["fileSize"], json!(1000));
        assert!((status.progress - 0.25).abs() < 1e-9);
        assert!((status.time_remaining - 7500.0).abs() < 1e-6);
        assert!(!status.is_downloading_metadata && !status.is_checking_files);

        let connecting = Snapshot {
            stage: Stage::Connecting,
            ..running
        };
        assert!(record_progress(&record, &connecting, None, 0.0).is_downloading_metadata);

        let outcome = Outcome {
            install_dir: library.join("steamapps/common/Team Fortress 2"),
            appmanifest: library.join("steamapps/appmanifest_440.acf"),
            build_id: 7,
            size: 1200,
            depots: Vec::new(),
        };
        let done = record_progress(&record, &running, Some(&outcome), 100.0);
        assert_eq!(done.download["status"], json!("complete"));
        assert_eq!(done.download["folderName"], json!("Team Fortress 2"));
        assert_eq!(done.download["fileSize"], json!(1200));
        assert_eq!(done.download["bytesDownloaded"], json!(1200));
        assert_eq!(done.progress, 1.0);
    }

    #[test]
    fn a_folder_is_offered_once() {
        let dir = std::env::temp_dir().join(format!("hydra-steam-libs-{}", std::process::id()));
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let paths = unique_folders(vec![
            a.clone(),
            b.clone(),
            a.join("."),
            dir.join("missing"),
            b.clone(),
        ]);
        assert_eq!(paths, vec![a, b]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_record_without_an_account_does_not_start() {
        let record = new_record(
            440,
            Path::new("/games/steam"),
            false,
            false,
            "public",
            "english",
        );
        assert_eq!(request(&record).unwrap_err(), "steam-sign-in-required");
    }
}
