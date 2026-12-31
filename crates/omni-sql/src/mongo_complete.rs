//! Completion inside a native MongoDB query envelope (Extended JSON):
//! envelope keys, databases, collections, operations, sampled fields,
//! query/update operators and aggregation stages. Port of the old UI's
//! `mongo-autocomplete.ts`; the JSON is scanned as typed, so it works on an
//! incomplete document.

use std::collections::HashMap;

use omni_core::{ColumnMeta, RelationMeta};

use crate::complete::{Catalog, Completion, CompletionItem, ItemKind};

const OPERATIONS: [&str; 7] = ["find", "aggregate", "insertOne", "updateOne", "updateMany", "deleteOne", "deleteMany"];
const ENVELOPE: [&str; 9] = ["database", "collection", "operation", "filter", "projection", "sort", "pipeline", "document", "update"];
const STAGES: [&str; 14] = [
    "$match", "$project", "$sort", "$group", "$limit", "$skip", "$unwind", "$lookup", "$addFields", "$set", "$unset", "$count", "$facet",
    "$replaceRoot",
];
const OPERATORS: [&str; 15] =
    ["$eq", "$ne", "$gt", "$gte", "$lt", "$lte", "$in", "$nin", "$exists", "$regex", "$and", "$or", "$not", "$nor", "$elemMatch"];
const EXPRESSIONS: [&str; 15] = [
    "$sum", "$avg", "$min", "$max", "$first", "$last", "$push", "$addToSet", "$cond", "$ifNull", "$concat", "$add", "$subtract",
    "$multiply", "$divide",
];
const UPDATES: [&str; 13] =
    ["$set", "$unset", "$inc", "$mul", "$min", "$max", "$push", "$pull", "$pop", "$addToSet", "$rename", "$setOnInsert", "$currentDate"];

#[derive(Debug, Clone, Default)]
struct Frame {
    key: String,
    array: bool,
    values: HashMap<String, String>,
}

#[derive(Debug)]
struct Context {
    stack: Vec<Frame>,
    root: HashMap<String, String>,
    key: String,
    expect_key: bool,
    /// Byte offset just after the opening quote of the string being typed.
    start: usize,
    partial: String,
}

