//! Removing a Steam install the way the Steam client does: the game's
//! folder in `steamapps/common`, its `appmanifest_<id>.acf`, and Hydra's
//! own records of it.
//!
//! The folder removed is only ever the one the game's own appmanifest names
//! (`installdir`), or for an install cancelled before it had one, the name
//! Hydra's installer recorded first; and only when that name is a single
//! plain folder name
//! inside the library's `steamapps/common`: a manifest that points
//! anywhere else (`..`, an absolute path, a nested path) removes nothing. A
//! folder that is a link (symlink or junction) loses the link, never what
//! it points to.

use std::path::{Component, Path, PathBuf};

use crate::appmanifest::{self, STEAM_UPDATING};
use crate::{Error, Result};

/// What an uninstall removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Removed {
    /// The game's folder (None when it was already gone).
    pub folder: Option<PathBuf>,
    pub appmanifest: PathBuf,
}

/// The folder the manifest's `installdir` names, if it is a single plain
/// folder name.
fn plain_folder_name(install_dir: &str) -> Option<&str> {
    let trimmed = install_dir.trim();
    if trimmed.is_empty() || trimmed.contains(['/', '\\']) || trimmed.contains(':') {
        return None;
    }
    let mut components = Path::new(trimmed).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Some(trimmed),
        _ => None,
    }
}

/// The installer's note of the folder name, in Hydra's records.
fn recorded_folder_path(state_dir: &Path) -> PathBuf {
    state_dir.join("install-folder")
}

/// Notes where an install puts its files, before any arrives.
pub(crate) fn record_install_folder(state_dir: &Path, name: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(state_dir)?;
    std::fs::write(recorded_folder_path(state_dir), name)
}

/// The game folder an uninstall would remove: `<library>/steamapps/common/
/// <installdir>` from the app's manifest, else the folder Hydra's installer
/// noted in `state_dir`. Err when there's neither, or the name is anything
/// but a plain folder.
pub fn install_folder(library: &Path, app_id: u32, state_dir: &Path) -> Result<PathBuf> {
    let install_dir = appmanifest::read_field(library, app_id, "installdir")
        .or_else(|| std::fs::read_to_string(recorded_folder_path(state_dir)).ok())
        .ok_or(Error::NotInstalled { app: app_id })?;
    let name = plain_folder_name(&install_dir).ok_or(Error::UnsafeInstallDir { app: app_id })?;
    Ok(library.join("steamapps").join("common").join(name))
}

/// Uninstalls the app from `library` and forgets Hydra's records in
/// `state_dir`. Refused while Steam itself is updating the app.
pub fn uninstall(library: &Path, app_id: u32, state_dir: &Path) -> Result<Removed> {
    if appmanifest::read_state_flags(library, app_id)
        .is_some_and(|flags| flags & STEAM_UPDATING != 0)
    {
        return Err(Error::SteamBusy { app: app_id });
    }
    let folder = install_folder(library, app_id, state_dir)?;
    let manifest = appmanifest::path(library, app_id);

    let removed_folder = match std::fs::symlink_metadata(&folder) {
        Ok(meta) if meta.file_type().is_symlink() || is_junction(&folder) => {
            remove_link(&folder)?;
            Some(folder)
        }
        Ok(meta) if meta.is_dir() => {
            std::fs::remove_dir_all(&folder).map_err(Error::Io)?;
            Some(folder)
        }
        Ok(_) => {
            std::fs::remove_file(&folder).map_err(Error::Io)?;
            Some(folder)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::Io(e)),
    };
    // the manifest last: if the folder couldn't go, Steam still knows it
    match std::fs::remove_file(&manifest) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::Io(e)),
    }
    if let Err(e) = std::fs::remove_dir_all(state_dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("[steam] couldn't remove {}: {e}", state_dir.display());
    }
    Ok(Removed {
        folder: removed_folder,
        appmanifest: manifest,
    })
}

