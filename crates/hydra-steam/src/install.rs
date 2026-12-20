//! One install or update of a Steam game into a Steam library, the way the
//! Steam client lays it out: the files in `steamapps/common/<installdir>`,
//! then `steamapps/appmanifest_<id>.acf` ([`crate::appmanifest`]).
//!
//! 1. **Connecting**: a session from the saved refresh token.
//! 2. **Preparing**: the product info, the depots to install, and for each
//!    its key, manifest request code and manifest; the download servers.
//!    The session is dropped after this: the files come over HTTP.
//! 3. **Downloading**: steamroom-client's depot jobs, one depot after
//!    another. A depot Hydra installed before is updated against its old
//!    manifest (only changed chunks download, removed files go); without one
//!    (a first install, or a game Steam installed) existing files are
//!    checked and kept when they match.
//! 4. **Finishing**: the staging folder goes and the appmanifest is written.
//!
//! What Hydra knows about its installs (the manifests per depot, the raw
//! manifests for delta updates) lives in `state_dir`, never in the game's
//! folder. Cancelling ([`Cancel`]) stops between chunks; the next run picks
//! up from the files already written.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use steamroom::cdn::{CdnClient, CdnServer, CdnServerPool};
use steamroom::depot::manifest::DepotManifest;
use steamroom::depot::{DepotId, DepotKey, ManifestId};
use steamroom::enums::DepotFileFlags;
use steamroom_client::download::{ChunkFetcher, DepotJob, OldChunkLoc};
use steamroom_client::event::DownloadEvent;
use steamroom_client::manifest::parse_cdn_manifest;

use crate::app_info::{AppDetails, Os, Target};
use crate::appmanifest::{self, AppManifest, InstalledDepot};
use crate::cdn_select::AdaptiveFetcher;
use crate::runtime::{Cancel, block_on};
use crate::session::Session;
use crate::throttle::Throttled;
use crate::{Error, Result};

/// Chunks downloading at once, per depot.
const MAX_DOWNLOADS: usize = 64;

/// What to install.
#[derive(Clone, Debug)]
pub struct Request {
    pub app_id: u32,
    pub account_name: String,
    pub refresh_token: String,
    pub steam_id: Option<u64>,
    /// The Steam library folder (the one holding `steamapps`).
    pub library: PathBuf,
    /// Hydra's own folder for this app's install records.
    pub state_dir: PathBuf,
    pub branch: String,
    /// Steam's language name ("english", ...).
    pub language: String,
    /// DLC app ids the account owns; their depots install too.
    pub owned_dlc: HashSet<u32>,
    /// Also find the DLC the account owns ([`crate::dlc`]) and install them.
    pub find_owned_dlc: bool,
    /// Check every existing file against the manifest (repair).
    pub verify: bool,
    /// The download region to ask Steam's CDN list for: the Steam client's
    /// ([`crate::region`]), else 0 (Steam picks by the connection).
    pub cell_id: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Stage {
    Connecting = 0,
    Preparing = 1,
    Downloading = 2,
    Finishing = 3,
    Done = 4,
}

impl Stage {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Stage::Connecting,
            1 => Stage::Preparing,
            2 => Stage::Downloading,
            3 => Stage::Finishing,
            _ => Stage::Done,
        }
    }
}

/// An install's live progress, shared with whoever polls it (the download
/// queue reads it every 2 seconds).
#[derive(Debug)]
pub struct Progress {
    stage: AtomicU8,
    bytes_done: AtomicU64,
    bytes_total: AtomicU64,
    files_done: AtomicU64,
    files_total: AtomicU64,
}

