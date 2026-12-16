//! Import connections from a file (omni-sql export or DBeaver's
//! `data-sources.json`), and export them, as in the old app.

use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{h_flex, v_flex, ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _};
use gpui_kit::component::Selectable as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::ConnectionGroup;
use omni_engine::omni_store::transfer::{self, Candidate, Source, Status};
use omni_engine::Engine;

pub type OnImported = Rc<dyn Fn(&mut Window, &mut App)>;

pub struct ConnectionImport {
    engine: Engine,
    source: Source,
    file: Option<String>,
    candidates: Vec<Candidate>,
    selected: HashSet<String>,
    message: Option<(bool, String)>,
    on_imported: OnImported,
}

impl ConnectionImport {
    pub fn open(engine: Engine, on_imported: OnImported, window: &mut Window, cx: &mut App) {
        let view = cx.new(|_| ConnectionImport { engine, source: Source::OmniSql, file: None, candidates: vec![], selected: HashSet::new(), message: None, on_imported });
        window.open_dialog(cx, move |dialog, _, _| dialog.title("Import connections").w(px(640.)).child(view.clone()));
    }

    fn set_source(&mut self, source: Source, cx: &mut Context<Self>) {
        self.source = source;
        self.file = None;
        self.candidates.clear();
        self.selected.clear();
        self.message = None;
        cx.notify();
    }

    fn choose_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Choose".into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let contents = std::fs::read_to_string(&path);
            this.update(cx, |this, cx| {
                this.message = None;
                let parsed = contents.map_err(anyhow::Error::from).and_then(|c| transfer::parse(this.source, &c, &this.engine.connections()));
                match parsed {
                    Ok(list) => {
                        // Duplicates stay visible but unchecked: importing the same file twice adds nothing.
                        this.selected = list.iter().filter(|c| c.status == Status::Ready).map(|c| c.source_id.clone()).collect();
                        this.candidates = list;
                        this.file = path.file_name().map(|n| n.to_string_lossy().to_string());
                    }
                    Err(e) => {
                        this.candidates.clear();
                        this.selected.clear();
                        this.message = Some((false, format!("{e:#}")));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.engine.store();
        let mut groups = store.groups().unwrap_or_default();
        let (mut done, mut failed) = (0, Vec::new());
        for cand in self.candidates.iter().filter(|c| self.selected.contains(&c.source_id)) {
            let Some(mut config) = cand.config.clone() else { continue };
            if let Some(folder) = &cand.folder {
                let found = groups.iter().find(|g| g.name.to_lowercase() == folder.to_lowercase()).map(|g| g.id.clone());
                let id = match found {
                    Some(id) => id,
                    None => {
                        let g = ConnectionGroup { id: format!("group-{}", uuid::Uuid::new_v4()), name: folder.clone() };
                        if let Err(e) = store.save_group(&g) {
                            failed.push(format!("{}: {e:#}", cand.label));
                            continue;
                        }
                        groups.push(g.clone());
                        g.id
                    }
                };
                config.group_id = Some(id);
            }
            match self.engine.save_connection(config, None) {
                Ok(()) => done += 1,
                Err(e) => failed.push(format!("{}: {e:#}", cand.label)),
            }
        }
        (self.on_imported)(window, cx);
        if failed.is_empty() {
            window.close_dialog(cx);
            window.push_notification(format!("{done} connections imported. Passwords are asked on first use."), cx);
        } else {
            self.message = Some((false, format!("{done} imported; failed: {}", failed.join("; "))));
            cx.notify();
        }
    }
}

/// Writes every exportable connection (without passwords) to a file the user picks.
pub fn export(engine: &Engine, window: &mut Window, cx: &mut App) {
    let connections = engine.connections();
    let groups = engine.store().groups().unwrap_or_default();
    let stamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let text = transfer::export(&connections, &groups, &stamp);
    let path = cx.prompt_for_new_path(&std::env::current_dir().unwrap_or_default(), Some("omni-sql-connections.json"));
    window
        .spawn(cx, async move |cx| {
            let Ok(Ok(Some(path))) = path.await else { return };
            let result = std::fs::write(&path, text);
            cx.update(|window, cx| match result {
                Ok(()) => window.push_notification(format!("Connections exported to {} (without passwords)", path.display()), cx),
                Err(e) => window.push_notification(format!("Export failed: {e}"), cx),
            })
            .ok();
        })
        .detach();
}

impl Render for ConnectionImport {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let hint = match self.source {
            Source::OmniSql => "A file made by Export connections on another computer. Passwords are not in it.",
            Source::Dbeaver => "DBeaver's data-sources.json (workspace6/General/.dbeaver). User names and passwords kept in DBeaver's encrypted file are asked on first use.",
        };
        let count = self.selected.len();
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_1()
                    .child(Button::new("src-omni").small().label("omni-sql").selected(self.source == Source::OmniSql).on_click(cx.listener(|this, _, _, cx| this.set_source(Source::OmniSql, cx))))
                    .child(Button::new("src-dbeaver").small().label("DBeaver").selected(self.source == Source::Dbeaver).on_click(cx.listener(|this, _, _, cx| this.set_source(Source::Dbeaver, cx)))),
            )
            .child(div().text_sm().text_color(muted).child(hint))
            .child(
                h_flex()
                    .gap_2()
                    .child(Button::new("imp-file").outline().small().label("Choose file…").on_click(cx.listener(|this, _, window, cx| this.choose_file(window, cx))))
                    .when_some(self.file.clone(), |el, f| el.child(div().text_sm().child(f))),
            )
            .when(!self.candidates.is_empty(), |el| {
                el.child(
                    div().id("imp-list").max_h(px(360.)).overflow_y_scroll().border_1().border_color(cx.theme().border).rounded_md().p_2().child(
                        v_flex().gap_1().children(self.candidates.iter().enumerate().map(|(i, c)| {
                            let id = c.source_id.clone();
                            let note = match &c.status {
                                Status::Ready => String::new(),
                                Status::Duplicate => " · already saved".into(),
                                Status::Unsupported(why) => format!(" · {why} ({})", c.driver),
                            };
                            let detail = c.config.as_ref().map(|k| format!("{} · {}", k.dialect.label(), k.endpoint)).unwrap_or_default();
                            h_flex()
                                .gap_2()
                                .child(
                                    Checkbox::new(("imp", i))
                                        .checked(self.selected.contains(&c.source_id))
                                        .disabled(c.config.is_none())
                                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                            if *checked {
                                                this.selected.insert(id.clone());
                                            } else {
                                                this.selected.remove(&id);
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    v_flex()
                                        .child(div().text_sm().child(format!("{}{}", c.label, c.folder.as_ref().map(|f| format!("  ({f})")).unwrap_or_default())))
                                        .child(div().text_xs().text_color(muted).child(format!("{detail}{note}"))),
                                )
                        })),
                    ),
                )
            })
            .when_some(self.message.clone(), |el, (ok, text)| el.child(div().text_sm().text_color(if ok { cx.theme().success } else { cx.theme().danger }).child(text)))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(Button::new("imp-cancel").outline().label("Close").on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        Button::new("imp-ok")
                            .primary()
                            .label(format!("Import {count}"))
                            .disabled(count == 0)
                            .on_click(cx.listener(|this, _, window, cx| this.import(window, cx))),
                    ),
            )
    }
}
