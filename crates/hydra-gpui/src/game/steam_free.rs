//! Free Steam games the account doesn't have yet: the download modals offer
//! "Add to Steam library and install" for them. Whether a game is free and
//! owned comes from Steam's store over the shared session
//! (`hydra_steam::shared`), asked once per game for a while; the click adds
//! the free license (`ClientRequestFreeLicense`) and starts the install.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui::App;
use hydra_steam::store::FreeStatus;

use crate::services::steam_room;
use crate::ui_thread;

/// How long a store answer is kept.
const STATUS_FOR: Duration = Duration::from_secs(10 * 60);

/// When the store answered, and what (None: Steam couldn't say).
type Answer = (Instant, Option<FreeStatus>);

thread_local! {
    /// Per app: None while loading, else when it was read and the answer
    /// (None: Steam couldn't say).
    static STATUS: RefCell<HashMap<u32, Option<Answer>>> = RefCell::new(HashMap::new());
}

fn app_number(app_id: &str) -> Option<u32> {
    (!app_id.is_empty() && app_id.len() <= 10 && app_id.bytes().all(|b| b.is_ascii_digit()))
        .then(|| app_id.parse().ok())
        .flatten()
        .filter(|app| *app > 0)
}

/// HYDRA_DEV_STEAM_FREE=1: every Steam game reads as free and not owned (to
/// look at the row without asking Steam).
fn dev_free() -> bool {
    std::env::var_os("HYDRA_DEV_STEAM_FREE").is_some()
}

/// The Steam row for a game with no Steam import, from Hydra's own Steam
/// client (signed in) and the store: Some(true) "add to library and
/// install" (free, not owned), Some(false) the plain install (the account
/// owns it, for example just claimed while the library sync hasn't brought
/// the import), None no row. Asks the store when there's no fresh answer;
/// `redraw` runs once it's in. None while asking.
pub(crate) fn offered(
    shop: &str,
    app_id: &str,
    redraw: impl FnOnce(&mut App) + Send + 'static,
) -> Option<bool> {
    if shop != "steam" {
        return None;
    }
    let app = app_number(app_id)?;
    if dev_free() {
        return Some(true);
    }
    if !steam_room::enabled() {
        return None;
    }
    let account = steam_room::device_account()?;
    let known = STATUS.with(|s| s.borrow().get(&app).cloned());
    match known {
        Some(Some((at, status))) if at.elapsed() < STATUS_FOR => match status? {
            FreeStatus { owned: true, .. } => Some(false),
            FreeStatus { free: true, .. } => Some(true),
            _ => None,
        },
        Some(None) => None,
        _ => {
            STATUS.with(|s| s.borrow_mut().insert(app, None));
            ui_thread::spawn(
                "steam-free-status",
                move || {
                    hydra_steam::shared::with_shared(&account, |session| session.free_status(app))
                },
                move |result, cx| {
                    let status = result
                        .inspect_err(|error| {
                            log::warn!("[steam] free status of {app}: {} ({error})", error.code())
                        })
                        .ok();
                    STATUS.with(|s| s.borrow_mut().insert(app, Some((Instant::now(), status))));
                    redraw(cx);
                },
            );
            None
        }
    }
}

/// UI thread: adds the game's free license to the Steam account, then runs
/// `install` (the caller's install, into the library it picked). A failure
/// toasts why and installs nothing.
pub(crate) fn claim_and_install(
    app_id: &str,
    title: &str,
    install: impl FnOnce(&mut App) + Send + 'static,
) {
    let Some(app) = app_number(app_id) else {
        return;
    };
    let title = title.to_string();
    let account = steam_room::device_account();
    let dev = dev_free();
    ui_thread::spawn(
        "steam-free-license",
        move || {
            if dev {
                log::info!("[steam] dev: free license for {app} not asked for");
                return Ok(());
            }
            let account = account.ok_or("steam-sign-in-required")?;
            hydra_steam::shared::with_shared(&account, |session| session.request_free_license(app))
                .map_err(|error| error.code())
        },
        move |result: Result<(), &'static str>, cx| match result {
            Ok(()) => {
                log::info!("[steam] added free app {app} to the account");
                STATUS.with(|s| {
                    s.borrow_mut().insert(
                        app,
                        Some((
                            Instant::now(),
                            Some(FreeStatus {
                                owned: true,
                                free: true,
                            }),
                        )),
                    )
                });
                crate::components::toast::success(
                    crate::app::tr_with(
                        "game_details.added_free_on_steam",
                        &[("title", title.as_str().into())],
                    ),
                    cx,
                );
                install(cx);
            }
            Err(code) => {
                log::warn!("[steam] free license for {app}: {code}");
                let key = match code {
                    "steam-not-free" => "game_details.steam_not_free".to_string(),
                    code => format!("settings.{}", steam_room::error_key(code)),
                };
                crate::components::toast::error(crate::app::tr(&key), cx);
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_app_numbers_are_asked_about() {
        assert_eq!(app_number("570"), Some(570));
        assert_eq!(app_number(""), None);
        assert_eq!(app_number("0"), None);
        assert_eq!(app_number("57a"), None);
        assert_eq!(app_number("12345678901"), None);
    }

    #[test]
    fn every_key_the_claim_uses_has_an_english_string() {
        let english: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../assets/locales/en/translation.json"
        ))
        .unwrap();
        for key in [
            "add_free_on_steam",
            "added_free_on_steam",
            "steam_not_free",
            "get_free_on_epic",
        ] {
            assert!(
                english["game_details"][key].is_string(),
                "game_details.{key}"
            );
        }
    }
}
