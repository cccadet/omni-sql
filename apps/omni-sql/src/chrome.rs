//! Pieces of the window layout shared by the workspace and the query tabs:
//! the logo, the icon of each database, the database a connection points
//! to, and the editor's minimap.

use crate::i18n::{t, tr};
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
        Dialect::Firestore => 0xffa000,
        Dialect::S3 => 0xe8912d,
        Dialect::Jdbc | Dialect::Odbc => 0x9aa0a6,
        Dialect::FlightSql => 0x3b9ec9,
        Dialect::BigQuery => 0x4386fa,
        Dialect::Snowflake => 0x29b5e8,
        Dialect::ClickHouse => 0xe0c200,
        Dialect::Trino => 0xdd00a1,
        Dialect::Cassandra => 0x1287b1,
        Dialect::Hana => 0x0070b1,
        Dialect::Db2 => 0x24a148,
    };
    Icon::new(Lucide::Database).small().text_color(rgb(color))
}

/// The old app's colors over gpui-kit's theme, after each light/dark change:
/// an amber primary (black text), a solid red for destructive buttons and a
/// dim backdrop behind dialogs (the default barely shows on the light theme).
pub fn apply_brand_colors(cx: &mut App) {
    let dark = cx.theme().mode.is_dark();
    gpui_kit::component::Theme::update(cx, |t| {
        let c = &mut t.colors;
        c.primary = amber();
        c.primary_hover = rgb(0xffc94d).into();
        c.primary_active = rgb(0xe0a21f).into();
        c.primary_foreground = black();
        c.button_primary = c.primary;
        c.button_primary_hover = c.primary_hover;
        c.button_primary_active = c.primary_active;
        c.button_primary_foreground = black();
        c.button_danger = rgb(0xdc2626).into();
        c.button_danger_hover = rgb(0xef4444).into();
        c.button_danger_active = rgb(0xb91c1c).into();
        c.button_danger_foreground = white();
        c.overlay = black().opacity(if dark { 0.55 } else { 0.4 });
    });
}

/// The keywords (SELECT, FROM…) in the old editor's bold amber instead of
/// the default blue; every other color stays the editor's default. Call
/// after every theme change.
pub fn apply_editor_theme(cx: &mut App) {
    // Notices open under the tabs and the toolbar: over them they took the clicks.
    gpui_kit::component::Theme::global_mut(cx).notification.margins.top = px(124.);
    use gpui_kit::component::highlighter::HighlightTheme;
    let dark = cx.theme().mode.is_dark();
    let base = if dark { HighlightTheme::default_dark() } else { HighlightTheme::default_light() };
    let Ok(mut value) = serde_json::to_value(base.as_ref()) else { return };
    let keyword = if dark { "#FECF78" } else { "#D97706" };
    if let Some(syntax) = value.pointer_mut("/style/syntax").and_then(|s| s.as_object_mut()) {
        syntax.insert("keyword".into(), serde_json::json!({ "color": keyword, "font_weight": 700 }));
    }
    if let Some(style) = value.pointer_mut("/style").and_then(|s| s.as_object_mut()) {
        let (line, active) = if dark { ("#6E6E6E", "#CCCCCC") } else { ("#9CA3AF", "#4B5563") };
        style.insert("editor.line_number".into(), line.into());
        style.insert("editor.active_line_number".into(), active.into());
    }
    if let Ok(theme) = serde_json::from_value::<HighlightTheme>(value) {
        gpui_kit::component::Theme::update(cx, |t| t.highlight_theme = Arc::new(theme));
    }
}

