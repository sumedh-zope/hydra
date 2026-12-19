//! The hero's Steam update buttons: "Update" and "Play without updating",
//! for a Steam game installed in a Steam library when Steam has a newer
//! build than its appmanifest records, or the account owns DLC the install
//! lacks.
//!
//! The check runs on a worker over the Steam session the app's reads share
//! (`hydra_steam::shared`, with Hydra's own Steam sign-in; the game page
//! sync on the same page uses it too). Its answer is kept for
//! [`CHECK_EVERY`] per app. The update itself goes through the
//! download queue (`steam_downloads::update`), which also installs owned
//! DLC the game lacks. `HYDRA_DEV_STEAM_UPDATE=<build>` and
//! `HYDRA_DEV_STEAM_NEW_DLC=<count>` pretend Steam has that build or that
//! many new DLC for any installed Steam game, to look at the buttons
//! without Steam.
//!
//! The hero asks every frame, so what the appmanifest says (which library
//! holds the game, Steam busy with it, its build and branch) is read once
//! and kept ([`Local`]) until the install watcher sees a Steam file change
//! (`steam_install_watch::generation`), the game's download record moves
//! on, or [`LOCAL_TTL`] passes. Searching every library for a manifest
//! took ~14 ms, the whole frame.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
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

/// How long a failed check stands before the next try (the network or the
/// session may be back).
const RETRY_FAILED: Duration = Duration::from_secs(60);

/// How long a read of an appmanifest stands without a change the watcher
/// saw (a folder it doesn't watch).
const LOCAL_TTL: Duration = Duration::from_secs(60);

/// What Steam's files say about an app on this PC.
#[derive(Clone)]
struct Local {
    /// The library whose `steamapps` holds its appmanifest.
    library: Option<std::path::PathBuf>,
    /// Steam itself is updating it.
    steam_updating: bool,
    installed: Option<u64>,
    branch: String,
}

/// A [`Local`] and what it was read under.
struct LocalRead {
    local: Local,
    generation: u64,
    /// The game's download status then (a finished install or update
    /// rewrote the appmanifest).
    status: Option<String>,
    at: Instant,
}

/// One app's last check.
#[derive(Clone)]
struct Check {
    at: Instant,
    /// How long it stands: [`CHECK_EVERY`], [`RETRY_FAILED`] after an error.
    stands: Duration,
    /// The branch it was for (a branch switch asks again).
    branch: String,
    /// Steam's current build.
    latest: Option<u64>,
    /// Owned DLC the install lacks.
    new_dlc: usize,
}

/// What Update brings: a newer build, owned DLC not installed yet, or both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offer {
    pub build: Option<u64>,
    pub new_dlc: usize,
}

impl Offer {
    fn of(installed: Option<u64>, latest: Option<u64>, new_dlc: usize) -> Option<Offer> {
        let build = hydra_steam::update::available(installed, latest);
        (build.is_some() || new_dlc > 0).then_some(Offer { build, new_dlc })
    }

