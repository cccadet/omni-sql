//! Small dialogs of the old app: S3 table information, background
//! processes and the DuckDB memory limit.

use crate::i18n::{t, tr};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, IconName, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_engine::omni_analysis::S3TableInfo;
use omni_engine::{Engine, MEMORY_LIMIT_OPTIONS_MB};

pub fn format_bytes(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let (mut v, mut u) = (bytes as f64, 0);
    while v >= 1024. && u < units.len() - 1 {
        v /= 1024.;
        u += 1;
    }
    if u == 0 { format!("{bytes} B") } else if v >= 100. { format!("{v:.0} {}", units[u]) } else { format!("{v:.1} {}", units[u]) }
}

pub fn format_mb(mb: u32) -> String {
    if mb >= 1024 && mb.is_multiple_of(1024) { format!("{} GB", mb / 1024) } else { format!("{mb} MB") }
}

// ───────────────────────── S3 table info

pub struct S3Info {
    format: String,
    result: Option<Result<S3TableInfo, String>>,
}

impl S3Info {
    /// `format`: shown as given (from the explorer's description).
    pub fn open(engine: Engine, conn: String, schema: String, name: String, format: String, window: &mut Window, cx: &mut App) {
        let view = cx.new(|_| S3Info { format, result: None });
        let rx = engine.s3_table_info(&conn, &schema, &name);
        let weak = view.downgrade();
        window
            .spawn(cx, async move |cx| {
                let result = match rx.await {
                    Ok(r) => r.map_err(|e| format!("{e:#}")),
                    Err(_) => return,
                };
                weak.update(cx, |v, cx| {
                    v.result = Some(result);
                    cx.notify();
                })
                .ok();
            })
            .detach();
        window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(tr!("Table info: {table}", table = format!("{schema}.{name}"))).w(px(640.)).child(view.clone()));
    }
}

impl Render for S3Info {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let body = match &self.result {
            None => div().text_sm().text_color(muted).child(t("Reading table metadata…")).into_any_element(),
            Some(Err(e)) => div().text_sm().text_color(cx.theme().danger).child(tr!("Error: {error}", error = e)).into_any_element(),
            Some(Ok(info)) => {
                let n = |v: u64| v.to_string();
                let rows: Vec<(&str, Option<String>)> = vec![
                    (t("Table format"), Some(self.format.clone())),
                    (t("Location"), Some(info.location.clone())),
                    (t("Partitions"), Some(if info.partition_columns.is_empty() { t("Not partitioned").into() } else { info.partition_columns.join(", ") })),
                    (t("Files"), info.file_count.map(n)),
                    (t("Size"), info.total_bytes.map(format_bytes)),
                    (t("Rows"), info.row_count.map(n)),
                    (t("Version"), info.version.clone()),
                    (t("Snapshots"), info.snapshot_count.map(n)),
                    (t("Last modified"), info.last_modified.clone()),
                    (t("Format version"), info.format_version.clone()),
                ];
                v_flex()
                    .gap_1()
                    .children(rows.into_iter().filter_map(|(k, v)| v.map(|v| (k, v))).map(|(k, v)| {
                        h_flex().gap_2().text_sm().child(div().w(px(160.)).flex_shrink_0().font_weight(FontWeight::SEMIBOLD).child(k)).child(div().flex_1().child(v))
                    }))
                    .when(!info.columns.is_empty(), |el| {
                        el.child(div().mt_3().text_sm().font_weight(FontWeight::SEMIBOLD).child(tr!("Columns ({count})", count = info.columns.len()))).child(
                            div().id("s3-cols").max_h(px(220.)).overflow_y_scroll().font_family(cx.theme().mono_font_family.clone()).text_xs().children(
                                info.columns.iter().map(|c| h_flex().gap_2().child(c.name.clone()).child(div().text_color(muted).child(c.data_type.clone()))),
                            ),
                        )
                    })
                    .when(!info.notes.is_empty(), |el| {
                        el.child(div().mt_3().text_sm().font_weight(FontWeight::SEMIBOLD).child(t("Notes")))
                            .children(info.notes.iter().map(|note| div().text_xs().child(format!("• {note}"))))
                    })
                    .into_any_element()
            }
        };
        v_flex()
            .gap_3()
            .child(body)
            .child(h_flex().justify_end().child(Button::new("s3-close").primary().label(t("Close")).on_click(|_, window, cx| window.close_dialog(cx))))
    }
}

// ───────────────────────── background processes

pub struct Processes {
    engine: Engine,
    _poll: Task<()>,
}

