//! The install pipeline end to end against a fake Steam CDN: real depot
//! jobs, real files in a temporary library, chunks encrypted the way Steam
//! serves them. Nothing here reaches the network; what it can't show is
//! whether the Steam client accepts the result (that needs a real Steam).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use steamroom::depot::manifest::{DepotManifest, ManifestChunk, ManifestFile};
use steamroom::depot::{ChunkId, DepotId, DepotKey};
use steamroom::util::checksum::{Sha1Hash, SteamAdler32};
use steamroom_client::download::{BoxError, ChunkFetcher};

use super::*;
use crate::app_info::{AppDetails, Branch, Os};
use crate::runtime::{Cancel, block_on};

const APP: u32 = 620;
const BASE: u32 = 621;
const DLC_DEPOT: u32 = 625;
const DLC_APP: u32 = 650;

/// Steam's chunk encryption: ECB(IV) ++ CBC(data, key, IV).
fn encrypt(data: &[u8], key: &DepotKey) -> Bytes {
    let iv = [0x42u8; 16];
    let mut chunk = steamroom::crypto::symmetric_encrypt_ecb_nopad(&iv, &key.0).unwrap();
    chunk.extend(steamroom::crypto::symmetric_encrypt_cbc(data, &key.0, &iv).unwrap());
    Bytes::from(chunk)
}

fn key(depot: u32) -> DepotKey {
    DepotKey([depot as u8; 32])
}

/// A file split into chunks of `chunk_size` bytes, the way a depot manifest
/// describes it.
struct FakeFile {
    name: &'static str,
    data: Vec<u8>,
}

fn file(name: &'static str, data: impl Into<Vec<u8>>) -> FakeFile {
    FakeFile {
        name,
        data: data.into(),
    }
}

/// Bytes that differ per seed, so every chunk has its own id. Real chunks
/// are always compressed; these aren't, so each starts with 0x01: a first
/// byte of 0x5D, `V` or `P` reads as LZMA, VZip or zip to steamroom.
fn content(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| {
            if i % CHUNK == 0 {
                1
            } else {
                seed.wrapping_mul(31).wrapping_add((i % 251) as u8)
            }
        })
        .collect()
}

const CHUNK: usize = 1024;

/// The fake CDN: every chunk any manifest built here needs, by id.
#[derive(Default)]
struct FakeCdn {
    chunks: Mutex<HashMap<ChunkId, Bytes>>,
    old_manifests: Mutex<HashMap<(u32, u64), DepotManifest>>,
    fetched: Mutex<Vec<ChunkId>>,
    fetches: AtomicUsize,
    /// Fail this many fetches once each before serving (a flaky CDN).
    fail_first: AtomicUsize,
    /// On this fetch, cancel the install and never answer.
    cancel_at: Mutex<Option<(usize, Cancel)>>,
    /// The free space the install sees; the real drive's when unset.
    free_space: Mutex<Option<u64>>,
}

impl FakeCdn {
    /// A depot manifest for `files`, its chunks put on the CDN.
    fn manifest(&self, depot: u32, files: &[FakeFile]) -> DepotManifest {
        let key = key(depot);
        let mut chunks = self.chunks.lock().unwrap();
        let files = files
            .iter()
            .map(|f| {
                let mut manifest_file = ManifestFile::new(f.name.to_string(), f.data.len() as u64);
                manifest_file.sha_content = Some(Sha1Hash::compute(&f.data).0);
                for (index, piece) in f.data.chunks(CHUNK).enumerate() {
                    let id = ChunkId(Sha1Hash::compute(piece).0);
                    chunks.insert(id.clone(), encrypt(piece, &key));
                    let mut chunk =
                        ManifestChunk::new(id, SteamAdler32::compute(piece).0, piece.len() as u32);
                    chunk.offset = Some((index * CHUNK) as u64);
                    manifest_file.chunks.push(chunk);
                }
                manifest_file
            })
            .collect();
        DepotManifest::new(files)
    }

    /// Keeps `manifest` as Hydra's cached copy of `manifest_id`.
    fn keep(&self, depot: u32, manifest_id: u64, manifest: &DepotManifest) {
        self.old_manifests
            .lock()
            .unwrap()
            .insert((depot, manifest_id), manifest.clone());
    }

    fn fetched(&self) -> HashSet<ChunkId> {
        self.fetched.lock().unwrap().iter().cloned().collect()
    }