impl Default for Progress {
    fn default() -> Self {
        Progress {
            stage: AtomicU8::new(Stage::Connecting as u8),
            bytes_done: AtomicU64::new(0),
            bytes_total: AtomicU64::new(0),
            files_done: AtomicU64::new(0),
            files_total: AtomicU64::new(0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub stage: Stage,
    /// Bytes in place: downloaded, or found correct on disk.
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub files_done: u64,
    pub files_total: u64,
}

impl Snapshot {
    /// 0..=1
    pub fn fraction(&self) -> f64 {
        if self.stage == Stage::Done {
            return 1.0;
        }
        if self.bytes_total == 0 {
            return 0.0;
        }
        (self.bytes_done as f64 / self.bytes_total as f64).min(1.0)
    }
}

impl Progress {
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            stage: Stage::from_u8(self.stage.load(Ordering::Relaxed)),
            bytes_done: self.bytes_done.load(Ordering::Relaxed),
            bytes_total: self.bytes_total.load(Ordering::Relaxed),
            files_done: self.files_done.load(Ordering::Relaxed),
            files_total: self.files_total.load(Ordering::Relaxed),
        }
    }

    fn set_stage(&self, stage: Stage) {
        self.stage.store(stage as u8, Ordering::Relaxed);
    }

    /// Applies one steamroom-client event. `sizes` maps the depot's file
    /// names to their sizes, for the files found complete on disk.
    fn apply(&self, event: &DownloadEvent, sizes: &HashMap<String, u64>) {
        match event {
            DownloadEvent::ChunkCompleted { bytes } => {
                self.bytes_done.fetch_add(*bytes, Ordering::Relaxed);
            }
            DownloadEvent::FileSkipped { filename } => {
                let size = sizes.get(filename).copied().unwrap_or(0);
                self.bytes_done.fetch_add(size, Ordering::Relaxed);
                self.files_done.fetch_add(1, Ordering::Relaxed);
            }
            DownloadEvent::FileCompleted { .. } => {
                self.files_done.fetch_add(1, Ordering::Relaxed);
            }
            DownloadEvent::ChunkFailed { error } => {
                log::warn!("[steam] chunk failed, retrying: {error}");
            }
            _ => {}
        }
    }
}

/// A finished install.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub install_dir: PathBuf,
    pub appmanifest: PathBuf,
    pub build_id: u64,
    pub size: u64,
    pub depots: Vec<InstalledDepot>,
}

/// A depot ready to download.
struct Plan {
    depot: u32,
    manifest_id: u64,
    key: DepotKey,
    manifest: DepotManifest,
    dlc_app_id: Option<u32>,
}

/// Hydra's record of an app's installed depots, in `state_dir/state.json`.
#[derive(Debug, Default, PartialEq, Eq)]
struct InstallState {
    /// Depot to the manifest installed (complete) in it.
    installed: BTreeMap<u32, u64>,
}

impl InstallState {
    fn path(state_dir: &Path) -> PathBuf {
        state_dir.join("state.json")
    }

    fn load(state_dir: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(Self::path(state_dir)) else {
            return Self::default();
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Self::default();
        };
        let installed = value
            .get("installed")
            .and_then(|v| v.as_object())
            .map(|map| {
                map.iter()
                    .filter_map(|(depot, manifest)| {
                        Some((depot.parse().ok()?, manifest.as_str()?.parse().ok()?))
                    })
                    .collect()
            })
            .unwrap_or_default();
        InstallState { installed }
    }

    /// Drops what the record says that the disk no longer backs, so those
    /// depots are checked file by file instead of skipped or patched over
    /// files that aren't there (the game removed or moved outside Hydra):
    /// - no install folder, or an empty one: nothing is installed;
    /// - an appmanifest for another folder: nothing is installed here;
    /// - an appmanifest: only the depots it lists at the same manifest;
    /// - no appmanifest but files: a first install that stopped part way,
    ///   kept as recorded so it resumes.
    fn keep_what_is_on_disk(&mut self, library: &Path, app: u32, install_dir: &Path) {
        let has_files = std::fs::read_dir(install_dir)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
        if !has_files {
            self.installed.clear();
            return;
        }
        if !appmanifest::path(library, app).exists() {
            return;
        }
        let folder = install_dir.file_name().map(|n| n.to_string_lossy());
        let same_folder = appmanifest::read_field(library, app, "installdir")
            .is_some_and(|dir| Some(dir.as_str()) == folder.as_deref());
        if !same_folder {
            self.installed.clear();
            return;
        }
        let listed = appmanifest::installed_manifests(library, app);
        self.installed
            .retain(|depot, manifest| listed.get(depot) == Some(manifest));
    }

