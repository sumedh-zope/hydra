//! Hydra's own Steam sign-in on this device (hydra-steam), behind a switch
//! while it proves itself: `HYDRA_STEAM_ROOM=1|0` decides, else the
//! server's `steam-room` feature flag.
//!
//! This is a separate thing from the Steam card's connection, which links a
//! Steam account to the Hydra account on Hydra's server for the library
//! sync. This sign-in stays on the device and is what installs from Steam's
//! servers will use. The refresh token is saved sealed with the OS key
//! store ([`hydra_steam::stored`]); the password is never kept.
//!
//! HYDRA_DEV_STEAM_ROOM_ACCOUNT=<name>: shows that account as signed in,
//! with no token, for screenshots.

use std::cell::RefCell;

use gpui::App;
use hydra_db::keys;
use hydra_steam::account::Account;
use hydra_steam::stored::StoredAccount;

use super::features;
use crate::app;

/// The server's feature flag.
pub const FLAG: &str = "steam-room";

/// The switch: the environment variable first, then the flag (on the UI
/// thread; worker threads read [`enabled_anywhere`]).
pub fn enabled() -> bool {
    let on = decide(std::env::var("HYDRA_STEAM_ROOM").ok().as_deref(), || {
        features::enabled(FLAG)
    });
    SWITCH.store(on, std::sync::atomic::Ordering::Relaxed);
    // launches through Steam start it silently first
    hydra_launch::steam_start::set_enabled(on);
    on
}

/// The switch as the UI thread last read it (at startup, then each time
/// the flags load or the settings show it).
static SWITCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn enabled_anywhere() -> bool {
    SWITCH.load(std::sync::atomic::Ordering::Relaxed)
}

/// The signed-in account, when the switch is on (any thread).
pub fn device_account() -> Option<Account> {
    enabled_anywhere().then(account).flatten()
}

fn decide(env: Option<&str>, flag: impl FnOnce() -> bool) -> bool {
    match env.map(str::trim) {
        Some("1" | "true" | "on") => true,
        Some("0" | "false" | "off") => false,
        _ => flag(),
    }
}

/// The signed-in account as the UI shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signed {
    pub account_name: String,
    pub steam_id: Option<u64>,
}

thread_local! {
    /// None: not read yet.
    static SIGNED: RefCell<Option<Option<Signed>>> = const { RefCell::new(None) };
}

fn mock() -> Option<Signed> {
    std::env::var("HYDRA_DEV_STEAM_ROOM_ACCOUNT")
        .ok()
        .filter(|name| !name.is_empty())
        .map(|account_name| Signed {
            account_name,
            steam_id: Some(76561197960287930),
        })
}

fn stored() -> Option<StoredAccount> {
    app::db().get(keys::STEAM_ROOM_ACCOUNT)
}

/// Who is signed in (on the UI thread; read from the database once).
pub fn signed() -> Option<Signed> {
    if let Some(account) = mock() {
        return Some(account);
    }
    SIGNED.with(|s| {
        s.borrow_mut()
            .get_or_insert_with(|| {
                stored().map(|stored| Signed {
                    steam_id: stored.steam_id.as_deref().and_then(|id| id.parse().ok()),
                    account_name: stored.account_name,
                })
            })
            .clone()
    })
}

/// The account with its token, for a Steam session (any thread). None when
/// signed out, or when the token doesn't open on this machine any more.
pub fn account() -> Option<Account> {
    stored()?.open()
}

/// Saves a finished sign-in (on the UI thread), then the settings card
/// shows it.
pub fn save(account: &Account, cx: &mut App) -> Result<(), String> {
    let stored = StoredAccount::seal(account).map_err(|e| e.to_string())?;
    app::db()
        .put(keys::STEAM_ROOM_ACCOUNT, &stored)
        .map_err(|e| e.to_string())?;
    log::info!(
        target: "steam-room",
        "Signed in to Steam on this device as {}",
        account.account_name
    );
    SIGNED.with(|s| {
        *s.borrow_mut() = Some(Some(Signed {
            account_name: account.account_name.clone(),
            steam_id: account.steam_id,
        }))
    });
    cx.refresh_windows();
    Ok(())
}

/// Forgets the account: the token is deleted. (Steam keeps the device in
/// the account's authorized devices until the user removes it there.)
pub fn sign_out(cx: &mut App) {
    if let Err(error) = app::db().delete(keys::STEAM_ROOM_ACCOUNT) {
        log::error!(target: "steam-room", "Couldn't delete the Steam sign-in: {error}");
        return;
    }
    log::info!(target: "steam-room", "Signed out of Steam on this device");
    hydra_steam::shared::forget();
    SIGNED.with(|s| *s.borrow_mut() = Some(None));
    cx.refresh_windows();
}