/// The old app's logo of each database (16×16 SVG).
fn dialect_svg(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Postgres => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M12.5 3C11.2 3 10.1 3.5 9.3 4.3L8 3.5L6.7 4.3C5.9 3.5 4.8 3 3.5 3C1.8 3 0.5 4.6 0.5 6.5C0.5 8.4 1.8 10 3.5 10C4.1 10 4.6 9.9 5.1 9.6L6 11.5L5.5 13.5H7L7.8 11.8C8.2 11.9 8.6 12 9 12C11 12 12.5 10.3 12.5 8.5C12.5 6.3 10.8 4.5 9 4.5C8.7 4.5 8.4 4.5 8.1 4.6L9 3L10.5 3.8C10.8 3.4 11.6 3 12.5 3Z" fill="#4b8bd6"/></svg>"##,
        Dialect::MySql => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M3 4.5C3 3.7 3.7 3 4.5 3H8C9 3 9.8 3.6 10.1 4.4L11.5 8L10.1 11.6C9.8 12.4 9 13 8 13H4.5C3.7 13 3 12.3 3 11.5V4.5Z" fill="#00758F"/><path d="M10.1 4.4L11.5 8L12.5 5.5C12.7 5 13.1 4.7 13.5 4.5C12.5 3.5 11.3 3.5 10.1 4.4Z" fill="#00A4D6"/><circle cx="11" cy="8" r="0.8" fill="white"/></svg>"##,
        Dialect::MariaDb => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><defs><linearGradient id="g" x1="3" y1="3" x2="13" y2="13" gradientUnits="userSpaceOnUse"><stop offset="0%" stop-color="#1b7a8c"/><stop offset="100%" stop-color="#0a9a9a"/></linearGradient></defs><path d="M4 3L5.5 6H10.5L12 3L13 5V9C13 11 11.5 13 9 13H7C4.5 13 3 11 3 9V5L4 3Z" fill="url(#g)"/><circle cx="6.5" cy="8" r="1" fill="white"/><circle cx="9.5" cy="8" r="1" fill="white"/><ellipse cx="8" cy="10" rx="1" ry="0.6" fill="#E8530E"/></svg>"##,
        Dialect::SqlServer => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M3 4.5V11.5C3 12.6 5.2 13.5 8 13.5C10.8 13.5 13 12.6 13 11.5V4.5" fill="#CC2927"/><ellipse cx="8" cy="11.5" rx="5" ry="2" fill="#A01E1C"/><ellipse cx="8" cy="4.5" rx="5" ry="2" fill="#E8403E"/><ellipse cx="8" cy="4.5" rx="3" ry="1.3" fill="#F06060" opacity="0.4"/></svg>"##,
        Dialect::Oracle => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><circle cx="8" cy="8" r="5.5" stroke="#F80000" stroke-width="2" fill="#F80000" fill-opacity="0.15"/></svg>"##,
        Dialect::Sqlite => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path fill="#1a6c9c" d="M3 3.5v9c0 1.1 2.2 2 5 2s5-.9 5-2v-9c0 1.1-2.2 2-5 2s-5-.9-5-2Z"/><ellipse cx="8" cy="3.5" rx="5" ry="2" fill="#0F80CC"/><path stroke="#97D9F6" stroke-width="0.8" fill="none" d="M3 7.5c0 1.1 2.2 2 5 2s5-.9 5-2"/></svg>"##,
        Dialect::DuckDb => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><circle cx="12" cy="12" r="11" fill="#fff100"/><circle cx="12" cy="12" r="6.8" fill="#111"/><circle cx="13.7" cy="10.3" r="3.1" fill="#fff100"/></svg>"##,
        Dialect::MongoDb => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path fill="#47A248" d="M8 0C6 3 3 5 3 8c0 3 2 5 5 6 3-1 5-3 5-6 0-3-3-5-5-8Z"/><path stroke="#235A27" d="M8 4v12"/></svg>"##,
        Dialect::S3 => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M3 5.5C3 4.1 5.2 3 8 3s5 1.1 5 2.5S10.8 8 8 8 3 6.9 3 5.5Z" fill="#E8722B"/><path d="M3 5.5v5C3 11.9 5.2 13 8 13s5-1.1 5-2.5v-5" stroke="#E8722B" stroke-width="1.5" fill="none"/></svg>"##,
        Dialect::Jdbc => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><rect x="5" y="2" width="6" height="5" rx="1" fill="#999"/><rect x="6.5" y="3.5" width="1" height="2" rx="0.3" fill="#555"/><rect x="8.5" y="3.5" width="1" height="2" rx="0.3" fill="#555"/><rect x="7.2" y="7" width="1.6" height="4" rx="0.5" fill="#999"/><rect x="6" y="10" width="4" height="2" rx="1" fill="#999"/></svg>"##,
        Dialect::FlightSql => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M2 3.5L6 8L2 12.5M6.5 3.5L10.5 8L6.5 12.5M11 3.5L15 8L11 12.5" stroke="#3b9ec9" stroke-width="1.8" fill="none" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
        Dialect::Firestore => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path fill="#FFA000" d="M2 5.500L14 1v4L2 9.500Z"/><path fill="#F57C00" d="M2 10.500L8 8.250L14 10.500V14L8 11.750L2 14Z"/></svg>"##,
        Dialect::BigQuery => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M4.500 1.500H11.500L15 8L11.500 14.500H4.500L1 8L4.500 1.500Z" fill="#4386FA"/><circle cx="7.500" cy="7.500" r="2.800" stroke="#fff" stroke-width="1.300" fill="none"/><path d="M9.700 9.700L11.500 11.500" stroke="#fff" stroke-width="1.500" stroke-linecap="round"/></svg>"##,
        Dialect::Snowflake => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M8 1.500V14.500M2.400 4.700L13.600 11.300M13.600 4.700L2.400 11.300M6.300 2.800L8 4.300L9.700 2.800M6.300 13.200L8 11.700L9.700 13.200" stroke="#29B5E8" stroke-width="1.500" fill="none" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
        Dialect::ClickHouse => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M2 2H3.700V14H2ZM5 2H6.700V14H5ZM8 2H9.700V14H8ZM11 2H12.700V14H11Z" fill="#E0C200"/><path d="M13.500 6.800H15V9.200H13.500Z" fill="#E03A3A"/></svg>"##,
        Dialect::Trino => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><ellipse cx="8" cy="9" rx="4.500" ry="5" fill="#DD00A1"/><path d="M5.500 5.500L4 1.500M10.500 5.500L12 1.500" stroke="#DD00A1" stroke-width="1.700" stroke-linecap="round"/><circle cx="6.300" cy="8.500" r="1" fill="#fff"/><circle cx="9.700" cy="8.500" r="1" fill="#fff"/></svg>"##,
        Dialect::Cassandra => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M1 8C3 4.500 5.500 3.200 8 3.200S13 4.500 15 8C13 11.500 10.500 12.800 8 12.800S3 11.500 1 8Z" fill="#1287B1"/><circle cx="8" cy="8" r="3" fill="#fff"/><circle cx="8" cy="8" r="1.400" fill="#123"/></svg>"##,
        Dialect::Hana => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M1 3.500H15L8.500 12.500H1V3.500Z" fill="#0070B1"/><path d="M4 5.500V10.500M7.500 5.500V10.500M4 8H7.500" stroke="#fff" stroke-width="1.300" stroke-linecap="round"/></svg>"##,
        Dialect::Db2 => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M3 4.500V11.500C3 12.600 5.200 13.500 8 13.500S13 12.600 13 11.500V4.500" fill="#198038"/><ellipse cx="8" cy="4.500" rx="5" ry="2" fill="#42BE65"/><path d="M3 8C3 9.100 5.200 10 8 10S13 9.100 13 8" stroke="#A7F0BA" stroke-width="0.900" fill="none"/></svg>"##,
        Dialect::Odbc => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><ellipse cx="6" cy="8" rx="3.5" ry="2.5" stroke="#999" stroke-width="1.5" fill="none"/><ellipse cx="10" cy="8" rx="3.5" ry="2.5" stroke="#999" stroke-width="1.5" fill="none"/></svg>"##,
    }
}

