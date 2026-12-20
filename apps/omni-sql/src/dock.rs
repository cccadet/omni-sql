//! The window's dock (gpui-kit): the explorer on the left, the editor and the
//! results in the center. Panels can be resized, collapsed and moved; the
//! layout and the window's place are kept in `omni-sql.db` and come back on
//! the next start.

use crate::i18n::t;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::dock::{
    BasePanel, DockArea, DockAreaState, DockEvent, DockLayout, DockPlacement, DockSkin, Panel, PanelControl, PanelEvent, PanelStyle, panel_handle,
    register_panel,
};
use gpui_kit::*;
use omni_engine::Engine;
use serde::{Deserialize, Serialize};

use crate::explorer::Explorer;
use crate::workspace::Workspace;

/// Setting with the dock's layout ([`DockAreaState`] as JSON).
const DOCK_SETTING: &str = "layout.dock";
/// Setting with the window's place ([`SavedWindow`]).
const WINDOW_SETTING: &str = "layout.window";
/// Layout version; a saved layout of another version is ignored.
const VERSION: usize = 1;
const EXPLORER: &str = "explorer";
const EDITOR: &str = "editor";
const RESULTS: &str = "results";

/// The explorer as a dock panel.
pub struct ExplorerPanel {
    explorer: Entity<Explorer>,
    focus: FocusHandle,
}

/// The query tabs' strip, toolbar and editor, drawn by the workspace for the
/// active tab.
pub struct EditorPanel {
    workspace: WeakEntity<Workspace>,
    focus: FocusHandle,
    _observe: Option<Subscription>,
}

/// The active tab's results.
pub struct ResultsPanel {
    workspace: WeakEntity<Workspace>,
    focus: FocusHandle,
    _observe: Option<Subscription>,
}

impl EventEmitter<PanelEvent> for ExplorerPanel {}
impl EventEmitter<PanelEvent> for EditorPanel {}
impl EventEmitter<PanelEvent> for ResultsPanel {}

macro_rules! focusable {
    ($($t:ty),*) => {$(
        impl Focusable for $t {
            fn focus_handle(&self, _: &App) -> FocusHandle {
                self.focus.clone()
            }
        }
    )*};
}
focusable!(ExplorerPanel, EditorPanel, ResultsPanel);

macro_rules! panel {
    ($t:ty, $name:expr, $title:expr) => {
        impl BasePanel for $t {
            fn panel_name(&self) -> &'static str {
                $name
            }
            // The three panels are the whole window: none can be closed.
            fn closable(&self, _: &App) -> bool {
                false
            }
        }
        impl Panel for $t {
            fn title(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                $title
            }
            fn zoom_control(&self, _: &App) -> Option<PanelControl> {
                Some(PanelControl::Menu)
            }
            fn inner_padding(&self, _: &App) -> bool {
                false
            }
            // Each panel carries its own header, as in the old app: no
            // "Explorer" / "Editor" / "Results" bar above it.
            fn title_bar(&self, _: &App) -> bool {
                false
            }
        }
    };
}
panel!(ExplorerPanel, EXPLORER, t("Explorer"));
panel!(EditorPanel, EDITOR, t("Editor"));
panel!(ResultsPanel, RESULTS, t("Results"));

impl Render for ExplorerPanel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().track_focus(&self.focus).child(self.explorer.clone())
    }
}

impl Render for EditorPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = self.workspace.update(cx, |w, cx| w.render_editor_panel(window, cx)).ok();
        div().size_full().track_focus(&self.focus).children(content)
    }
}

impl Render for ResultsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = self.workspace.update(cx, |w, cx| w.render_results_panel(window, cx)).ok();
        div().size_full().track_focus(&self.focus).children(content)
    }
}

/// The dock and its panels, owned by the workspace.
pub struct Dock {
    pub area: Entity<DockArea>,
    explorer: Entity<ExplorerPanel>,
    editor: Entity<EditorPanel>,
    results: Entity<ResultsPanel>,
    /// Bumped on each layout change; a save runs only for the latest one.
    generation: Rc<std::cell::Cell<u64>>,
    _subs: Vec<Subscription>,
}

