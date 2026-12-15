//! Whether an installed game has an update: the build in its appmanifest
//! against the branch's build in Steam's product info.

use std::path::Path;

use crate::Result;
use crate::account::Account;
use crate::app_info::AppDetails;
use crate::appmanifest;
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

/// Blocking: the branch's current build, from Steam (a short session).
pub fn latest_build(account: &Account, app_id: u32, branch: &str) -> Result<Option<u64>> {
    block_on(async {
        let session = Session::open(&account.account_name, &account.refresh_token).await?;
        let info = session.app_info(app_id).await?;
        Ok(AppDetails::parse(app_id, &info).build_id(branch))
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
