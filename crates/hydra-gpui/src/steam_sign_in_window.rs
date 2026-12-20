//! The Steam sign-in window for Hydra's own Steam client (hydra-steam): a
//! 560x620 modal dialog over the main window, laid out like the
//! RetroAchievements one.
//!
//! - **QR code** first: Steam's challenge drawn as a code for the Steam
//!   mobile app. A new code replaces it whenever Steam rotates the
//!   challenge; once scanned, the window asks for the approval in the app.
//! - **Account name and password** as the fallback, then **Steam Guard**: a
//!   code from the app or email, or an approval in the app, whichever comes
//!   first.
//!
//! A finished sign-in is saved by services/steam_room.rs (the token sealed,
//! never the password) and the window closes. Closing it stops whatever is
//! still waiting on Steam.
//!
//! HYDRA_DEV_STEAM_SIGN_IN=<seconds>: opens the window that long after the
//! main one. HYDRA_DEV_STEAM_SIGN_IN_STEP=qr|scanned|password|guard|error:
//! shows that step with made-up data and never contacts Steam.

use std::cell::RefCell;
use std::sync::Arc;

use gpui::{
    AnyWindowHandle, App, AppContext, Bounds, Context, Entity, FocusHandle, Focusable,
    InteractiveElement, IntoElement, ParentElement, Render, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, TitlebarOptions, Window, WindowBounds, WindowKind,
    WindowOptions, actions, div, img, prelude::FluentBuilder, px, size, svg,
};
use gpui_elements::editable_text::{EditableTextState, TextChanged};
use hydra_steam::Cancel;
use hydra_steam::account::{Account, CodeSource, GuardStep, PasswordSignIn, PasswordStep};
use hydra_steam::qr::{self, Modules, QrEvent};

use crate::app::{self, tr};
use crate::assets::icon;
use crate::components::button::{ButtonTheme, button};
use crate::components::text_field::{FieldTheme, field, text_state};
use crate::components::toast;
use crate::services::steam_room;
use crate::theme::{self, hex};
use crate::ui_thread;

actions!(steam_sign_in_window, [FocusPrevious]);

pub fn key_bindings() -> Vec<gpui::KeyBinding> {
    vec![gpui::KeyBinding::new(
        "shift-tab",
        FocusPrevious,
        Some("SteamSignIn"),
    )]
}

thread_local! {
    static OPEN: RefCell<Option<(AnyWindowHandle, Entity<SteamSignIn>)>> =
        const { RefCell::new(None) };
}

fn t(key: &str) -> SharedString {
    tr(&format!("settings.{key}"))
}

const CONTENT_WIDTH: f32 = 560.;
const CONTENT_HEIGHT: f32 = 620.;
const BORDER_WIDTH: f32 = 1.;
/// The QR code's side on screen.
const QR_SIDE: f32 = 232.;

#[derive(Clone)]
enum Step {
    Qr {
        /// None until Steam sends the first code
        code: Option<Arc<RenderImage>>,
        scanned: bool,
    },
    Password,
    Guard {
        step: Arc<GuardStep>,
        source: Option<CodeSource>,
        approval: bool,
    },
    /// HYDRA_DEV_STEAM_SIGN_IN_STEP=guard: the step without Steam
    GuardPreview,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Password,
    Code,
}

pub struct SteamSignIn {
    step: Step,
    name: Entity<EditableTextState>,
    password: Entity<EditableTextState>,
    code: Entity<EditableTextState>,
    password_revealed: bool,
    submitting: bool,
    error: Option<SharedString>,
    /// Stops the QR polling or the Guard approval wait
    waiting: Option<Cancel>,
    focus: FocusHandle,
    focused_for: Option<&'static str>,
    _subs: Vec<gpui::Subscription>,
}