impl Dock {
    /// Builds the dock for `workspace` (being constructed: `cx` is its
    /// context) and restores the saved layout, or the default one.
    pub fn new(engine: &Engine, explorer: Entity<Explorer>, window: &mut Window, cx: &mut Context<Workspace>) -> Self {
        let workspace = cx.weak_entity();
        let (area, skin) = DockSkin::dock_area("omni-dock", Some(VERSION), window, cx);
        skin.set_panel_style(PanelStyle::Auto, cx);
        let explorer = cx.new(|cx| ExplorerPanel { explorer, focus: cx.focus_handle() });
        let editor = cx.new(|cx| EditorPanel { workspace: workspace.clone(), focus: cx.focus_handle(), _observe: None });
        let results = cx.new(|cx| ResultsPanel { workspace, focus: cx.focus_handle(), _observe: None });

        // A saved layout names its panels; they are the ones already built.
        let (e, d, r) = (explorer.clone(), editor.clone(), results.clone());
        register_panel(cx, EXPLORER, move |_, _, _| panel_handle(e.clone()));
        register_panel(cx, EDITOR, move |_, _, _| panel_handle(d.clone()));
        register_panel(cx, RESULTS, move |_, _, _| panel_handle(r.clone()));

        let mut dock = Self { area, explorer, editor, results, generation: Rc::default(), _subs: vec![] };
        let saved = engine
            .store()
            .setting::<serde_json::Value>(DOCK_SETTING)
            .and_then(|v| serde_json::from_value::<DockAreaState>(v).ok())
            .filter(|s| s.version == Some(VERSION));
        let loaded = saved.is_some_and(|state| {
            dock.area.update(cx, |a, cx| a.load(state, window, cx)).is_ok() && dock.has_all_panels(cx)
        });
        if !loaded {
            dock.reset(window, cx);
        }

        let (engine, generation) = (engine.clone(), dock.generation.clone());
        let save = cx.subscribe(&dock.area, move |_, area, event: &DockEvent, cx| {
            if !matches!(event, DockEvent::LayoutChanged) {
                return;
            }
            let id = generation.get() + 1;
            generation.set(id);
            let (engine, generation, area) = (engine.clone(), generation.clone(), area.downgrade());
            cx.spawn(async move |_, cx| {
                cx.background_executor().timer(Duration::from_millis(500)).await;
                if generation.get() != id {
                    return;
                }
                let state = area.read_with(cx, |a, cx| a.dump(cx)).ok();
                if let Some(state) = state.and_then(|s| serde_json::to_value(s).ok())
                    && let Err(e) = engine.store().set_setting(DOCK_SETTING, &state)
                {
                    tracing::warn!("could not save the dock layout: {e:#}");
                }
            })
            .detach();
        });
        dock._subs.push(save);
        dock
    }

    /// Makes the editor and results panels redraw when the workspace does
    /// (it redraws when the active tab changes or notifies).
    pub fn follow(&mut self, workspace: &Entity<Workspace>, cx: &mut App) {
        let ws = workspace.clone();
        self.editor.update(cx, |p, cx| p._observe = Some(cx.observe(&ws, |_, _, cx| cx.notify())));
        self.results.update(cx, |p, cx| p._observe = Some(cx.observe(&ws, |_, _, cx| cx.notify())));
    }

    /// The default layout: explorer docked left, editor over results.
    pub fn reset(&mut self, window: &mut Window, cx: &mut App) {
        let (explorer, editor, results) = (self.explorer.clone(), self.editor.clone(), self.results.clone());
        self.area.update(cx, |a, cx| {
            a.set_dock(DockPlacement::Left, DockLayout::tabs().panel_view(panel_handle(explorer), cx), window, cx);
            // The old app's sidebar width: narrower cuts the sync status and the search hint.
            a.set_dock_size(DockPlacement::Left, px(260.), window, cx);
            a.set_center(
                DockLayout::v_split()
                    .child(DockLayout::tabs().panel_view(panel_handle(editor), cx), Some(px(400.)))
                    .child(DockLayout::tabs().panel_view(panel_handle(results), cx), None),
                window,
                cx,
            );
        });
    }

    /// Hides or shows the explorer (the ☰ menu's "Toggle sidebar").
    pub fn toggle_explorer(&mut self, window: &mut Window, cx: &mut App) {
        self.area.update(cx, |a, cx| a.toggle_dock(DockPlacement::Left, window, cx));
    }

    /// A saved layout must still hold the three panels.
    fn has_all_panels(&self, cx: &App) -> bool {
        let state = serde_json::to_string(&self.area.read(cx).dump(cx)).unwrap_or_default();
        [EXPLORER, EDITOR, RESULTS].iter().all(|name| state.contains(&format!("\"{name}\"")))
    }
}

/// The window's place, as saved.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct SavedWindow {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

impl SavedWindow {
    fn of(bounds: WindowBounds) -> Self {
        let (b, maximized) = match bounds {
            WindowBounds::Windowed(b) => (b, false),
            WindowBounds::Maximized(b) | WindowBounds::Fullscreen(b) => (b, true),
        };
        Self { x: b.origin.x.into(), y: b.origin.y.into(), width: b.size.width.into(), height: b.size.height.into(), maximized }
    }

