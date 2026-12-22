//! Connection environments with a color each (the old app's
//! `Environments.tsx`). A connection keeps the environment's id in its
//! `environment` option; development, staging and production are built in
//! and keep their ids, so the production checks keep working.


use crate::i18n::{t, tr};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::ConnectionConfig;
use omni_engine::Engine;
use serde::{Deserialize, Serialize};

use crate::settings::OnSaved;

const SETTING: &str = "environments";
const MAX: usize = 50;
const MAX_NAME: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvColor {
    Green,
    Yellow,
    Orange,
    Red,
    Berry,
    Purple,
    Blue,
    Teal,
    Gray,
}

pub const COLORS: [EnvColor; 9] = [EnvColor::Green, EnvColor::Yellow, EnvColor::Orange, EnvColor::Red, EnvColor::Berry, EnvColor::Purple, EnvColor::Blue, EnvColor::Teal, EnvColor::Gray];

impl EnvColor {
    pub fn hsla(self) -> Hsla {
        let (h, s, l) = match self {
            EnvColor::Green => (142., 0.60, 0.40),
            EnvColor::Yellow => (45., 0.90, 0.48),
            EnvColor::Orange => (25., 0.90, 0.52),
            EnvColor::Red => (0., 0.72, 0.52),
            EnvColor::Berry => (330., 0.65, 0.52),
            EnvColor::Purple => (270., 0.55, 0.55),
            EnvColor::Blue => (215., 0.75, 0.52),
            EnvColor::Teal => (175., 0.60, 0.38),
            EnvColor::Gray => (220., 0.08, 0.55),
        };
        hsla(h / 360., s, l, 1.)
    }

    pub fn label(self) -> &'static str {
        match self {
            EnvColor::Green => t("Green"),
            EnvColor::Yellow => t("Yellow"),
            EnvColor::Orange => t("Orange"),
            EnvColor::Red => t("Red"),
            EnvColor::Berry => t("Pink"),
            EnvColor::Purple => t("Purple"),
            EnvColor::Blue => t("Blue"),
            EnvColor::Teal => t("Teal"),
            EnvColor::Gray => t("Gray"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Environment {
    pub id: String,
    /// Absent on a built-in environment: its default name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub color: EnvColor,
}

impl Environment {
    pub fn name(&self) -> String {
        match (&self.name, self.id.as_str()) {
            (Some(n), _) => n.clone(),
            (None, "development") => t("Development").into(),
            (None, "staging") => t("Staging").into(),
            (None, "production") => t("Production").into(),
            (None, id) => id.to_string(),
        }
    }
}

fn built_in(id: &str) -> bool {
    matches!(id, "development" | "staging" | "production")
}

pub fn defaults() -> Vec<Environment> {
    [("development", EnvColor::Green), ("staging", EnvColor::Yellow), ("production", EnvColor::Red)]
        .into_iter()
        .map(|(id, color)| Environment { id: id.into(), name: None, color })
        .collect()
}

/// Drops malformed or duplicate entries, as the old app did.
fn clean(list: Vec<Environment>) -> Vec<Environment> {
    let mut out: Vec<Environment> = Vec::new();
    for mut e in list.into_iter().take(MAX) {
        e.name = e.name.map(|n| n.trim().chars().take(MAX_NAME).collect::<String>()).filter(|n| !n.is_empty());
        if e.id.is_empty() || out.iter().any(|x| x.id == e.id) || (e.name.is_none() && !built_in(&e.id)) {
            continue;
        }
        out.push(e);
    }
    out
}

#[derive(Clone)]
pub struct Environments(pub Vec<Environment>);

impl Global for Environments {}

impl Environments {
    pub fn load(engine: &Engine) -> Self {
        let s = engine.store();
        let list = s
            .setting::<Vec<Environment>>(SETTING)
            .or_else(|| s.setting::<String>("legacy:omni-sql:environments").and_then(|raw| serde_json::from_str(&raw).ok()))
            .map(clean)
            .unwrap_or_else(defaults);
        Self(list)
    }

    pub fn get(cx: &App) -> &[Environment] {
        &cx.global::<Self>().0
    }

    /// The connection's environment. A value saved before environments had
    /// ids (free text such as "Production") matches by name.
    pub fn of<'a>(cx: &'a App, c: &ConnectionConfig) -> Option<&'a Environment> {
        let value = c.environment()?;
        let list = Self::get(cx);
        list.iter().find(|e| e.id == value).or_else(|| list.iter().find(|e| e.name().eq_ignore_ascii_case(value)))
    }
}

/// A small colored dot.
pub fn dot(color: EnvColor) -> Div {
    div().size(px(8.)).flex_shrink_0().rounded_full().bg(color.hsla())
}

/// The environment's name on its color, for lists and the status bar.
pub fn badge(e: &Environment) -> Div {
    let c = e.color.hsla();
    div().px_1().rounded_sm().text_xs().bg(c.opacity(0.18)).border_1().border_color(c.opacity(0.6)).child(e.name())
}

struct Row {
    id: String,
    name: Entity<InputState>,
    color: EnvColor,
}

pub struct EnvironmentsDialog {
    engine: Engine,
    rows: Vec<Row>,
    on_saved: OnSaved,
}

impl EnvironmentsDialog {
    pub fn open(engine: Engine, on_saved: OnSaved, window: &mut Window, cx: &mut App) {
        let list = Environments::get(cx).to_vec();
        let view = cx.new(|cx| {
            let rows = list.iter().map(|e| Row { id: e.id.clone(), name: cx.new(|cx| InputState::new(window, cx).default_value(e.name())), color: e.color }).collect();
            Self { engine, rows, on_saved }
        });
        window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(t("Environments")).w(px(560.)).child(view.clone()));
    }