    fn reset_counts(&self) {
        self.fetched.lock().unwrap().clear();
        self.fetches.store(0, Ordering::SeqCst);
    }
}

struct FakeFetcher(Arc<FakeCdn>);

impl ChunkFetcher for FakeFetcher {
    async fn fetch_chunk(
        &self,
        _depot: DepotId,
        chunk: &ChunkId,
    ) -> std::result::Result<Bytes, BoxError> {
        let cdn = &self.0;
        let count = cdn.fetches.fetch_add(1, Ordering::SeqCst) + 1;
        let cancel = cdn.cancel_at.lock().unwrap().clone();
        if let Some((at, cancel)) = cancel
            && count >= at
        {
            cancel.cancel();
            std::future::pending::<()>().await;
        }
        if cdn
            .fail_first
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err("503 from the fake CDN".into());
        }
        cdn.fetched.lock().unwrap().push(chunk.clone());
        cdn.chunks
            .lock()
            .unwrap()
            .get(chunk)
            .cloned()
            .ok_or_else(|| format!("no chunk {chunk}").into())
    }
}

impl Sources for Arc<FakeCdn> {
    type Fetcher = FakeFetcher;

    fn fetcher(&self, _depot: u32) -> Result<Arc<FakeFetcher>> {
        Ok(Arc::new(FakeFetcher(self.clone())))
    }

    fn old_manifest(&self, plan: &Plan, manifest_id: u64) -> Option<DepotManifest> {
        self.old_manifests
            .lock()
            .unwrap()
            .get(&(plan.depot, manifest_id))
            .cloned()
    }

    fn free_space(&self, folder: &Path) -> Option<u64> {
        let fake = *self.free_space.lock().unwrap();
        fake.or_else(|| fs2::available_space(folder).ok())
    }
}

struct Library {
    root: PathBuf,
}

impl Library {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("hydra-steam-offline-{name}-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("steamapps")).unwrap();
        Library { root }
    }

    fn game(&self) -> PathBuf {
        self.root.join("steamapps/common/Portal 2")
    }

    fn read(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.game().join(name)).unwrap()
    }

    fn request(&self, verify: bool) -> Request {
        Request {
            app_id: APP,
            account_name: "tester".into(),
            refresh_token: String::new(),
            steam_id: Some(76561197960287930),
            library: self.root.clone(),
            state_dir: self.root.join("hydra-state"),
            branch: "public".into(),
            language: "english".into(),
            owned_dlc: HashSet::from([DLC_APP]),
            find_owned_dlc: false,
            verify,
            cell_id: 0,
        }
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.root).ok();
    }
}

fn details(build_id: u64) -> AppDetails {
    AppDetails {
        app_id: APP,
        name: "Portal 2".into(),
        install_dir: "Portal 2".into(),
        oslist: vec!["windows".into()],
        branches: BTreeMap::from([(
            "public".to_string(),
            Branch {
                build_id: Some(build_id),
                password_required: false,
                description: None,
            },
        )]),
        depots: Vec::new(),
    }
}

fn plan(depot: u32, manifest_id: u64, manifest: DepotManifest, dlc: Option<u32>) -> Plan {
    Plan {
        depot,
        manifest_id,
        key: key(depot),
        manifest,
        dlc_app_id: dlc,
    }
}

fn run(
    library: &Library,
    cdn: &Arc<FakeCdn>,
    build_id: u64,
    plans: Vec<Plan>,
    verify: bool,
    cancel: &Cancel,
) -> (Result<Outcome>, Snapshot) {
    let request = library.request(verify);
    let progress = Arc::new(Progress::default());
    let prepared = Prepared {
        details: details(build_id),
        os: Os::Windows,
        plans,
    };
    let result = block_on(cancel.run(finish(&request, prepared, &progress, cdn)));
    (result, progress.snapshot())
}

fn base_files() -> Vec<FakeFile> {
    vec![
        file("portal2.exe", content(1, 3 * CHUNK + 100)),
        file("bin\\engine.dll", content(2, 2 * CHUNK)),
        file("portal2\\maps\\sp_a1_intro1.bsp", content(3, 5 * CHUNK + 7)),
        file("portal2\\cfg\\empty.cfg", Vec::new()),
        file("readme.txt", b"thinking with portals".to_vec()),
    ]
}

