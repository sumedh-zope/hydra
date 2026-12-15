//! `steamapps/appmanifest_<id>.acf`, the file that makes the Steam client
//! treat a folder in `steamapps/common` as an installed game. Hydra writes
//! only what it knows and Steam needs from it: the app, its folder, "fully
//! installed" (`StateFlags` 4), the build, the installed depots and their
//! manifests, the language and branch, so Steam neither downloads the game
//! again nor shows it as needing an update. Everything else in the file is
//! Steam's: kept as Steam wrote it when the file is replaced, and filled in
//! by Steam itself (it tolerates missing keys and rewrites the file in its
//! own layout when it next touches the game).
//!
//! A Windows game installed on Linux also gets the Proton platform override
//! Steam writes for it.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use steamroom::types::key_value::{KeyValue, KvValue};

use crate::app_info::Os;

/// The `StateFlags` bits Steam sets while it downloads, updates or
/// validates an app.
pub const STEAM_UPDATING: u32 = 256 | 512 | 1024;

/// Steam's "fully installed" state.
pub const STATE_FULLY_INSTALLED: u32 = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledDepot {
    pub depot: u32,
    pub manifest: u64,
    pub size: u64,
    /// The DLC app the depot belongs to, if any.
    pub dlc_app_id: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppManifest {
    pub app_id: u32,
    pub name: String,
    pub install_dir: String,
    pub build_id: u64,
    pub size_on_disk: u64,
    /// The SteamID64 of the account that owns the install.
    pub last_owner: Option<u64>,
    /// Unix seconds.
    pub last_updated: u64,
    pub language: String,
    pub branch: String,
    pub depots: Vec<InstalledDepot>,
    /// Set for a Windows build installed on Linux (Proton).
    pub platform_override: Option<Os>,
}

/// The manifest's file name.
pub fn file_name(app_id: u32) -> String {
    format!("appmanifest_{app_id}.acf")
}

/// `<library>/steamapps/appmanifest_<id>.acf`
pub fn path(library: &Path, app_id: u32) -> PathBuf {
    library.join("steamapps").join(file_name(app_id))
}

/// Escapes a value the way Steam's KeyValues writer does.
fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

struct Writer {
    out: String,
    depth: usize,
}

impl Writer {
    fn indent(&mut self) {
        for _ in 0..self.depth {
            self.out.push('\t');
        }
    }

    fn field(&mut self, key: &str, value: impl std::fmt::Display) {
        self.indent();
        let value = escape(&value.to_string());
        self.out.push_str(&format!("\"{key}\"\t\t\"{value}\"\n"));
    }

    fn open(&mut self, key: &str) {
        self.indent();
        self.out.push_str(&format!("\"{key}\"\n"));
        self.indent();
        self.out.push_str("{\n");
        self.depth += 1;
    }

    fn close(&mut self) {
        self.depth -= 1;
        self.indent();
        self.out.push_str("}\n");
    }
}

/// The top-level fields Hydra writes itself.
const OWN_FIELDS: [&str; 9] = [
    "appid",
    "universe",
    "name",
    "StateFlags",
    "installdir",
    "LastUpdated",
    "SizeOnDisk",
    "buildid",
    "LastOwner",
];

/// The Steam client's fields about a download or update in progress: left
/// out (the install is finished), so Steam sees no download half done.
const PROGRESS_FIELDS: [&str; 9] = [
    "StagingSize",
    "UpdateResult",
    "BytesToDownload",
    "BytesDownloaded",
    "BytesToStage",
    "BytesStaged",
    "TargetBuildID",
    "FullValidateAfterNextUpdate",
    "StagingFolder",
];

/// The Steam client's sections an update keeps whole (the redistributables
/// it installs from other apps).
const KEPT_SECTIONS: [&str; 1] = ["SharedDepots"];

/// The config keys Hydra writes itself; the rest of an old `UserConfig` or
/// `MountedConfig` (`DisabledDLC`, `optionaldlc`, ...) stays.
const OWN_CONFIG: [&str; 4] = [
    "language",
    "BetaKey",
    "platform_override_dest",
    "platform_override_source",
];

/// A child of a KeyValues section, case ignored.
fn child<'a>(kv: &'a KeyValue, key: &str) -> Option<&'a KeyValue> {
    match &kv.value {
        KvValue::Children(children) => children
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, child)| child),
        _ => None,
    }
}