/// Marks of the databases that speak another one's protocol.
fn product_svg(product: &str) -> Option<&'static str> {
    Some(match product {
        "cockroachdb" => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><circle cx="8" cy="8" r="6.5" fill="#6933FF"/><path d="M8 3.5C10.5 6 10.5 10 8 12.5C5.500 10 5.500 6 8 3.500Z" fill="#fff"/></svg>"##,
        "yugabytedb" => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M3 2.500L8 9V14M13 2.500L8 9" stroke="#FF5F3B" stroke-width="2.600" fill="none" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
        "timescaledb" => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><rect x="1.500" y="1.500" width="13" height="13" rx="3" fill="#FDB515"/><path d="M4 11L7 7L9 9L12 5" stroke="#111" stroke-width="1.500" fill="none" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
        "supabase" => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M9 1L2.500 9.500H8V15L13.500 6.500H9V1Z" fill="#3ECF8E"/></svg>"##,
        "neon" => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M3 13V3H13V11L8 6.500V13H3Z" fill="#00B87A"/></svg>"##,
        "tidb" => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M8 1L14 4.500V11.500L8 15L2 11.500V4.500L8 1Z" fill="#E4002B"/><path d="M8 4L5 5.800V7.500L7.200 6.200V11.500L8.800 12.300V6.200L11 7.500V5.800L8 4Z" fill="#fff"/></svg>"##,
        "singlestore" => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><circle cx="8" cy="8" r="5.500" stroke="#AA00FF" stroke-width="2.400" fill="none" stroke-dasharray="26 9"/><circle cx="8" cy="8" r="1.800" fill="#AA00FF"/></svg>"##,
        "scylladb" => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M8 2C11.500 2 13.500 4.500 13.500 7.500C13.500 10 12 11 12 14H10.500V11H8.800V14H7.200V11H5.500V14H4C4 11 2.500 10 2.500 7.500C2.500 4.500 4.500 2 8 2Z" fill="#57D1E5"/><circle cx="6" cy="7.500" r="1" fill="#123"/><circle cx="10" cy="7.500" r="1" fill="#123"/></svg>"##,
        _ => return None,
    })
}