    fn save(&self, state_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(state_dir)?;
        let installed: serde_json::Map<String, serde_json::Value> = self
            .installed
            .iter()
            // manifest ids are u64: strings keep them exact in any JSON reader
            .map(|(depot, manifest)| (depot.to_string(), manifest.to_string().into()))
            .collect();
        let text = serde_json::to_string_pretty(&serde_json::json!({ "installed": installed }))
            .map_err(std::io::Error::other)?;
        let temporary = state_dir.join("state.json.tmp");
        std::fs::write(&temporary, text)?;
        std::fs::rename(temporary, Self::path(state_dir))
    }
}

fn manifest_cache_path(state_dir: &Path, depot: u32, manifest: u64) -> PathBuf {
    state_dir
        .join("manifests")
        .join(format!("{depot}_{manifest}.zip"))
}

fn read_cached_manifest(state_dir: &Path, depot: u32, manifest: u64) -> Option<DepotManifest> {
    let bytes = std::fs::read(manifest_cache_path(state_dir, depot, manifest)).ok()?;
    parse_cdn_manifest(&bytes).ok()
}

fn decrypted(mut manifest: DepotManifest, key: &DepotKey) -> DepotManifest {
    if manifest.filenames_encrypted
        && let Err(error) = manifest.decrypt_filenames(key)
    {
        log::warn!("[steam] couldn't decrypt the manifest's file names: {error}");
    }
    manifest
}

/// Each old file's chunks and where they sit, so unchanged chunks are
/// reused from disk (steamroom-client's delta update).
fn old_file_layouts(old: &DepotManifest) -> HashMap<String, Vec<OldChunkLoc>> {
    let mut map = HashMap::with_capacity(old.files.len());
    for file in old.files.iter().filter(|f| !f.chunks.is_empty()) {
        let mut running = 0u64;
        let chunks = file
            .chunks
            .iter()
            .map(|chunk| {
                let offset = chunk.offset.unwrap_or(running);
                running = offset + u64::from(chunk.uncompressed_size);
                OldChunkLoc {
                    id: chunk.id.clone(),
                    offset,
                    size: chunk.uncompressed_size,
                }
            })
            .collect();
        map.insert(file.normalized_path(), chunks);
    }
    map
}

fn manifest_size(manifest: &DepotManifest) -> u64 {
    manifest.files.iter().map(|f| f.size).sum()
}

/// The manifest's files, leaving out its folder entries.
fn file_count(manifest: &DepotManifest) -> u64 {
    manifest
        .files
        .iter()
        .filter(|f| !DepotFileFlags::from_bits_retain(f.flags).is_directory())
        .count() as u64
}

/// The bytes the install still has to write: each file's size less what is
/// already on disk under its name (a file being updated grows, a kept file
/// costs nothing). A file in two depots is counted once, at its larger size.
fn space_needed(install_dir: &Path, plans: &[Plan]) -> u64 {
    let mut sizes: HashMap<&str, u64> = HashMap::new();
    for plan in plans {
        for file in &plan.manifest.files {
            if DepotFileFlags::from_bits_retain(file.flags).is_directory() {
                continue;
            }
            let size = sizes.entry(file.filename.as_str()).or_default();
            *size = (*size).max(file.size);
        }
    }
    sizes
        .into_iter()
        .map(|(name, size)| {
            let on_disk = std::fs::metadata(install_dir.join(name.replace('\\', "/")))
                .map(|m| m.len())
                .unwrap_or(0);
            size.saturating_sub(on_disk)
        })
        .sum()
}

/// The install folder in the library.
pub fn install_dir(library: &Path, details: &AppDetails) -> PathBuf {
    let folder = if details.install_dir.is_empty() {
        details.app_id.to_string()
    } else {
        details.install_dir.clone()
    };
    library.join("steamapps").join("common").join(folder)
}

/// Installs or updates the app, blocking the calling thread.
pub fn install(request: &Request, progress: &Arc<Progress>, cancel: &Cancel) -> Result<Outcome> {
    block_on(cancel.run(run(request.clone(), progress.clone())))
}

