//! Settings (a dialog): model services (add an account, test its connection, delete it) and Advanced.

use std::{borrow::Cow, collections::HashMap, sync::Arc};

use crate::pipeline_editor::PipelineEditor;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, FocusableExt as _, Icon, Sizable as _, StyledExt as _, WindowExt as _,
    alert::Alert,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    switch::Switch,
    tag::Tag,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use studio_core::{
    Studio,
    model::{Account, NewAccount, PROTOCOLS},
};

/// Accounts were added or removed.
pub struct AccountsChanged;

pub(crate) enum TestState {
    Running,
    Passed(SharedString),
    Failed(SharedString),
}

#[derive(Clone, Copy, PartialEq)]
enum Section {
    General,
    Models,
    Pipelines,
}

pub struct SettingsView {
    section: Section,
    /// Fixed height while shown in the dialog; `None` fills the window (screenshots).
    pub(crate) height: Option<Pixels>,
    pub(crate) pipelines: Entity<PipelineEditor>,
    /// The add-a-service form is showing instead of the list.
    adding: bool,
    /// The account the form edits; `None` adds a new one.
    editing: Option<i64>,
    /// Accounts text and image work would go to now (marked "in use").
    in_use: Vec<i64>,
    /// Accounts whose key has to be entered again.
    key_missing: Vec<i64>,
    studio: Arc<Studio>,
    pub(crate) accounts: Vec<Account>,
    pub(crate) tests: HashMap<i64, TestState>,
    /// Index into `PROTOCOLS`.
    protocol: usize,
    name: Entity<InputState>,
    base_url: Entity<InputState>,
    api_key: Entity<InputState>,
    model: Entity<InputState>,
    error: Option<SharedString>,
}

impl EventEmitter<AccountsChanged> for SettingsView {}

