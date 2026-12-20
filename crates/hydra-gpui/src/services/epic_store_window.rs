//! Epic's checkout for a free game in an "Epic Games Store" window: the user
//! signs in and places the $0 order there themselves; Hydra only opens the
//! page and learns when the window closes.
//!
//! The profile is kept (`Partitions/epic-store`), so the store sign-in
//! survives for the next free game. Only https navigations are allowed;
//! https popups (a sign-in with another provider) load in the same view.
//! The window is a webview_host.rs host.

use std::cell::RefCell;

use gpui::App;
use hydra_epic::protocol::is_https_navigation;

use super::webview_host::{self, Host, Spec};

const WINDOW_WIDTH: f64 = 1000.0;
const WINDOW_HEIGHT: f64 = 860.0;

thread_local! {
    static OPEN: RefCell<Option<Host>> = const { RefCell::new(None) };
}

fn profile_dir() -> Option<std::path::PathBuf> {
    hydra_db::paths::native_user_data().map(|d| d.join("Partitions").join("epic-store"))
}

/// Opens `url` (an Epic checkout); `on_closed` runs when the user closes
/// the window. A window already open is replaced.
pub fn open(url: String, on_closed: impl FnOnce(&mut App) + 'static, cx: &mut App) {
    if !is_https_navigation(&url) {
        return;
    }
    if let Some(host) = OPEN.with(|o| o.borrow_mut().take()) {
        host.close(cx);
    }
    let spec = Spec {
        title: "Epic Games Store".into(),
        size: (WINDOW_WIDTH, WINDOW_HEIGHT),
        hidden: false,
        overlay: false,
        screen: Some("window.epic_store"),
        surface: "epic_store",
        profile: profile_dir(),
        on_closed: Some(Box::new(move |cx| {
            OPEN.with(|o| o.borrow_mut().take());
            on_closed(cx);
        })),
    };
    let popup_target: std::rc::Rc<RefCell<std::rc::Weak<wry::WebView>>> = Default::default();
    let popup_view = popup_target.clone();
    webview_host::create(
        spec,
        Box::new(move |builder| {
            builder
                .with_url(url)
                .with_navigation_handler(|url: String| is_https_navigation(&url))
                .with_new_window_req_handler(move |url: String, _features| {
                    if is_https_navigation(&url)
                        && let Some(view) = popup_view.borrow().upgrade()
                    {
                        let _ = view.load_url(&url);
                    }
                    wry::NewWindowResponse::Deny
                })
        }),
        cx,
        move |result, _cx| match result {
            Ok(host) => {
                *popup_target.borrow_mut() = std::rc::Rc::downgrade(&host.webview);
                OPEN.with(|o| *o.borrow_mut() = Some(host));
            }
            Err(error) => log::warn!("[epic] store window: {error}"),
        },
    );
}