fn scalar(kv: &KeyValue) -> Option<String> {
    match &kv.value {
        KvValue::String(s) => Some(s.clone()),
        KvValue::Int32(n) | KvValue::Color(n) | KvValue::Pointer(n) => Some(n.to_string()),
        KvValue::UInt64(n) => Some(n.to_string()),
        KvValue::Int64(n) => Some(n.to_string()),
        KvValue::Float32(n) => Some(n.to_string()),
        KvValue::Children(_) => None,
    }
}

impl Writer {
    /// A whole subtree, as it was read.
    fn tree(&mut self, kv: &KeyValue) {
        match &kv.value {
            KvValue::Children(children) => {
                self.open(&kv.key);
                for child in children.values() {
                    self.tree(child);
                }
                self.close();
            }
            _ => {
                if let Some(value) = scalar(kv) {
                    self.field(&kv.key, value);
                }
            }
        }
    }
}

/// An existing manifest's `AppState` tree.
fn read_tree(library: &Path, app_id: u32) -> Option<KeyValue> {
    let text = std::fs::read_to_string(path(library, app_id)).ok()?;
    steamroom::types::key_value::parse_text_kv(&text).ok()
}

impl AppManifest {
    /// The file's text, in Steam's layout (tabs, keys in Steam's order).
    pub fn to_vdf(&self) -> String {
        self.to_vdf_over(None)
    }

    /// [`AppManifest::to_vdf`] replacing `old` (the manifest there now):
    /// the Steam client's own fields in it (`LastPlayed`, the auto-update
    /// settings, ... but not [`PROGRESS_FIELDS`]), [`KEPT_SECTIONS`] and
    /// the other config keys carry over.
    pub fn to_vdf_over(&self, old: Option<&KeyValue>) -> String {
        let mut w = Writer {
            out: String::new(),
            depth: 0,
        };
        w.open("AppState");
        w.field("appid", self.app_id);
        w.field("universe", 1);
        w.field("name", &self.name);
        w.field("StateFlags", STATE_FULLY_INSTALLED);
        w.field("installdir", &self.install_dir);
        w.field("LastUpdated", self.last_updated);
        w.field("SizeOnDisk", self.size_on_disk);
        w.field("buildid", self.build_id);
        if let Some(owner) = self.last_owner {
            w.field("LastOwner", owner);
        }
        // the Steam client's own fields, as it last wrote them (its download
        // counters, the user's settings); Steam fills in any it misses
        if let Some(KvValue::Children(fields)) = old.map(|old| &old.value) {
            for field in fields.values() {
                let own = OWN_FIELDS.iter().any(|own| own.eq_ignore_ascii_case(&field.key))
                    // the owner Steam knew, when Hydra doesn't know it
                    && !(self.last_owner.is_none() && field.key.eq_ignore_ascii_case("LastOwner"));
                let section = matches!(field.value, KvValue::Children(_));
                let progress = PROGRESS_FIELDS
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&field.key));
                if !own && !section && !progress {
                    w.tree(field);
                }
            }
        }
        w.open("InstalledDepots");
        for depot in &self.depots {
            w.open(&depot.depot.to_string());
            w.field("manifest", depot.manifest);
            w.field("size", depot.size);
            if let Some(dlc) = depot.dlc_app_id {
                w.field("dlcappid", dlc);
            }
            w.close();
        }
        w.close();
        for section in KEPT_SECTIONS {
            if let Some(tree) = old.and_then(|old| child(old, section)) {
                w.tree(tree);
            }
        }
        for section in ["UserConfig", "MountedConfig"] {
            w.open(section);
            w.field("language", &self.language);
            if self.branch != "public" {
                w.field("BetaKey", &self.branch);
            }
            if let Some(source) = self.platform_override {
                w.field("platform_override_dest", "linux");
                w.field("platform_override_source", source.steam_name());
            }
            if let Some(KvValue::Children(fields)) =
                old.and_then(|old| child(old, section)).map(|s| &s.value)
            {
                for field in fields.values() {
                    if !OWN_CONFIG
                        .iter()
                        .any(|own| own.eq_ignore_ascii_case(&field.key))
                    {
                        w.tree(field);
                    }
                }
            }
            w.close();
        }
        w.close();
        w.out
    }

    /// Writes the manifest into `library`'s `steamapps`, replacing it in one
    /// step (a temporary file, then a rename) so Steam never reads half of it.
    /// The Steam client's own settings in the manifest it replaces carry
    /// over ([`AppManifest::to_vdf_over`]).
    pub fn write(&self, library: &Path) -> std::io::Result<PathBuf> {
        let target = path(library, self.app_id);
        let directory = target.parent().expect("steamapps");
        std::fs::create_dir_all(directory)?;
        let old = read_tree(library, self.app_id);
        let temporary = directory.join(format!(".{}.hydra-tmp", file_name(self.app_id)));
        {
            let mut file = std::fs::File::create(&temporary)?;
            file.write_all(self.to_vdf_over(old.as_ref()).as_bytes())?;
            file.sync_all()?;
        }
        std::fs::rename(&temporary, &target)?;
        Ok(target)
    }
}

