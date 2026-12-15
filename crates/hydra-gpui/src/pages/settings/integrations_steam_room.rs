//! The "Steam on this device" card: Hydra's own Steam sign-in
//! (services/steam_room.rs), shown while its switch is on. Unlike the Steam
//! card above it, it needs no Hydra account: the sign-in stays on this
//! device, for installing Steam games without the Steam client's window.

use gpui::{App, SharedString};

use super::{Card, Profile, Tone, action, t};
use crate::components::button::ButtonTheme;
use crate::components::modal::{self, Confirm};
use crate::components::toast;
use crate::services::steam_room;

pub(super) fn on_action(action: &str, cx: &mut App) {
    match action {
        "sign-in" => crate::steam_sign_in_window::open(cx),
        "sign-out" => confirm_sign_out(cx),
        _ => {}
    }
}

fn confirm_sign_out(cx: &mut App) {
    modal::confirm(
        Confirm::new(
            t("steam_room_sign_out_confirm_title"),
            t("steam_room_sign_out_confirm_description"),
            t("steam_room_sign_out"),
            t("cancel"),
            true,
            |_, cx| {
                steam_room::sign_out(cx);
                toast::success(t("steam_room_signed_out"), cx);
            },
        ),
        cx,
    );
}

/// The card, or None while the switch is off.
pub(super) fn card() -> Option<Card> {
    if !steam_room::enabled() {
        return None;
    }
    let signed = steam_room::signed();
    let mut card = Card {
        id: "steam-room",
        title: t("steam_room"),
        status: t(if signed.is_some() {
            "steam_room_status_signed_in"
        } else {
            "integration_status_not_connected"
        }),
        tone: if signed.is_some() {
            Tone::Success
        } else {
            Tone::Neutral
        },
        loading: false,
        actions: Vec::new(),
        description: None,
        profile: None,
        messages: Vec::new(),
        hint: None,
        note: None,
        plain: None,
        progress: None,
    };
    match signed {
        Some(signed) => {
            card.profile = Some(Profile {
                avatar: None,
                username: signed.account_name.into(),
                meta: signed
                    .steam_id
                    .map(|id| SharedString::from(format!("SteamID {id}")))
                    .unwrap_or_default(),
            });
            card.actions.push(action(
                "sign-out",
                t("steam_room_sign_out"),
                ButtonTheme::Danger,
                "",
                true,
            ));
        }
        None => {
            card.description = Some(t("steam_room_description"));
            card.actions.push(action(
                "sign-in",
                t("steam_room_sign_in"),
                ButtonTheme::Primary,
                "link",
                true,
            ));
        }
    }
    Some(card)
}