async fn run(request: Request, progress: Arc<Progress>) -> Result<Outcome> {
    let app = request.app_id;
    if appmanifest::read_state_flags(&request.library, app)
        .is_some_and(|flags| flags & appmanifest::STEAM_UPDATING != 0)
    {
        return Err(Error::SteamBusy { app });
    }

    progress.set_stage(Stage::Connecting);
    let session = Session::open(&request.account_name, &request.refresh_token).await?;

    progress.set_stage(Stage::Preparing);
    // a locked branch's depots come with its saved key (crate::branches)
    let details =
        crate::branches::app_details(&session, app, &request.branch, &request.state_dir).await?;
    // where the files go, before any arrives: a cancelled first install can
    // still be removed (it has no appmanifest yet)
    if let Some(name) = install_dir(&request.library, &details).file_name() {
        crate::uninstall::record_install_folder(&request.state_dir, &name.to_string_lossy())?;
    }
    let os = details.install_os();
    let target = Target {
        os,
        arch: "64",
        language: request.language.clone(),
        branch: request.branch.clone(),
    };
    let mut owned_dlc = request.owned_dlc.clone();
    let mut known_keys = HashMap::new();
    if request.find_owned_dlc {
        let probe = crate::dlc::SessionProbe {
            session: &session,
            app,
            language: &request.language,
        };
        let found = crate::dlc::find_owned(&probe, &details.dlc_depots(&target), true).await?;
        owned_dlc.extend(found.apps);
        known_keys = found.keys;
    }
    let selected = details.select(&target, &owned_dlc);
    if selected.is_empty() {
        return Err(Error::NoDepots {
            app,
            branch: request.branch.clone(),
        });
    }
    let dlc_of: HashMap<u32, Option<u32>> = details
        .depots
        .iter()
        .map(|d| (d.id, d.dlc_app_id))
        .collect();
    let servers = session.cdn_servers_for(app, request.cell_id).await?;
    let first_host = servers[0].0.host.clone();
    let cdn = CdnClient::new()?;
    let pool = CdnServerPool::new(servers.iter().map(|s| s.0.clone()).collect());
    let mut plans = Vec::with_capacity(selected.len());
    let mut auth_tokens = HashMap::new();
    // a game's depot the account's licenses don't include (some games ship
    // the same files in a depot per package) is left out, as the Steam
    // client does, while another depot installs
    let mut refused = None;
    for choice in &selected {
        let key = match known_keys.remove(&choice.depot) {
            Some(key) => key,
            None => match session.depot_key(app, choice.depot).await {
                Ok(key) => key,
                Err(error @ Error::NotOwned { .. })
                    if dlc_of.get(&choice.depot).copied().flatten().is_none() =>
                {
                    log::info!(
                        "[steam] depot {} isn't in the account's licenses, left out",
                        choice.depot
                    );
                    refused.get_or_insert(error);
                    continue;
                }
                Err(error) => return Err(error),
            },
        };
        let auth = session.cdn_auth_token(app, choice.depot, &first_host).await;
        let manifest = match read_cached_manifest(&request.state_dir, choice.depot, choice.manifest)
        {
            Some(manifest) => manifest,
            None => {
                // a public manifest on a beta is asked for as public's
                let branch = if choice.from_public {
                    "public"
                } else {
                    request.branch.as_str()
                };
                let code = session
                    .manifest_request_code(app, choice.depot, choice.manifest, branch)
                    .await?;
                let raw = cdn
                    .download_manifest_pooled(
                        &pool,
                        DepotId(choice.depot),
                        ManifestId(choice.manifest),
                        code,
                        auth.as_deref(),
                    )
                    .await?;
                let path = manifest_cache_path(&request.state_dir, choice.depot, choice.manifest);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&path, &raw)?;
                parse_cdn_manifest(&raw).map_err(|e| Error::Steam(e.to_string()))?
            }
        };
        auth_tokens.insert(choice.depot, auth);
        plans.push(Plan {
            depot: choice.depot,
            manifest_id: choice.manifest,
            manifest: decrypted(manifest, &key),
            key,
            dlc_app_id: dlc_of.get(&choice.depot).copied().flatten(),
        });
    }
    if plans.is_empty()
        && let Some(error) = refused
    {
        return Err(error);
    }
    drop(session);

    let sources = CdnSources {
        servers,
        token_host: first_host,
        auth_tokens,
        state_dir: request.state_dir.clone(),
    };
    let prepared = Prepared { details, os, plans };
    finish(&request, prepared, &progress, &sources).await
}