/// Focus the open window, else create it.
pub fn open(cx: &mut App) {
    let open = OPEN.with(|o| o.borrow().clone());
    if let Some((window, _)) = open {
        if window.update(cx, |_, window, _| window.activate()).is_ok() {
            return;
        }
        OPEN.with(|o| o.borrow_mut().take());
    }
    if crate::shell::main_window(cx).is_none() {
        return;
    }
    let custom = crate::components::window_title_bar::has_custom_title_bar();
    let (width, height) = if custom {
        (
            CONTENT_WIDTH + BORDER_WIDTH * 2.,
            CONTENT_HEIGHT + crate::components::window_title_bar::HEIGHT + BORDER_WIDTH * 2.,
        )
    } else {
        (CONTENT_WIDTH, CONTENT_HEIGHT)
    };
    let bounds = Bounds::centered(None, size(px(width), px(height)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Hydra".into()),
            appears_transparent: custom,
            traffic_light_position: None,
        }),
        kind: WindowKind::Dialog,
        is_resizable: false,
        is_minimizable: custom,
        window_decorations: crate::services::prefs::window_decorations(),
        app_id: Some(crate::services::taskbar_identity::APP_ID.into()),
        ..Default::default()
    };
    let result = crate::services::taskbar_identity::open_window(cx, options, |window, cx| {
        window.on_window_should_close(cx, |_, cx| {
            if let Some((_, entity)) = OPEN.with(|o| o.borrow_mut().take()) {
                entity.update(cx, |w, _| w.stop_waiting());
            }
            focus_main(cx);
            true
        });
        crate::services::analytics::watch(window, "window.steam_sign_in", cx);
        cx.new(|cx| SteamSignIn::new(window, cx))
    });
    match result {
        Ok(handle) => {
            if let Ok(entity) = handle.entity(cx) {
                OPEN.with(|o| *o.borrow_mut() = Some((handle.into(), entity.clone())));
                entity.update(cx, |w, cx| w.start(cx));
            }
        }
        Err(error) => log::error!("Steam sign-in window: {error}"),
    }
}

/// Close the window (deferred), stopping what waits on Steam. Safe to call
/// from inside an update of the window itself (a finished sign-in does):
/// the entity is only touched once that update has ended.
pub fn close(cx: &mut App) {
    if let Some((window, entity)) = OPEN.with(|o| o.borrow_mut().take()) {
        cx.defer(move |cx| {
            entity.update(cx, |w, _| w.stop_waiting());
            let _ = window.update(cx, |_, window, _| window.remove_window());
            focus_main(cx);
        });
    }
}

/// HYDRA_DEV_STEAM_SIGN_IN=<seconds>: the window opens that long after the
/// main one.
pub fn dev_hook(cx: &mut App) {
    let Some(seconds) = std::env::var("HYDRA_DEV_STEAM_SIGN_IN")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
    else {
        return;
    };
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(std::time::Duration::from_secs_f32(seconds))
            .await;
        let _ = cx.update(open);
    })
    .detach();
}

fn focus_main(cx: &mut App) {
    if let Some(main) = crate::shell::main_window(cx) {
        cx.defer(move |cx| {
            let _ = main.update(cx, |_, window, _| window.activate());
        });
    }
}

fn preview_step() -> Option<String> {
    std::env::var("HYDRA_DEV_STEAM_SIGN_IN_STEP")
        .ok()
        .filter(|s| !s.is_empty())
}

/// The code as an image GPUI draws: black on white, BGRA.
fn code_image(url: &str) -> Option<Arc<RenderImage>> {
    let modules = Modules::of(url)?;
    // whole pixels a module, at about QR_SIDE on a 2x screen
    let scale = ((QR_SIDE * 2.) as usize / (modules.width + 4)).max(1);
    let (side, mut pixels) = modules.rgba(scale, 2);
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(side as u32, side as u32, pixels)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// Runs a sign-in on its own thread (they block on Steam), then `done` on
/// the window.
fn on_thread<T: Send + 'static>(
    weak: gpui::WeakEntity<SteamSignIn>,
    work: impl FnOnce() -> T + Send + 'static,
    done: impl FnOnce(&mut SteamSignIn, T, &mut Context<SteamSignIn>) + Send + 'static,
) {
    std::thread::Builder::new()
        .name("steam-sign-in".into())
        .spawn(move || {
            let value = work();
            ui_thread::invoke(move |cx| {
                let _ = weak.update(cx, |w, cx| {
                    done(w, value, cx);
                    cx.notify();
                });
            });
        })
        .ok();
}