    /// The Update button's tooltip.
    fn describe(&self) -> String {
        let build = self.build.map(|build| {
            crate::app::tr_with(
                "settings.steam_room_update_available",
                &[("build", build.to_string().into())],
            )
            .to_string()
        });
        let dlc = (self.new_dlc > 0).then(|| {
            crate::app::tr_with(
                "settings.steam_room_update_new_dlc",
                &[("count", self.new_dlc.to_string().into())],
            )
            .to_string()
        });
        [build, dlc]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

thread_local! {
    /// Checks by app id: done, or running (None).
    static CHECKS: RefCell<HashMap<u32, Option<Check>>> = RefCell::new(HashMap::new());
    /// By app id, bumped by [`forget`]: a check of that app that started
    /// before keeps its answer to itself.
    static FORGOTTEN: RefCell<HashMap<u32, u64>> = RefCell::new(HashMap::new());
    /// Steam's files by app id, read under the watcher's generation.
    static LOCALS: RefCell<HashMap<u32, LocalRead>> = RefCell::new(HashMap::new());
    /// [`installed`]'s reads by app id.
    static INSTALLED: RefCell<HashMap<u32, InstalledRead>> = RefCell::new(HashMap::new());
}

/// What [`installed`] found (the library and branch), under which watcher
/// generation, when.
type InstalledRead = (Option<(PathBuf, String)>, u64, Instant);

/// The library holding `app_id`'s appmanifest and the branch the install
/// is on, for views that render every frame (the options' and Big
/// Picture's danger zones): read again only after a Steam file change the
/// watcher saw, or [`LOCAL_TTL`].
pub(crate) fn installed(app_id: u32) -> Option<(PathBuf, String)> {
    let generation = crate::services::steam_install_watch::generation();
    if let Some(found) = INSTALLED.with(|i| {
        i.borrow()
            .get(&app_id)
            .filter(|(_, at_generation, at)| {
                *at_generation == generation && at.elapsed() < LOCAL_TTL
            })
            .map(|(found, ..)| found.clone())
    }) {
        return found;
    }
    let found = steam_downloads::library_of(app_id).map(|library| {
        let branch = hydra_steam::appmanifest::read_branch(&library, app_id);
        (library, branch)
    });
    INSTALLED.with(|i| {
        i.borrow_mut()
            .insert(app_id, (found.clone(), generation, Instant::now()))
    });
    found
}

impl LocalRead {
    /// Whether nothing that could change the read happened since.
    fn current(&self, generation: u64, status: Option<&str>) -> bool {
        self.generation == generation
            && self.status.as_deref() == status
            && self.at.elapsed() < LOCAL_TTL
    }
}

/// What Steam's files say about `app_id`, read again only after a change.
fn local(app_id: u32, member: &LibraryGame) -> Local {
    let generation = crate::services::steam_install_watch::generation();
    let status = member
        .download()
        .and_then(|d| d.get("status"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let kept = LOCALS.with(|l| {
        l.borrow().get(&app_id).and_then(|read| {
            read.current(generation, status.as_deref())
                .then(|| read.local.clone())
        })
    });
    if let Some(local) = kept {
        return local;
    }
    let library = steam_downloads::library_of(app_id);
    let local = match &library {
        Some(library) => Local {
            steam_updating: hydra_steam::appmanifest::read_state_flags(library, app_id)
                .is_some_and(|flags| flags & hydra_steam::appmanifest::STEAM_UPDATING != 0),
            installed: hydra_steam::update::installed_build(library, app_id),
            branch: hydra_steam::appmanifest::read_branch(library, app_id),
            library: Some(library.clone()),
        },
        None => Local {
            library: None,
            steam_updating: false,
            installed: None,
            branch: String::new(),
        },
    };
    LOCALS.with(|l| {
        l.borrow_mut().insert(
            app_id,
            LocalRead {
                local: local.clone(),
                generation,
                status,
                at: Instant::now(),
            },
        )
    });
    local
}

/// `HYDRA_DEV_STEAM_UPDATE=<build>` and `HYDRA_DEV_STEAM_NEW_DLC=<count>`.
fn dev_offer(installed: Option<u64>) -> Option<Option<Offer>> {
    let number = |name: &str| std::env::var(name).ok()?.trim().parse::<u64>().ok();
    let build = number("HYDRA_DEV_STEAM_UPDATE");
    let dlc = number("HYDRA_DEV_STEAM_NEW_DLC");
    (build.is_some() || dlc.is_some())
        .then(|| Offer::of(installed.or(Some(0)), build, dlc.unwrap_or(0) as usize))
}

/// Forgets the app's check (its update was queued, or finished, or its
/// branch changes).
pub(crate) fn forget(app_id: u32) {
    CHECKS.with(|c| c.borrow_mut().remove(&app_id));
    LOCALS.with(|l| l.borrow_mut().remove(&app_id));
    INSTALLED.with(|i| i.borrow_mut().remove(&app_id));
    FORGOTTEN.with(|f| *f.borrow_mut().entry(app_id).or_default() += 1);
}

/// What the hero shows instead of Play for a Steam game.
pub enum SteamHero {
    /// Its update downloads or waits in the queue: a disabled "Updating…".
    Updating,
    /// "Update" (its tooltip says what it brings) and "Play without
    /// updating".
    Available(Offer),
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

/// What a hero (desktop or Big Picture) shows for `member` in place of
/// Play, starting an update check when none is fresh; `redraw` runs on the
/// UI thread once it answers. None: Play (no update, or not known yet).
pub(crate) fn hero_state(
    member: &LibraryGame,
    redraw: impl FnOnce(&mut gpui::App) + Send + 'static,
) -> Option<SteamHero> {
    if member.shop() != "steam" || member.flag("isDeleted") {
        return None;
    }
    if updating(member) {
        return Some(SteamHero::Updating);
    }
    offer(member, redraw).map(SteamHero::Available)
}

/// What an update would bring, when anything.
fn offer(
    member: &LibraryGame,
    redraw: impl FnOnce(&mut gpui::App) + Send + 'static,
) -> Option<Offer> {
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
    // `branch`: the one the install is on (a beta the Steam client chose
    // stays)
    let Local {
        library,
        steam_updating,
        installed,
        branch,
    } = local(app_id, member);
    let library = library?;
    // Steam itself is updating it
    if steam_updating {
        return None;
    }
    if let Some(offer) = dev_offer(installed) {
        return offer;
    }
    let known = CHECKS.with(|c| c.borrow().get(&app_id).cloned());
    match known {
        Some(Some(check)) if check.at.elapsed() < check.stands && check.branch == branch => {
            // against the appmanifest now (an update may have finished
            // elsewhere since)
            Offer::of(installed, check.latest, check.new_dlc)
        }
        Some(None) => None,
        _ => {
            check(app_id, library, branch, installed, redraw);
            None
        }
    }
}

fn check(
    app_id: u32,
    library: std::path::PathBuf,
    branch: String,
    installed: Option<u64>,
    redraw: impl FnOnce(&mut gpui::App) + Send + 'static,
) {
    let Some(account) = crate::services::steam_room::device_account() else {
        return;
    };
    CHECKS.with(|c| c.borrow_mut().insert(app_id, None));
    let forgotten = |app_id: u32| FORGOTTEN.with(|f| f.borrow().get(&app_id).copied());
    let asked_at = forgotten(app_id);
    let branch_asked = branch.clone();
    ui_thread::spawn(
        "steam-update-check",
        move || {
            hydra_steam::shared::with_shared(&account, |session| {
                session.check_update(&library, app_id, &branch_asked)
            })
        },
        move |result, cx| {
            let (latest, new_dlc, stands) = match result {
                Ok(latest) => (latest.build, latest.new_dlc.len(), CHECK_EVERY),
                Err(error) => {
                    log::warn!("[steam] update check of {app_id}: {}", error.code());
                    (None, 0, RETRY_FAILED)
                }
            };
            // forgotten while it ran (an update queued or done, a branch
            // switch): the next frame asks again
            if forgotten(app_id) != asked_at {
                redraw(cx);
                return;
            }
            if let Some(offer) = Offer::of(installed, latest, new_dlc) {
                log::info!("[steam] {app_id}: update available {offer:?}");
            }
            CHECKS.with(|c| {
                c.borrow_mut().insert(
                    app_id,
                    Some(Check {
                        at: Instant::now(),
                        stands,
                        branch,
                        latest,
                        new_dlc,
                    }),
                )
            });
            redraw(cx);
        },
    );
}

/// The Update button's work: the check is dropped (the next one asks Steam
/// again) and the update queued. Err(code) for the caller's toast.
pub(crate) fn start_update(app_id: &str) -> Result<(), &'static str> {
    if let Ok(app) = app_id.parse() {
        forget(app);
    }
    steam_downloads::queue_update(app_id)
}

impl GamePage {
    /// The desktop hero's Steam state (see [`hero_state`]).
    pub(crate) fn steam_hero(
        &mut self,
        member: &LibraryGame,
        cx: &mut Context<Self>,
    ) -> Option<SteamHero> {
        let weak = cx.entity().downgrade();
        hero_state(member, move |cx| {
            let _ = weak.update(cx, |_, cx| cx.notify());
        })
    }

    pub(crate) fn render_steam_hero(
        &mut self,
        state: SteamHero,
        member: &LibraryGame,
        border: gpui::Rgba,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let offer = match state {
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
            SteamHero::Available(offer) => offer,
        };
        let app_id = member.object_id().to_string();
        let update = outline_button(
            "hero-steam-update",
            Some("download"),
            Some(tr("game_details.epic_update")),
            border,
        );
        let update = crate::components::title_tip::title(update, offer.describe()).on_click(
            cx.listener(move |_: &mut GamePage, _, _, cx| {
                steam_downloads::update(&app_id, cx);
                cx.notify();
            }),
        );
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

#[cfg(test)]
mod tests {
    use super::*;

    fn read(generation: u64, status: Option<&str>, age: Duration) -> LocalRead {
        LocalRead {
            local: Local {
                library: None,
                steam_updating: false,
                installed: Some(1),
                branch: "public".into(),
            },
            generation,
            status: status.map(str::to_string),
            at: Instant::now().checked_sub(age).unwrap(),
        }
    }

    #[test]
    fn a_kept_read_stands_until_a_change() {
        let kept = read(3, Some("active"), Duration::ZERO);
        assert!(kept.current(3, Some("active")));
        // the watcher saw a Steam file change
        assert!(!kept.current(4, Some("active")));
        // the download finished (it rewrote the appmanifest)
        assert!(!kept.current(3, Some("complete")));
        assert!(!kept.current(3, None));
        // too old
        assert!(!read(3, None, LOCAL_TTL + Duration::from_secs(1)).current(3, None));
    }

    #[test]
    fn an_offer_needs_a_newer_build_or_new_dlc() {
        assert_eq!(Offer::of(Some(10), Some(10), 0), None);
        assert_eq!(
            Offer::of(Some(10), Some(11), 0),
            Some(Offer {
                build: Some(11),
                new_dlc: 0
            })
        );
        assert_eq!(
            Offer::of(Some(10), Some(10), 2),
            Some(Offer {
                build: None,
                new_dlc: 2
            })
        );
    }
}