#[test]
fn a_first_install_lays_the_game_out_like_steam() {
    let library = Library::new("first");
    let cdn = Arc::new(FakeCdn::default());
    let mut base = cdn.manifest(BASE, &base_files());
    // an empty folder the game expects, listed as its own entry
    let mut saves = ManifestFile::new("portal2\\SAVE".to_string(), 0);
    saves.flags = steamroom::enums::DepotFileFlags::DIRECTORY.bits();
    base.files.push(saves);
    let dlc = cdn.manifest(DLC_DEPOT, &[file("dlc\\pack.vpk", content(9, 4 * CHUNK))]);
    let plans = vec![
        plan(BASE, 1001, base.clone(), None),
        plan(DLC_DEPOT, 2001, dlc.clone(), Some(DLC_APP)),
    ];

    let (result, progress) = run(&library, &cdn, 7777, plans, false, &Cancel::new());
    let outcome = result.unwrap();

    // every file, byte for byte, with Windows paths turned into folders
    for f in base_files() {
        assert_eq!(
            library.read(&f.name.replace('\\', "/")),
            f.data,
            "{}",
            f.name
        );
    }
    assert_eq!(library.read("dlc/pack.vpk"), content(9, 4 * CHUNK));
    assert!(library.game().join("portal2/SAVE").is_dir());
    assert!(!library.game().join(".DepotDownloader").exists());

    // the outcome and the progress agree with the manifests
    let total = manifest_size(&base) + manifest_size(&dlc);
    assert_eq!(outcome.install_dir, library.game());
    assert_eq!(outcome.build_id, 7777);
    assert_eq!(outcome.size, total);
    assert_eq!(progress.stage, Stage::Done);
    assert_eq!(progress.bytes_total, total);
    assert_eq!(progress.bytes_done, total);
    assert_eq!(progress.files_total, 6);
    assert_eq!(progress.files_done, 6);

    // the appmanifest Steam reads
    assert_eq!(outcome.appmanifest, appmanifest::path(&library.root, APP));
    assert_eq!(
        appmanifest::read_state_flags(&library.root, APP),
        Some(appmanifest::STATE_FULLY_INSTALLED)
    );
    let acf = std::fs::read_to_string(&outcome.appmanifest).unwrap();
    for expected in [
        "\"installdir\"\t\t\"Portal 2\"",
        "\"buildid\"\t\t\"7777\"",
        "\"LastOwner\"\t\t\"76561197960287930\"",
        "\"621\"",
        "\"manifest\"\t\t\"1001\"",
        "\"625\"",
        "\"dlcappid\"\t\t\"650\"",
    ] {
        assert!(acf.contains(expected), "{expected} missing from\n{acf}");
    }
    if cfg!(target_os = "linux") {
        assert!(acf.contains("platform_override_source"), "{acf}");
    }

    // Hydra's own record of what's on disk
    let state = InstallState::load(&library.request(false).state_dir);
    assert_eq!(
        state.installed,
        BTreeMap::from([(BASE, 1001), (DLC_DEPOT, 2001)])
    );
}

#[test]
fn an_update_downloads_only_what_changed_and_removes_dropped_files() {
    let library = Library::new("update");
    let cdn = Arc::new(FakeCdn::default());
    let v1 = cdn.manifest(BASE, &base_files());
    cdn.keep(BASE, 1001, &v1);
    run(
        &library,
        &cdn,
        1,
        vec![plan(BASE, 1001, v1, None)],
        false,
        &Cancel::new(),
    )
    .0
    .unwrap();

    // v2: the exe's last chunk changes, the map goes, a new file comes
    let mut exe = content(1, 3 * CHUNK + 100);
    exe[3 * CHUNK + 5] ^= 0xff;
    let v2_files = vec![
        file("portal2.exe", exe.clone()),
        file("bin\\engine.dll", content(2, 2 * CHUNK)),
        file("portal2\\cfg\\empty.cfg", Vec::new()),
        file("readme.txt", b"thinking with portals".to_vec()),
        file("portal2\\maps\\sp_a1_intro2.bsp", content(4, 2 * CHUNK)),
    ];
    let v2 = cdn.manifest(BASE, &v2_files);
    cdn.reset_counts();
    let (result, _) = run(
        &library,
        &cdn,
        2,
        vec![plan(BASE, 1002, v2.clone(), None)],
        false,
        &Cancel::new(),
    );
    let outcome = result.unwrap();

    let exe_last = ChunkId(Sha1Hash::compute(&exe[3 * CHUNK..]).0);
    let new_map: HashSet<ChunkId> = content(4, 2 * CHUNK)
        .chunks(CHUNK)
        .map(|c| ChunkId(Sha1Hash::compute(c).0))
        .collect();
    let mut expected = new_map;
    expected.insert(exe_last);
    assert_eq!(
        cdn.fetched(),
        expected,
        "only the new chunks come from the CDN"
    );

    for f in &v2_files {
        assert_eq!(
            library.read(&f.name.replace('\\', "/")),
            f.data,
            "{}",
            f.name
        );
    }
    assert!(
        !library
            .game()
            .join("portal2/maps/sp_a1_intro1.bsp")
            .exists()
    );
    assert_eq!(outcome.build_id, 2);
    let state = InstallState::load(&library.request(false).state_dir);
    assert_eq!(state.installed, BTreeMap::from([(BASE, 1002)]));
}