    /// Fits the saved place inside one of `screens` (their visible areas):
    /// the one it overlaps most, else the first. The size is cut down to the
    /// screen and the window moved in, so no part of it is off screen.
    pub fn fit(&self, screens: &[Bounds<Pixels>], min: Size<Pixels>) -> Option<WindowBounds> {
        let saved = Bounds::new(point(px(self.x), px(self.y)), size(px(self.width), px(self.height)));
        let overlap = |s: &Bounds<Pixels>| {
            let i = s.intersect(&saved);
            f32::from(i.size.width).max(0.) * f32::from(i.size.height).max(0.)
        };
        let screen = screens.iter().max_by(|a, b| overlap(a).total_cmp(&overlap(b))).filter(|s| overlap(s) > 0.).or(screens.first())?;
        let width = saved.size.width.clamp(min.width.min(screen.size.width), screen.size.width);
        let height = saved.size.height.clamp(min.height.min(screen.size.height), screen.size.height);
        let x = saved.origin.x.clamp(screen.origin.x, screen.origin.x + screen.size.width - width);
        let y = saved.origin.y.clamp(screen.origin.y, screen.origin.y + screen.size.height - height);
        let bounds = Bounds::new(point(x, y), size(width, height));
        Some(if self.maximized { WindowBounds::Maximized(bounds) } else { WindowBounds::Windowed(bounds) })
    }
}

/// Where the window opens: the saved place fitted to the screens, else
/// centered at the default size.
pub fn initial_window_bounds(engine: &Engine, default: Size<Pixels>, min: Size<Pixels>, cx: &App) -> WindowBounds {
    let screens: Vec<_> = cx.displays().iter().map(|d| d.visible_bounds()).collect();
    engine
        .store()
        .setting::<SavedWindow>(WINDOW_SETTING)
        .and_then(|saved| saved.fit(&screens, min))
        .unwrap_or_else(|| WindowBounds::Windowed(Bounds::centered(None, default, cx)))
}

/// Saves the window's place whenever it moves or changes size (debounced).
pub fn keep_window_bounds(engine: Engine, window: &mut Window, cx: &mut Context<Workspace>) -> Subscription {
    let generation: Rc<std::cell::Cell<u64>> = Rc::default();
    cx.observe_window_bounds(window, move |_, window, cx| {
        let saved = SavedWindow::of(window.window_bounds());
        let id = generation.get() + 1;
        generation.set(id);
        let (engine, generation) = (engine.clone(), generation.clone());
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(Duration::from_millis(500)).await;
            if generation.get() == id
                && let Err(e) = engine.store().set_setting(WINDOW_SETTING, &saved)
            {
                tracing::warn!("could not save the window's place: {e:#}");
            }
        })
        .detach();
    })
}

#[cfg(test)]
mod tests {
    use super::SavedWindow;
    use gpui_kit::{Bounds, WindowBounds, point, px, size};

    #[test]
    fn a_saved_window_is_fitted_inside_a_screen() {
        let screens = [Bounds::new(point(px(0.), px(0.)), size(px(1920.), px(1040.))), Bounds::new(point(px(1920.), px(0.)), size(px(1280.), px(984.)))];
        let min = size(px(900.), px(560.));
        let place = |x, y, w, h| SavedWindow { x, y, width: w, height: h, maximized: false };

        // Partly below the first screen: moved up, size kept.
        let WindowBounds::Windowed(b) = place(100., 600., 1440., 900.).fit(&screens, min).unwrap() else { panic!() };
        assert_eq!((b.origin.x, b.origin.y, b.size.height), (px(100.), px(140.), px(900.)));
        // Mostly on the second screen, larger than it: cut to it.
        let WindowBounds::Windowed(b) = place(1900., 10., 1600., 1200.).fit(&screens, min).unwrap() else { panic!() };
        assert_eq!(b, Bounds::new(point(px(1920.), px(0.)), size(px(1280.), px(984.))));
        // On a screen that is gone: brought to the first one.
        let WindowBounds::Windowed(b) = place(-3000., 50., 1000., 700.).fit(&screens, min).unwrap() else { panic!() };
        assert_eq!(b.origin, point(px(0.), px(50.)));
        // Maximized stays maximized.
        assert!(matches!(SavedWindow { maximized: true, ..place(0., 0., 1000., 700.) }.fit(&screens, min), Some(WindowBounds::Maximized(_))));
        assert!(place(0., 0., 1000., 700.).fit(&[], min).is_none());
    }
}
