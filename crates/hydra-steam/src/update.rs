//! Whether an installed game has an update: the build in its appmanifest
//! against the branch's build in Steam's product info.

use std::path::Path;

use crate::Result;
use crate::account::Account;
use crate::app_info::{AppDetails, Target};
use crate::appmanifest;
use crate::dlc::{SessionProbe, find_owned};
use crate::runtime::block_on;
use crate::session::Session;

/// The build the library's appmanifest records for the app.
pub fn installed_build(library: &Path, app_id: u32) -> Option<u64> {
    appmanifest::read_field(library, app_id, "buildid")?
        .trim()
        .parse()
        .ok()
        .filter(|build| *build != 0)
}

/// What Steam has for an installed game.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Latest {
    /// The branch's current build.
    pub build: Option<u64>,
    /// Owned DLC with depots the install doesn't have (bought since).
    pub new_dlc: Vec<u32>,
}

/// The DLC depots the install doesn't have yet.
fn missing(candidates: Vec<(u32, u32)>, installed: &[u32]) -> Vec<(u32, u32)> {
    candidates
        .into_iter()
        .filter(|(depot, _)| !installed.contains(depot))
        .collect()
}

/// Blocking: the branch's current build and the owned DLC the install in
/// `library` lacks, from Steam (a short session; the store alone says
/// which DLC are owned, so a check stays a few calls).
pub fn check(account: &Account, library: &Path, app_id: u32, branch: &str) -> Result<Latest> {
    block_on(async {
        let session = Session::open(&account.account_name, &account.refresh_token).await?;
        let details = AppDetails::parse(app_id, &session.app_info(app_id).await?);
        let language = appmanifest::read_field(library, app_id, "language")
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| "english".into());
        let target = Target {
            os: details.install_os(),
            arch: "64",
            language: language.clone(),
            branch: branch.to_string(),
        };
        let candidates = missing(
            details.dlc_depots(&target),
            &appmanifest::installed_depots(library, app_id),
        );
        let probe = SessionProbe {
            session: &session,
            app: app_id,
            language: &language,
        };
        let found = find_owned(&probe, &candidates, false).await?;
        let mut new_dlc: Vec<u32> = found.apps.into_iter().collect();
        new_dlc.sort_unstable();
        Ok(Latest {
            build: details.build_id(branch),
            new_dlc,
        })
    })
}

/// The build to update to: Steam's, when both are known and differ.
pub fn available(installed: Option<u64>, latest: Option<u64>) -> Option<u64> {
    match (installed, latest) {
        (Some(installed), Some(latest)) if latest != 0 && latest != installed => Some(latest),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_needs_both_builds_and_a_difference() {
        assert_eq!(available(Some(10), Some(11)), Some(11));
        assert_eq!(available(Some(10), Some(10)), None);
        assert_eq!(available(None, Some(11)), None);
        assert_eq!(available(Some(10), None), None);
        assert_eq!(available(Some(10), Some(0)), None);
    }

    #[test]
    fn only_dlc_depots_the_install_lacks_are_new() {
        let candidates = vec![(626, 999), (627, 1000)];
        assert_eq!(missing(candidates, &[621, 626]), [(627, 1000)]);
    }

    #[test]
    fn the_installed_depots_come_from_the_appmanifest() {
        let dir = std::env::temp_dir().join(format!("hydra-steam-depots-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("steamapps")).unwrap();
        std::fs::write(
            appmanifest::path(&dir, 440),
            "\"AppState\"\n{\n\t\"appid\"\t\"440\"\n\t\"InstalledDepots\"\n\t{\n\t\t\"441\"\n\t\t{\n\t\t\t\"manifest\"\t\"1\"\n\t\t}\n\t\t\"626\"\n\t\t{\n\t\t\t\"manifest\"\t\"2\"\n\t\t}\n\t}\n}\n",
        )
        .unwrap();
        let mut depots = appmanifest::installed_depots(&dir, 440);
        depots.sort_unstable();
        assert_eq!(depots, [441, 626]);
        assert!(appmanifest::installed_depots(&dir, 441).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_installed_build_comes_from_the_appmanifest() {
        let dir = std::env::temp_dir().join(format!("hydra-steam-update-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("steamapps")).unwrap();
        std::fs::write(
            appmanifest::path(&dir, 440),
            "\"AppState\"\n{\n\t\"appid\"\t\t\"440\"\n\t\"buildid\"\t\t\"1234\"\n}\n",
        )
        .unwrap();
        assert_eq!(installed_build(&dir, 440), Some(1234));
        assert_eq!(installed_build(&dir, 441), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
