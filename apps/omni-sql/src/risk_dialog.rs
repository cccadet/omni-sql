//! Confirmation before running destructive SQL (the old app's): every
//! finding with its statement; critical ones ask for the object's name to be
//! typed, warning-level ones can be trusted for the connection from then on.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_engine::Engine;
use omni_sql::{RiskAnalysis, RiskKind, RiskLevel};
use crate::i18n::{t, tr};


const TRUSTED: &str = "trustedWarningConnections";

/// Connections whose warning-level statements run without asking.
fn trusted(engine: &Engine) -> Vec<String> {
    engine
        .store()
        .setting(TRUSTED)
        .or_else(|| crate::settings::legacy(engine, "trusted-warning-connections"))
        .unwrap_or_default()
}

/// How many connections stopped warning ("Do not warn again").
pub fn trusted_count(engine: &Engine) -> usize {
    trusted(engine).iter().filter(|id| engine.connection(id).is_some()).count()
}

/// Every connection warns again.
pub fn forget_trusted(engine: &Engine) -> anyhow::Result<()> {
    engine.store().set_setting(TRUSTED, &Vec::<String>::new())
}

/// Production always asks: "Do not warn again" does not apply to it.
fn production(engine: &Engine, connection: &str) -> bool {
    engine.connection(connection).is_some_and(|c| omni_mcp::is_production(&c))
}

/// Whether running this needs the dialog on `connection`.
pub fn needs_confirmation(engine: &Engine, connection: &str, risk: &RiskAnalysis) -> bool {
    match risk.level() {
        RiskLevel::None => false,
        RiskLevel::Warning => production(engine, connection) || !trusted(engine).iter().any(|c| c == connection),
        RiskLevel::Critical => true,
    }
}

/// The name to type before a critical run: the first finding's object.
fn object_to_type(risk: &RiskAnalysis) -> Option<String> {
    (risk.level() == RiskLevel::Critical).then(|| risk.findings.iter().find_map(|f| f.object.clone())).flatten()
}

pub fn describe(kind: RiskKind) -> &'static str {
    match kind {
        RiskKind::Truncate => t("TRUNCATE removes every row from a table"),
        RiskKind::Drop => t("DROP removes a database object"),
        RiskKind::DeleteWithoutWhere => t("DELETE has no WHERE clause"),
        RiskKind::UpdateWithoutWhere => t("UPDATE has no WHERE clause"),
        RiskKind::AlterDrop => t("ALTER TABLE removes part of the table definition"),
        RiskKind::MongoUpdate => t("Native MongoDB update modifies documents"),
        RiskKind::MongoDelete => t("Native MongoDB deletion removes documents"),
    }
}

/// Runs the SQL once confirmed.
pub type OnConfirm = Rc<dyn Fn(&mut Window, &mut App)>;

pub struct RiskDialog {
    engine: Engine,
    connection: String,
    /// The environment by its name and color; the saved value when the environment is gone.
    environment: Option<Result<crate::environments::Environment, String>>,
    risk: RiskAnalysis,
    object: Option<String>,
    typed: Entity<InputState>,
    trust: bool,
    on_confirm: OnConfirm,
    _sub: Subscription,
}

impl RiskDialog {
    pub fn open(engine: Engine, connection: String, risk: RiskAnalysis, on_confirm: OnConfirm, window: &mut Window, cx: &mut App) {
        let environment = engine.connection(&connection).and_then(|c| {
            let saved = c.environment()?.to_string();
            Some(crate::environments::Environments::of(cx, &c).cloned().ok_or(saved))
        });
        let object = object_to_type(&risk);
        let view = cx.new(|cx| {
            let placeholder = object.as_ref().map(|o| tr!("Type {object} to confirm", object = o)).unwrap_or_default();
            let typed = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            if object.is_some() {
                typed.update(cx, |s, cx| s.focus(window, cx));
            }
            let _sub = cx.observe(&typed, |_, _, cx| cx.notify());
            Self { engine, connection, environment, risk, object, typed, trust: false, on_confirm, _sub }
        });
        window.open_dialog(cx, move |dialog, _, _| {
            let form = view.clone();
            dialog
                .centered()
                .title(t("Review destructive SQL"))
                .w(px(560.))
                // Enter runs only what was confirmed by typing the object's name.
                .on_ok(move |_, window, cx| {
                    form.update(cx, |f, cx| {
                        if f.object.is_some() && f.can_run(cx) {
                            f.confirm(window, cx);
                        }
                    });
                    false
                })
                .child(view.clone())
        });
    }

    fn can_run(&self, cx: &App) -> bool {
        self.object.as_ref().is_none_or(|o| *self.typed.read(cx).value() == *o.as_str())
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.trust {
            let mut list = trusted(&self.engine);
            if !list.contains(&self.connection) {
                list.push(self.connection.clone());
            }
            if let Err(e) = self.engine.store().set_setting(TRUSTED, &list) {
                window.push_notification(tr!("Could not save the choice: {error}", error = format!("{e:#}")), cx);
            }
        }
        window.close_dialog(cx);
        (self.on_confirm)(window, cx);
    }
}

impl Render for RiskDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let critical = self.risk.level() == RiskLevel::Critical;
        let can_run = self.can_run(cx);
        let theme = cx.theme();
        let findings = self.risk.findings.iter().map(|f| {
            let color = if f.level == RiskLevel::Critical { theme.danger } else { theme.warning };
            v_flex()
                .gap_1()
                .pl_2()
                .border_l_3()
                .border_color(color)
                .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(describe(f.kind)))
                .child(
                    div()
                        .max_h(px(130.))
                        .overflow_hidden()
                        .p_2()
                        .rounded_md()
                        .bg(theme.secondary)
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_xs()
                        .whitespace_normal()
                        .child(f.statement.clone()),
                )
        });
        let message = if critical {
            t("This execution changes or removes database objects and requires additional confirmation.")
        } else {
            t("This execution can remove or overwrite data. Review every SQL statement before continuing.")
        };
        v_flex()
            .gap_3()
            .when_some(self.environment.clone(), |el, env| {
                el.child(match env {
                    Ok(e) => h_flex().gap_1p5().text_sm().child(t("Connection environment:")).child(crate::environments::badge(&e)).into_any_element(),
                    Err(saved) => div().text_sm().child(tr!("Connection environment: {environment}", environment = saved)).into_any_element(),
                })
            })
            .child(div().text_sm().child(message))
            .children(findings)
            .when(self.object.is_some(), |el| el.child(Input::new(&self.typed)))
            .when(self.risk.level() == RiskLevel::Warning && !production(&self.engine, &self.connection), |el| {
                el.child(
                    Checkbox::new("risk-trust")
                        .label(t("Do not warn again for warning-level SQL statements on this connection"))
                        .checked(self.trust)
                        .on_click(cx.listener(|this, v: &bool, _, cx| {
                            this.trust = *v;
                            cx.notify();
                        })),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("risk-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        Button::new("risk-run")
                            .danger()
                            .label(t("I understand, execute"))
                            .disabled(!can_run)
                            .on_click(cx.listener(|this, _, window, cx| this.confirm(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use omni_core::Dialect;

    use super::object_to_type;

    #[test]
    fn only_critical_statements_ask_for_the_object_name() {
        let drop = omni_sql::analyze_risk("DROP TABLE public.orders", Dialect::Postgres);
        assert!(object_to_type(&drop).is_some_and(|o| o.contains("orders")), "{drop:?}");
        let delete = omni_sql::analyze_risk("DELETE FROM orders", Dialect::Postgres);
        assert_eq!(object_to_type(&delete), None);
    }
}
