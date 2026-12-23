//! Import connections from a file (omni-sql export or DBeaver's
//! `data-sources.json`), and export them, as in the old app.

use crate::i18n::{n, t, t_dyn, tr};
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

/// Why an entry cannot be imported (`Status::Unsupported`), listed here for translation.
const _REASONS: [&str; 3] = [n("driver not supported"), n("invalid entry"), n("no address")];

/// Why a file cannot be read (errors of `transfer`), listed here for translation.
const _FILE_ERRORS: [&str; 5] = [
    n("not a valid connection file"),
    n("not an omni-sql connection export"),
    n("the file comes from a newer omni-sql version"),
    n("not a DBeaver data-sources.json"),
    n("not a readable DBeaver credentials-config.json"),
];

pub type OnImported = Rc<dyn Fn(&mut Window, &mut App)>;

pub struct ConnectionImport {
    engine: Engine,
    source: Source,
    file: Option<String>,
    /// The chosen file's text, parsed again when credentials are added.
    contents: Option<String>,
    /// DBeaver's saved logins, when the user added `credentials-config.json`.
    credentials: std::collections::HashMap<String, transfer::SavedLogin>,
    credentials_file: Option<String>,
    candidates: Vec<Candidate>,
    selected: HashSet<String>,
    message: Option<(bool, String)>,
    on_imported: OnImported,
}

impl ConnectionImport {
    pub fn open(engine: Engine, on_imported: OnImported, window: &mut Window, cx: &mut App) {
        let view = cx.new(|_| ConnectionImport { engine, source: Source::OmniSql, file: None, contents: None, credentials: Default::default(), credentials_file: None, candidates: vec![], selected: HashSet::new(), message: None, on_imported });
        window.open_dialog(cx, move |dialog, _, _| dialog.centered().on_ok(crate::chrome::enter_keeps_open).title(t("Import connections")).w(px(640.)).child(view.clone()));
    }

    fn set_source(&mut self, source: Source, cx: &mut Context<Self>) {
        self.source = source;
        self.file = None;
        self.contents = None;
        self.credentials.clear();
        self.credentials_file = None;
        self.candidates.clear();
        self.selected.clear();
        self.message = None;
        cx.notify();
    }

