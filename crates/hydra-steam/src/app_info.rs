//! A game's product info (Steam's PICS `appinfo`): its name, install folder,
//! branches and depots, and which depots an install takes.
//!
//! The depot rules follow the Steam client and DepotDownloader:
//! - a depot is installed when it has a manifest on the branch and matches
//!   the platform (`oslist`), the architecture (`osarch`) and the language;
//! - low-violence depots are left out;
//! - a DLC's depot only when the account owns the DLC;
//! - shared depots (`sharedinstall`, `depotfromapp`: the Steamworks
//!   redistributables) are left to the Steam client, which installs them on
//!   the game's first launch.

use std::collections::{BTreeMap, HashMap, HashSet};

use steamroom::types::key_value::{KeyValue, KvValue};

/// The operating system whose depots are installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Windows,
    Linux,
    MacOs,
}

impl Os {
    /// Steam's `oslist` name.
    pub fn steam_name(self) -> &'static str {
        match self {
            Os::Windows => "windows",
            Os::Linux => "linux",
            Os::MacOs => "macos",
        }
    }

    fn host() -> Self {
        if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::MacOs
        } else {
            Os::Linux
        }
    }
}

/// What an install is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub os: Os,
    /// "64" or "32", Steam's `osarch`.
    pub arch: &'static str,
    /// Steam's language name ("english", "brazilian", ...).
    pub language: String,
    pub branch: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Branch {
    pub build_id: Option<u64>,
    pub password_required: bool,
    /// What the developer calls it ("Public beta"), when they say.
    pub description: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Depot {
    pub id: u32,
    /// Branch name to manifest id.
    pub manifests: BTreeMap<String, u64>,
    pub max_size: Option<u64>,
    pub oslist: Vec<String>,
    pub osarch: Option<String>,
    pub language: Option<String>,
    pub low_violence: bool,
    pub dlc_app_id: Option<u32>,
    pub shared: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppDetails {
    pub app_id: u32,
    pub name: String,
    pub install_dir: String,
    /// The app's own `oslist` (empty when Steam lists none).
    pub oslist: Vec<String>,
    pub branches: BTreeMap<String, Branch>,
    pub depots: Vec<Depot>,
}

/// A depot to install and its manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selected {
    pub depot: u32,
    pub manifest: u64,
    /// The branch has no manifest of its own for this depot: the manifest
    /// is the public one (as Steam and DepotDownloader fall back).
    pub from_public: bool,
}

fn child<'a>(kv: &'a KeyValue, key: &str) -> Option<&'a KeyValue> {
    kv.get(key)
}

/// A value as text: Steam writes numbers as strings in text KeyValues and as
/// integers in binary ones.
fn text(kv: &KeyValue) -> Option<String> {
    match &kv.value {
        KvValue::String(s) => Some(s.clone()),
        KvValue::Int32(n) => Some(n.to_string()),
        KvValue::UInt64(n) => Some(n.to_string()),
        KvValue::Int64(n) => Some(n.to_string()),
        _ => None,
    }
}

fn text_at(kv: &KeyValue, key: &str) -> Option<String> {
    child(kv, key).and_then(text).filter(|s| !s.is_empty())
}

fn number_at<T: std::str::FromStr>(kv: &KeyValue, key: &str) -> Option<T> {
    text_at(kv, key)?.trim().parse().ok()
}

fn flag_at(kv: &KeyValue, key: &str) -> bool {
    text_at(kv, key).is_some_and(|v| v == "1")
}

fn children(kv: &KeyValue) -> impl Iterator<Item = (&String, &KeyValue)> {
    match &kv.value {
        KvValue::Children(map) => Some(map.iter()),
        _ => None,
    }
    .into_iter()
    .flatten()
}

