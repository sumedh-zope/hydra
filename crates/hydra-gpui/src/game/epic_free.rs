//! Free Epic games the account doesn't have yet: the download modals offer
//! "Get for free on Epic and install". Whether the store's offer is free
//! now is asked once per game for a while (`hydra_store::epic::free_offer`).
//! The click opens Epic's checkout (`epic_store_window`), where the user
//! places the $0 order; when the window closes the Epic library syncs, and
//! once the game is imported its page opens the install.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use gpui::App;
use hydra_store::epic::FreeOffer;

use crate::services::epic;
use crate::ui_thread;

/// How long a store answer is kept.
const OFFER_FOR: Duration = Duration::from_secs(10 * 60);

/// When the store answered, and the free offer (None: not free).
type Answer = (Instant, Option<FreeOffer>);

thread_local! {
    /// Per game: None while loading, else when it was read and the free
    /// offer (None: not free, or the store couldn't say).
    static OFFERS: RefCell<HashMap<String, Option<Answer>>> = RefCell::new(HashMap::new());
    /// Games whose checkout closed: their page opens the install once the
    /// sync imports them.
    static PENDING: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

/// The Epic link the install needs: Hydra signed in, Epic linked and
/// confirmed, installs available.
fn linked() -> Option<String> {
    if !super::epic_install::installation_available() {
        return None;
    }
    let state = epic::state()?;
    if !state.confirmed || state.reason.is_some() {
        return None;
    }
    state.connected().map(|c| c.connection_id.clone())
}

/// The free offer when the row shows for an Epic game without an Epic
/// import: Epic linked, and the store's offer costs nothing now. Asks the
/// store when there's no fresh answer; `redraw` runs once it's in. None
/// while asking.
pub(crate) fn offered(
    shop: &str,
    object_id: &str,
    redraw: impl FnOnce(&mut App) + Send + 'static,
) -> Option<FreeOffer> {
    if shop != "epic" || linked().is_none() {
        return None;
    }
    let known = OFFERS.with(|o| o.borrow().get(object_id).cloned());
    match known {
        Some(Some((at, offer))) if at.elapsed() < OFFER_FOR => offer,
        Some(None) => None,
        _ => {
            let id = object_id.to_string();
            OFFERS.with(|o| o.borrow_mut().insert(id.clone(), None));
            ui_thread::spawn(
                "epic-free-offer",
                {
                    let id = id.clone();
                    move || hydra_store::epic::free_offer(&hydra_store::http_client(), &id)
                },
                move |result, cx| {
                    let offer = result
                        .inspect_err(|error| log::warn!("[epic] free offer of {id}: {error}"))
                        .ok()
                        .flatten();
                    OFFERS.with(|o| o.borrow_mut().insert(id, Some((Instant::now(), offer))));
                    redraw(cx);
                },
            );
            None
        }
    }
}

/// UI thread: opens Epic's checkout for the offer. When the user closes the
/// window, the Epic library syncs and the game waits for its install.
pub(crate) fn get(object_id: &str, offer: &FreeOffer, cx: &mut App) {
    let Some(connection_id) = linked() else {
        return;
    };
    let id = object_id.to_string();
    log::info!("[epic] checkout opened for free offer of {id}");
    crate::services::epic_store_window::open(
        offer.checkout_url(),
        move |cx| {
            log::info!("[epic] checkout closed for {id}; syncing the library");
            PENDING.with(|p| p.borrow_mut().insert(id.clone()));
            // forget the answer: owned now, or still to get
            OFFERS.with(|o| o.borrow_mut().remove(&id));
            epic::start_sync(&connection_id, move |error| {
                log::warn!("[epic] library sync after the checkout: {error}");
                PENDING.with(|p| p.borrow_mut().remove(&id));
            });
            let _ = cx;
        },
        cx,
    );
}

/// Whether the game's checkout closed and its install is still to open.
pub(crate) fn pending(object_id: &str) -> bool {
    PENDING.with(|p| p.borrow().contains(object_id))
}

/// The install opened (or isn't wanted any more).
pub(crate) fn clear(object_id: &str) {
    PENDING.with(|p| p.borrow_mut().remove(object_id));
}
