//! Pieces of the window layout shared by the workspace and the query tabs:
//! the logo, the icon of each database, the database a connection points
//! to, and the editor's minimap.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::input::{EditorState, RopeExt as _};
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _};
use gpui_kit::*;
use omni_core::{ConnectionConfig, Dialect};

/// The accretion-disk black hole (decided in docs/LAYOUT_0.md).
const LOGO: &[u8] = include_bytes!("../assets/omni-sql.svg");

/// Amber of the old app: Run button, active tab underline.
pub fn amber() -> Hsla {
    rgb(0xf7b52c).into()
}

pub fn logo(size: Pixels) -> impl IntoElement {
    thread_local! {
        static IMAGE: Arc<Image> = Arc::new(Image::from_bytes(ImageFormat::Svg, LOGO.to_vec()));
    }
    img(ImageSource::Image(IMAGE.with(Arc::clone))).size(size).flex_shrink_0()
}

/// A database icon in the color of its engine.
pub fn dialect_icon(dialect: Dialect) -> Icon {
    let color: u32 = match dialect {
        Dialect::Postgres => 0x4b8bd6,
        Dialect::MySql | Dialect::MariaDb => 0x2fa4c8,
        Dialect::SqlServer => 0xd0453b,
        Dialect::Oracle => 0xe2563c,
        Dialect::Sqlite => 0x5aa9e6,
        Dialect::DuckDb => 0xf4c430,
        Dialect::MongoDb => 0x4faa41,
        Dialect::S3 => 0xe8912d,
        Dialect::Jdbc | Dialect::Odbc => 0x9aa0a6,
    };
    Icon::new(Lucide::Database).small().text_color(rgb(color))
}

/// The database a connection opens: the path of a URL or `host/db`, the
/// file name of a local database, empty when the endpoint does not say.
pub fn database_name(c: &ConnectionConfig) -> String {
    let e = c.endpoint.trim();
    match c.dialect {
        Dialect::Sqlite | Dialect::DuckDb => std::path::Path::new(e).file_name().and_then(|n| n.to_str()).unwrap_or(e).to_string(),
        Dialect::Odbc | Dialect::Jdbc | Dialect::S3 => String::new(),
        _ => {
            let rest = e.split_once("://").map_or(e, |(_, r)| r);
            let rest = rest.rsplit_once('@').map_or(rest, |(_, r)| r);
            rest.split_once('/').map(|(_, db)| db.split(['?', ';']).next().unwrap_or("").to_string()).unwrap_or_default()
        }
    }
}

/// Second line of a query tab: `connection · database`.
pub fn tab_subtitle(c: Option<&ConnectionConfig>) -> String {
    match c {
        Some(c) => match database_name(c) {
            db if db.is_empty() => c.label.clone(),
            db => format!("{} · {db}", c.label),
        },
        None => "No connection".into(),
    }
}

/// "3 min ago" style age of a timestamp in milliseconds.
pub fn age(ms: i64) -> String {
    let mins = (omni_engine::omni_store::now_ms() - ms).max(0) / 60_000;
    match mins {
        0 => "just now".into(),
        m if m < 60 => format!("{m} min ago"),
        m if m < 60 * 24 => format!("{}h ago", m / 60),
        m => format!("{}d ago", m / (60 * 24)),
    }
}

/// Width of the diagnostics lane on the minimap's right edge.
const RULER_WIDTH: f32 = 4.;
const MINIMAP_WIDTH: f32 = 96.;
const ROW: f32 = 2.;
const CHAR: f32 = 1.;
const MAX_COLS: usize = 88;

/// Where the map is: `first` editor row at the top of the editor, `rows`
/// visible in the editor, and the map's own offset when it is taller than
/// its box (it then scrolls with the editor, as Monaco's).
#[derive(Clone, Copy)]
struct MapGeometry {
    first: f32,
    rows: f32,
    offset: f32,
}

fn geometry(lines: usize, scroll_top: f32, line_height: f32, height: f32) -> MapGeometry {
    let rows = (height / line_height).max(1.);
    let first = scroll_top / line_height;
    let total = lines as f32 * ROW;
    let max_first = (lines as f32 - rows).max(0.);
    let offset = if total <= height || max_first <= 0. { 0. } else { (total - height) * (first / max_first).clamp(0., 1.) };
    MapGeometry { first, rows, offset }
}