impl SteamSignIn {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = text_state(cx);
        let password = text_state(cx);
        let code = text_state(cx);
        let subs = [&name, &password, &code]
            .into_iter()
            .map(|state| {
                cx.subscribe(state, |w: &mut SteamSignIn, _, _: &TextChanged, cx| {
                    if !w.submitting {
                        w.error = None;
                    }
                    cx.notify();
                })
            })
            .collect();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        SteamSignIn {
            step: Step::Qr {
                code: None,
                scanned: false,
            },
            name,
            password,
            code,
            password_revealed: false,
            submitting: false,
            error: None,
            waiting: None,
            focus,
            focused_for: None,
            _subs: subs,
        }
    }

    fn text(&self, which: Field, cx: &App) -> String {
        match which {
            Field::Name => self.name.read(cx),
            Field::Password => self.password.read(cx),
            Field::Code => self.code.read(cx),
        }
        .as_str()
        .to_string()
    }

    fn stop_waiting(&mut self) {
        if let Some(cancel) = self.waiting.take() {
            cancel.cancel();
        }
    }

    /// The first step: the QR code, or the dev preview.
    fn start(&mut self, cx: &mut Context<Self>) {
        match preview_step().as_deref() {
            None => self.start_qr(cx),
            Some(step) => self.preview(step, cx),
        }
    }

    fn preview(&mut self, step: &str, cx: &mut Context<Self>) {
        let code = code_image("https://s.team/q/1/1234567890123456789");
        self.step = match step {
            "scanned" => Step::Qr {
                code,
                scanned: true,
            },
            "password" => Step::Password,
            "guard" => Step::GuardPreview,
            _ => Step::Qr {
                code,
                scanned: false,
            },
        };
        if step == "error" {
            self.error = Some(t("steam_room_error_unavailable"));
        }
        cx.notify();
    }

    fn start_qr(&mut self, cx: &mut Context<Self>) {
        self.stop_waiting();
        self.error = None;
        self.step = Step::Qr {
            code: None,
            scanned: false,
        };
        let cancel = Cancel::new();
        self.waiting = Some(cancel.clone());
        let weak = cx.entity().downgrade();
        let events = weak.clone();
        on_thread(
            weak,
            move || {
                qr::sign_in(&cancel, move |event| {
                    let events = events.clone();
                    ui_thread::invoke(move |cx| {
                        let _ = events.update(cx, |w, cx| {
                            w.on_qr_event(event);
                            cx.notify();
                        });
                    });
                })
            },
            |w, result, cx| {
                if matches!(w.step, Step::Qr { .. }) {
                    w.finish(result, cx);
                }
            },
        );
        cx.notify();
    }

    fn on_qr_event(&mut self, event: QrEvent) {
        let Step::Qr { code, scanned } = &mut self.step else {
            return;
        };
        match event {
            QrEvent::Code(url) => *code = code_image(&url),
            QrEvent::Scanned => *scanned = true,
        }
    }

    fn use_password(&mut self, cx: &mut Context<Self>) {
        self.stop_waiting();
        self.error = None;
        self.step = Step::Password;
        self.focused_for = None;
        cx.notify();
    }

    /// A sign-in ended: saved and closed, or the error shown (a cancel is
    /// the window moving on, and shows nothing).
    fn finish(&mut self, result: hydra_steam::Result<Account>, cx: &mut Context<Self>) {
        self.submitting = false;
        match result {
            Ok(account) => {
                self.stop_waiting();
                match steam_room::save(&account, cx) {
                    Ok(()) => {
                        toast::success(
                            app::tr_with(
                                "settings.steam_room_signed_in",
                                &[("name", account.account_name.as_str().into())],
                            ),
                            cx,
                        );
                        close(cx);
                    }
                    Err(error) => {
                        log::error!(target: "steam-room", "Saving the Steam sign-in: {error}");
                        self.error = Some(t("steam_room_save_error"));
                    }
                }
            }
            Err(hydra_steam::Error::Cancelled) => {}
            Err(error) => {
                log::warn!(target: "steam-room", "Steam sign-in: {error}");
                self.error = Some(t(steam_room::error_key(error.code())));
            }
        }
    }

    fn can_submit(&self, cx: &App) -> bool {
        if self.submitting {
            return false;
        }
        match &self.step {
            Step::Password => {
                !self.text(Field::Name, cx).trim().is_empty()
                    && !self.text(Field::Password, cx).is_empty()
            }
            Step::Guard { source, .. } => {
                source.is_some() && !self.text(Field::Code, cx).trim().is_empty()
            }
            _ => false,
        }
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if !self.can_submit(cx) || preview_step().is_some() {
            return;
        }
        self.submitting = true;
        self.error = None;
        let weak = cx.entity().downgrade();
        match self.step.clone() {
            Step::Password => {
                let name = self.text(Field::Name, cx).trim().to_string();
                let password = self.text(Field::Password, cx);
                on_thread(
                    weak,
                    move || PasswordSignIn::begin(&name, &password),
                    |w, result, cx| match result {
                        Ok(PasswordStep::Done(account)) => w.finish(Ok(account), cx),
                        Ok(PasswordStep::Guard(step)) => {
                            w.submitting = false;
                            // the password field empties: it's no longer needed
                            w.password.update(cx, |t, cx| t.emplace("", cx));
                            w.enter_guard(Arc::new(step), cx);
                        }
                        Err(error) => w.finish(Err(error), cx),
                    },
                );
            }
            Step::Guard { step, .. } => {
                let code = self.text(Field::Code, cx);
                on_thread(
                    weak,
                    move || step.submit_code(&code),
                    |w, result, cx| {
                        if matches!(result, Err(hydra_steam::Error::InvalidGuardCode)) {
                            w.code.update(cx, |t, cx| t.emplace("", cx));
                        }
                        w.finish(result, cx)
                    },
                );
            }
            _ => self.submitting = false,
        }
        cx.notify();
    }

    /// Steam Guard: the code field, and the approval wait alongside it.
    fn enter_guard(&mut self, step: Arc<GuardStep>, cx: &mut Context<Self>) {
        let source = step.code_source();
        let approval = step.accepts_approval();
        self.step = Step::Guard {
            step: step.clone(),
            source,
            approval,
        };
        self.focused_for = None;
        if approval {
            let cancel = Cancel::new();
            self.waiting = Some(cancel.clone());
            on_thread(
                cx.entity().downgrade(),
                move || step.wait_for_approval(&cancel),
                |w, result, cx| {
                    if matches!(w.step, Step::Guard { .. }) {
                        // a code sent meanwhile finishes on its own
                        if !matches!(result, Err(hydra_steam::Error::Cancelled)) {
                            w.finish(result, cx);
                        }
                    }
                },
            );
        }
        cx.notify();
    }

    fn fields(&self) -> Vec<&Entity<EditableTextState>> {
        match self.step {
            Step::Password => vec![&self.name, &self.password],
            Step::Guard { .. } | Step::GuardPreview => vec![&self.code],
            Step::Qr { .. } => Vec::new(),
        }
    }

    fn move_focus(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let handles: Vec<FocusHandle> = self
            .fields()
            .iter()
            .map(|s| s.read(cx).focus_handle(cx))
            .collect();
        if handles.is_empty() {
            return;
        }
        let current = handles.iter().position(|h| h.is_focused(window));
        let count = handles.len() as isize;
        let next = match current {
            Some(i) => (i as isize + step).rem_euclid(count) as usize,
            None => 0,
        };
        window.focus(&handles[next], cx);
    }

    /// A labelled field.
    fn form_field(
        &self,
        id: &'static str,
        which: Field,
        label: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let state = match which {
            Field::Name => &self.name,
            Field::Password => &self.password,
            Field::Code => &self.code,
        };
        let secret = which == Field::Password;
        let len = state.read(cx).as_str().chars().count();
        let mask = (secret && !self.password_revealed).then_some(len);
        let revealed = self.password_revealed;
        let input = field(
            id,
            state,
            label.clone(),
            FieldTheme::Primary,
            mask,
            !self.submitting,
            false,
        )
        .relative()
        .when(secret, |d| {
            d.pr(px(33.)).child(
                div()
                    .id("steam-password-reveal")
                    .absolute()
                    .right(px(0.))
                    .top(px(2.))
                    .w(px(32.))
                    .h(px(34.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(cx.listener(|w: &mut SteamSignIn, _, _, cx| {
                        w.password_revealed = !w.password_revealed;
                        cx.notify();
                    }))
                    .child(
                        svg()
                            .path(icon(if revealed { "eye-closed-16" } else { "eye-16" }))
                            .size(px(16.))
                            .text_color(hex(theme::MUTED)),
                    ),
            )
        });
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .h(px(19.))
                    .flex()
                    .items_center()
                    .text_color(hex(theme::MUTED))
                    .child(label),
            )
            .child(input)
    }

    fn link(
        &self,
        id: &'static str,
        label: SharedString,
        on_click: impl Fn(&mut SteamSignIn, &mut Context<SteamSignIn>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        div()
            .id(id)
            .cursor_pointer()
            .underline()
            .text_size(px(theme::SMALL_SIZE))
            .text_color(hex(0xc0c1c7))
            .hover(|s| s.text_color(hex(theme::MUTED)))
            .on_click(cx.listener(move |w: &mut SteamSignIn, _, _, cx| on_click(w, cx)))
            .child(label)
            .into_any_element()
    }

    fn qr_body(
        &self,
        code: Option<Arc<RenderImage>>,
        scanned: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let failed = self.error.is_some();
        let frame = div()
            .size(px(QR_SIDE))
            .flex_none()
            .rounded(px(8.))
            .overflow_hidden()
            .bg(hex(0xffffff))
            .flex()
            .items_center()
            .justify_center()
            .map(|d| match code.filter(|_| !failed) {
                Some(code) => d.child(
                    img(code)
                        .size(px(QR_SIDE))
                        .when(scanned, |i| i.opacity(0.25)),
                ),
                None => d
                    .bg(hex(theme::DARK_BACKGROUND))
                    .border_1()
                    .border_color(theme::border()),
            });
        let status = if failed {
            None
        } else if scanned {
            Some(t("steam_room_qr_scanned"))
        } else if matches!(self.step, Step::Qr { code: None, .. }) {
            Some(t("steam_room_qr_loading"))
        } else {
            Some(t("steam_room_qr_description"))
        };
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(16.))
            .child(frame)
            .children(status.map(|s| {
                div()
                    .max_w(px(360.))
                    .text_center()
                    .line_height(px(21.))
                    .text_color(hex(if scanned { theme::MUTED } else { theme::BODY }))
                    .child(s)
            }))
            .when(failed, |d| {
                d.child(
                    button("steam-qr-retry", ButtonTheme::Outline)
                        .label(t("steam_room_try_again"))
                        .on_click(cx.listener(|w: &mut SteamSignIn, _, _, cx| w.start_qr(cx))),
                )
            })
            .child(self.link(
                "steam-use-password",
                t("steam_room_use_password"),
                |w, cx| w.use_password(cx),
                cx,
            ))
            .into_any_element()
    }

    fn password_body(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(self.form_field(
                "steam-account-name",
                Field::Name,
                t("steam_room_account_name"),
                cx,
            ))
            .child(self.form_field(
                "steam-password",
                Field::Password,
                t("steam_room_password"),
                cx,
            ))
            .child(
                div()
                    .text_size(px(theme::SMALL_SIZE))
                    .line_height(px(18.))
                    .text_color(hex(theme::BODY))
                    .child(t("steam_room_password_note")),
            )
            .child(self.link(
                "steam-use-qr",
                t("steam_room_use_qr"),
                |w, cx| w.start_qr(cx),
                cx,
            ))
            .into_any_element()
    }

    fn guard_body(
        &self,
        source: Option<CodeSource>,
        approval: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let prompt = match source {
            Some(CodeSource::Authenticator) => t("steam_room_guard_code_authenticator"),
            Some(CodeSource::Email) => t("steam_room_guard_code_email"),
            None => t("steam_room_guard_approve_only"),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(
                div()
                    .line_height(px(21.))
                    .text_color(hex(theme::BODY))
                    .child(prompt),
            )
            .when(source.is_some(), |d| {
                d.child(self.form_field(
                    "steam-guard-code",
                    Field::Code,
                    t("steam_room_guard_code"),
                    cx,
                ))
            })
            .when(source.is_some() && approval, |d| {
                d.child(
                    div()
                        .text_size(px(theme::SMALL_SIZE))
                        .text_color(hex(theme::MUTED))
                        .child(t("steam_room_guard_approve")),
                )
            })
            .into_any_element()
    }
}

impl Render for SteamSignIn {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // the step's first field takes the focus once
        let step_name = match self.step {
            Step::Qr { .. } => "qr",
            Step::Password => "password",
            Step::Guard { .. } | Step::GuardPreview => "guard",
        };
        if self.focused_for != Some(step_name) {
            self.focused_for = Some(step_name);
            if let Some(first) = self.fields().first() {
                let handle = first.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
            }
        }
        let (title, body, submit) = match self.step.clone() {
            Step::Qr { code, scanned } => (
                t("steam_room_qr_title"),
                self.qr_body(code, scanned, cx),
                false,
            ),
            Step::Password => (t("steam_room_qr_title"), self.password_body(cx), true),
            Step::Guard {
                source, approval, ..
            } => (
                t("steam_room_guard_title"),
                self.guard_body(source, approval, cx),
                source.is_some(),
            ),
            Step::GuardPreview => (
                t("steam_room_guard_title"),
                self.guard_body(Some(CodeSource::Authenticator), true, cx),
                true,
            ),
        };
        let header = div()
            .flex()
            .gap(px(16.))
            .child(
                svg()
                    .path(icon("steam-integration-logo"))
                    .size(px(40.))
                    .flex_none()
                    .text_color(hex(theme::MUTED)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .h(px(33.))
                            .flex()
                            .items_center()
                            .text_size(px(24.))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(hex(theme::MUTED))
                            .child(title),
                    )
                    .child(
                        div()
                            .line_height(px(21.))
                            .text_color(hex(theme::BODY))
                            .child(t("steam_room_description")),
                    ),
            );
        let can_submit = self.can_submit(cx);
        let actions = div()
            .pt(px(8.))
            .flex()
            .justify_end()
            .gap(px(8.))
            .child(
                button("steam-sign-in-cancel", ButtonTheme::Outline)
                    .label(t("cancel"))
                    .on_click(|_, _, cx| close(cx)),
            )
            .when(submit, |d| {
                d.child(
                    button("steam-sign-in-submit", ButtonTheme::Primary)
                        .label(t("steam_room_submit"))
                        .disabled(!can_submit)
                        .on_click(cx.listener(|w: &mut SteamSignIn, _, _, cx| w.submit(cx))),
                )
            });
        div()
            .id("steam-sign-in-window")
            .key_context("SteamSignIn")
            .track_focus(&self.focus)
            .on_action(cx.listener(
                |w: &mut SteamSignIn, _: &gpui_elements::editable_text::actions::Enter, _, cx| {
                    w.submit(cx)
                },
            ))
            .on_action(cx.listener(
                |w: &mut SteamSignIn,
                 _: &gpui_elements::editable_text::actions::Tab,
                 window,
                 cx| w.move_focus(1, window, cx),
            ))
            .on_action(
                cx.listener(|w: &mut SteamSignIn, _: &FocusPrevious, window, cx| {
                    w.move_focus(-1, window, cx)
                }),
            )
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(hex(theme::DARK_BACKGROUND))
            .text_size(px(theme::BODY_SIZE))
            .text_color(hex(theme::BODY))
            .map(theme::root_font)
            .when(
                crate::components::window_title_bar::has_custom_title_bar(),
                |d| {
                    d.border_1().border_color(theme::border()).child(
                        crate::components::window_title_bar::window_title_bar(
                            "steam-sign-in-title-bar",
                            |window, _| window.minimize_window(),
                            |_, cx| close(cx),
                        ),
                    )
                },
            )
            .child(
                div()
                    .id("steam-sign-in-content")
                    .flex_1()
                    .min_h(px(0.))
                    .p(px(32.))
                    .flex()
                    .flex_col()
                    .gap(px(24.))
                    .overflow_y_scroll()
                    .child(header)
                    .child(body)
                    .children(self.error.clone().map(|e| {
                        div()
                            .min_h(px(18.))
                            .text_size(px(theme::SMALL_SIZE))
                            .text_color(hex(theme::ERROR))
                            .when(matches!(self.step, Step::Qr { .. }), |d| d.text_center())
                            .child(e)
                    }))
                    .child(div().flex_1())
                    .child(actions),
            )
    }
}