fn list_at(kv: &KeyValue, key: &str) -> Vec<String> {
    text_at(kv, key)
        .map(|list| {
            list.split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// The manifest id on one branch: `"public" { "gid" "123" }`, or the older
/// `"public" "123"`.
fn manifest_id(branch: &KeyValue) -> Option<u64> {
    match &branch.value {
        KvValue::Children(_) => number_at(branch, "gid"),
        _ => text(branch)?.trim().parse().ok(),
    }
}

impl AppDetails {
    /// Reads PICS app info. `root` is the tree under the `appinfo` key (or
    /// the `appinfo` node itself).
    pub fn parse(app_id: u32, root: &KeyValue) -> Self {
        let root = child(root, "appinfo").unwrap_or(root);
        let common = child(root, "common");
        let config = child(root, "config");
        let mut details = AppDetails {
            app_id,
            name: common.and_then(|c| text_at(c, "name")).unwrap_or_default(),
            install_dir: config
                .and_then(|c| text_at(c, "installdir"))
                .unwrap_or_default(),
            oslist: common.map(|c| list_at(c, "oslist")).unwrap_or_default(),
            ..Default::default()
        };
        let Some(depots) = child(root, "depots") else {
            return details;
        };
        if let Some(branches) = child(depots, "branches") {
            for (name, branch) in children(branches) {
                details.branches.insert(
                    name.to_ascii_lowercase(),
                    Branch {
                        build_id: number_at(branch, "buildid"),
                        password_required: flag_at(branch, "pwdrequired"),
                        description: text_at(branch, "description").filter(|d| !d.is_empty()),
                    },
                );
            }
        }
        for (key, depot) in children(depots) {
            let Ok(id) = key.parse::<u32>() else {
                continue; // "branches", "baselanguages", "workshopdepot", ...
            };
            let depot_config = child(depot, "config");
            let config_list = |key: &str| depot_config.map(|c| list_at(c, key)).unwrap_or_default();
            let config_text = |key: &str| depot_config.and_then(|c| text_at(c, key));
            let mut entry = Depot {
                id,
                max_size: number_at(depot, "maxsize"),
                oslist: config_list("oslist"),
                osarch: config_text("osarch"),
                language: config_text("language").map(|l| l.to_ascii_lowercase()),
                low_violence: depot_config.is_some_and(|c| flag_at(c, "lowviolence")),
                dlc_app_id: number_at(depot, "dlcappid"),
                shared: flag_at(depot, "sharedinstall") || text_at(depot, "depotfromapp").is_some(),
                ..Default::default()
            };
            if let Some(manifests) = child(depot, "manifests") {
                for (branch, value) in children(manifests) {
                    if let Some(manifest) = manifest_id(value) {
                        entry
                            .manifests
                            .insert(branch.to_ascii_lowercase(), manifest);
                    }
                }
            }
            details.depots.push(entry);
        }
        details
    }

    /// The build on a branch.
    pub fn build_id(&self, branch: &str) -> Option<u64> {
        self.branches.get(branch).and_then(|b| b.build_id)
    }

    /// The OS whose depots this machine installs: its own when the game
    /// ships for it, else Windows (Proton on Linux). macOS gets no Windows
    /// fallback.
    pub fn install_os(&self) -> Os {
        let host = Os::host();
        if host == Os::Windows || self.oslist.is_empty() {
            return host;
        }
        if self.oslist.iter().any(|os| os == host.steam_name()) || host == Os::MacOs {
            host
        } else {
            Os::Windows
        }
    }

    /// The DLC depots `target` would add if every DLC were owned, as
    /// (depot, DLC app id), in depot order.
    pub fn dlc_depots(&self, target: &Target) -> Vec<(u32, u32)> {
        let dlc_of: HashMap<u32, u32> = self
            .depots
            .iter()
            .filter_map(|d| Some((d.id, d.dlc_app_id?)))
            .collect();
        let all: HashSet<u32> = dlc_of.values().copied().collect();
        self.select(target, &all)
            .into_iter()
            .filter_map(|s| Some((s.depot, *dlc_of.get(&s.depot)?)))
            .collect()
    }

    /// The depots to install for `target`, in id order. `owned_dlc` holds
    /// the DLC app ids the account owns.
    pub fn select(&self, target: &Target, owned_dlc: &HashSet<u32>) -> Vec<Selected> {
        let mut selected: Vec<Selected> = self
            .depots
            .iter()
            .filter(|depot| !depot.shared && !depot.low_violence)
            .filter(|depot| {
                depot.oslist.is_empty()
                    || depot.oslist.iter().any(|os| os == target.os.steam_name())
            })
            .filter(|depot| {
                depot
                    .osarch
                    .as_deref()
                    .is_none_or(|arch| arch == target.arch)
            })
            .filter(|depot| {
                depot
                    .language
                    .as_deref()
                    .is_none_or(|language| language == target.language)
            })
            .filter(|depot| depot.dlc_app_id.is_none_or(|dlc| owned_dlc.contains(&dlc)))
            .filter_map(|depot| {
                // a beta build may leave depots as they are on public
                let (manifest, from_public) = match depot.manifests.get(&target.branch) {
                    Some(manifest) => (*manifest, false),
                    None => (*depot.manifests.get("public")?, true),
                };
                Some(Selected {
                    depot: depot.id,
                    manifest,
                    from_public,
                })
            })
            .collect();
        selected.sort_by_key(|s| s.depot);
        selected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use steamroom::types::key_value::parse_text_kv;

    const APP: &str = r#"
"appinfo"
{
	"appid"		"620"
	"common"
	{
		"name"		"Portal 2"
		"oslist"		"windows,linux"
	}
	"config"
	{
		"installdir"		"Portal 2"
	}
	"depots"
	{
		"228988"
		{
			"depotfromapp"		"228980"
			"sharedinstall"		"1"
		}
		"621"
		{
			"maxsize"		"1000"
			"manifests"
			{
				"public"
				{
					"gid"		"1111"
					"size"		"900"
				}
				"beta"		"1112"
			}
		}
		"622"
		{
			"config"
			{
				"oslist"		"windows"
			}
			"manifests"
			{
				"public"
				{
					"gid"		"2222"
				}
			}
		}
		"623"
		{
			"config"
			{
				"oslist"		"linux"
				"osarch"		"64"
			}
			"manifests"
			{
				"public"
				{
					"gid"		"3333"
				}
			}
		}
		"624"
		{
			"config"
			{
				"language"		"french"
			}
			"manifests"
			{
				"public"
				{
					"gid"		"4444"
				}
			}
		}
		"625"
		{
			"config"
			{
				"lowviolence"		"1"
			}
			"manifests"
			{
				"public"
				{
					"gid"		"5555"
				}
			}
		}
		"626"
		{
			"dlcappid"		"999"
			"manifests"
			{
				"public"
				{
					"gid"		"6666"
				}
			}
		}
		"branches"
		{
			"public"
			{
				"buildid"		"12345"
			}
			"beta"
			{
				"buildid"		"12350"
				"pwdrequired"		"1"
			}
		}
	}
}
"#;

    fn details() -> AppDetails {
        AppDetails::parse(620, &parse_text_kv(APP).expect("fixture parses"))
    }

    fn target(os: Os, language: &str, branch: &str) -> Target {
        Target {
            os,
            arch: "64",
            language: language.into(),
            branch: branch.into(),
        }
    }

    fn depots(selected: &[Selected]) -> Vec<u32> {
        selected.iter().map(|s| s.depot).collect()
    }

    #[test]
    fn reads_the_name_folder_and_branches() {
        let details = details();
        assert_eq!(details.name, "Portal 2");
        assert_eq!(details.install_dir, "Portal 2");
        assert_eq!(details.oslist, ["windows", "linux"]);
        assert_eq!(details.build_id("public"), Some(12345));
        assert!(details.branches["beta"].password_required);
    }

    #[test]
    fn reads_both_manifest_forms() {
        let details = details();
        let depot = details.depots.iter().find(|d| d.id == 621).unwrap();
        assert_eq!(depot.manifests["public"], 1111);
        assert_eq!(depot.manifests["beta"], 1112);
        assert_eq!(depot.max_size, Some(1000));
    }

    #[test]
    fn windows_takes_the_windows_and_shared_language_depots() {
        let selected = details().select(&target(Os::Windows, "english", "public"), &HashSet::new());
        assert_eq!(depots(&selected), [621, 622]);
        assert_eq!(selected[1].manifest, 2222);
    }

    #[test]
    fn linux_takes_its_own_depots() {
        let selected = details().select(&target(Os::Linux, "english", "public"), &HashSet::new());
        assert_eq!(depots(&selected), [621, 623]);
    }

    #[test]
    fn a_language_adds_its_depot() {
        let selected = details().select(&target(Os::Windows, "french", "public"), &HashSet::new());
        assert_eq!(depots(&selected), [621, 622, 624]);
    }

    #[test]
    fn the_dlc_depots_are_those_owning_would_add() {
        let dlc = details().dlc_depots(&target(Os::Windows, "english", "public"));
        assert_eq!(dlc, [(626, 999)]);
        // a branch without the DLC's own manifest installs its public one
        assert_eq!(
            details().dlc_depots(&target(Os::Windows, "english", "beta")),
            [(626, 999)]
        );
    }

    #[test]
    fn owned_dlc_adds_its_depot() {
        let owned = HashSet::from([999]);
        let selected = details().select(&target(Os::Windows, "english", "public"), &owned);
        assert_eq!(depots(&selected), [621, 622, 626]);
    }

    #[test]
    fn shared_and_low_violence_depots_are_left_out() {
        let all = details().select(
            &target(Os::Windows, "english", "public"),
            &HashSet::from([999]),
        );
        assert!(!depots(&all).contains(&228988));
        assert!(!depots(&all).contains(&625));
    }

    #[test]
    fn a_branch_takes_public_manifests_for_depots_it_leaves_alone() {
        let selected = details().select(&target(Os::Windows, "english", "beta"), &HashSet::new());
        assert_eq!(
            selected,
            [
                Selected {
                    depot: 621,
                    manifest: 1112,
                    from_public: false,
                },
                Selected {
                    depot: 622,
                    manifest: 2222,
                    from_public: true,
                },
            ]
        );
    }

    #[test]
    fn a_32_bit_target_skips_64_bit_depots() {
        let mut target = target(Os::Linux, "english", "public");
        target.arch = "32";
        assert_eq!(depots(&details().select(&target, &HashSet::new())), [621]);
    }
}
