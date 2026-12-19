//! A game's branches (betas): the ones Steam lists, the password-locked ones
//! a password unlocks, and the depots of a locked branch.
//!
//! Steam leaves a locked branch's depots out of the product info; with the
//! branch's key (the hash Steam returns for its password) it sends them on
//! their own, and they're merged into the app's `depots`. The keys are kept
//! per game in `state_dir/branch_keys.json`, sealed with the OS key store
//! like the refresh token, so updates and repairs on that branch work later
//! without the password. Hydra never keeps the password itself.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use steamroom::apps::{BranchPasswordHash, UnlockedBranch};
use steamroom::types::key_value::{KeyValue, KvValue};

use crate::app_info::AppDetails;
use crate::session::Session;
use crate::{Error, Result};

/// One branch as the picker shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchInfo {
    pub name: String,
    pub description: Option<String>,
    pub build_id: Option<u64>,
    pub password_required: bool,
    /// Locked, and this game has its saved key (it was unlocked before).
    pub unlocked: bool,
}

/// The branches to offer, `public` first, then by name. A locked branch is
/// listed only once it is unlocked: Steam's own client hides the others.
pub fn offered(details: &AppDetails, state_dir: &Path) -> Vec<BranchInfo> {
    let keys = SavedKeys::load(state_dir);
    let mut list: Vec<BranchInfo> = details
        .branches
        .iter()
        .map(|(name, branch)| BranchInfo {
            name: name.clone(),
            description: branch.description.clone(),
            build_id: branch.build_id,
            password_required: branch.password_required,
            unlocked: branch.password_required && keys.get(name).is_some(),
        })
        .filter(|b| !b.password_required || b.unlocked)
        .collect();
    list.sort_by_key(|b| (b.name != "public", b.name.clone()));
    list
}

/// The saved branch keys of one game.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SavedKeys {
    /// Branch name to its key in hex, sealed when `encrypted`.
    keys: BTreeMap<String, String>,
    encrypted: bool,
}

const KEYS_FILE: &str = "branch_keys.json";