#[test]
fn a_cancelled_install_leaves_no_record_and_the_next_run_finishes_it() {
    let library = Library::new("cancel");
    let cdn = Arc::new(FakeCdn::default());
    let many: Vec<FakeFile> = (0..24u8)
        .map(|i| {
            file(
                Box::leak(format!("data\\file{i:02}.bin").into_boxed_str()),
                content(i, CHUNK),
            )
        })
        .collect();
    let manifest = cdn.manifest(BASE, &many);
    let cancel = Cancel::new();
    *cdn.cancel_at.lock().unwrap() = Some((12, cancel.clone()));

    let (result, progress) = run(
        &library,
        &cdn,
        3,
        vec![plan(BASE, 1001, manifest.clone(), None)],
        false,
        &cancel,
    );
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    assert_eq!(progress.stage, Stage::Downloading);
    assert!(progress.bytes_done < progress.bytes_total);
    // neither Hydra nor Steam may think the game is installed
    assert!(
        InstallState::load(&library.request(false).state_dir)
            .installed
            .is_empty()
    );
    assert!(!appmanifest::path(&library.root, APP).exists());

    *cdn.cancel_at.lock().unwrap() = None;
    cdn.reset_counts();
    let (result, progress) = run(
        &library,
        &cdn,
        3,
        vec![plan(BASE, 1001, manifest, None)],
        false,
        &Cancel::new(),
    );
    result.unwrap();
    for f in &many {
        assert_eq!(
            library.read(&f.name.replace('\\', "/")),
            f.data,
            "{}",
            f.name
        );
    }
    // files finished before the cancel are checked and kept, not fetched again
    assert!(
        cdn.fetched().len() < many.len(),
        "fetched {} again",
        cdn.fetched().len()
    );
    assert_eq!(progress.bytes_done, progress.bytes_total);
    assert_eq!(progress.files_done, many.len() as u64);
}

#[test]
fn a_repair_replaces_damaged_and_missing_files() {
    let library = Library::new("repair");
    let cdn = Arc::new(FakeCdn::default());
    let manifest = cdn.manifest(BASE, &base_files());
    run(
        &library,
        &cdn,
        1,
        vec![plan(BASE, 1001, manifest.clone(), None)],
        false,
        &Cancel::new(),
    )
    .0
    .unwrap();

    let mut damaged = library.read("portal2.exe");
    damaged[10] ^= 0xff;
    std::fs::write(library.game().join("portal2.exe"), damaged).unwrap();
    std::fs::remove_file(library.game().join("bin/engine.dll")).unwrap();
    cdn.reset_counts();

    run(
        &library,
        &cdn,
        1,
        vec![plan(BASE, 1001, manifest, None)],
        true,
        &Cancel::new(),
    )
    .0
    .unwrap();
    for f in base_files() {
        assert_eq!(
            library.read(&f.name.replace('\\', "/")),
            f.data,
            "{}",
            f.name
        );
    }
    // the intact map and readme weren't downloaded again
    let map_chunk = ChunkId(Sha1Hash::compute(&content(3, 5 * CHUNK + 7)[..CHUNK]).0);
    assert!(!cdn.fetched().contains(&map_chunk));
}

#[test]
fn a_flaky_cdn_is_retried() {
    let library = Library::new("flaky");
    let cdn = Arc::new(FakeCdn::default());
    let manifest = cdn.manifest(BASE, &base_files());
    cdn.fail_first.store(2, Ordering::SeqCst);
    run(
        &library,
        &cdn,
        1,
        vec![plan(BASE, 1001, manifest, None)],
        false,
        &Cancel::new(),
    )
    .0
    .unwrap();
    assert_eq!(library.read("portal2.exe"), content(1, 3 * CHUNK + 100));
}