/// Where the cursor is: only inside a string (a key or a value being typed).
fn context(text: &str, cursor: usize) -> Option<Context> {
    let prefix = &text[..cursor];
    let mut stack: Vec<Frame> = vec![];
    let mut root = HashMap::new();
    let mut key = String::new();
    let mut expect_key = false;
    let bytes = prefix.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let start = i + 1;
                let mut j = start;
                let mut closed = false;
                while j < bytes.len() {
                    match bytes[j] {
                        b'\\' => j += 2,
                        b'"' => {
                            closed = true;
                            break;
                        }
                        _ => j += 1,
                    }
                }
                if !closed {
                    let partial = prefix.get(start..).unwrap_or_default().to_string();
                    return Some(Context { stack, root, key, expect_key, start, partial });
                }
                let decoded: String = serde_json::from_str(&prefix[i..=j]).ok()?;
                if expect_key {
                    key = decoded;
                } else if stack.len() == 1 {
                    root.insert(key.clone(), decoded);
                } else if let Some(top) = stack.last_mut() {
                    top.values.insert(key.clone(), decoded);
                }
                i = j + 1;
                continue;
            }
            c @ (b'{' | b'[') => {
                stack.push(Frame { key: std::mem::take(&mut key), array: c == b'[', values: HashMap::new() });
                expect_key = c == b'{';
            }
            b'}' | b']' => {
                key = stack.pop().map(|f| f.key).unwrap_or_default();
                expect_key = false;
            }
            b':' => expect_key = false,
            b',' => {
                key.clear();
                expect_key = !stack.last().is_some_and(|f| f.array);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn field_names(columns: &[ColumnMeta], prefix: &str, out: &mut Vec<String>) {
    for c in columns {
        let name = format!("{prefix}{}", c.name);
        out.push(name.clone());
        field_names(&c.fields, &format!("{name}."), out);
    }
}

fn names_of(columns: &[ColumnMeta]) -> Vec<String> {
    let mut out = vec![];
    field_names(columns, "", &mut out);
    out
}

fn strs(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// Completion for `text` (one statement) at `cursor`; `None` when the cursor
/// is not inside a string of a JSON envelope.
pub fn complete_mongo(text: &str, cursor: usize, cat: &Catalog) -> Option<Completion> {
    let Context { stack, mut root, key, expect_key, start, partial } = context(text, cursor)?;
    if let Ok(serde_json::Value::Object(q)) = serde_json::from_str::<serde_json::Value>(text) {
        for field in ["database", "collection"] {
            if let Some(v) = q.get(field).and_then(|v| v.as_str()) {
                root.entry(field.to_string()).or_insert_with(|| v.to_string());
            }
        }
    }
    let relations: Vec<(&str, &RelationMeta)> =
        cat.schemas.iter().flat_map(|s| s.relations.iter().map(move |r| (s.name.as_str(), r))).collect();
    let database = root.get("database").cloned();
    let in_db = |schema: &str| database.as_deref().is_none_or(|d| d == schema);
    let find = |name: Option<&String>| relations.iter().find(|(s, r)| Some(&r.name) == name && in_db(s)).map(|(_, r)| *r);
    let relation = find(root.get("collection"));
    let mut fields = relation.map(|r| names_of(&r.columns)).unwrap_or_default();
    let parent = stack.last().map(|f| f.key.as_str()).unwrap_or("");
    let grandparent = stack.len().checked_sub(2).and_then(|i| stack.get(i));
    let lookup_at = stack.iter().rposition(|f| f.key == "$lookup");
    let foreign = lookup_at.and_then(|i| find(stack[i].values.get("from")));
    let foreign_fields = foreign.map(|r| names_of(&r.columns)).unwrap_or_default();
    let foreign_pipeline = lookup_at.is_some_and(|i| stack[i + 1..].iter().any(|f| f.key == "pipeline"));
    if foreign_pipeline {
        fields = foreign_fields.clone();
    }
    let filter_at = stack.iter().position(|f| f.key == "filter" || f.key == "$match");
    let mut nested: &[ColumnMeta] = (if foreign_pipeline { foreign } else { relation }).map(|r| r.columns.as_slice()).unwrap_or(&[]);
    for frame in &stack[filter_at.map_or(stack.len(), |i| i + 1)..] {
        if !frame.key.is_empty() && !frame.key.starts_with('$') {
            nested = nested.iter().find(|c| c.name == frame.key).map(|c| c.fields.as_slice()).unwrap_or(&[]);
        }
    }
    let in_pipeline = stack.iter().any(|f| f.key == "pipeline");
    let collections = || relations.iter().filter(|(s, _)| in_db(s)).map(|(_, r)| r.name.clone()).collect::<Vec<_>>();

    let names: Vec<String> = if stack.len() == 1 {
        if expect_key {
            strs(&ENVELOPE)
        } else {
            match key.as_str() {
                "database" => cat.schemas.iter().map(|s| s.name.clone()).collect(),
                "collection" => collections(),
                "operation" => strs(&OPERATIONS),
                _ => vec![],
            }
        }
    } else if expect_key {
        let scope = if parent.is_empty() { grandparent.map(|f| f.key.as_str()).unwrap_or("") } else { parent };
        if grandparent.is_some_and(|g| g.key == "pipeline" && g.array) {
            strs(&STAGES)
        } else if parent == "$lookup" {
            strs(&["from", "localField", "foreignField", "as", "let", "pipeline"])
        } else if parent == "$unwind" {
            strs(&["path", "includeArrayIndex", "preserveNullAndEmptyArrays"])
        } else if parent == "$replaceRoot" {
            strs(&["newRoot"])
        } else if parent == "$facet" || parent == "let" {
            vec![]
        } else if ["filter", "$match", "$and", "$or", "$nor", "$elemMatch"].contains(&scope) {
            let mut v = if parent == "$elemMatch" { names_of(nested) } else { fields.clone() };
            v.extend(strs(&OPERATORS));
            v
        } else if ["projection", "sort", "$project", "$sort", "$set", "$addFields", "document"].contains(&parent)
            || (stack.iter().any(|f| f.key == "update") && UPDATES.contains(&parent))
        {
            fields.clone()
        } else if parent == "$group" {
            let mut v = vec!["_id".to_string()];
            v.extend(fields.clone());
            v
        } else if parent == "update" {
            strs(&UPDATES)
        } else if filter_at.is_some() && !nested.is_empty() {
            names_of(nested)
        } else if in_pipeline {
            strs(&EXPRESSIONS)
        } else {
            strs(&OPERATORS)
        }
    } else if parent == "$lookup" {
        match key.as_str() {
            "from" => collections(),
            "localField" => fields.clone(),
            "foreignField" => foreign_fields,
            _ => vec![],
        }
    } else if (key == "$unset" || parent == "$unset") && in_pipeline {
        fields.clone()
    } else if in_pipeline && partial.starts_with('$') {
        fields.iter().map(|f| format!("${f}")).collect()
    } else {
        vec![]
    };

    let lower = partial.to_lowercase();
    let mut seen = std::collections::HashSet::new();
    let items = names
        .into_iter()
        .filter(|n| n.to_lowercase().starts_with(&lower) && seen.insert(n.clone()))
        .map(|n| {
            let insert = serde_json::to_string(&n).unwrap_or_default();
            let insert = insert[1..insert.len() - 1].to_string();
            CompletionItem { kind: ItemKind::Keyword, label: n, insert, detail: None, tag: None, documentation: None, relevance: 100 }
        })
        .collect();
    Some(Completion { items, replace: start..cursor })
}

/// A starting query for a new MongoDB tab: the URI's database (or the first
/// one in the metadata) and one of its collections.
pub fn initial_mongo_query(endpoint: &str, cat: &Catalog) -> String {
    let from_uri = endpoint
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('/'))
        .map(|(_, path)| path.split('?').next().unwrap_or_default().to_string())
        .filter(|d| !d.is_empty());
    let database = from_uri.or_else(|| cat.schemas.first().map(|s| s.name.clone())).unwrap_or_else(|| "database".into());
    let collection = cat
        .schemas
        .iter()
        .find(|s| s.name == database)
        .and_then(|s| s.relations.first())
        .map(|r| r.name.clone())
        .unwrap_or_else(|| "collection".into());
    let q = serde_json::json!({ "database": database, "collection": collection, "operation": "find", "filter": {} });
    serde_json::to_string_pretty(&q).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use omni_core::{RelationKind, SchemaMeta};

    use super::*;

    fn col(name: &str, fields: Vec<ColumnMeta>) -> ColumnMeta {
        ColumnMeta {
            name: name.into(),
            data_type: "JSON".into(),
            nullable: true,
            is_primary_key: false,
            default_value: None,
            description: None,
            foreign_key_to: None,
            fields,
        }
    }

    fn catalog() -> Catalog {
        let rel = |name: &str, columns| RelationMeta { name: name.into(), kind: RelationKind::Table, description: None, columns, constraints: vec![], stats: None };
        Catalog::new(
            vec![SchemaMeta {
                name: "shop".into(),
                relations: vec![
                    rel("orders", vec![col("_id", vec![]), col("status", vec![]), col("items", vec![col("sku", vec![])])]),
                    rel("products", vec![col("sku", vec![]), col("price", vec![])]),
                ],
                functions: vec![],
            }],
            vec![],
        )
    }

    fn labels(text: &str) -> Vec<String> {
        let cursor = text.find('|').unwrap();
        let text = text.replace('|', "");
        complete_mongo(&text, cursor, &catalog()).map(|c| c.items.into_iter().map(|i| i.label).collect()).unwrap_or_default()
    }

    #[test]
    fn envelope_keys_and_values() {
        assert_eq!(labels(r#"{"col|"#), ["collection"]);
        assert_eq!(labels(r#"{"database":"shop","collection":"o|"#), ["orders"]);
        assert_eq!(labels(r#"{"operation":"up|"#), ["updateOne", "updateMany"]);
        assert!(labels(r#"{"database": |"#).is_empty(), "outside a string");
    }

    #[test]
    fn fields_operators_and_stages() {
        let filter = labels(r#"{"database":"shop","collection":"orders","operation":"find","filter":{"|"#);
        assert!(filter.contains(&"items.sku".to_string()) && filter.contains(&"$or".to_string()), "{filter:?}");
        let stage = labels(r#"{"database":"shop","collection":"orders","operation":"aggregate","pipeline":[{"$gr|"#);
        assert_eq!(stage, ["$group"]);
        let refs = labels(r#"{"database":"shop","collection":"orders","operation":"aggregate","pipeline":[{"$group":{"_id":"$st|"#);
        assert_eq!(refs, ["$status"]);
        let from = labels(r#"{"database":"shop","collection":"orders","operation":"aggregate","pipeline":[{"$lookup":{"from":"pr|"#);
        assert_eq!(from, ["products"]);
        let update = labels(r#"{"database":"shop","collection":"orders","operation":"updateOne","filter":{},"update":{"$i|"#);
        assert_eq!(update, ["$inc"]);
    }

    #[test]
    fn initial_query_uses_uri_database() {
        let q = initial_mongo_query("mongodb://h:27017/shop?authSource=admin", &catalog());
        assert!(q.contains(r#""database": "shop""#) && q.contains(r#""collection": "orders""#), "{q}");
    }
}