impl SettingsView {
    pub fn new(studio: Arc<Studio>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let pipelines = cx.new(|cx| PipelineEditor::new(studio.clone(), window, cx));
        let mut input = |placeholder: Cow<'static, str>, masked: bool, cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
            })
        };
        let mut this = Self {
            section: Section::General,
            height: None,
            pipelines,
            adding: false,
            editing: None,
            in_use: vec![],
            key_missing: vec![],
            studio,
            accounts: vec![],
            tests: HashMap::new(),
            protocol: 0,
            name: input(t!("settings.name_placeholder"), false, cx),
            base_url: input("https://api.deepseek.com/v1".into(), false, cx),
            api_key: input("sk-…".into(), true, cx),
            model: input("deepseek-chat".into(), false, cx),
            error: None,
        };
        this.reload(cx);
        this
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.pipelines.update(cx, |p, _| p.reload());
        match self.studio.list_accounts() {
            Ok(a) => self.accounts = a,
            Err(e) => self.error = Some(format!("{e:#}").into()),
        }
        self.key_missing = self
            .accounts
            .iter()
            .filter(|a| self.studio.key_missing(a))
            .map(|a| a.id)
            .collect();
        self.in_use = [
            self.studio
                .text_client("agent.writer")
                .map(|c| c.account_id),
            self.studio
                .image_client("image.default")
                .map(|c| c.account_id),
        ]
        .into_iter()
        .flatten()
        .collect();
        cx.notify();
    }

    /// Opens the form, empty for a new service or filled from `account`. The key is never
    /// shown; left empty it stays as it is.
    fn open_form(
        &mut self,
        account: Option<&Account>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.adding = true;
        self.error = None;
        self.editing = account.map(|a| a.id);
        self.protocol = account
            .and_then(|a| PROTOCOLS.iter().position(|p| *p == a.protocol))
            .unwrap_or(0);
        let values = [
            (&self.name, account.map(|a| a.name.clone())),
            (&self.base_url, account.and_then(|a| a.base_url.clone())),
            (&self.api_key, None),
            (&self.model, account.map(|a| a.models.join(", "))),
        ];
        for (input, v) in values {
            input.update(cx, |s, cx| s.set_value(v.unwrap_or_default(), window, cx));
        }
        cx.notify();
    }

    fn add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = |s: &Entity<InputState>| s.read(cx).value().trim().to_string();
        let new = NewAccount {
            name: value(&self.name),
            protocol: PROTOCOLS[self.protocol].into(),
            base_url: Some(value(&self.base_url)),
            api_key: Some(value(&self.api_key)),
            models: value(&self.model).split(',').map(str::to_string).collect(),
        };
        let saved = match self.editing {
            Some(id) => self.studio.update_account(id, new),
            None => self.studio.add_account(new),
        };
        match saved {
            Ok(account) => {
                self.error = None;
                self.adding = false;
                self.editing = None;
                for s in [&self.name, &self.base_url, &self.api_key, &self.model] {
                    s.update(cx, |s, cx| s.set_value("", window, cx));
                }
                self.reload(cx);
                cx.emit(AccountsChanged);
                self.test(account.id, cx);
            }
            Err(e) => {
                self.error = Some(format!("{e:#}").into());
                cx.notify();
            }
        }
    }

    fn test(&mut self, id: i64, cx: &mut Context<Self>) {
        self.tests.insert(id, TestState::Running);
        cx.notify();
        let studio = self.studio.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { studio.test_account(id) })
                .await;
            this.update(cx, |this, cx| {
                let state = match result {
                    Ok(reply) => {
                        TestState::Passed(t!("settings.test_ok", reply = reply.trim()).into())
                    }
                    Err(e) => TestState::Failed(format!("{e:#}").into()),
                };
                this.tests.insert(id, state);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn confirm_delete(&mut self, account: &Account, window: &mut Window, cx: &mut Context<Self>) {
        let (id, name) = (account.id, account.name.clone());
        let weak = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let weak = weak.clone();
            alert
                .title(t!("settings.delete_title", name = name))
                .description(t!("settings.delete_body"))
                .show_cancel(true)
                .cancel_text(t!("common.cancel"))
                .ok_text(t!("common.delete"))
                .on_ok(move |_, _, cx| {
                    if let Some(this) = weak.upgrade() {
                        this.update(cx, |this, cx| {
                            if let Err(e) = this.studio.delete_account(id) {
                                this.error = Some(format!("{e:#}").into());
                            }
                            this.tests.remove(&id);
                            this.reload(cx);
                            cx.emit(AccountsChanged);
                        });
                    }
                    true
                })
        });
    }

    fn render_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let item =
            |id: &'static str, icon: IconName, label: Cow<'static, str>, section: Section| {
                let on = self.section == section;
                h_flex()
                    .id(id)
                    .gap_2()
                    .px_2()
                    .py_1p5()
                    .rounded(theme.radius)
                    .text_sm()
                    .cursor_pointer()
                    .when(on, |d| {
                        d.bg(theme.sidebar_accent)
                            .text_color(theme.sidebar_accent_foreground)
                            .font_medium()
                    })
                    .when(!on, |d| {
                        d.text_color(theme.muted_foreground)
                            .hover(|d| d.bg(theme.sidebar_accent.opacity(0.5)))
                    })
                    .child(Icon::new(icon).size_4())
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.section = section;
                        this.adding = false;
                        cx.notify();
                    }))
                    .test_support()
            };
        v_flex()
            .w(px(200.))
            .h_full()
            .flex_none()
            .p_3()
            .gap_1()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .rounded_l(theme.radius_lg)
            .child(
                div()
                    .px_2()
                    .pt_1()
                    .pb_3()
                    .text_base()
                    .font_semibold()
                    .child(t!("settings.title")),
            )
            .child(item(
                "nav-general",
                IconName::Settings,
                t!("settings.general"),
                Section::General,
            ))
            .child(item(
                "nav-models",
                IconName::Server,
                t!("settings.models"),
                Section::Models,
            ))
            .child(item(
                "nav-pipelines",
                IconName::Workflow,
                t!("settings.pipelines"),
                Section::Pipelines,
            ))
            .child(div().flex_1())
            .child(
                div()
                    .px_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(concat!("AI Drama Studio ", env!("CARGO_PKG_VERSION"))),
            )
    }

    /// Switches the interface language at once and remembers it for the next launch.
    fn language_picker(&self) -> impl IntoElement {
        let current = studio_core::i18n::current();
        let shown = studio_core::i18n::LANGUAGES
            .iter()
            .find(|(code, _)| *code == current)
            .map_or(current.as_str(), |(_, name)| name)
            .to_string();
        let root = self.studio.root().to_path_buf();
        Button::new("language")
            .small()
            .outline()
            .label(shown)
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                for (code, name) in studio_core::i18n::LANGUAGES {
                    let root = root.clone();
                    menu = menu.item(
                        PopupMenuItem::new(*name)
                            .checked(*code == current)
                            .on_click(move |_, window, cx| {
                                if let Err(e) = studio_core::i18n::save(&root, code) {
                                    window.push_notification(format!("{e:#}"), cx);
                                }
                                gpui_kit::component::set_locale(code);
                                cx.refresh_windows();
                            }),
                    );
                }
                menu
            })
    }

    fn render_general(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let row = h_flex()
            .px_4()
            .py_3()
            .gap_4()
            .justify_between()
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_sm().font_medium().child(t!("settings.language")))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(t!("settings.language_hint")),
                    ),
            )
            .child(self.language_picker());
        v_flex()
            .size_full()
            .child(Self::page_header(
                t!("settings.general"),
                t!("settings.general_hint"),
                None,
                cx,
            ))
            .child(
                div().px_6().py_4().child(
                    v_flex()
                        .rounded(theme.radius_lg)
                        .border_1()
                        .border_color(theme.border)
                        .child(row),
                ),
            )
            .into_any_element()
    }

    /// Title, one line under it, and an optional action on the right.
    fn page_header(
        title: Cow<'static, str>,
        hint: Cow<'static, str>,
        action: Option<AnyElement>,
        cx: &App,
    ) -> impl IntoElement {
        h_flex()
            .flex_none()
            .items_start()
            .justify_between()
            .gap_4()
            .pl_6()
            // Room for the dialog's close button.
            .pr_12()
            .pt_5()
            .pb_4()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_lg().font_semibold().child(title))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(hint),
                    ),
            )
            .children(action)
    }

    fn render_account(&self, account: &Account, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let protocol = protocol_name(&account.protocol);
        let state = self.tests.get(&account.id);
        let (dot, word) = match state {
            _ if !account.enabled => (theme.muted_foreground, t!("settings.state_disabled")),
            None => (theme.muted_foreground, t!("settings.state_untested")),
            Some(TestState::Running) => (theme.info, t!("settings.state_testing")),
            Some(TestState::Passed(_)) => (theme.success, t!("settings.state_ok")),
            Some(TestState::Failed(_)) => (theme.danger, t!("settings.state_failed")),
        };
        let running = matches!(state, Some(TestState::Running));
        let id = account.id as u64;
        let for_delete = account.clone();
        let for_edit = account.clone();
        let message = match state {
            Some(TestState::Passed(m)) => Some((theme.success, m.clone())),
            Some(TestState::Failed(m)) => Some((theme.danger, m.clone())),
            _ => None,
        };
        v_flex()
            .px_4()
            .py_3()
            .gap_2()
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(
                        div()
                            .size_9()
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius)
                            .bg(theme.secondary)
                            .when(!account.enabled, |d| d.opacity(0.5))
                            .child(Icon::new(protocol_icon(&account.protocol)).size_4()),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .when(!account.enabled, |d| d.opacity(0.5))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .font_semibold()
                                            .truncate()
                                            .child(account.name.clone()),
                                    )
                                    .child(Tag::secondary().xsmall().child(protocol))
                                    .when(self.in_use.contains(&account.id), |el| {
                                        el.child(crate::ui::status_tag(
                                            theme.success,
                                            t!("settings.in_use"),
                                        ))
                                    })
                                    .when(self.key_missing.contains(&account.id), |el| {
                                        el.child(crate::ui::status_tag(
                                            theme.warning,
                                            t!("settings.key_missing"),
                                        ))
                                    }),
                            )
                            .when_some(
                                account.base_url.clone().filter(|u| !u.is_empty()),
                                |el, url| {
                                    el.child(
                                        div()
                                            .text_xs()
                                            .font_family(theme.mono_font_family.clone())
                                            .text_color(theme.muted_foreground)
                                            .truncate()
                                            .child(url),
                                    )
                                },
                            )
                            .child(
                                h_flex().flex_wrap().gap_1().children(
                                    account
                                        .models
                                        .iter()
                                        .filter(|m| !m.is_empty())
                                        .map(|m| Tag::new().outline().xsmall().child(m.clone())),
                                ),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .mr_2()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(div().size_2().rounded_full().bg(dot))
                                    .child(word),
                            )
                            .child(
                                Switch::new(("enabled", id))
                                    .checked(account.enabled)
                                    .tooltip(if account.enabled {
                                        t!("settings.disable_tip")
                                    } else {
                                        t!("settings.enable")
                                    })
                                    .mr_2()
                                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                        if let Err(e) =
                                            this.studio.set_account_enabled(id as i64, *on)
                                        {
                                            this.error = Some(format!("{e:#}").into());
                                        }
                                        this.reload(cx);
                                        cx.emit(AccountsChanged);
                                    })),
                            )
                            .child(
                                Button::new(("test", id))
                                    .small()
                                    .outline()
                                    .icon(IconName::RefreshCw)
                                    .label(t!("settings.test"))
                                    .loading(running)
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| this.test(id as i64, cx)),
                                    ),
                            )
                            .child(
                                Button::new(("edit", id))
                                    .small()
                                    .ghost()
                                    .icon(IconName::Pencil)
                                    .tooltip(t!("common.edit"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_form(Some(&for_edit), window, cx)
                                    })),
                            )
                            .child(
                                Button::new(("delete", id))
                                    .small()
                                    .ghost()
                                    .icon(IconName::Trash)
                                    .tooltip(t!("common.delete"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.confirm_delete(&for_delete, window, cx)
                                    })),
                            ),
                    ),
            )
            .when_some(message, |el, (color, m)| {
                el.child(
                    div()
                        .ml(px(48.))
                        .px_2()
                        .py_1()
                        .rounded(theme.radius)
                        .bg(color.opacity(0.08))
                        .text_xs()
                        .text_color(color)
                        .child(m),
                )
            })
    }

    fn render_models(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let add = Button::new("new-account")
            .small()
            .primary()
            .icon(IconName::Plus)
            .label(t!("settings.add"))
            .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx)));
        let body = if self.accounts.is_empty() {
            v_flex()
                .py_16()
                .gap_2()
                .items_center()
                .child(
                    Icon::new(IconName::Server)
                        .size_8()
                        .text_color(theme.muted_foreground),
                )
                .child(div().font_semibold().child(t!("settings.empty")))
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(t!("settings.empty_hint")),
                )
                .into_any_element()
        } else {
            let mut groups = v_flex().gap_5();
            for (key, icon) in GROUPS {
                let members: Vec<&Account> = self
                    .accounts
                    .iter()
                    .filter(|a| protocol_group(&a.protocol) == *key)
                    .collect();
                if members.is_empty() {
                    continue;
                }
                let n = members.len();
                groups = groups.child(
                    v_flex()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_2()
                                .text_sm()
                                .child(Icon::new(*icon).size_4().text_color(theme.muted_foreground))
                                .child(
                                    div()
                                        .font_semibold()
                                        .child(t!(format!("settings.group_{key}"))),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(t!("settings.count", n = n)),
                                )
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(t!(format!("settings.group_{key}_hint"))),
                                ),
                        )
                        .child(
                            v_flex()
                                .rounded(theme.radius_lg)
                                .border_1()
                                .border_color(theme.border)
                                .children(members.into_iter().enumerate().map(|(i, a)| {
                                    div()
                                        .when(i + 1 < n, |d| {
                                            d.border_b_1().border_color(theme.border)
                                        })
                                        .child(self.render_account(a, cx))
                                })),
                        ),
                );
            }
            groups.into_any_element()
        };
        v_flex()
            .size_full()
            .child(Self::page_header(
                t!("settings.models"),
                t!("settings.models_hint"),
                Some(add.into_any_element()),
                cx,
            ))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(div().px_6().py_4().child(body)),
            )
            .into_any_element()
    }

    fn render_form(&self, cx: &mut Context<Self>) -> AnyElement {
        /// Where each protocol usually lives, and a model id from `data/models.toml`.
        fn example(protocol: &str) -> Cow<'static, str> {
            t!(format!("settings.example_{protocol}"))
        }
        let theme = cx.theme().clone();
        let picked = self.protocol;
        let editing = self.editing.is_some();
        let field =
            |label: Cow<'static, str>, control: AnyElement, hint: Option<Cow<'static, str>>| {
                v_flex()
                    .gap_1p5()
                    .child(div().text_sm().font_medium().child(label))
                    .child(control)
                    .when_some(hint, |el, h| {
                        el.child(div().text_xs().text_color(theme.muted_foreground).child(h))
                    })
            };
        let card = |i: usize, p: &'static str, cx: &mut Context<Self>| {
            let on = i == picked;
            v_flex()
                .id(("protocol", i))
                .px_3()
                .py_1p5()
                .gap_0p5()
                .rounded(theme.radius)
                .border_1()
                .cursor_pointer()
                .when(on, |d| {
                    d.border_color(theme.primary)
                        .bg(theme.primary.opacity(0.08))
                })
                .when(!on, |d| {
                    d.border_color(theme.border)
                        .hover(|d| d.bg(theme.secondary.opacity(0.5)))
                })
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .font_medium()
                        .child(Icon::new(protocol_icon(p)).size_3p5())
                        .child(protocol_name(p)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(t!(format!("settings.use_{p}"))),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.protocol = i;
                    cx.notify();
                }))
                .test_support()
        };
        let mut protocols = v_flex().gap_2();
        for (key, _) in GROUPS {
            let cards: Vec<_> = PROTOCOLS
                .iter()
                .enumerate()
                .filter(|(_, p)| protocol_group(p) == *key)
                .map(|(i, p)| card(i, p, cx))
                .collect();
            if cards.is_empty() {
                continue;
            }
            // Group name in a narrow left column keeps the picker short.
            protocols = protocols.child(
                h_flex()
                    .items_start()
                    .gap_3()
                    .child(
                        div()
                            .w(px(56.))
                            .flex_none()
                            .pt_2()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(t!(format!("settings.group_{key}"))),
                    )
                    .child(div().flex_1().grid().grid_cols(4).gap_2().children(cards)),
            );
        }
        let back = Button::new("back")
            .small()
            .ghost()
            .icon(IconName::ArrowLeft)
            .label(t!("common.back"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.adding = false;
                this.error = None;
                cx.notify();
            }));
        v_flex()
            .size_full()
            .child(Self::page_header(
                if editing {
                    t!("settings.edit_title")
                } else {
                    t!("settings.add_title")
                },
                if editing {
                    t!("settings.edit_hint")
                } else {
                    t!("settings.add_hint")
                },
                Some(back.into_any_element()),
                cx,
            ))
            .child(
                div().flex_1().min_h_0().overflow_y_scrollbar().child(
                    v_flex()
                        .px_6()
                        .py_4()
                        .gap_5()
                        .child(field(
                            t!("settings.protocol"),
                            protocols.into_any_element(),
                            None,
                        ))
                        .child(
                            div()
                                .grid()
                                .grid_cols(2)
                                .gap_4()
                                .child(field(
                                    t!("settings.name"),
                                    Input::new(&self.name)
                                        .focus_ring(false)
                                        .id("account-name")
                                        .into_any_element(),
                                    None,
                                ))
                                .child(field(
                                    t!("settings.model"),
                                    Input::new(&self.model)
                                        .focus_ring(false)
                                        .id("account-model")
                                        .into_any_element(),
                                    Some(t!("settings.model_hint")),
                                )),
                        )
                        .child(field(
                            t!("settings.base_url"),
                            Input::new(&self.base_url)
                                .focus_ring(false)
                                .id("account-url")
                                .into_any_element(),
                            Some(example(PROTOCOLS[picked])),
                        ))
                        .child(field(
                            t!("settings.api_key"),
                            Input::new(&self.api_key)
                                .focus_ring(false)
                                .mask_toggle()
                                .into_any_element(),
                            Some(if editing {
                                t!("settings.key_hint_edit")
                            } else {
                                t!("settings.key_hint_add")
                            }),
                        ))
                        .when_some(self.error.clone(), |el, e| {
                            el.child(Alert::error("settings-error", e))
                        }),
                ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .justify_end()
                    .gap_2()
                    .px_6()
                    .py_3()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("cancel-add")
                            .small()
                            .outline()
                            .label(t!("common.cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.adding = false;
                                this.error = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("add")
                            .small()
                            .primary()
                            .label(if editing {
                                t!("settings.save_test")
                            } else {
                                t!("settings.add_test")
                            })
                            .on_click(cx.listener(|this, _, window, cx| this.add(window, cx))),
                    ),
            )
            .into_any_element()
    }

    fn render_pipelines(&self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .size_full()
            .child(Self::page_header(
                t!("settings.pipelines"),
                t!("settings.pipelines_hint"),
                None,
                cx,
            ))
            .child(div().flex_1().min_h_0().child(self.pipelines.clone()))
            .into_any_element()
    }
}