/// The logo of a saved connection's database: its product's, else the dialect's.
pub fn connection_logo(c: &ConnectionConfig, size: Pixels) -> impl IntoElement + use<> {
    svg_logo(c.product().and_then(|p| product_svg(p.id)).unwrap_or_else(|| dialect_svg(c.dialect)), size)
}

/// The logo of a product.
pub fn product_logo(p: &omni_core::Product, size: Pixels) -> impl IntoElement + use<> {
    svg_logo(product_svg(p.id).unwrap_or_else(|| dialect_svg(p.dialect)), size)
}

/// The logo of a database, as the old app drew it beside each connection.
pub fn dialect_logo(dialect: Dialect, size: Pixels) -> impl IntoElement + use<> {
    svg_logo(dialect_svg(dialect), size)
}

fn svg_logo(svg: &'static str, size: Pixels) -> impl IntoElement + use<> {
    thread_local! {
        static CACHE: std::cell::RefCell<std::collections::HashMap<&'static str, Arc<Image>>> = Default::default();
    }
    let image = CACHE.with(|c| c.borrow_mut().entry(svg).or_insert_with(|| Arc::new(Image::from_bytes(ImageFormat::Svg, svg.as_bytes().to_vec()))).clone());
    img(ImageSource::Image(image)).size(size).flex_shrink_0()
}

/// The database a connection opens: the path of a URL or `host/db`, the
/// file name of a local database, empty when the endpoint does not say.
pub fn database_name(c: &ConnectionConfig) -> String {
    let e = c.endpoint.trim();
    match c.dialect {
        Dialect::Sqlite | Dialect::DuckDb => std::path::Path::new(e).file_name().and_then(|n| n.to_str()).unwrap_or(e).to_string(),
        Dialect::Odbc | Dialect::Jdbc | Dialect::FlightSql | Dialect::S3 => String::new(),
        Dialect::BigQuery | Dialect::Firestore => e.to_string(),
        Dialect::Snowflake => c.option_str("database").unwrap_or_default().to_string(),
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
        None => t("No connection").into(),
    }
}

/// "3 min ago" style age of a timestamp in milliseconds.
pub fn age(ms: i64) -> String {
    let mins = (omni_engine::omni_store::now_ms() - ms).max(0) / 60_000;
    match mins {
        0 => t("just now").into(),
        m if m < 60 => tr!("{minutes} min ago", minutes = m),
        m if m < 60 * 24 => tr!("{hours}h ago", hours = m / 60),
        m => tr!("{days}d ago", days = m / (60 * 24)),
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
        Activity, ArrowDown, ArrowUp, ArrowUpDown, ChevronDown, ChevronLeft, ChevronRight, CircleCheck, CircleX, Columns3, Copy, Database, Download, EllipsisVertical, Funnel, Grid3x3,
        Clock, Info, Key, KeyRound, Link, LoaderCircle, LogOut, Menu, MessageSquare, Network, Pencil, Plug, RotateCcw, Save, Search, Server, SquareFunction, Table,
        TextCursorInput, Trash, TriangleAlert, Undo2, Wrench,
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

/// For `on_ok` of dialogs without an action of their own for Enter: the
/// default closes the dialog, losing what was typed in it.
pub fn enter_keeps_open(_: &ClickEvent, _: &mut Window, _: &mut App) -> bool {
    false
}
