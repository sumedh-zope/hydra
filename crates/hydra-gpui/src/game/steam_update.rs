//! The hero's Steam update buttons: "Update" and "Play without updating",
//! for a Steam game installed in a Steam library when Steam has a newer
//! build than its appmanifest records.
//!
//! The check opens a short Steam session on a worker (with Hydra's own
//! Steam sign-in) and is kept for [`CHECK_EVERY`] per app, so moving
//! between pages doesn't sign in again. The update itself goes through the
//! download queue (`steam_downloads::update`). `HYDRA_DEV_STEAM_UPDATE=<build>`
//! pretends that build is available for any installed Steam game, to look
//! at the buttons without Steam.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui::{Context, IntoElement, ParentElement, StatefulInteractiveElement, Styled};
use hydra_core::library::LibraryGame;

use super::GamePage;
use super::widgets::outline_button;
use crate::app::tr;
use crate::services::steam_downloads;
use crate::ui_thread;

/// How long a check's answer stands.
const CHECK_EVERY: Duration = Duration::from_secs(30 * 60);

/// One app's last check.
#[derive(Clone, Copy)]
struct Check {
    at: Instant,
    /// The build to update to, if any.
    update: Option<u64>,
}

thread_local! {
    /// Checks by app id: done, or running (None).
    static CHECKS: RefCell<HashMap<u32, Option<Check>>> = RefCell::new(HashMap::new());
}

fn dev_build() -> Option<u64> {
    std::env::var("HYDRA_DEV_STEAM_UPDATE")
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Forgets the app's check (its update was queued, or finished).
pub fn forget(app_id: u32) {
    CHECKS.with(|c| c.borrow_mut().remove(&app_id));
}

/// What the hero shows instead of Play for a Steam game.
pub enum SteamHero {
    /// Its update downloads or waits in the queue: a disabled "Updating…".
    Updating,
    /// "Update" (titled with the build) and "Play without updating".
    Available(u64),
}

/// Whether the record is an update of an installed game that is still
/// downloading or queued.
fn updating(member: &LibraryGame) -> bool {
    let Some(download) = member.download() else {
        return false;
    };
    let update = download
        .get("steam")
        .and_then(|s| s.get("update"))
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    let queued = download.get("queued").and_then(serde_json::Value::as_bool) == Some(true);
    update && (queued || hydra_core::library::is_downloading(member))
}

impl GamePage {
    /// What the hero shows for a Steam game in place of Play, starting an
    /// update check when none is fresh. None: Play (no update, or not
    /// known yet).
    pub(crate) fn steam_hero(
        &mut self,
        member: &LibraryGame,
        cx: &mut Context<Self>,
    ) -> Option<SteamHero> {
        if member.shop() != "steam" || member.flag("isDeleted") {
            return None;
        }
        if updating(member) {
            return Some(SteamHero::Updating);
        }
        self.steam_update(member, cx).map(SteamHero::Available)
    }

    /// The build Steam has, when it differs from the installed one.
    fn steam_update(&mut self, member: &LibraryGame, cx: &mut Context<Self>) -> Option<u64> {
        let app_id: u32 = member.object_id().parse().ok()?;
        if !steam_downloads::available() || hydra_core::library::is_downloading(member) {
            return None;
        }
        let queued = member
            .download()
            .and_then(|d| d.get("queued"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        if queued {
            return None;
        }
        let library = steam_downloads::library_of(app_id)?;
        // Steam itself is updating it
        if hydra_steam::appmanifest::read_state_flags(&library, app_id)
            .is_some_and(|flags| flags & hydra_steam::appmanifest::STEAM_UPDATING != 0)
        {
            return None;
        }
        let installed = hydra_steam::update::installed_build(&library, app_id);
        if let Some(build) = dev_build() {
            return hydra_steam::update::available(installed.or(Some(0)), Some(build));
        }
        let known = CHECKS.with(|c| c.borrow().get(&app_id).copied());
        match known {
            Some(Some(check)) if check.at.elapsed() < CHECK_EVERY => {
                // the appmanifest moved on (an update finished elsewhere)
                check
                    .update
                    .and_then(|latest| hydra_steam::update::available(installed, Some(latest)))
            }
            Some(None) => None,
            _ => {
                self.check_steam_update(app_id, installed, cx);
                None
            }
        }
    }

    fn check_steam_update(&mut self, app_id: u32, installed: Option<u64>, cx: &mut Context<Self>) {
        let Some(account) = crate::services::steam_room::device_account() else {
            return;
        };
        CHECKS.with(|c| c.borrow_mut().insert(app_id, None));
        let weak = cx.entity().downgrade();
        ui_thread::spawn(
            "steam-update-check",
            move || hydra_steam::update::latest_build(&account, app_id, "public"),
            move |result, cx| {
                let update = match result {
                    Ok(latest) => hydra_steam::update::available(installed, latest),
                    Err(error) => {
                        log::warn!("[steam] update check of {app_id}: {}", error.code());
                        None
                    }
                };
                if let Some(build) = update {
                    log::info!("[steam] {app_id}: build {build} is available");
                }
                CHECKS.with(|c| {
                    c.borrow_mut().insert(
                        app_id,
                        Some(Check {
                            at: Instant::now(),
                            update,
                        }),
                    )
                });
                let _ = weak.update(cx, |_, cx| cx.notify());
            },
        );
    }

    pub(crate) fn render_steam_hero(
        &mut self,
        state: SteamHero,
        member: &LibraryGame,
        border: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let build = match state {
            SteamHero::Updating => {
                return outline_button(
                    "hero-steam-updating",
                    Some("download"),
                    Some(tr("game_details.epic_updating")),
                    border,
                )
                .opacity(crate::theme::DISABLED_OPACITY)
                .cursor(gpui::CursorStyle::OperationNotAllowed)
                .into_any_element();
            }
            SteamHero::Available(build) => build,
        };
        let app_id = member.object_id().to_string();
        let update = outline_button(
            "hero-steam-update",
            Some("download"),
            Some(tr("game_details.epic_update")),
            border,
        );
        let update = crate::components::title_tip::title(
            update,
            crate::app::tr_with(
                "settings.steam_room_update_available",
                &[("build", build.to_string().into())],
            ),
        )
        .on_click(cx.listener(move |_: &mut GamePage, _, _, cx| {
            if let Ok(app) = app_id.parse() {
                forget(app);
            }
            steam_downloads::update(&app_id, cx);
            cx.notify();
        }));
        let member = member.clone();
        let play = outline_button(
            "hero-steam-play-anyway",
            Some("play"),
            Some(tr("game_details.epic_play_without_update")),
            border,
        )
        .on_click(cx.listener(move |page: &mut GamePage, _, _, cx| {
            page.launch_member(&member, Default::default(), cx)
        }));
        gpui::div()
            .flex()
            .items_center()
            .gap(gpui::px(16.))
            .child(update)
            .child(play)
            .into_any_element()
    }
}