#[test]
fn steam_installs_are_checked_not_overwritten() {
    // a game Steam already installed: Hydra has no record, so it checks the
    // files and downloads nothing that matches
    let library = Library::new("adopt");
    let cdn = Arc::new(FakeCdn::default());
    let manifest = cdn.manifest(BASE, &base_files());
    for f in base_files() {
        let path = library.game().join(f.name.replace('\\', "/"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &f.data).unwrap();
    }
    let (result, progress) = run(
        &library,
        &cdn,
        1,
        vec![plan(BASE, 1001, manifest, None)],
        false,
        &Cancel::new(),
    );
    result.unwrap();
    assert!(cdn.fetched().is_empty(), "fetched {:?}", cdn.fetched());
    assert_eq!(progress.bytes_done, progress.bytes_total);
}

#[test]
fn an_install_too_big_for_the_drive_stops_before_writing() {
    let library = Library::new("full");
    let cdn = Arc::new(FakeCdn::default());
    let manifest = cdn.manifest(BASE, &base_files());
    let total: u64 = manifest.files.iter().map(|f| f.size).sum();
    *cdn.free_space.lock().unwrap() = Some(total - 1);
    let (result, _) = run(
        &library,
        &cdn,
        1,
        vec![plan(BASE, 1001, manifest.clone(), None)],
        false,
        &Cancel::new(),
    );
    match result {
        Err(Error::DiskFull { needed, free }) => assert_eq!((needed, free), (total, total - 1)),
        other => panic!("expected DiskFull, got {other:?}"),
    }
    assert_eq!(cdn.fetches.load(Ordering::SeqCst), 0);

    // files already on disk count: with them in place, the room is enough
    *cdn.free_space.lock().unwrap() = None;
    run(
        &library,
        &cdn,
        1,
        vec![plan(BASE, 1001, manifest.clone(), None)],
        false,
        &Cancel::new(),
    )
    .0
    .unwrap();
    *cdn.free_space.lock().unwrap() = Some(0);
    run(
        &library,
        &cdn,
        1,
        vec![plan(BASE, 1001, manifest, None)],
        true,
        &Cancel::new(),
    )
    .0
    .unwrap();
}

#[test]
fn an_update_skips_a_depot_already_at_its_manifest() {
    let library = Library::new("unchanged");
    let cdn = Arc::new(FakeCdn::default());
    let manifest = cdn.manifest(BASE, &base_files());
    run(
        &library,
        &cdn,
        1,
        vec![plan(BASE, 1001, manifest.clone(), None)],
        false,
        &Cancel::new(),
    )
    .0
    .unwrap();
    cdn.reset_counts();
    let exe = library.game().join("portal2.exe");
    let written = std::fs::metadata(&exe).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    // a new build that left this depot's manifest as it was
    let (result, progress) = run(
        &library,
        &cdn,
        2,
        vec![plan(BASE, 1001, manifest, None)],
        false,
        &Cancel::new(),
    );
    assert_eq!(result.unwrap().build_id, 2);
    assert_eq!(cdn.fetches.load(Ordering::SeqCst), 0);
    assert_eq!(progress.bytes_done, progress.bytes_total);
    assert_eq!(library.read("portal2.exe"), content(1, 3 * CHUNK + 100));
    // not even rewritten from its own chunks
    assert_eq!(
        std::fs::metadata(&exe).unwrap().modified().unwrap(),
        written
    );
}

#[test]
fn a_game_removed_outside_hydra_installs_again_in_full() {
    let library = Library::new("removed");
    let cdn = Arc::new(FakeCdn::default());
    let manifest = cdn.manifest(BASE, &base_files());
    let install = |library: &Library| {
        run(
            library,
            &cdn,
            1,
            vec![plan(BASE, 1001, manifest.clone(), None)],
            false,
            &Cancel::new(),
        )
        .0
        .unwrap()
    };
    install(&library);
    // the Steam client uninstalls it; Hydra's record stays
    std::fs::remove_dir_all(library.game()).unwrap();
    std::fs::remove_file(appmanifest::path(&library.root, APP)).unwrap();

    install(&library);
    assert_eq!(library.read("portal2.exe"), content(1, 3 * CHUNK + 100));
    assert_eq!(library.read("readme.txt"), b"thinking with portals");
}
