//! App settings kept in `omni-sql.db` (the old app's settings dialog):
//! formatting, grid density, the column comment in the status bar and the
//! experimental linked tables. Values saved by the previous app are read
//! from its imported `legacy:` keys until changed here.

use crate::i18n::{n, t, t_dyn, tr};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Icon, Selectable as _, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::Dialect;
use omni_engine::Engine;
use omni_sql::{Case, FormatOptions};
use crate::i18n::Language;
use serde::de::DeserializeOwned;

/// Runs after a settings dialog saved.
pub type OnSaved = Rc<dyn Fn(&mut Window, &mut App)>;

const FORMAT: &str = "format";
const DENSITY: &str = "density";
const COLUMN_COMMENTS: &str = "columnComments";
const LINKED_TABLES: &str = "linkedTables";
const DESKTOP_NOTIFICATIONS: &str = "desktopNotifications";
const WORD_SUGGESTIONS: &str = "wordSuggestions";
const FORMAT_SHORTCUT: &str = "formatShortcut";
/// `beta` or `stable`, as the previous app kept it.
const UPDATE_CHANNEL: &str = "updateChannel";
/// The format shortcut when none was chosen (the old app's default).
pub const DEFAULT_FORMAT_SHORTCUT: &str = if cfg!(target_os = "macos") { "Cmd+Alt+L" } else { "Ctrl+Alt+L" };

#[derive(Clone, PartialEq)]
pub struct Settings {
    pub format: FormatOptions,
    pub compact: bool,
    pub column_comments: bool,
    pub linked_tables: bool,
    pub desktop_notifications: bool,
    /// Words of the editor's own text join the database suggestions.
    pub word_suggestions: bool,
    /// Shortcut of Format SQL as shown, e.g. `Ctrl+Alt+L`.
    pub format_shortcut: String,
    /// Offer beta versions too (Windows and macOS).
    pub beta_updates: bool,
    pub language: Language,
}

impl Global for Settings {}

/// A value the previous app saved, as imported from its localStorage.
pub(crate) fn legacy<T: DeserializeOwned>(engine: &Engine, key: &str) -> Option<T> {
    let raw = engine.store().setting::<String>(&format!("legacy:omni-sql:{key}"))?;
    serde_json::from_str(&raw).ok().or_else(|| serde_json::from_value(serde_json::Value::String(raw)).ok())
}

/// Whether betas are offered: the saved choice, or else whether the running
/// app is a beta, so whoever installs one keeps receiving the next.
fn receives_betas(saved: Option<&str>, version: &str) -> bool {
    match saved {
        Some(channel) => channel == "beta",
        None => crate::update::Version::parse(version).is_some_and(|v| v.is_beta()),
    }
}

impl Settings {
    pub fn load(engine: &Engine) -> Self {
        let s = engine.store();
        Self {
            format: s.setting(FORMAT).or_else(|| legacy(engine, "formatterSettings")).unwrap_or_default(),
            compact: s.setting::<String>(DENSITY).or_else(|| legacy(engine, "density")).is_some_and(|d| d == "compact"),
            column_comments: s.setting(COLUMN_COMMENTS).or_else(|| legacy::<bool>(engine, "statusBar:columnComments")).unwrap_or(true),
            linked_tables: s.setting(LINKED_TABLES).or_else(|| legacy::<bool>(engine, "experimental:linkedTables")).unwrap_or(false),
            desktop_notifications: s.setting(DESKTOP_NOTIFICATIONS).or_else(|| legacy::<bool>(engine, "desktopNotifications")).unwrap_or(true),
            // The old app kept both inside its formatter settings.
            word_suggestions: s
                .setting(WORD_SUGGESTIONS)
                .or_else(|| legacy::<serde_json::Value>(engine, "formatterSettings")?.get("wordBasedSuggestions")?.as_bool())
                .unwrap_or(true),
            format_shortcut: s
                .setting(FORMAT_SHORTCUT)
                .or_else(|| Some(legacy::<serde_json::Value>(engine, "formatterSettings")?.get("keybinding")?.as_str()?.to_string()))
                .filter(|k| shortcut_keystrokes(k).is_some())
                .unwrap_or_else(|| DEFAULT_FORMAT_SHORTCUT.to_string()),
            beta_updates: receives_betas(Self::saved_channel(engine).as_deref(), crate::update::CURRENT),
            language: crate::i18n::load(engine),
        }
    }