/// Steam refused the saved sign-in (expired, revoked, the password
/// changed): the dead token is forgotten, so the settings card asks to sign
/// in again and nothing keeps trying it.
pub fn expire(cx: &mut App) {
    if mock().is_some() {
        return;
    }
    if let Err(error) = app::db().delete(keys::STEAM_ROOM_ACCOUNT) {
        log::error!(target: "steam-room", "Couldn't forget the expired Steam sign-in: {error}");
        return;
    }
    log::warn!(target: "steam-room", "The Steam sign-in on this device expired");
    hydra_steam::shared::forget();
    SIGNED.with(|s| *s.borrow_mut() = Some(None));
    cx.refresh_windows();
}

/// The settings key for a sign-in error code from hydra-steam.
pub fn error_key(code: &str) -> &'static str {
    match code {
        "steam-invalid-password" => "steam_room_error_invalid_password",
        "steam-invalid-guard-code" => "steam_room_error_invalid_code",
        "steam-qr-expired" => "steam_room_error_qr_expired",
        "steam-unsupported-confirmation" => "steam_room_error_unsupported",
        "steam-sign-in-expired" => "steam_room_error_expired",
        "steam-not-installed" => "steam_room_error_not_installed",
        "steam-busy" => "steam_room_error_busy",
        "steam-unsafe-install-dir" => "steam_room_error_unsafe_folder",
        "steam-disk-error" => "steam_room_error_disk",
        "steam-sign-in-required" => "steam_room_error_sign_in_required",
        "steam-not-owned" => "steam_room_error_not_owned",
        "steam-no-app-info" | "steam-no-depots" => "steam_room_error_no_depots",
        "steam-no-cdn-servers" | "steam-download-failed" => "steam_room_error_download",
        "steam-rate-limited" => "steam_room_error_rate_limited",
        "steam-denied" => "steam_room_error_denied",
        "steam-disk-full" => "steam_room_error_disk_full",
        "steam-branch-locked" => "steam_room_error_branch_locked",
        "steam-already-downloading" => "steam_room_error_already_downloading",
        "steam-wrong-branch-password" => "steam_room_error_wrong_branch_password",
        "steam-invalid-download" => "steam_room_error_invalid_download",
        "game-running" => "steam_room_error_game_running",
        _ => "steam_room_error_unavailable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_decides_before_the_flag() {
        assert!(decide(Some("1"), || false));
        assert!(!decide(Some("0"), || true));
        assert!(decide(Some(" true "), || false));
        assert!(decide(None, || true));
        assert!(!decide(None, || false));
        assert!(decide(Some("maybe"), || true));
    }

    #[test]
    fn every_key_the_sign_in_uses_has_an_english_string() {
        let english: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../assets/locales/en/translation.json"
        ))
        .unwrap();
        let settings = &english["settings"];
        let mut keys: Vec<&str> = [
            "steam-invalid-password",
            "steam-invalid-guard-code",
            "steam-qr-expired",
            "steam-unsupported-confirmation",
            "steam-sign-in-expired",
            "steam-unavailable",
            "steam-not-installed",
            "steam-busy",
            "steam-unsafe-install-dir",
            "steam-disk-error",
            "steam-sign-in-required",
            "steam-not-owned",
            "steam-no-depots",
            "steam-download-failed",
            "steam-rate-limited",
            "steam-denied",
            "steam-disk-full",
            "steam-branch-locked",
            "steam-already-downloading",
            "steam-wrong-branch-password",
            "steam-invalid-download",
            "game-running",
            "something-new",
        ]
        .into_iter()
        .map(error_key)
        .collect();
        // the window's and the card's own strings
        for source in [
            include_str!("../steam_sign_in_window.rs"),
            include_str!("../pages/settings/integrations_steam_room.rs"),
            include_str!("steam_downloads.rs"),
            include_str!("../game/option_actions.rs"),
            include_str!("../game/options.rs"),
            include_str!("../game/steam_branch.rs"),
            include_str!("../big_picture/modals/download_game/source_list.rs"),
        ] {
            keys.extend(source.split('"').filter(|part| {
                part.trim_start_matches("settings.")
                    .starts_with("steam_room")
            }));
        }
        assert!(keys.len() > 30, "found {} keys", keys.len());
        for key in keys {
            let key = key.trim_start_matches("settings.");
            assert!(
                settings[key].is_string(),
                "settings.{key} has no English string"
            );
        }
    }
}