/// Monaco-style minimap beside the editor: each line drawn as blocks of
/// its words, the visible part shown on hover; click or drag to scroll.
/// `marks`: (line, color) of each diagnostic, drawn on the right edge over
/// the whole text, as Monaco's overview ruler.
pub fn minimap(editor: &Entity<EditorState>, marks: Vec<(usize, Hsla)>, cx: &App) -> AnyElement {
    let state = editor.read(cx);
    let rope = state.text().clone();
    let line_height = state.line_height().map_or(18., f32::from);
    let scroll_top = -(state.scroll_y_f64() as f32);
    let lines = rope.lines_len().max(1);
    let theme = cx.theme();
    let ink = theme.foreground.opacity(0.35);
    let slider = theme.foreground.opacity(0.14);
    let bounds_cell: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::default();
    let scroll_to = {
        let (editor, cell) = (editor.clone(), bounds_cell.clone());
        move |y: Pixels, cx: &mut App| {
            let Some(b) = cell.get() else { return };
            let g = geometry(lines, scroll_top, line_height, f32::from(b.size.height));
            let row = (f32::from(y - b.origin.y) + g.offset) / ROW;
            let first = (row - g.rows / 2.).clamp(0., (lines as f32 - 1.).max(0.));
            editor.update(cx, |e, cx| e.set_scroll_y_f64(-(first as f64 * line_height as f64), cx));
        }
    };
    let scroll_drag = scroll_to.clone();
    let cell = bounds_cell.clone();
    div()
        .id("minimap")
        .w(px(MINIMAP_WIDTH))
        .h_full()
        .flex_shrink_0()
        .on_mouse_down(MouseButton::Left, move |e: &MouseDownEvent, _, cx| scroll_to(e.position.y, cx))
        .on_mouse_move(move |e: &MouseMoveEvent, window, cx| {
            if e.pressed_button == Some(MouseButton::Left) {
                scroll_drag(e.position.y, cx);
            }
            // The slider follows the pointer in and out.
            window.refresh();
        })
        .child(
            canvas(
                move |bounds, _, _| {
                    cell.set(Some(bounds));
                    bounds
                },
                move |_, bounds, window, _| {
                    let height = f32::from(bounds.size.height);
                    let g = geometry(lines, scroll_top, line_height, height);
                    let first = (g.offset / ROW) as usize;
                    let last = (((g.offset + height) / ROW).ceil() as usize).min(lines);
                    let left = bounds.origin.x + px(6.);
                    let block = |s: usize, e: usize, y: Pixels| Bounds::new(point(left + px(s as f32 * CHAR), y), size(px((e - s) as f32 * CHAR), px(ROW - 0.5)));
                    for row in first..last {
                        let y = bounds.origin.y + px(row as f32 * ROW - g.offset);
                        let mut start: Option<usize> = None;
                        let mut col = 0usize;
                        for ch in rope.slice_line(row).chars() {
                            if col >= MAX_COLS || ch == '\n' || ch == '\r' {
                                break;
                            }
                            match (ch.is_whitespace(), start) {
                                (false, None) => start = Some(col),
                                (true, Some(s)) => {
                                    window.paint_quad(fill(block(s, col, y), ink));
                                    start = None;
                                }
                                _ => {}
                            }
                            col += if ch == '\t' { 4 } else { 1 };
                        }
                        if let Some(s) = start {
                            window.paint_quad(fill(block(s, col, y), ink));
                        }
                    }
                    if bounds.contains(&window.mouse_position()) {
                        let y = bounds.origin.y + px(g.first * ROW - g.offset);
                        window.paint_quad(fill(Bounds::new(point(bounds.origin.x, y), size(bounds.size.width, px(g.rows * ROW))), slider));
                    }
                    // Overview ruler: the whole text over the height, one mark per
                    // diagnostic line.
                    let lane = bounds.origin.x + bounds.size.width - px(RULER_WIDTH);
                    let mark_height = (height / lines as f32).clamp(2., 6.);
                    for (line, color) in &marks {
                        let y = bounds.origin.y + px((*line as f32 / lines as f32) * (height - mark_height));
                        window.paint_quad(fill(Bounds::new(point(lane, y), size(px(RULER_WIDTH), px(mark_height))), *color));
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

// Lucide icons beyond gpui-kit's default component set, embedded one by one.
gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        ChevronDown, ChevronLeft, ChevronRight, CircleCheck, CircleX, Columns3, Database, Download, EllipsisVertical, Funnel, Grid3x3, Info, LoaderCircle, Menu, MessageSquare,
        Network, Pencil, Save, Search, SquareFunction, Table, Trash, TriangleAlert, Undo2, Wrench,
    ]
);

/// gpui-kit's assets plus [`ExtraIcons`].
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> anyhow::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        match ExtraIcons.load(path)? {
            Some(bytes) => Ok(Some(bytes)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}