impl SavedKeys {
    fn load(state_dir: &Path) -> Self {
        std::fs::read(state_dir.join(KEYS_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn get(&self, branch: &str) -> Option<BranchPasswordHash> {
        let stored = self.keys.get(branch)?;
        let opened = hydra_safe_storage::open(stored, self.encrypted)?;
        Some(BranchPasswordHash(from_hex(&opened)?))
    }

    /// Adds `unlocked` to the saved keys (all sealed alike: re-sealed when
    /// the key store came or went since).
    fn save(state_dir: &Path, unlocked: &[UnlockedBranch]) -> Result<()> {
        let old = SavedKeys::load(state_dir);
        let mut plain: BTreeMap<String, String> = old
            .keys
            .iter()
            .filter_map(|(name, stored)| {
                Some((
                    name.clone(),
                    hydra_safe_storage::open(stored, old.encrypted)?,
                ))
            })
            .collect();
        for branch in unlocked {
            plain.insert(
                branch.name.to_ascii_lowercase(),
                to_hex(&branch.password_hash.0),
            );
        }
        let mut saved = SavedKeys::default();
        for (name, key) in plain {
            let (sealed, encrypted) =
                hydra_safe_storage::seal(&key).map_err(|e| Error::Steam(e.to_string()))?;
            saved.encrypted = encrypted;
            saved.keys.insert(name, sealed);
        }
        std::fs::create_dir_all(state_dir)?;
        let json = serde_json::to_vec_pretty(&saved).map_err(|e| Error::Steam(e.to_string()))?;
        let temporary = state_dir.join(format!("{KEYS_FILE}.tmp"));
        std::fs::write(&temporary, json)?;
        std::fs::rename(temporary, state_dir.join(KEYS_FILE))?;
        Ok(())
    }
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Merges a locked branch's depot section into the app info tree (its
/// `appinfo` node or the node holding it).
pub fn merge_private_depots(root: &mut KeyValue, depots: KeyValue) {
    let target = match &mut root.value {
        KvValue::Children(children) if children.contains_key("appinfo") => {
            children.get_mut("appinfo").expect("checked")
        }
        _ => root,
    };
    target.merge(KvValue::Children(BTreeMap::from([(
        "depots".to_owned(),
        KeyValue {
            key: "depots".to_owned(),
            value: depots.value,
        },
    )])));
}

/// The app's details on `branch`: the product info, with the branch's own
/// depots merged in when it is locked. [`Error::BranchLocked`] when it is
/// locked and this game has no saved key for it.
pub(crate) async fn app_details(
    session: &Session,
    app: u32,
    branch: &str,
    state_dir: &Path,
) -> Result<AppDetails> {
    let (token, mut info) = session.app_info_with_token(app).await?;
    let details = AppDetails::parse(app, &info);
    let locked = details
        .branches
        .get(branch)
        .is_some_and(|b| b.password_required);
    if !locked {
        return Ok(details);
    }
    let key = SavedKeys::load(state_dir)
        .get(branch)
        .ok_or_else(|| Error::BranchLocked {
            app,
            branch: branch.to_string(),
        })?;
    let unlocked = UnlockedBranch {
        name: branch.to_string(),
        password_hash: key,
    };
    let depots = session.private_depots(&token, &unlocked).await?;
    merge_private_depots(&mut info, depots);
    Ok(AppDetails::parse(app, &info))
}

/// Tries a branch password: the branches it unlocks (their keys saved for
/// this game). [`Error::WrongBranchPassword`] when Steam refuses it.
pub(crate) async fn unlock(
    session: &Session,
    app: u32,
    password: &str,
    state_dir: &Path,
) -> Result<Vec<String>> {
    let unlocked = session.check_branch_password(app, password).await?;
    if unlocked.is_empty() {
        return Err(Error::WrongBranchPassword);
    }
    SavedKeys::save(state_dir, &unlocked)?;
    Ok(unlocked
        .into_iter()
        .map(|b| b.name.to_ascii_lowercase())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use steamroom::types::key_value::parse_text_kv;

    const APP: &str = r#""appinfo"
{
	"common" { "name" "Game" }
	"depots"
	{
		"10"
		{
			"manifests" { "public" { "gid" "100" } }
		}
		"branches"
		{
			"public" { "buildid" "1" }
			"beta" { "buildid" "2" "description" "Open beta" }
			"staff" { "buildid" "3" "pwdrequired" "1" }
		}
	}
}
"#;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hydra-steam-branches-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn unlocked(name: &str, byte: u8) -> UnlockedBranch {
        UnlockedBranch {
            name: name.into(),
            password_hash: BranchPasswordHash([byte; 32]),
        }
    }

    #[test]
    fn offers_public_first_and_hides_locked_branches_until_unlocked() {
        hydra_safe_storage::use_test_keys();
        let dir = temp_dir("offer");
        let details = AppDetails::parse(1, &parse_text_kv(APP).unwrap());
        let names = |list: Vec<BranchInfo>| list.into_iter().map(|b| b.name).collect::<Vec<_>>();
        assert_eq!(names(offered(&details, &dir)), ["public", "beta"]);
        assert_eq!(
            offered(&details, &dir)[1].description.as_deref(),
            Some("Open beta")
        );

        SavedKeys::save(&dir, &[unlocked("Staff", 7)]).unwrap();
        let list = offered(&details, &dir);
        assert_eq!(names(list.clone()), ["public", "beta", "staff"]);
        assert!(list[2].unlocked && list[2].password_required);
        assert_eq!(list[2].build_id, Some(3));
    }

    #[test]
    fn saved_keys_come_back_and_new_ones_join_them() {
        hydra_safe_storage::use_test_keys();
        let dir = temp_dir("keys");
        SavedKeys::save(&dir, &[unlocked("staff", 1)]).unwrap();
        SavedKeys::save(&dir, &[unlocked("press", 2)]).unwrap();
        let keys = SavedKeys::load(&dir);
        assert_eq!(keys.get("staff").map(|k| k.0), Some([1; 32]));
        assert_eq!(keys.get("press").map(|k| k.0), Some([2; 32]));
        assert!(keys.get("beta").is_none());
        if keys.encrypted {
            let text = std::fs::read_to_string(dir.join(KEYS_FILE)).unwrap();
            assert!(!text.contains(&to_hex(&[1; 32])), "the keys are sealed");
        }
    }

    #[test]
    fn a_locked_branchs_depots_merge_into_the_app() {
        let mut info = parse_text_kv(APP).unwrap();
        let private = parse_text_kv(
            r#""depots"
{
	"10" { "manifests" { "staff" { "gid" "300" } } }
	"11" { "manifests" { "staff" { "gid" "301" } } }
}"#,
        )
        .unwrap();
        merge_private_depots(&mut info, private);
        let details = AppDetails::parse(1, &info);
        let depot = |id| details.depots.iter().find(|d| d.id == id).unwrap();
        assert_eq!(depot(10).manifests.get("public"), Some(&100));
        assert_eq!(depot(10).manifests.get("staff"), Some(&300));
        assert_eq!(depot(11).manifests.get("staff"), Some(&301));
        assert_eq!(details.build_id("beta"), Some(2), "the rest stays");
    }

    #[test]
    fn hex_round_trips() {
        let bytes = [0xab; 32];
        assert_eq!(from_hex(&to_hex(&bytes)), Some(bytes));
        assert_eq!(from_hex("zz"), None);
    }
}