    fn choose_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(t("Choose").into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let contents = std::fs::read_to_string(&path);
            this.update(cx, |this, cx| {
                match contents {
                    Ok(c) => {
                        this.contents = Some(c);
                        this.file = path.file_name().map(|n| n.to_string_lossy().to_string());
                        this.reparse();
                    }
                    Err(e) => {
                        this.contents = None;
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

    /// DBeaver's `credentials-config.json`: users and passwords for the import.
    fn choose_credentials(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(t("Choose").into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let read = std::fs::read(&path).map_err(anyhow::Error::from).and_then(|data| transfer::dbeaver_credentials(&data));
            this.update(cx, |this, cx| {
                match read {
                    Ok(creds) => {
                        this.credentials = creds;
                        this.credentials_file = path.file_name().map(|n| n.to_string_lossy().to_string());
                        this.message = None;
                        this.reparse();
                    }
                    Err(e) => this.message = Some((false, t_dyn(&format!("{e:#}")).to_string())),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn reparse(&mut self) {
        let Some(contents) = &self.contents else { return };
        self.message = None;
        match transfer::parse(self.source, contents, &self.engine.connections(), &self.credentials) {
            Ok(list) => {
                // Duplicates stay visible but unchecked: importing the same file twice adds nothing.
                self.selected = list.iter().filter(|c| c.status == Status::Ready).map(|c| c.source_id.clone()).collect();
                self.candidates = list;
            }
            Err(e) => {
                self.candidates.clear();
                self.selected.clear();
                self.message = Some((false, t_dyn(&format!("{e:#}")).to_string()));
            }
        }
    }

    fn import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.engine.store();
        let mut groups = store.groups().unwrap_or_default();
        let (mut done, mut with_password, mut failed) = (0, 0, Vec::new());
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
            match self.engine.save_connection(config, cand.password.clone()) {
                Ok(()) if cand.password.is_some() => {
                    done += 1;
                    with_password += 1;
                }
                Ok(()) => done += 1,
                Err(e) => failed.push(format!("{}: {e:#}", cand.label)),
            }
        }
        (self.on_imported)(window, cx);
        if failed.is_empty() {
            window.close_dialog(cx);
            let note = if with_password == done { String::new() } else { format!(" {}", t("Missing passwords are asked on first use.")) };
            window.push_notification(format!("{}{note}", tr!("{count} connections imported.", count = done)), cx);
        } else {
            self.message = Some((false, tr!("{count} imported; failed: {failures}", count = done, failures = failed.join("; "))));
            cx.notify();
        }
    }
}

/// Writes every exportable connection (without passwords) to a file the user picks. Only `only`, when given.
pub fn export(engine: &Engine, only: Option<Vec<String>>, window: &mut Window, cx: &mut App) {
    let connections: Vec<_> = engine.connections().into_iter().filter(|c| only.as_ref().is_none_or(|ids| ids.contains(&c.id))).collect();
    let groups = engine.store().groups().unwrap_or_default();
    let stamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let text = transfer::export(&connections, &groups, &stamp);
    let path = cx.prompt_for_new_path(&crate::dump_dialog::documents_dir(), Some("omni-sql-connections.json"));
    window
        .spawn(cx, async move |cx| {
            let Ok(Ok(Some(path))) = path.await else { return };
            let result = std::fs::write(&path, text);
            cx.update(|window, cx| match result {
                Ok(()) => window.push_notification(tr!("Connections exported to {path} (without passwords)", path = path.display()), cx),
                Err(e) => window.push_notification(tr!("Export failed: {error}", error = e), cx),
            })
            .ok();
        })
        .detach();
}

impl Render for ConnectionImport {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let hint = match self.source {
            Source::OmniSql => t("A file made by Export connections on another computer. Passwords are not in it."),
            Source::Dbeaver => t("DBeaver's data-sources.json (workspace6/General/.dbeaver). Optional: also add credentials-config.json from the same folder to import user names and passwords; they go straight to the keyring and are never exported."),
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
                    .child(Button::new("imp-file").outline().small().label(t("Choose file…")).on_click(cx.listener(|this, _, window, cx| this.choose_file(window, cx))))
                    .when_some(self.file.clone(), |el, f| el.child(div().text_sm().child(f))),
            )
            .when(self.source == Source::Dbeaver, |el| {
                el.child(
                    h_flex()
                        .gap_2()
                        .child(Button::new("imp-creds").outline().small().label(t("Add credentials-config.json…")).on_click(cx.listener(|this, _, window, cx| this.choose_credentials(window, cx))))
                        .when_some(self.credentials_file.clone(), |el, f| el.child(div().text_sm().child(format!("{f} · {}", tr!("{count} saved logins", count = self.credentials.len()))))),
                )
            })
            .when(!self.candidates.is_empty(), |el| {
                el.child(
                    div().id("imp-list").max_h(px(360.)).overflow_y_scroll().border_1().border_color(cx.theme().border).rounded_md().p_2().child(
                        v_flex().gap_1().children(self.candidates.iter().enumerate().map(|(i, c)| {
                            let id = c.source_id.clone();
                            let note = match &c.status {
                                Status::Ready => None,
                                Status::Duplicate => Some(t("already saved").to_string()),
                                Status::Unsupported(why) => Some(format!("{} ({})", t_dyn(why), c.driver)),
                            };
                            let detail = c.config.as_ref().map(|k| format!("{} · {}", k.dialect.label(), k.endpoint));
                            let detail = detail.into_iter().chain(note).collect::<Vec<_>>().join(" · ");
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
                                        .child(div().text_xs().text_color(muted).child(detail)),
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
                    .child(Button::new("imp-cancel").outline().label(t("Close")).on_click(|_, window, cx| window.close_dialog(cx)))
                    .child(
                        Button::new("imp-ok")
                            .primary()
                            .label(tr!("Import {count}", count = count))
                            .disabled(count == 0)
                            .on_click(cx.listener(|this, _, window, cx| this.import(window, cx))),
                    ),
            )
    }
}
