//! The Options "Steam branch" row: which branch (beta) the installed game
//! is on, and a menu of the branches Steam offers for it to switch to,
//! with "Enter a beta password…" for a private one.
//!
//! The list comes over the shared Steam session (`hydra_steam::shared`); a
//! switch is an install on the new branch through the download queue
//! (`steam_downloads::queue_branch`), so only the files that differ
//! download and the appmanifest's `BetaKey` records it for the Steam
//! client too. A password goes to Steam once; Hydra keeps only the key
//! Steam returns (`hydra_steam::branches`), so the branch's updates and
//! repairs work later without it.
//!
//! `HYDRA_DEV_STEAM_BRANCHES=public,beta,staff*` stands in for Steam's list
//! (`*`: locked, and its own name is its password), to look at the menu and
//! the password dialog without Steam.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{App, Bounds, Pixels, SharedString};
use hydra_steam::branches::BranchInfo;

use crate::app::{tr, tr_with};
use crate::components::{dropdown, prompt, toast};
use crate::services::{steam_downloads, steam_room};
use crate::ui_thread;

/// The menu's item ids (its ids are static): one per branch.
const BRANCH_IDS: [&str; 16] = [
    "steam-branch-0",
    "steam-branch-1",
    "steam-branch-2",
    "steam-branch-3",
    "steam-branch-4",
    "steam-branch-5",
    "steam-branch-6",
    "steam-branch-7",
    "steam-branch-8",
    "steam-branch-9",
    "steam-branch-10",
    "steam-branch-11",
    "steam-branch-12",
    "steam-branch-13",
    "steam-branch-14",
    "steam-branch-15",
];
const PASSWORD_ID: &str = "steam-branch-password";

/// A loaded list and when it came.
type Loaded = (Instant, Vec<BranchInfo>);

/// How long a loaded list stands for [`cached`].
const LIST_FOR: Duration = Duration::from_secs(10 * 60);

thread_local! {
    /// [`cached`]'s lists by app id: loaded, or loading (None).
    static LISTS: RefCell<HashMap<u32, Option<Loaded>>> =
        RefCell::new(HashMap::new());
    /// Dev: the locked branches unlocked this run.
    static DEV_UNLOCKED: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

/// The branch the installed game is on (`public` when it isn't installed in
/// a Steam library Hydra sees).
pub(crate) fn current(app_id: u32) -> String {
    steam_downloads::library_of(app_id)
        .map(|library| hydra_steam::appmanifest::read_branch(&library, app_id))
        .unwrap_or_else(|| "public".to_string())
}

/// How a branch reads: "Public" for `public`, else its name and the
/// developer's description.
pub(crate) fn label(branch: &str, description: Option<&str>) -> SharedString {
    if branch == "public" {
        return tr("settings.steam_room_branch_public");
    }
    match description {
        Some(description) => format!("{branch} · {description}").into(),
        None => branch.to_string().into(),
    }
}

/// `HYDRA_DEV_STEAM_BRANCHES`, when set.
fn dev_branches() -> Option<Vec<BranchInfo>> {
    let list = std::env::var("HYDRA_DEV_STEAM_BRANCHES").ok()?;
    let unlocked = DEV_UNLOCKED.with(|u| u.borrow().clone());
    Some(
        list.split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| {
                let locked = name.ends_with('*');
                let name = name.trim_end_matches('*').to_ascii_lowercase();
                BranchInfo {
                    unlocked: locked && unlocked.contains(&name),
                    description: (name == "beta").then(|| "Open beta".to_string()),
                    build_id: None,
                    password_required: locked,
                    name,
                }
            })
            .filter(|b| !b.password_required || b.unlocked)
            .collect(),
    )
}

/// Dev: a locked branch's password is its own name.
fn dev_unlock(password: &str) -> Option<Result<Vec<String>, &'static str>> {
    let list = std::env::var("HYDRA_DEV_STEAM_BRANCHES").ok()?;
    let name = password.trim().to_ascii_lowercase();
    let locked = list
        .split(',')
        .map(str::trim)
        .any(|b| b.ends_with('*') && b.trim_end_matches('*').eq_ignore_ascii_case(&name));
    if !locked {
        return Some(Err("steam-wrong-branch-password"));
    }
    DEV_UNLOCKED.with(|u| u.borrow_mut().insert(name.clone()));
    Some(Ok(vec![name]))
}

/// Loads the game's branches on a worker; `done` gets them, or an error
/// code, on the UI thread.
pub(crate) fn load(
    app_id: u32,
    done: impl FnOnce(Result<Vec<BranchInfo>, &'static str>, &mut App) + Send + 'static,
) {
    let dev = dev_branches();
    let account = steam_room::device_account();
    ui_thread::spawn(
        "steam-branches",
        move || {
            if let Some(list) = dev {
                return Ok(list);
            }
            let account = account.ok_or("steam-sign-in-required")?;
            let state_dir = steam_downloads::state_dir(app_id);
            hydra_steam::shared::with_shared(&account, |session| {
                session.branches(app_id, &state_dir)
            })
            .map_err(|error| error.code())
        },
        done,
    );
}

/// UI thread: the game's branches for a view that renders them in place
/// (Big Picture), loading them when none are fresh; `redraw` runs once
/// they are in. Empty while loading, or when Steam couldn't list them.
pub(crate) fn cached(
    app_id: u32,
    redraw: impl FnOnce(&mut App) + Send + 'static,
) -> Vec<BranchInfo> {
    let known = LISTS.with(|l| l.borrow().get(&app_id).cloned());
    match known {
        Some(Some((at, list))) if at.elapsed() < LIST_FOR => list,
        Some(None) => Vec::new(),
        _ => {
            LISTS.with(|l| l.borrow_mut().insert(app_id, None));
            load(app_id, move |result, cx| {
                let list = result.unwrap_or_else(|code| {
                    log::warn!("[steam] branches of {app_id}: {code}");
                    Vec::new()
                });
                LISTS.with(|l| l.borrow_mut().insert(app_id, Some((Instant::now(), list))));
                redraw(cx);
            });
            Vec::new()
        }
    }
}

/// Queues the switch of the installed game to `branch`. Err(code), for
/// the caller's own toast (Big Picture shows its own).
pub(crate) fn switch(app_id: &str, branch: &str) -> Result<(), &'static str> {
    steam_downloads::queue_branch(app_id, branch)
}