    fn saved_channel(engine: &Engine) -> Option<String> {
        engine.store().setting::<String>(UPDATE_CHANNEL).or_else(|| legacy(engine, "updateChannel"))
    }

    fn save(&self, engine: &Engine) -> anyhow::Result<()> {
        let s = engine.store();
        s.set_setting(FORMAT, &self.format)?;
        s.set_setting(DENSITY, &if self.compact { "compact" } else { "comfortable" })?;
        s.set_setting(COLUMN_COMMENTS, &self.column_comments)?;
        s.set_setting(LINKED_TABLES, &self.linked_tables)?;
        s.set_setting(DESKTOP_NOTIFICATIONS, &self.desktop_notifications)?;
        s.set_setting(WORD_SUGGESTIONS, &self.word_suggestions)?;
        s.set_setting(FORMAT_SHORTCUT, &self.format_shortcut)?;
        // Only a choice is kept: the default of a beta must not follow the
        // user to the stable version.
        if self.beta_updates != receives_betas(Self::saved_channel(engine).as_deref(), crate::update::CURRENT) {
            s.set_setting(UPDATE_CHANNEL, &if self.beta_updates { "beta" } else { "stable" })?;
        }
        s.set_setting(crate::i18n::SETTING, &self.language.tag())?;
        Ok(())
    }

    pub fn get(cx: &App) -> &Self {
        cx.global::<Self>()
    }
}

/// `Ctrl+Alt+L` as GPUI keystrokes (`ctrl-alt-l`); None without a key or
/// without a modifier (a bare key would steal typing).
pub fn shortcut_keystrokes(shortcut: &str) -> Option<String> {
    let mut parts: Vec<String> = shortcut.split('+').map(|p| p.trim().to_lowercase()).collect();
    let key = parts.pop().filter(|k| !k.is_empty())?;
    if key.chars().count() == 1 && !key.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let mut modifiers = Vec::new();
    for p in &parts {
        let m = match p.as_str() {
            "ctrl" | "control" => "ctrl",
            "alt" | "option" => "alt",
            "shift" => "shift",
            "cmd" | "command" | "meta" | "win" | "super" => "cmd",
            _ => return None,
        };
        if !modifiers.contains(&m) {
            modifiers.push(m);
        }
    }
    if modifiers.is_empty() {
        return None;
    }
    modifiers.push(&key);
    Some(modifiers.join("-"))
}

/// Binds Format SQL to `shortcut` in the query tabs, disabling `previous`.
/// Returns false when GPUI does not accept the keys.
pub fn bind_format_shortcut(previous: Option<&str>, shortcut: &str, cx: &mut App) -> bool {
    let Some(keys) = shortcut_keystrokes(shortcut) else { return false };
    let context = || KeyBindingContextPredicate::parse("QueryTab").ok().map(Rc::new);
    let Ok(binding) = KeyBinding::load(&keys, Box::new(crate::workspace::FormatSql), context(), false, None, cx) else { return false };
    let old = previous
        .and_then(shortcut_keystrokes)
        .filter(|k| *k != keys)
        .and_then(|k| KeyBinding::load(&k, Box::new(NoAction), context(), false, None, cx).ok());
    cx.bind_keys(old.into_iter().chain([binding]));
    true
}

const PREVIEW: &str = "select o.id, count(*) as total, cast(o.amount as decimal(10,2)) from orders o join users u on u.id = o.user_id where o.status in ('paid', 'sent') group by o.id";

#[derive(Clone, Copy, PartialEq)]
enum Section {
    General,
    Editor,
    Formatting,
}

pub struct SettingsDialog {
    engine: Engine,
    draft: Settings,
    section: Section,
    dialect: Dialect,
    on_saved: OnSaved,
    shortcut: Entity<InputState>,
    _sub: Subscription,
}

