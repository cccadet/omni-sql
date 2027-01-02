//! Read-only document view of a MongoDB result, as in the old app: each
//! document is a tree whose objects and arrays open and close, with the BSON
//! type beside each value. The tree is flattened into rows of one height so
//! a long result scrolls as a virtual list.

use crate::i18n::tr;
use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use omni_core::DocValue;

#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    /// An object or array (or a whole document): `label` is its type and size.
    Node { label: String, open: bool },
    /// A value, or `{}` / `[]` inside an open empty node (no key).
    Scalar { text: String, kind: &'static str },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    /// Identifies a node across renders, for opening and closing it.
    pub path: String,
    pub depth: usize,
    pub key: String,
    pub body: Body,
}

/// The visible rows of the documents at `rows` (indices into `docs`, in the
/// order shown, as the grid's filter, sort and page leave them): documents
/// start open, nested nodes closed; a path in `toggled` flips that.
pub fn flatten(docs: &[DocValue], rows: &[usize], toggled: &HashSet<String>) -> Vec<Line> {
    let mut out = vec![];
    for &i in rows {
        if let Some(d) = docs.get(i) {
            push(&mut out, i.to_string(), 0, tr!("Document {number}", number = i + 1), d, toggled);
        }
    }
    out
}

fn push(out: &mut Vec<Line>, path: String, depth: usize, key: String, v: &DocValue, toggled: &HashSet<String>) {
    let children: Vec<(String, &DocValue)> = match v {
        DocValue::Scalar { text, kind } => {
            let key = if depth == 0 { key } else { serde_json::to_string(&key).unwrap_or(key) };
            out.push(Line { path, depth, key, body: Body::Scalar { text: text.clone(), kind } });
            return;
        }
        DocValue::Object(fields) => fields.iter().map(|(k, v)| (k.clone(), v)).collect(),
        DocValue::Array(items) => items.iter().enumerate().map(|(i, v)| (i.to_string(), v)).collect(),
    };
    let open = (depth == 0) != toggled.contains(&path);
    let label = match v {
        DocValue::Array(_) => format!("Array [{}]", children.len()),
        _ => format!("Object {{{}}}", children.len()),
    };
    out.push(Line { path: path.clone(), depth, key, body: Body::Node { label, open } });
    if !open {
        return;
    }
    if children.is_empty() {
        let text = if matches!(v, DocValue::Array(_)) { "[]" } else { "{}" };
        out.push(Line { path: format!("{path}/"), depth: depth + 1, key: String::new(), body: Body::Scalar { text: text.into(), kind: "" } });
    }
    for (k, child) in children {
        push(out, format!("{path}/{k}"), depth + 1, k, child, toggled);
    }
}

const ROW: f32 = 22.;

/// Opens or closes the node at a path.
pub type OnToggle = Rc<dyn Fn(String, &mut App)>;