/// What the preparing step found: the app and its depots ready to download.
struct Prepared {
    details: AppDetails,
    os: Os,
    plans: Vec<Plan>,
}

/// Where the downloading step gets chunks and old manifests. Steam's CDN and
/// Hydra's manifest cache in an install; a fake CDN in the tests.
trait Sources {
    type Fetcher: ChunkFetcher + 'static;
    fn fetcher(&self, depot: u32) -> Result<Arc<Self::Fetcher>>;
    /// The depot's manifest `manifest_id`, file names decrypted, if kept.
    fn old_manifest(&self, plan: &Plan, manifest_id: u64) -> Option<DepotManifest>;
    /// The free bytes on the drive holding `folder`.
    fn free_space(&self, folder: &Path) -> Option<u64> {
        fs2::available_space(folder).ok()
    }
}

struct CdnSources {
    /// With their priority classes, in order of preference.
    servers: Vec<(CdnServer, u32)>,
    /// The host the depots' auth tokens were issued for.
    token_host: String,
    auth_tokens: HashMap<u32, Option<String>>,
    state_dir: PathBuf,
}

impl Sources for CdnSources {
    type Fetcher = AdaptiveFetcher;

    fn fetcher(&self, depot: u32) -> Result<Arc<AdaptiveFetcher>> {
        Ok(Arc::new(AdaptiveFetcher::new(
            CdnClient::new()?,
            self.servers.clone(),
            self.auth_tokens
                .get(&depot)
                .cloned()
                .flatten()
                .map(|token| (self.token_host.clone(), token)),
            depot,
        )))
    }

    fn old_manifest(&self, plan: &Plan, manifest_id: u64) -> Option<DepotManifest> {
        read_cached_manifest(&self.state_dir, plan.depot, manifest_id)
            .map(|old| decrypted(old, &plan.key))
    }
}