/// The depots an existing manifest lists under `InstalledDepots`, with
/// their manifest ids.
pub fn installed_manifests(library: &Path, app_id: u32) -> BTreeMap<u32, u64> {
    let Some(tree) = read_tree(library, app_id) else {
        return BTreeMap::new();
    };
    let Some(KvValue::Children(depots)) = child(&tree, "InstalledDepots").map(|d| &d.value) else {
        return BTreeMap::new();
    };
    depots
        .iter()
        .filter_map(|(id, depot)| {
            let manifest = child(depot, "manifest").and_then(scalar)?;
            Some((id.parse().ok()?, manifest.trim().parse().ok()?))
        })
        .collect()
}

/// A top-level field of an existing manifest (`installdir`, `buildid`, ...),
/// case ignored.
pub fn read_field(library: &Path, app_id: u32, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path(library, app_id)).ok()?;
    let kv = steamroom::types::key_value::parse_text_kv(&text).ok()?;
    let steamroom::types::key_value::KvValue::Children(children) = &kv.value else {
        return None;
    };
    children
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .and_then(|(_, child)| child.as_str())
        .map(str::to_string)
}

/// A key of an installed game's config: under `UserConfig`, else
/// `MountedConfig` (case ignored), when it has a value.
pub fn read_config(library: &Path, app_id: u32, key: &str) -> Option<String> {
    let tree = read_tree(library, app_id)?;
    ["UserConfig", "MountedConfig"].iter().find_map(|section| {
        child(child(&tree, section)?, key)
            .and_then(scalar)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

/// The branch an installed game is on: the `BetaKey` the Steam client (or
/// Hydra) wrote, lowercase; `public` when there is none or no manifest.
pub fn read_branch(library: &Path, app_id: u32) -> String {
    read_config(library, app_id, "BetaKey")
        .map(|key| key.to_ascii_lowercase())
        .unwrap_or_else(|| "public".to_string())
}

/// The language an installed game is in (Steam's name: "english",
/// "german", ...), when its manifest says.
pub fn read_language(library: &Path, app_id: u32) -> Option<String> {
    read_config(library, app_id, "language").map(|l| l.to_ascii_lowercase())
}

/// The depot ids under an existing manifest's `InstalledDepots`.
pub fn installed_depots(library: &Path, app_id: u32) -> Vec<u32> {
    let Ok(text) = std::fs::read_to_string(path(library, app_id)) else {
        return Vec::new();
    };
    let Ok(kv) = steamroom::types::key_value::parse_text_kv(&text) else {
        return Vec::new();
    };
    let steamroom::types::key_value::KvValue::Children(children) = &kv.value else {
        return Vec::new();
    };
    children
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("InstalledDepots"))
        .and_then(|(_, depots)| match &depots.value {
            steamroom::types::key_value::KvValue::Children(depots) => {
                Some(depots.keys().filter_map(|id| id.parse().ok()).collect())
            }
            _ => None,
        })
        .unwrap_or_default()
}

/// The `StateFlags` of an existing manifest, if there is one.
pub fn read_state_flags(library: &Path, app_id: u32) -> Option<u32> {
    let text = std::fs::read_to_string(path(library, app_id)).ok()?;
    text.lines().find_map(|line| {
        let mut parts = line.split('"').filter(|p| !p.trim().is_empty());
        let key = parts.next()?;
        let value = parts.next()?;
        key.eq_ignore_ascii_case("StateFlags")
            .then(|| value.parse().ok())
            .flatten()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use steamroom::types::key_value::parse_text_kv;

    fn manifest() -> AppManifest {
        AppManifest {
            app_id: 620,
            name: "Portal \"2\"".into(),
            install_dir: "Portal 2".into(),
            build_id: 12345,
            size_on_disk: 1900,
            last_owner: Some(76561197960287930),
            last_updated: 1_700_000_000,
            language: "english".into(),
            branch: "public".into(),
            depots: vec![
                InstalledDepot {
                    depot: 621,
                    manifest: 1111,
                    size: 900,
                    dlc_app_id: None,
                },
                InstalledDepot {
                    depot: 626,
                    manifest: 6666,
                    size: 1000,
                    dlc_app_id: Some(999),
                },
            ],
            platform_override: None,
        }
    }

    #[test]
    fn writes_a_finished_install_steam_can_read() {
        let text = manifest().to_vdf();
        let kv = parse_text_kv(&text).expect("the manifest parses as KeyValues");
        let field = |key: &str| kv.get(key).and_then(|v| v.as_str()).map(str::to_string);
        assert_eq!(field("appid").as_deref(), Some("620"));
        assert_eq!(field("StateFlags").as_deref(), Some("4"));
        assert_eq!(field("buildid").as_deref(), Some("12345"));
        assert_eq!(field("name").as_deref(), Some("Portal \"2\""));
        let depots = kv.get("InstalledDepots").expect("installed depots");
        let dlc = depots.get("626").expect("the DLC depot");
        assert_eq!(dlc.get("manifest").and_then(|v| v.as_str()), Some("6666"));
        assert_eq!(dlc.get("dlcappid").and_then(|v| v.as_str()), Some("999"));
        assert!(!text.contains("platform_override"));
        assert!(!text.contains("BetaKey"));
        // nothing of Steam's own made up
        for steams in [
            "BytesToDownload",
            "TargetBuildID",
            "AutoUpdateBehavior",
            "LastPlayed",
        ] {
            assert!(!text.contains(steams), "{steams}");
        }
    }

    #[test]
    fn a_windows_build_on_linux_gets_the_proton_override() {
        let mut manifest = manifest();
        manifest.platform_override = Some(Os::Windows);
        manifest.branch = "beta".into();
        let text = manifest.to_vdf();
        assert!(text.contains("\"platform_override_source\"\t\t\"windows\""));
        assert!(text.contains("\"platform_override_dest\"\t\t\"linux\""));
        assert!(text.contains("\"BetaKey\"\t\t\"beta\""));
    }

    #[test]
    fn writes_and_reads_back_the_state() {
        let library = std::env::temp_dir().join(format!("hydra-steam-acf-{}", std::process::id()));
        let written = manifest().write(&library).expect("written");
        assert_eq!(
            written,
            library.join("steamapps").join("appmanifest_620.acf")
        );
        assert_eq!(read_state_flags(&library, 620), Some(STATE_FULLY_INSTALLED));
        assert_eq!(read_state_flags(&library, 621), None);
        std::fs::remove_dir_all(&library).ok();
    }

    #[test]
    fn reads_the_branch_back() {
        let library =
            std::env::temp_dir().join(format!("hydra-steam-acf-branch-{}", std::process::id()));
        assert_eq!(read_branch(&library, 620), "public", "no manifest");
        manifest().write(&library).unwrap();
        assert_eq!(read_branch(&library, 620), "public", "no BetaKey");
        let mut beta = manifest();
        beta.branch = "beta".into();
        beta.write(&library).unwrap();
        assert_eq!(read_branch(&library, 620), "beta");

        // the Steam client's own manifest: only MountedConfig has it
        let steam = "\"AppState\"\n{\n\t\"appid\"\t\t\"620\"\n\t\"UserConfig\"\n\t{\n\t\t\"language\"\t\t\"english\"\n\t}\n\t\"MountedConfig\"\n\t{\n\t\t\"BetaKey\"\t\t\"Prerelease\"\n\t}\n}\n";
        std::fs::write(path(&library, 620), steam).unwrap();
        assert_eq!(read_branch(&library, 620), "prerelease");
        assert_eq!(read_language(&library, 620).as_deref(), Some("english"));
        std::fs::remove_dir_all(&library).ok();
    }

    #[test]
    fn an_update_keeps_the_steam_clients_own_settings() {
        let library =
            std::env::temp_dir().join(format!("hydra-steam-acf-keep-{}", std::process::id()));
        std::fs::create_dir_all(library.join("steamapps")).unwrap();
        let steam = "\"AppState\"\n{\n\t\"appid\"\t\t\"620\"\n\t\"LastPlayed\"\t\t\"1699999999\"\n\t\"LastOwner\"\t\t\"1\"\n\t\"AutoUpdateBehavior\"\t\t\"1\"\n\t\"AllowOtherDownloadsWhileRunning\"\t\t\"2\"\n\t\"BytesToDownload\"\t\t\"500\"\n\t\"TargetBuildID\"\t\t\"9\"\n\t\"SomeNewSteamField\"\t\t\"x\"\n\t\"InstalledDepots\"\n\t{\n\t\t\"621\"\n\t\t{\n\t\t\t\"manifest\"\t\t\"1\"\n\t\t}\n\t}\n\t\"SharedDepots\"\n\t{\n\t\t\"228988\"\t\t\"228980\"\n\t}\n\t\"UserConfig\"\n\t{\n\t\t\"language\"\t\t\"german\"\n\t\t\"DisabledDLC\"\t\t\"999\"\n\t}\n\t\"MountedConfig\"\n\t{\n\t\t\"language\"\t\t\"german\"\n\t\t\"BetaKey\"\t\t\"old\"\n\t}\n}\n";
        std::fs::write(path(&library, 620), steam).unwrap();
        assert_eq!(
            installed_manifests(&library, 620),
            BTreeMap::from([(621, 1)])
        );
        manifest().write(&library).unwrap();
        let kv = read_tree(&library, 620).unwrap();
        let field = |key: &str| child(&kv, key).and_then(scalar);
        assert_eq!(field("LastPlayed").as_deref(), Some("1699999999"));
        assert_eq!(field("AutoUpdateBehavior").as_deref(), Some("1"));
        assert_eq!(
            field("AllowOtherDownloadsWhileRunning").as_deref(),
            Some("2")
        );
        assert_eq!(field("LastOwner").as_deref(), Some("76561197960287930"));
        assert_eq!(field("SomeNewSteamField").as_deref(), Some("x"));
        assert!(field("BytesToDownload").is_none(), "no download half done");
        assert!(field("TargetBuildID").is_none());
        assert_eq!(field("appid").as_deref(), Some("620"), "once");
        let text = std::fs::read_to_string(path(&library, 620)).unwrap();
        assert_eq!(text.matches("\"LastOwner\"").count(), 1);
        let shared = child(&kv, "SharedDepots").unwrap();
        assert_eq!(
            child(shared, "228988").and_then(scalar).as_deref(),
            Some("228980")
        );
        let user = child(&kv, "UserConfig").unwrap();
        assert_eq!(
            child(user, "DisabledDLC").and_then(scalar).as_deref(),
            Some("999")
        );
        assert_eq!(
            child(user, "language").and_then(scalar).as_deref(),
            Some("english")
        );
        let mounted = child(&kv, "MountedConfig").unwrap();
        assert!(
            child(mounted, "BetaKey").is_none(),
            "Hydra's branch replaces Steam's"
        );
        assert_eq!(
            installed_manifests(&library, 620),
            BTreeMap::from([(621, 1111), (626, 6666)])
        );
        std::fs::remove_dir_all(&library).ok();
    }
}