/// The rows as a virtual list. `on_toggle` opens or closes the node at a path.
pub fn view(lines: Rc<Vec<Line>>, on_toggle: OnToggle, cx: &App) -> AnyElement {
    let theme = cx.theme().clone();
    // The old app's colors (Fluent's palette, close to MongoDB Compass):
    // strings green, numbers and booleans blue, other values plain.
    let dark = theme.mode.is_dark();
    let (green, blue) = if dark { (rgb(0x54b054), rgb(0x479ef5)) } else { (rgb(0x0e700e), rgb(0x115ea3)) };
    let count = lines.len();
    uniform_list("documents", count, move |range, _, _| {
        range
            .filter_map(|i| lines.get(i).map(|l| (i, l.clone())))
            .map(|(i, line)| {
                // One guide line per level, as the old app's nested borders.
                let guides = (0..line.depth).map(|_| div().ml(px(12.)).w(px(12.)).h(px(ROW)).flex_shrink_0().border_l_1().border_color(theme.muted_foreground.opacity(0.35)));
                let row = div()
                    .id(("doc-line", i))
                    .h(px(ROW))
                    .pl(px(12.))
                    .pr_3()
                    .flex()
                    .items_center()
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.foreground)
                    .whitespace_nowrap()
                    .when(line.depth == 0, |r| r.border_t_1().border_color(theme.border))
                    .children(guides);
                let type_label = |kind: String| div().flex_shrink_0().ml_2().text_size(px(11.)).text_color(theme.muted_foreground).child(kind);
                match line.body {
                    Body::Node { label, open } => {
                        let on_toggle = on_toggle.clone();
                        let path = line.path.clone();
                        let top = line.depth == 0;
                        row.cursor_pointer()
                            .hover(|s| s.bg(theme.secondary))
                            .child(
                                div()
                                    .w(px(18.))
                                    .flex_shrink_0()
                                    .child(Icon::new(if open { Lucide::ChevronDown } else { Lucide::ChevronRight }).xsmall().text_color(theme.muted_foreground)),
                            )
                            .child(div().when(top, |d| d.font_family(theme.font_family.clone()).font_weight(FontWeight::SEMIBOLD)).child(line.key))
                            .child(type_label(label))
                            .on_click(move |_, _, cx| on_toggle(path.clone(), cx))
                            .into_any_element()
                    }
                    Body::Scalar { text, kind } => {
                        let value_color: Hsla = match kind {
                            "String" => green.into(),
                            "Int32" | "Int64" | "Double" | "Decimal128" | "Boolean" => blue.into(),
                            _ => theme.foreground,
                        };
                        row.child(div().w(px(18.)).flex_shrink_0())
                            .when(!line.key.is_empty(), |r| r.child(div().child(format!("{}: ", line.key))))
                            .child(div().min_w_0().truncate().text_color(value_color).child(text))
                            .when(!kind.is_empty(), |r| r.child(type_label(kind.to_string())))
                            .into_any_element()
                    }
                }
            })
            .collect()
    })
    .size_full()
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use omni_core::DocValue;

    use super::{flatten, Body, Line};

    fn s(text: &str, kind: &'static str) -> DocValue {
        DocValue::Scalar { text: text.into(), kind }
    }

    #[test]
    fn documents_start_open_and_nested_nodes_closed() {
        let docs = vec![DocValue::Object(vec![
            ("_id".into(), s("65a1", "ObjectId")),
            ("items".into(), DocValue::Array(vec![s("1", "Int32")])),
            ("empty".into(), DocValue::Object(vec![])),
        ])];
        let keys = |lines: &[Line]| lines.iter().map(|l| l.key.clone()).collect::<Vec<_>>();
        let closed = flatten(&docs, &[0], &HashSet::new());
        assert_eq!(keys(&closed), vec!["Document 1", "\"_id\"", "items", "empty"]);
        assert_eq!(closed[2].body, Body::Node { label: "Array [1]".into(), open: false });

        let opened = flatten(&docs, &[0], &HashSet::from(["0/items".to_string(), "0/empty".to_string()]));
        assert_eq!(keys(&opened), vec!["Document 1", "\"_id\"", "items", "\"0\"", "empty", ""]);
        assert_eq!(opened[5].body, Body::Scalar { text: "{}".into(), kind: "" });

        let folded = flatten(&docs, &[0], &HashSet::from(["0".to_string()]));
        assert_eq!(keys(&folded), vec!["Document 1"]);
    }

    #[test]
    fn shows_only_the_given_documents_in_their_order() {
        let docs: Vec<DocValue> = (0..3).map(|i| DocValue::Object(vec![("n".into(), s(&i.to_string(), "Int32"))])).collect();
        let lines = flatten(&docs, &[2, 0, 7], &HashSet::new());
        let heads: Vec<_> = lines.iter().filter(|l| l.depth == 0).map(|l| (l.key.clone(), l.path.clone())).collect();
        assert_eq!(heads, vec![("Document 3".to_string(), "2".to_string()), ("Document 1".to_string(), "0".to_string())], "numbered and keyed by the result row; rows past the documents are skipped");
    }
}