impl SettingsDialog {
    pub fn open(engine: Engine, dialect: Dialect, on_saved: OnSaved, window: &mut Window, cx: &mut App) {
        let draft = Settings::get(cx).clone();
        let view = cx.new(|cx| {
            let shortcut = cx.new(|cx| InputState::new(window, cx).placeholder(DEFAULT_FORMAT_SHORTCUT).default_value(draft.format_shortcut.clone()));
            let _sub = cx.observe(&shortcut, |_, _, cx| cx.notify());
            Self { engine, draft, section: Section::General, dialect, on_saved, shortcut, _sub }
        });
        window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(t("Settings")).w(px(760.)).child(view.clone()));
    }

    fn case_picker(id: &'static str, label: &'static str, value: Case, preserve: &'static str, set: fn(&mut FormatOptions, Case), cx: &mut Context<Self>) -> impl IntoElement {
        let name = move |c: Case| match c {
            Case::Preserve => preserve,
            Case::Upper => "UPPER",
            Case::Lower => "lower",
        };
        let view = cx.entity().downgrade();
        h_flex().gap_2().child(div().w(px(150.)).text_sm().child(label)).child(Button::new(id).outline().small().label(name(value)).dropdown_menu(move |mut menu, _, _| {
            for c in [Case::Preserve, Case::Upper, Case::Lower] {
                let view = view.clone();
                menu = menu.item(PopupMenuItem::new(name(c)).checked(c == value).on_click(move |_, _, cx| {
                    view.update(cx, |this, cx| {
                        set(&mut this.draft.format, c);
                        cx.notify();
                    })
                    .ok();
                }));
            }
            menu
        }))
    }

    /// The draft back to the defaults [`Settings::load`] falls back to, except
    /// the language and the update channel (changing those by mistake is worse).
    fn restore_defaults(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let d = &mut self.draft;
        d.format = FormatOptions::default();
        d.compact = false;
        d.column_comments = true;
        d.linked_tables = false;
        d.desktop_notifications = true;
        d.word_suggestions = true;
        d.format_shortcut = DEFAULT_FORMAT_SHORTCUT.to_string();
        self.shortcut.update(cx, |s, cx| s.set_value(DEFAULT_FORMAT_SHORTCUT, window, cx));
        cx.notify();
    }

    fn render_general(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let hint = |s: &'static str| div().pl_6().text_xs().text_color(cx.theme().muted_foreground).child(s);
        let notifications = v_flex()
            .gap_1()
            .child(Checkbox::new("desktop-notifications").label(t("Desktop notifications")).checked(self.draft.desktop_notifications).on_click(cx.listener(|this, v: &bool, _, cx| {
                this.draft.desktop_notifications = *v;
                cx.notify();
            })))
            .child(hint(t("While omni-sql is in the background, show a system notification and flash the taskbar when an MCP client asks for approval or a query that ran for 10 seconds or more finishes.")))
            // The Store updates its version, and has no betas.
            .when(!crate::update::from_store(), |general| {
                general
                    .child(Checkbox::new("beta-updates").label(t("Receive beta versions")).checked(self.draft.beta_updates).on_click(cx.listener(|this, v: &bool, _, cx| {
                        this.draft.beta_updates = *v;
                        cx.notify();
                    })))
                    .child(hint(t("Also offer prereleases (vX.Y.Z-beta.N), which ship before a stable version. A newer stable version is still offered.")))
            });
        let language = self.draft.language;
        let view = cx.entity().downgrade();
        let languages = v_flex()
            .gap_1()
            .child(h_flex().gap_2().child(div().w(px(150.)).text_sm().child(t("Language"))).child(Button::new("language").outline().small().label(language.name()).dropdown_menu(move |mut menu, _, _| {
                for l in Language::ALL {
                    let view = view.clone();
                    menu = menu.item(PopupMenuItem::new(l.name()).checked(l == language).on_click(move |_, _, cx| {
                        view.update(cx, |this, cx| {
                            this.draft.language = l;
                            cx.notify();
                        })
                        .ok();
                    }));
                }
                menu
            })))
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(t("Some texts, such as field hints, change after omni-sql restarts.")));
        v_flex()
            .gap_3()
            .child(languages)
            .child(
                h_flex()
                    .gap_2()
                    .child(div().w(px(150.)).text_sm().child(t("Grid density")))
                    .child(Button::new("comfortable").small().label(t("Comfortable")).selected(!self.draft.compact).on_click(cx.listener(|this, _, _, cx| {
                        this.draft.compact = false;
                        cx.notify();
                    })))
                    .child(Button::new("compact").small().label(t("Compact")).selected(self.draft.compact).on_click(cx.listener(|this, _, _, cx| {
                        this.draft.compact = true;
                        cx.notify();
                    }))),
            )
            .child(notifications)
            .child(
                v_flex()
                    .gap_1()
                    .child(Checkbox::new("column-comments").label(t("Show the comment of the column under the cursor in the status bar")).checked(self.draft.column_comments).on_click(cx.listener(
                        |this, v: &bool, _, cx| {
                            this.draft.column_comments = *v;
                            cx.notify();
                        },
                    )))
                    .child(hint(t("Read from the cached metadata; nothing is queried."))),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(Checkbox::new("linked-tables").label(t("Linked tables for S3 joins (experimental)")).checked(self.draft.linked_tables).on_click(cx.listener(|this, v: &bool, _, cx| {
                        this.draft.linked_tables = *v;
                        cx.notify();
                    })))
                    .child(hint(t("Adds \"Link for S3 joins…\" to a result: each S3 query reads the rows it needs from the source connection."))),
            )
            .when(crate::risk_dialog::trusted_count(&self.engine) > 0, |el| {
                let count = crate::risk_dialog::trusted_count(&self.engine);
                el.child(
                    h_flex()
                        .gap_2()
                        .child(div().text_sm().child(tr!("Connections that no longer warn about risky statements: {count}", count = count)))
                        .child(Button::new("forget-trusted").outline().small().label(t("Warn again")).on_click(cx.listener(|this, _, window, cx| {
                            if let Err(e) = crate::risk_dialog::forget_trusted(&this.engine) {
                                window.push_notification(tr!("Could not save the choice: {error}", error = format!("{e:#}")), cx);
                            }
                            cx.notify();
                        }))),
                )
            })
    }

    fn render_editor(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let hint = |s: &'static str| div().pl_6().text_xs().text_color(cx.theme().muted_foreground).child(s);
        v_flex().gap_3().child(
            v_flex()
                .gap_1()
                .child(Checkbox::new("word-suggestions").label(t("Suggest words from the current SQL document")).checked(self.draft.word_suggestions).on_click(cx.listener(
                    |this, v: &bool, _, cx| {
                        this.draft.word_suggestions = *v;
                        cx.notify();
                    },
                )))
                .child(hint(t("Words already typed in the editor are listed after the database suggestions."))),
        )
    }

    fn render_formatting(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let f = self.draft.format.clone();
        let typed = self.shortcut.read(cx).value().to_string();
        let invalid = shortcut_keystrokes(&typed).is_none();
        let preview = omni_sql::format_sql_with(PREVIEW, self.dialect, &f);
        let indent_label = if f.use_tabs { t("Tab").to_string() } else { tr!("{count} spaces", count = f.tab_width) };
        let view = cx.entity().downgrade();
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().w(px(150.)).text_sm().child(t("Shortcut")))
                    .child(div().w(px(200.)).child(Input::new(&self.shortcut).small()))
                    .when(invalid, |row| row.child(div().text_xs().text_color(cx.theme().danger).child(t("Invalid shortcut. Use at least one modifier.")))),
            )
            .child(Self::case_picker("kw-case", t("Keywords"), f.keyword_case, t("As formatted (UPPER)"), |o, c| o.keyword_case = c, cx))
            .child(Self::case_picker("fn-case", t("Functions"), f.function_case, t("As formatted (UPPER)"), |o, c| o.function_case = c, cx))
            .child(Self::case_picker("type-case", t("Data types"), f.data_type_case, t("As formatted"), |o, c| o.data_type_case = c, cx))
            .child(Self::case_picker("id-case", t("Identifiers"), f.identifier_case, t("As written"), |o, c| o.identifier_case = c, cx))
            .child(h_flex().gap_2().child(div().w(px(150.)).text_sm().child(t("Indent"))).child(Button::new("indent").outline().small().label(indent_label).dropdown_menu(move |mut menu, _, _| {
                for (label, tabs, width) in [(n("2 spaces"), false, 2u8), (n("4 spaces"), false, 4), (n("Tab"), true, f.tab_width)] {
                    let view = view.clone();
                    menu = menu.item(PopupMenuItem::new(t_dyn(label)).checked(f.use_tabs == tabs && (tabs || f.tab_width == width)).on_click(move |_, _, cx| {
                        view.update(cx, |this, cx| {
                            this.draft.format.use_tabs = tabs;
                            this.draft.format.tab_width = width;
                            cx.notify();
                        })
                        .ok();
                    }));
                }
                menu
            })))
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(t("Identifier case changes unquoted names; databases that compare names by case may then not find them.")))
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_sm().child(tr!("Preview ({dialect})", dialect = self.dialect.label())))
                    .child(div().id("fmt-preview").max_h(px(220.)).overflow_y_scroll().p_2().rounded_md().bg(cx.theme().secondary).font_family(cx.theme().mono_font_family.clone()).text_xs().whitespace_normal().child(preview)),
            )
    }
}

