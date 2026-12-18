use gpui::{
    App, Context, Entity, FocusHandle, Focusable, Render, Subscription, Window, div, prelude::*, px,
};

use crate::app::AppModel;
use crate::assets::ICON_SHIELD;
use crate::ui::components::{
    app_icon, button, handle_focus_traversal, icon, register_field_tab_stop,
};
use crate::ui::text_input::TextField;

pub struct LockWindow {
    model: Entity<AppModel>,
    password_field: Entity<TextField>,
    error: Option<String>,
    verifying: bool,
    focus_pending: bool,
    focus_handle: FocusHandle,
    appearance_subscription: Option<Subscription>,
}

impl LockWindow {
    pub fn new(model: Entity<AppModel>, cx: &mut Context<Self>) -> Self {
        let weak = cx.weak_entity();
        let password_field = cx.new(|cx| {
            TextField::new(t!("Password"), cx)
                .masked(true)
                .on_enter(move |window, cx| {
                    let _ = weak.update(cx, |view, cx| view.submit(window, cx));
                })
        });
        register_field_tab_stop(&password_field, cx);
        Self {
            model,
            password_field,
            error: None,
            verifying: false,
            focus_pending: false,
            focus_handle: cx.focus_handle(),
            appearance_subscription: None,
        }
    }

    pub fn password_focus(&self, cx: &App) -> FocusHandle {
        self.password_field.read(cx).focus_handle(cx)
    }

    fn submit(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.verifying {
            return;
        }
        let password = self.password_field.read(cx).content().to_string();
        if password.is_empty() {
            self.error = Some(t!("Enter your password.").to_string());
            cx.notify();
            return;
        }
        let Some(hash) = self.model.read(cx).settings.lock.hash.clone() else {
            self.error = Some(t!("Incorrect password.").to_string());
            self.password_field.update(cx, |field, cx| field.clear(cx));
            self.focus_pending = true;
            cx.notify();
            return;
        };
        self.verifying = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let verified = cx
                .background_executor()
                .spawn(async move { crate::lock::verify_password(&hash, &password) })
                .await;
            let _ = this.update(cx, |view, cx| view.finish_verification(verified, cx));
        })
        .detach();
    }

    fn finish_verification(&mut self, verified: bool, cx: &mut Context<Self>) {
        self.verifying = false;
        if verified {
            self.error = None;
            self.model
                .update(cx, |model, cx| model.unlock_after_verification(cx));
            return;
        }
        self.error = Some(t!("Incorrect password.").to_string());
        self.password_field.update(cx, |field, cx| field.clear(cx));
        self.focus_pending = true;
        cx.notify();
    }

    fn quit(&mut self, cx: &mut Context<Self>) {
        self.model.update(cx, |model, cx| model.quit(cx));
    }
}

impl Focusable for LockWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for LockWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if window.focused(cx).is_none() {
            window.focus(&self.focus_handle, cx);
        }
        window.set_window_title(t!("Welcome to OxideZap"));

        // The theme is resolved from the window appearance on every render, so a
        // repaint is enough when the system appearance changes. Register once per
        // view; a recreated window gets a new view and a new subscription.
        if self.appearance_subscription.is_none() {
            self.appearance_subscription =
                Some(cx.observe_window_appearance(window, |_this, _window, cx| cx.notify()));
        }
        if self.focus_pending {
            self.focus_pending = false;
            let focus = self.password_field.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        }

        let theme = self.model.read(cx).theme(window);
        window.set_rem_size(theme.rem_size());
        let password_field = self.password_field.clone();
        let error = self.error.clone();

        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme.bg)
            .track_focus(&self.focus_handle)
            .on_key_down(handle_focus_traversal)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(16.))
                    .w(px(390.))
                    .p(px(28.))
                    .rounded_lg()
                    .bg(theme.surface)
                    .border_1()
                    .border_color(theme.border)
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(10.))
                            .child(app_icon(60.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(7.))
                                    .child(icon(ICON_SHIELD, 16.0, theme.accent))
                                    .child(
                                        div()
                                            .text_size(theme.font_px(18.))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(theme.text)
                                            .child(t!("OxideZap is locked")),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(theme.font_px(12.))
                                    .text_color(theme.text_muted)
                                    .child(t!(
                                        "Enter your password to return to WhatsApp. Account windows stay hidden until you unlock."
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.))
                            .child(password_field)
                            .when_some(error, |style, error| {
                                style.child(
                                    div()
                                        .text_size(theme.font_px(11.))
                                        .text_color(theme.danger)
                                        .child(error),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(8.))
                            .child(div().flex_1().child(button(
                                "unlock",
                                t!("Unlock"),
                                theme,
                                true,
                                cx.listener(|this, _event, window, cx| {
                                    this.submit(window, cx);
                                }),
                            )))
                            .child(button(
                                "quit-locked",
                                t!("Quit"),
                                theme,
                                false,
                                cx.listener(|this, _event, _window, cx| {
                                    this.quit(cx);
                                }),
                            )),
                    )
                    .child(div().text_size(theme.font_px(10.)).text_color(theme.text_faint).child(
                        t!("The password is stored as an Argon2id hash in your config directory."),
                    )),
            )
    }
}
