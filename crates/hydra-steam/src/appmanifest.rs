//! `steamapps/appmanifest_<id>.acf`, the file that makes the Steam client
//! treat a folder in `steamapps/common` as an installed game: written with
//! the fields Steam itself writes for a finished install (`StateFlags` 4,
//! the build, the installed depots and their manifests), so Steam neither
//! downloads the game again nor shows it as needing an update.
//!
//! A Windows game installed on Linux also gets the Proton platform override
//! Steam writes for it.

use std::io::Write as _;
use std::path::{Path, PathBuf};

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

impl AppManifest {
    /// The file's text, in Steam's layout (tabs, keys in Steam's order).
    pub fn to_vdf(&self) -> String {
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
        w.field("LastPlayed", 0);
        w.field("SizeOnDisk", self.size_on_disk);
        w.field("StagingSize", 0);
        w.field("buildid", self.build_id);
        if let Some(owner) = self.last_owner {
            w.field("LastOwner", owner);
        }
        w.field("DownloadType", 1);
        w.field("UpdateResult", 0);
        w.field("BytesToDownload", 0);
        w.field("BytesDownloaded", 0);
        w.field("BytesToStage", 0);
        w.field("BytesStaged", 0);
        w.field("TargetBuildID", 0);
        w.field("AutoUpdateBehavior", 0);
        w.field("AllowOtherDownloadsWhileRunning", 0);
        w.field("ScheduledAutoUpdate", 0);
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
        w.open("UserConfig");
        w.field("language", &self.language);
        if self.branch != "public" {
            w.field("BetaKey", &self.branch);
        }
        if let Some(source) = self.platform_override {
            w.field("platform_override_dest", "linux");
            w.field("platform_override_source", source.steam_name());
        }
        w.close();
        w.open("MountedConfig");
        w.field("language", &self.language);
        if self.branch != "public" {
            w.field("BetaKey", &self.branch);
        }
        if let Some(source) = self.platform_override {
            w.field("platform_override_dest", "linux");
            w.field("platform_override_source", source.steam_name());
        }
        w.close();
        w.close();
        w.out
    }

    /// Writes the manifest into `library`'s `steamapps`, replacing it in one
    /// step (a temporary file, then a rename) so Steam never reads half of it.
    pub fn write(&self, library: &Path) -> std::io::Result<PathBuf> {
        let target = path(library, self.app_id);
        let directory = target.parent().expect("steamapps");
        std::fs::create_dir_all(directory)?;
        let temporary = directory.join(format!(".{}.hydra-tmp", file_name(self.app_id)));
        {
            let mut file = std::fs::File::create(&temporary)?;
            file.write_all(self.to_vdf().as_bytes())?;
            file.sync_all()?;
        }
        std::fs::rename(&temporary, &target)?;
        Ok(target)
    }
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

/// The branch an installed game is on: the `BetaKey` the Steam client (or
/// Hydra) wrote under `UserConfig` (else `MountedConfig`), lowercase;
/// `public` when there is none or no manifest.
pub fn read_branch(library: &Path, app_id: u32) -> String {
    use steamroom::types::key_value::KvValue;
    let beta_key = || -> Option<String> {
        let text = std::fs::read_to_string(path(library, app_id)).ok()?;
        let kv = steamroom::types::key_value::parse_text_kv(&text).ok()?;
        let KvValue::Children(sections) = &kv.value else {
            return None;
        };
        ["UserConfig", "MountedConfig"].iter().find_map(|section| {
            let (_, config) = sections
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(section))?;
            let KvValue::Children(fields) = &config.value else {
                return None;
            };
            fields
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("BetaKey"))
                .and_then(|(_, value)| value.as_str())
                .map(|key| key.trim().to_ascii_lowercase())
                .filter(|key| !key.is_empty())
        })
    };
    beta_key().unwrap_or_else(|| "public".to_string())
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
        std::fs::remove_dir_all(&library).ok();
    }
}