    fn usage(&self, id: &str, cx: &App) -> usize {
        let list = Environments::get(cx);
        self.engine.connections().iter().filter(|c| c.environment().is_some_and(|v| v == id || list.iter().any(|e| e.id == id && e.name().eq_ignore_ascii_case(v)))).count()
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let list: Vec<Environment> = self
            .rows
            .iter()
            .map(|r| {
                let name = r.name.read(cx).value().trim().to_string();
                let default = Environment { id: r.id.clone(), name: None, color: r.color }.name();
                // A built-in environment keeps no name while it has its default one.
                let name = (!(built_in(&r.id) && name == default)).then_some(name);
                Environment { id: r.id.clone(), name, color: r.color }
            })
            .collect();
        if list.iter().any(|e| e.name.as_deref().is_some_and(str::is_empty)) {
            window.push_notification(t("Every environment needs a name."), cx);
            return;
        }
        let list = clean(list);
        if let Err(e) = self.engine.store().set_setting(SETTING, &list) {
            window.push_notification(tr!("Could not save the environments: {error}", error = format!("{e:#}")), cx);
            return;
        }
        cx.set_global(Environments(list));
        window.close_dialog(cx);
        (self.on_saved)(window, cx);
    }
}

impl Render for EnvironmentsDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let count = self.rows.len();
        v_flex()
            .gap_2()
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(t("The color marks connections in the explorer and the status bar. Production asks before risky statements.")))
            .children(self.rows.iter().enumerate().map(|(i, r)| {
                let used = self.usage(&r.id, cx);
                let view = view.clone();
                let color = r.color;
                h_flex()
                    .gap_2()
                    .child(Button::new(("env-color", i)).ghost().small().child(dot(color)).tooltip(color.label()).dropdown_menu(move |mut menu, _, _| {
                        for c in COLORS {
                            let view = view.clone();
                            menu = menu.item(PopupMenuItem::new(c.label()).checked(c == color).on_click(move |_, _, cx| {
                                view.update(cx, |this, cx| {
                                    this.rows[i].color = c;
                                    cx.notify();
                                })
                                .ok();
                            }));
                        }
                        menu
                    }))
                    .child(div().flex_1().child(Input::new(&r.name).small()))
                    .child(div().w(px(90.)).text_xs().text_color(cx.theme().muted_foreground).child(match used {
                        0 => String::new(),
                        1 => t("1 connection").into(),
                        n => tr!("{count} connections", count = n),
                    }))
                    .child(Button::new(("env-up", i)).ghost().xsmall().icon(IconName::ChevronUp).disabled(i == 0).on_click(cx.listener(move |this, _, _, cx| {
                        this.rows.swap(i, i - 1);
                        cx.notify();
                    })))
                    .child(Button::new(("env-down", i)).ghost().xsmall().icon(IconName::ChevronDown).disabled(i + 1 == count).on_click(cx.listener(move |this, _, _, cx| {
                        this.rows.swap(i, i + 1);
                        cx.notify();
                    })))
                    .child(Button::new(("env-del", i)).ghost().xsmall().icon(IconName::Delete).tooltip(if used > 0 { t("Remove (its connections lose their environment)") } else { t("Remove") }).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.rows.remove(i);
                            cx.notify();
                        },
                    )))
            }))
            .child(h_flex().child(Button::new("env-add").ghost().small().icon(IconName::Plus).label(t("Add environment")).disabled(count >= MAX).on_click(cx.listener(|this, _, window, cx| {
                let id = format!("env-{}", uuid::Uuid::new_v4());
                let name = cx.new(|cx| InputState::new(window, cx).placeholder(t("Name")));
                name.update(cx, |s, cx| s.focus(window, cx));
                this.rows.push(Row { id, name, color: EnvColor::Blue });
                cx.notify();
            }))))
            .when(self.rows.is_empty(), |el| el.child(div().text_sm().child(t("No environments."))))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("env-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(Button::new("env-save").primary().label(t("Save")).on_click(cx.listener(|this, _, window, cx| this.save(window, cx)))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::core::prelude::v1::test]
    fn reads_the_old_apps_list_and_drops_bad_entries() {
        let raw = r#"[{"id":"development","color":"green"},{"id":"env-1","name":"  QA  ","color":"teal"},{"id":"env-1","name":"dup","color":"red"},{"id":"env-2","color":"blue"}]"#;
        let list = clean(serde_json::from_str(raw).unwrap());
        assert_eq!(list.iter().map(|e| (e.id.as_str(), e.name())).collect::<Vec<_>>(), vec![("development", "Development".to_string()), ("env-1", "QA".to_string())]);
        assert!(serde_json::from_str::<Vec<Environment>>(r#"[{"id":"x","name":"y","color":"magenta"}]"#).is_err());
    }
}