/// Downloads the prepared depots and writes the appmanifest.
async fn finish<S: Sources>(
    request: &Request,
    prepared: Prepared,
    progress: &Arc<Progress>,
    sources: &S,
) -> Result<Outcome> {
    let app = request.app_id;
    let Prepared { details, os, plans } = prepared;
    progress.set_stage(Stage::Downloading);
    progress.bytes_total.store(
        plans.iter().map(|p| manifest_size(&p.manifest)).sum(),
        Ordering::Relaxed,
    );
    progress.files_total.store(
        plans.iter().map(|p| file_count(&p.manifest)).sum(),
        Ordering::Relaxed,
    );
    let install_dir = install_dir(&request.library, &details);
    let mut state = InstallState::load(&request.state_dir);
    state.keep_what_is_on_disk(&request.library, app, &install_dir);
    std::fs::create_dir_all(&install_dir)?;
    let needed = space_needed(&install_dir, &plans);
    if let Some(free) = sources.free_space(&install_dir)
        && needed > free
    {
        return Err(Error::DiskFull { needed, free });
    }
    let mut installed = Vec::with_capacity(plans.len());
    let (mut bytes_before, mut files_before) = (0, 0);
    for plan in &plans {
        // already at this manifest (an update that didn't touch this
        // depot): nothing to do. Without an old manifest to diff against,
        // steamroom-client would stage and replace every file again (from
        // the installed file's own chunks, but a full rewrite on disk). A
        // repair still checks it.
        if !request.verify && state.installed.get(&plan.depot) == Some(&plan.manifest_id) {
            log::info!("[steam] depot {} of {app} is up to date", plan.depot);
            bytes_before += manifest_size(&plan.manifest);
            files_before += file_count(&plan.manifest);
            progress.bytes_done.store(bytes_before, Ordering::Relaxed);
            progress.files_done.store(files_before, Ordering::Relaxed);
            installed.push(InstalledDepot {
                depot: plan.depot,
                manifest: plan.manifest_id,
                size: manifest_size(&plan.manifest),
                dlc_app_id: plan.dlc_app_id,
            });
            continue;
        }
        let old = state
            .installed
            .get(&plan.depot)
            .filter(|old| **old != plan.manifest_id)
            .and_then(|old| sources.old_manifest(plan, *old));
        let known = state.installed.contains_key(&plan.depot);
        let fetcher = Arc::new(Throttled::new(
            sources.fetcher(plan.depot)?,
            &crate::throttle::LIMITER,
        ));
        let (events, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut job = DepotJob::builder()
            .depot_id(DepotId(plan.depot))
            .depot_key(plan.key.clone())
            .install_dir(install_dir.clone())
            // chunks in flight: steamroom's 16 left the line half used (the
            // speed test in cdn_select.rs's docs); 64 filled it, more didn't
            // add. At most 64 chunks (~1 MB each) are held at once.
            .max_downloads(MAX_DOWNLOADS)
            // without a record of what's on disk, check the files there
            .verify(request.verify || !known)
            .event_sender(events);
        if let Some(old) = &old {
            job = job
                .old_manifest_files(old.files.iter().map(|f| f.normalized_path()).collect())
                .old_file_layouts(old_file_layouts(old));
        }
        let job = job
            .build()
            .map_err(|e| Error::Download(format!("depot {}: {e}", plan.depot)))?;
        let sizes: HashMap<String, u64> = plan
            .manifest
            .files
            .iter()
            .map(|f| (f.filename.clone(), f.size))
            .collect();
        let watcher = {
            let progress = progress.clone();
            tokio::spawn(async move {
                while let Some(event) = receiver.recv().await {
                    progress.apply(&event, &sizes);
                }
            })
        };
        // the record says "not installed" while files change
        state.installed.remove(&plan.depot);
        state.save(&request.state_dir)?;
        let result = job.download(&plan.manifest, fetcher).await;
        drop(job);
        let _ = watcher.await;
        let stats =
            result.map_err(|report| Error::Download(format!("depot {}: {report}", plan.depot)))?;
        log::info!(
            "[steam] depot {} of {app}: {} files written, {} kept, {} removed",
            plan.depot,
            stats.files_completed,
            stats.files_skipped,
            stats.files_removed
        );
        // steamroom-client sends no event for an empty file it writes, and
        // reused chunks may not count: a finished depot is complete
        bytes_before += manifest_size(&plan.manifest);
        files_before += file_count(&plan.manifest);
        progress.bytes_done.store(bytes_before, Ordering::Relaxed);
        progress.files_done.store(files_before, Ordering::Relaxed);
        state.installed.insert(plan.depot, plan.manifest_id);
        state.save(&request.state_dir)?;
        installed.push(InstalledDepot {
            depot: plan.depot,
            manifest: plan.manifest_id,
            size: manifest_size(&plan.manifest),
            dlc_app_id: plan.dlc_app_id,
        });
    }

    progress.set_stage(Stage::Finishing);
    // steamroom-client stages files under the install folder
    let staging = install_dir.join(".DepotDownloader");
    if staging.exists()
        && let Err(error) = std::fs::remove_dir_all(&staging)
    {
        log::warn!("[steam] couldn't remove {}: {error}", staging.display());
    }
    let size = installed.iter().map(|d| d.size).sum();
    let build_id = details.build_id(&request.branch).unwrap_or(0);
    let manifest = AppManifest {
        app_id: app,
        name: details.name.clone(),
        install_dir: install_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        build_id,
        size_on_disk: size,
        last_owner: request.steam_id,
        last_updated: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        language: request.language.clone(),
        branch: request.branch.clone(),
        depots: installed.clone(),
        platform_override: (cfg!(target_os = "linux") && os == Os::Windows).then_some(Os::Windows),
    };
    let appmanifest = manifest.write(&request.library)?;
    progress.set_stage(Stage::Done);
    Ok(Outcome {
        install_dir,
        appmanifest,
        build_id,
        size,
        depots: installed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hydra-steam-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        dir
    }

    #[test]
    fn the_install_record_round_trips_large_manifest_ids() {
        let dir = temp_dir("state");
        let state = InstallState {
            installed: BTreeMap::from([(621, u64::MAX - 7), (622, 5)]),
        };
        state.save(&dir).unwrap();
        assert_eq!(InstallState::load(&dir), state);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_or_broken_record_is_empty() {
        let dir = temp_dir("broken");
        assert_eq!(InstallState::load(&dir), InstallState::default());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(InstallState::path(&dir), "{ not json").unwrap();
        assert_eq!(InstallState::load(&dir), InstallState::default());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn progress_counts_downloaded_and_kept_bytes() {
        let progress = Progress::default();
        progress.bytes_total.store(1000, Ordering::Relaxed);
        progress.set_stage(Stage::Downloading);
        let sizes = HashMap::from([("bin/game.exe".to_string(), 600)]);
        progress.apply(&DownloadEvent::ChunkCompleted { bytes: 300 }, &sizes);
        progress.apply(
            &DownloadEvent::FileSkipped {
                filename: "bin/game.exe".into(),
            },
            &sizes,
        );
        let snapshot = progress.snapshot();
        assert_eq!(snapshot.bytes_done, 900);
        assert_eq!(snapshot.files_done, 1);
        assert!((snapshot.fraction() - 0.9).abs() < 1e-9);
        progress.set_stage(Stage::Done);
        assert_eq!(progress.snapshot().fraction(), 1.0);
    }

    #[test]
    fn the_record_only_keeps_what_the_disk_backs() {
        let library = temp_dir("backed");
        let folder = library.join("steamapps").join("common").join("Portal 2");
        let recorded = || InstallState {
            installed: BTreeMap::from([(621, 1111), (626, 6666)]),
        };

        // removed outside Hydra: no folder
        let mut state = recorded();
        state.keep_what_is_on_disk(&library, 620, &folder);
        assert!(state.installed.is_empty());

        // a first install that stopped: files, no appmanifest
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("portal2.exe"), "x").unwrap();
        let mut state = recorded();
        state.keep_what_is_on_disk(&library, 620, &folder);
        assert_eq!(state, recorded());

        // the appmanifest lists one depot at that manifest, one at another
        std::fs::write(
            appmanifest::path(&library, 620),
            "\"AppState\"\n{\n\t\"installdir\"\t\t\"Portal 2\"\n\t\"InstalledDepots\"\n\t{\n\t\t\"621\"\n\t\t{\n\t\t\t\"manifest\"\t\t\"1111\"\n\t\t}\n\t\t\"626\"\n\t\t{\n\t\t\t\"manifest\"\t\t\"5555\"\n\t\t}\n\t}\n}\n",
        )
        .unwrap();
        let mut state = recorded();
        state.keep_what_is_on_disk(&library, 620, &folder);
        assert_eq!(state.installed, BTreeMap::from([(621, 1111)]));

        // an appmanifest for another folder
        std::fs::write(
            appmanifest::path(&library, 620),
            "\"AppState\"\n{\n\t\"installdir\"\t\t\"Elsewhere\"\n}\n",
        )
        .unwrap();
        let mut state = recorded();
        state.keep_what_is_on_disk(&library, 620, &folder);
        assert!(state.installed.is_empty());
        std::fs::remove_dir_all(&library).ok();
    }

    #[test]
    fn the_install_folder_falls_back_to_the_app_id() {
        let library = Path::new("/games");
        let mut details = AppDetails {
            app_id: 620,
            ..Default::default()
        };
        assert_eq!(
            install_dir(library, &details),
            Path::new("/games/steamapps/common/620")
        );
        details.install_dir = "Portal 2".into();
        assert_eq!(
            install_dir(library, &details),
            Path::new("/games/steamapps/common/Portal 2")
        );
    }

    #[test]
    fn steam_working_on_an_app_blocks_the_install() {
        let library = temp_dir("busy");
        std::fs::create_dir_all(library.join("steamapps")).unwrap();
        std::fs::write(
            appmanifest::path(&library, 620),
            "\"AppState\"\n{\n\t\"appid\"\t\t\"620\"\n\t\"StateFlags\"\t\t\"1026\"\n}\n",
        )
        .unwrap();
        let request = Request {
            app_id: 620,
            account_name: "a".into(),
            refresh_token: "t".into(),
            steam_id: None,
            library: library.clone(),
            state_dir: library.join("state"),
            branch: "public".into(),
            language: "english".into(),
            owned_dlc: HashSet::new(),
            find_owned_dlc: false,
            verify: false,
            cell_id: 0,
        };
        let result = install(&request, &Arc::new(Progress::default()), &Cancel::new());
        assert!(matches!(result, Err(Error::SteamBusy { app: 620 })));
        std::fs::remove_dir_all(&library).ok();
    }
}

#[cfg(test)]
#[path = "install_offline_tests.rs"]
mod offline_tests;