impl Processes {
    pub fn open(engine: Engine, window: &mut Window, cx: &mut App) {
        let view = cx.new(|cx| {
            // Refresh every 2 s while open, as the old dialog did.
            let poll = cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            });
            Processes { engine, _poll: poll }
        });
        window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(t("Background processes")).w(px(520.)).child(view.clone()));
    }

    fn confirm_stop(&self, window: &mut Window, cx: &mut Context<Self>) {
        let (engine, this) = (self.engine.clone(), cx.entity().downgrade());
        window.open_alert_dialog(cx, move |alert, _, _| {
            let alert = alert.centered();
            let (engine, this) = (engine.clone(), this.clone());
            alert
                .title(t("Stop the JVM sidecar?"))
                .description(t("Open JDBC connections are closed; running JDBC queries fail. It starts again on the next JDBC use."))
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(Button::new("stop-cancel").outline().label(t("Cancel")).on_click(|_, window, cx| window.close_dialog(cx)))
                        .child(Button::new("stop-ok").danger().label(t("Stop")).on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            engine.stop_jvm();
                            this.update(cx, |_, cx| cx.notify()).ok();
                        })),
                )
        });
    }
}

impl Render for Processes {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pid = self.engine.jvm_pid();
        let muted = cx.theme().muted_foreground;
        v_flex()
            .gap_3()
            .child(div().text_sm().child(t("omni-sql runs these processes in the background:")))
            .child(
                h_flex()
                    .gap_4()
                    .justify_between()
                    .child(div().text_sm().child(tr!("JVM sidecar (JDBC) — {state}", state = pid.map_or(t("stopped").to_string(), |p| tr!("running (PID {pid})", pid = p)))))
                    .child(Button::new("stop-jvm").outline().small().label(t("Stop")).disabled(pid.is_none()).on_click(cx.listener(|this, _, window, cx| this.confirm_stop(window, cx)))),
            )
            .child(div().text_xs().text_color(muted).child(tr!("The app itself: PID {pid}. Queries, MCP and local analysis run inside it.", pid = std::process::id())))
            .child(div().text_xs().text_color(muted).child(t("MCP clients start `omni-sql mcp` themselves; those bridges end with the client.")))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("proc-refresh").outline().label(t("Refresh")).on_click(cx.listener(|_, _, _, cx| cx.notify())))
                    .child(Button::new("proc-close").primary().label(t("Close")).on_click(|_, window, cx| window.close_dialog(cx))),
            )
    }
}

// ───────────────────────── memory limit

pub struct MemoryLimit {
    engine: Engine,
    current: u32,
    choice: u32,
    saving: bool,
    error: Option<String>,
    on_saved: std::rc::Rc<dyn Fn(&mut App)>,
}

impl MemoryLimit {
    pub fn open(engine: Engine, on_saved: std::rc::Rc<dyn Fn(&mut App)>, window: &mut Window, cx: &mut App) {
        let current = engine.memory_limit_mb();
        let view = cx.new(|_| MemoryLimit { engine, current, choice: current, saving: false, error: None, on_saved });
        window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(t("DuckDB memory limit")).w(px(440.)).child(view.clone()));
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.saving = true;
        self.error = None;
        cx.notify();
        let rx = self.engine.set_memory_limit_mb(self.choice);
        cx.spawn_in(window, async move |this, cx| {
            let result = rx.await;
            this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match result {
                    Ok(Ok(_)) => {
                        (this.on_saved)(cx);
                        window.close_dialog(cx);
                    }
                    Ok(Err(e)) => this.error = Some(match format!("{e:#}") {
                        busy if busy == omni_engine::omni_analysis::MEMORY_LIMIT_BUSY =>
                            t("Wait for the running local queries to finish before changing the memory limit").to_string(),
                        other => other,
                    }),
                    Err(_) => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for MemoryLimit {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let choice = self.choice;
        v_flex()
            .gap_3()
            .child(
                h_flex().gap_2().child(div().text_sm().child(t("Memory limit"))).child(
                    Button::new("mem-choice").outline().small().label(format_mb(choice)).icon(IconName::ChevronDown).disabled(self.saving).dropdown_menu(
                        move |mut menu, _, _| {
                            for mb in MEMORY_LIMIT_OPTIONS_MB {
                                let this = this.clone();
                                menu = menu.item(PopupMenuItem::new(format_mb(mb)).checked(mb == choice).on_click(move |_, _, cx| {
                                    this.update(cx, |v, cx| {
                                        v.choice = mb;
                                        cx.notify();
                                    })
                                    .ok();
                                }));
                            }
                            menu
                        },
                    ),
                ),
            )
            .child(div().text_xs().text_color(cx.theme().muted_foreground).child(
                t("Memory DuckDB may use for local analysis, S3 and MongoDB SQL. Above it, large operations spill to disk. Temporary results are cleared when the limit changes."),
            ))
            .when_some(self.error.clone(), |el, e| el.child(div().text_sm().text_color(cx.theme().danger).child(e)))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("mem-cancel").outline().label(t("Cancel")).disabled(self.saving).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        Button::new("mem-save")
                            .primary()
                            .label(t("Save"))
                            .disabled(self.saving || self.choice == self.current)
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    ),
            )
    }
}