fn switch_with_toast(app_id: &str, branch: &str, cx: &mut App) {
    match switch(app_id, branch) {
        Ok(()) => toast::success(
            tr_with(
                "settings.steam_room_branch_started",
                &[("branch", label(branch, None).to_string().into())],
            ),
            cx,
        ),
        Err(code) => error_toast(code, cx),
    }
}

fn error_toast(code: &str, cx: &mut App) {
    log::warn!("[steam] branch: {code}");
    toast::error(tr(&format!("settings.{}", steam_room::error_key(code))), cx);
}

/// UI thread: the row's "Change": the branch menu opens at `anchor` once
/// the list is in.
pub(crate) fn choose(app_id: String, anchor: Option<Bounds<Pixels>>, _cx: &mut App) {
    let Ok(app) = app_id.parse::<u32>() else {
        return;
    };
    load(app, move |result, cx| match result {
        Ok(list) => show_menu(app_id, list, anchor, cx),
        Err(code) => error_toast(code, cx),
    });
}

fn show_menu(app_id: String, list: Vec<BranchInfo>, anchor: Option<Bounds<Pixels>>, cx: &mut App) {
    let Some(anchor) = anchor else { return };
    let Ok(app) = app_id.parse::<u32>() else {
        return;
    };
    let on = current(app);
    let list: Vec<BranchInfo> = list.into_iter().take(BRANCH_IDS.len()).collect();
    let mut items: Vec<dropdown::Item> = list
        .iter()
        .zip(BRANCH_IDS)
        .map(|(branch, id)| {
            let icon = if branch.password_required {
                "unlock"
            } else {
                "stack"
            };
            dropdown::Item::new(id, label(&branch.name, branch.description.as_deref()), icon)
                .checked(branch.name == on)
        })
        .collect();
    items.push(dropdown::Item::new(
        PASSWORD_ID,
        tr("settings.steam_room_branch_password_item"),
        "key",
    ));
    dropdown::show(
        items,
        anchor,
        dropdown::Align::End,
        move |id, _, cx| {
            if id == PASSWORD_ID {
                ask_password(app_id.clone(), anchor, cx);
                return;
            }
            let Some(branch) = BRANCH_IDS
                .iter()
                .position(|b| *b == id)
                .and_then(|index| list.get(index))
            else {
                return;
            };
            if branch.name != on {
                switch_with_toast(&app_id, &branch.name, cx);
            }
        },
        cx,
    );
}

/// The beta password dialog; a password that unlocks a branch reopens the
/// menu with it.
fn ask_password(app_id: String, anchor: Bounds<Pixels>, cx: &mut App) {
    prompt::show(
        prompt::Prompt {
            title: tr("settings.steam_room_branch_password_title"),
            description: Some(tr("settings.steam_room_branch_password_description")),
            body: None,
            label: tr("settings.steam_room_branch_password_label"),
            placeholder: SharedString::default(),
            text: String::new(),
            confirm_label: tr("settings.steam_room_branch_unlock"),
            confirm_icon: None,
            cancel_label: tr("settings.steam_room_branch_cancel"),
            max_len: Some(128),
            needs_text: true,
            submit_on_enter: true,
            on_submit: Rc::new(move |password, _, cx| unlock(app_id.clone(), password, anchor, cx)),
        },
        cx,
    );
}

fn unlock(app_id: String, password: String, anchor: Bounds<Pixels>, cx: &mut App) {
    let Ok(app) = app_id.parse::<u32>() else {
        return;
    };
    prompt::set_busy(true, tr("settings.steam_room_branch_unlocking"), cx);
    let account = steam_room::device_account();
    let dev = dev_unlock(&password);
    ui_thread::spawn(
        "steam-branch-unlock",
        move || {
            if let Some(result) = dev {
                return result;
            }
            let account = account.ok_or("steam-sign-in-required")?;
            let state_dir = steam_downloads::state_dir(app);
            hydra_steam::shared::with_shared(&account, |session| {
                session.unlock_branch(app, &password, &state_dir)
            })
            .map_err(|error| error.code())
        },
        move |result, cx| match result {
            Ok(names) => {
                prompt::close(cx);
                toast::success(
                    tr_with(
                        "settings.steam_room_branch_unlocked",
                        &[("branches", names.join(", ").into())],
                    ),
                    cx,
                );
                choose(app_id, Some(anchor), cx);
            }
            Err(code) => {
                prompt::set_busy(false, tr("settings.steam_room_branch_unlock"), cx);
                prompt::set_error(tr(&format!("settings.{}", steam_room::error_key(code))), cx);
            }
        },
    );
}