impl Render for SettingsDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let section = self.section;
        let tab = |id: &'static str, label: &'static str, s: Section, cx: &mut Context<Self>| {
            Button::new(id).ghost().small().label(label).selected(section == s).on_click(cx.listener(move |this, _, _, cx| {
                this.section = s;
                cx.notify();
            }))
        };
        let body = match section {
            Section::General => self.render_general(cx).into_any_element(),
            Section::Editor => self.render_editor(cx).into_any_element(),
            Section::Formatting => self.render_formatting(cx).into_any_element(),
        };
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_4()
                    .items_start()
                    .child(
                        v_flex()
                            .w(px(140.))
                            .flex_shrink_0()
                            .gap_1()
                            .child(tab("sec-general", t("General"), Section::General, cx))
                            .child(tab("sec-editor", t("Editor"), Section::Editor, cx))
                            .child(tab("sec-format", t("Formatting"), Section::Formatting, cx)),
                    )
                    .child(div().flex_1().min_w_0().min_h(px(320.)).child(body)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("set-defaults")
                            .ghost()
                            .icon(Icon::new(Lucide::RotateCcw))
                            .label(t("Restore defaults"))
                            .tooltip(t("Back to the default values; the language and the update channel stay. Nothing is saved until Save."))
                            .on_click(cx.listener(|this, _, window, cx| this.restore_defaults(window, cx))),
                    )
                    .child(div().flex_1())
                    .child(Button::new("set-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("set-save").primary().label(t("Save")).on_click(cx.listener(|this, _, window, cx| {
                        let shortcut = this.shortcut.read(cx).value().trim().to_string();
                        let previous = Settings::get(cx).format_shortcut.clone();
                        if shortcut != previous && !bind_format_shortcut(Some(&previous), &shortcut, cx) {
                            this.section = Section::Formatting;
                            window.push_notification(t("Invalid shortcut. Use at least one modifier."), cx);
                            cx.notify();
                            return;
                        }
                        this.draft.format_shortcut = shortcut;
                        if let Err(e) = this.draft.save(&this.engine) {
                            window.push_notification(tr!("Could not save the settings: {error}", error = format!("{e:#}")), cx);
                            return;
                        }
                        crate::i18n::set(this.draft.language);
                        cx.set_global(this.draft.clone());
                        window.refresh();
                        window.close_dialog(cx);
                        (this.on_saved)(window, cx);
                    }))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{receives_betas, Settings, LINKED_TABLES};
    use omni_engine::Engine;
    use omni_engine::omni_store::Store;

    #[test]
    fn linked_tables_follow_the_previous_app_until_changed_here() {
        let engine = Engine::with_store(Store::open_in_memory().unwrap()).unwrap();
        assert!(!Settings::load(&engine).linked_tables);
        let old = [("omni-sql:experimental:linkedTables".to_string(), "true".to_string())].into();
        engine.store().apply_local_storage(&old).unwrap();
        assert!(Settings::load(&engine).linked_tables);
        engine.store().set_setting(LINKED_TABLES, &false).unwrap();
        assert!(!Settings::load(&engine).linked_tables);
    }

    #[test]
    fn betas_are_offered_to_beta_users_unless_they_chose_otherwise() {
        assert!(receives_betas(None, "0.30.0-beta.2"));
        assert!(!receives_betas(None, "0.30.0"));
        assert!(!receives_betas(Some("stable"), "0.30.0-beta.2"));
        assert!(receives_betas(Some("beta"), "0.30.0"));
    }
}