/// Groups on the list and in the form; `settings.group_<key>` is the title and
/// `settings.group_<key>_hint` how the app picks within the group.
const GROUPS: &[(&str, IconName)] = &[
    ("text", IconName::MessageSquare),
    ("image", IconName::Image),
    ("speech", IconName::AudioLines),
    ("video", IconName::Video),
];

/// A protocol's display name.
fn protocol_name(protocol: &str) -> Cow<'static, str> {
    t!(format!("protocol.{protocol}"))
}

fn protocol_group(protocol: &str) -> &'static str {
    match protocol {
        "openai" => "text",
        "seedream" | "openai_image" => "image",
        "openai_speech" | "volc_speech" | "dashscope_speech" | "mimo_speech" => "speech",
        "seedance" | "kling" | "wan" | "openai_video" | "videos_json" => "video",
        // The test-only mock protocol is not listed.
        _ => "",
    }
}

fn protocol_icon(protocol: &str) -> IconName {
    match protocol {
        "openai" => IconName::MessageSquare,
        "seedream" | "openai_image" => IconName::Image,
        "openai_speech" | "volc_speech" | "dashscope_speech" | "mimo_speech" => {
            IconName::AudioLines
        }
        _ => IconName::Video,
    }
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.section {
            Section::General => self.render_general(cx),
            Section::Models if self.adding => self.render_form(cx),
            Section::Models => self.render_models(cx),
            Section::Pipelines => self.render_pipelines(cx),
        };
        h_flex()
            .w_full()
            .map(|d| match self.height {
                Some(h) => d.h(h),
                None => d.h_full(),
            })
            .child(self.render_nav(cx))
            .child(div().flex_1().min_w_0().h_full().child(content))
    }
}