#[cfg(windows)]
fn is_junction(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

#[cfg(not(windows))]
fn is_junction(_path: &Path) -> bool {
    false
}

/// Removes a link itself (a directory link on Windows is removed as a
/// folder, which removes only the link).
fn remove_link(path: &Path) -> Result<()> {
    std::fs::remove_file(path)
        .or_else(|_| std::fs::remove_dir(path))
        .map_err(Error::Io)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hydra-steam-uninstall-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("steamapps").join("common")).unwrap();
        dir
    }

    fn write_manifest(library: &Path, app_id: u32, install_dir: &str, flags: u32) {
        let text = format!(
            "\"AppState\"\n{{\n\t\"appid\"\t\t\"{app_id}\"\n\t\"StateFlags\"\t\t\"{flags}\"\n\t\"installdir\"\t\t\"{}\"\n}}\n",
            install_dir.replace('\\', "\\\\")
        );
        std::fs::write(appmanifest::path(library, app_id), text).unwrap();
    }

    #[test]
    fn plain_names_only() {
        assert_eq!(plain_folder_name("Portal 2"), Some("Portal 2"));
        for bad in [
            "",
            " ",
            "..",
            ".",
            "../x",
            "a/b",
            "a\\b",
            "/etc",
            "C:\\Games",
            "C:",
            "common/..",
        ] {
            assert_eq!(plain_folder_name(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn removes_the_folder_the_manifest_names() {
        let lib = library("ok");
        write_manifest(&lib, 620, "Portal 2", 4);
        let game = lib.join("steamapps/common/Portal 2");
        std::fs::create_dir_all(game.join("bin")).unwrap();
        std::fs::write(game.join("bin/game.exe"), b"x").unwrap();
        let neighbour = lib.join("steamapps/common/Other");
        std::fs::create_dir_all(&neighbour).unwrap();
        let state = lib.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("state.json"), b"{}").unwrap();

        let removed = uninstall(&lib, 620, &state).unwrap();
        assert_eq!(removed.folder.as_deref(), Some(game.as_path()));
        assert!(!game.exists());
        assert!(!appmanifest::path(&lib, 620).exists());
        assert!(!state.exists());
        assert!(neighbour.exists(), "other games stay");
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn a_manifest_pointing_elsewhere_removes_nothing() {
        let lib = library("escape");
        let outside = lib.join("precious");
        std::fs::create_dir_all(&outside).unwrap();
        for target in ["../../precious", "..", "a/b", "/precious"] {
            write_manifest(&lib, 70, target, 4);
            let error = uninstall(&lib, 70, &lib.join("state")).unwrap_err();
            assert_eq!(error.code(), "steam-unsafe-install-dir", "{target}");
            assert!(appmanifest::path(&lib, 70).exists());
        }
        assert!(outside.exists());
        assert!(lib.join("steamapps/common").exists());
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn no_manifest_is_not_installed() {
        let lib = library("missing");
        assert_eq!(
            uninstall(&lib, 10, &lib.join("state")).unwrap_err().code(),
            "steam-not-installed"
        );
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn refused_while_steam_updates_it() {
        let lib = library("busy");
        write_manifest(&lib, 20, "Busy", 4 | 1024);
        std::fs::create_dir_all(lib.join("steamapps/common/Busy")).unwrap();
        assert_eq!(
            uninstall(&lib, 20, &lib.join("state")).unwrap_err().code(),
            "steam-busy"
        );
        assert!(lib.join("steamapps/common/Busy").exists());
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_folder_loses_only_the_link() {
        let lib = library("link");
        let real = lib.join("elsewhere");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("keep.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(&real, lib.join("steamapps/common/Linked")).unwrap();
        write_manifest(&lib, 30, "Linked", 4);
        uninstall(&lib, 30, &lib.join("state")).unwrap();
        assert!(!lib.join("steamapps/common/Linked").exists());
        assert!(real.join("keep.txt").exists());
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn a_cancelled_first_install_leaves_by_the_noted_folder() {
        let lib = library("partial");
        let state = lib.join("state");
        record_install_folder(&state, "Half Done").unwrap();
        let game = lib.join("steamapps/common/Half Done");
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("part.bin"), b"x").unwrap();
        let removed = uninstall(&lib, 50, &state).unwrap();
        assert_eq!(removed.folder.as_deref(), Some(game.as_path()));
        assert!(!game.exists() && !state.exists());

        // a noted name is checked like a manifest's
        record_install_folder(&state, "../../precious").unwrap();
        assert_eq!(
            uninstall(&lib, 50, &state).unwrap_err().code(),
            "steam-unsafe-install-dir"
        );
        let _ = std::fs::remove_dir_all(&lib);
    }

    #[test]
    fn already_gone_folder_still_removes_the_manifest() {
        let lib = library("gone");
        write_manifest(&lib, 40, "Gone", 4);
        let removed = uninstall(&lib, 40, &lib.join("state")).unwrap();
        assert_eq!(removed.folder, None);
        assert!(!appmanifest::path(&lib, 40).exists());
        let _ = std::fs::remove_dir_all(&lib);
    }
}
