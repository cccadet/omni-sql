//! `/mongo`: converts a bounded SELECT subset into a native MongoDB query
//! envelope (`find` or `aggregate`), without running anything. Port of the
//! old backend's `mongo-sql.ts`, which walked the serde JSON of this same
//! polyglot-sql AST (its TypeScript SDK is a binding of the crate); the walk
//! below keeps that shape so the behaviour stays the same.
//!
//! Supported: one collection, fields and aliases, comparisons, AND/OR/NOT,
//! IN, IS NULL, GROUP BY with COUNT/SUM/AVG/MIN/MAX, HAVING, ORDER BY, LIMIT,
//! and the "latest row" CTE joined back to the same collection. Anything else
//! fails with a reason instead of being dropped.

use polyglot_sql::DialectType;
use serde_json::{Map, Value, json};

type R<T> = Result<T, String>;

fn fail<T>(reason: impl std::fmt::Display) -> R<T> {
    Err(format!("SQL → MongoDB: {reason}"))
}

const AGGREGATES: [&str; 5] = ["count", "sum", "avg", "min", "max"];
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// Strips the `/mongo` command prefix; `None` when the text has none.
pub fn mongo_command_sql(text: &str) -> Option<&str> {
    let rest = text.trim_start();
    let head = rest.get(..6)?;
    if !head.eq_ignore_ascii_case("/mongo") {
        return None;
    }
    let after = &rest[6..];
    if after.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some(after.trim_start())
}

/// Converts one SELECT into a pretty-printed native query envelope.
/// `mongo_match` turns equality and `list_contains` into native `$match`
/// filters (indexable, with MongoDB's array-membership semantics).
pub fn mongo_sql_to_native(sql: &str, default_database: Option<&str>, mongo_match: bool) -> R<String> {
    if sql.trim().is_empty() || sql.len() > 100_000 {
        return fail("write one SELECT of at most 100 KB");
    }
    let parsed = polyglot_sql::parse(sql, DialectType::Generic).map_err(|_| "SQL → MongoDB: write one valid SELECT".to_string())?;
    if parsed.len() != 1 {
        return fail("write one valid SELECT");
    }
    let ast = serde_json::to_value(&parsed[0]).map_err(|e| format!("SQL → MongoDB: {e}"))?;
    if !is(&ast, "select") {
        return fail("write one valid SELECT");
    }
    let query = translate_select(&ast, default_database, mongo_match)?;
    Ok(serde_json::to_string_pretty(&query).unwrap_or_default())
}

// ───────── JSON helpers over the externally tagged AST

pub(crate) fn is(e: &Value, kind: &str) -> bool {
    e.as_object().is_some_and(|o| o.contains_key(kind))
}

pub(crate) fn at<'a>(e: &'a Value, path: &[&str]) -> &'a Value {
    let mut v = e;
    for k in path {
        v = v.get(k).unwrap_or(&Value::Null);
    }
    v
}

pub(crate) fn s<'a>(e: &'a Value, path: &[&str]) -> Option<&'a str> {
    at(e, path).as_str()
}

/// Set in the JavaScript sense the old code used: not null, false or `[]`.
pub(crate) fn present(v: &Value) -> bool {
    !(v.is_null() || *v == Value::Bool(false) || v.as_array().is_some_and(Vec::is_empty))
}

pub(crate) fn items(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}

fn identifier(name: &str) -> R<String> {
    if name.is_empty() || name.contains('\0') || name.split('.').any(|p| p.is_empty() || p.starts_with('$')) {
        return fail("unsupported field name");
    }
    Ok(name.to_string())
}

fn literal(e: &Value) -> R<Value> {
    if is(e, "null") {
        return Ok(Value::Null);
    }
    if let Some(b) = at(e, &["boolean", "value"]).as_bool() {
        return Ok(Value::Bool(b));
    }
    if is(e, "neg") {
        let v = literal(at(e, &["neg", "this"]))?;
        return match v.as_f64() {
            Some(n) => Ok(number(-n)),
            None => fail("a negative literal must be numeric"),
        };
    }
    if is(e, "literal") {
        let value = s(e, &["literal", "value"]).unwrap_or_default();
        match s(e, &["literal", "literal_type"]) {
            Some("string") => return Ok(Value::String(value.to_string())),
            Some("number") => {
                let n: f64 = value.parse().unwrap_or(f64::NAN);
                if !n.is_finite() || (n.fract() == 0.0 && n.abs() > MAX_SAFE_INTEGER) {
                    return fail("numeric literal beyond the supported precision");
                }
                return Ok(number(n));
            }
            _ => {}
        }
    }
    fail("use text, number, boolean or NULL literals")
}

fn number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() <= MAX_SAFE_INTEGER { json!(n as i64) } else { json!(n) }
}

fn non_null(v: Value) -> Value {
    json!({ "$ne": [{ "$ifNull": [v, null] }, null] })
}

fn obj(pairs: impl IntoIterator<Item = (String, Value)>) -> Value {
    Value::Object(pairs.into_iter().collect())
}

// ───────── SELECT

#[derive(Clone)]
struct Agg {
    kind: &'static str,
    field: Option<String>,
    signature: String,
}

struct Output {
    source: Value,
    agg: Option<Agg>,
    name: String,
}

struct AggSlot {
    signature: String,
    reference: Value,
    defaults: Map<String, Value>,
}

struct Tr {
    qualifier: String,
    outputs: Vec<Output>,
    groups: Vec<String>,
    group: Map<String, Value>,
    aggregates: Vec<AggSlot>,
}

impl Tr {
    fn column(&self, e: &Value) -> R<String> {
        if !is(e, "column") || at(e, &["column", "join_mark"]).as_bool() == Some(true) {
            return fail("only field references are supported here");
        }
        if let Some(q) = s(e, &["column", "table", "name"])
            && q != self.qualifier
        {
            return fail("field qualifier differs from the collection");
        }
        identifier(s(e, &["column", "name", "name"]).unwrap_or_default())
    }

    fn aggregate(&self, e: &Value) -> R<Option<Agg>> {
        for kind in AGGREGATES {
            let Some(v) = e.get(kind) else { continue };
            if present(&v["distinct"]) || !v["filter"].is_null() || !items(&v["order_by"]).is_empty() {
                return fail("DISTINCT, FILTER and ORDER BY inside aggregates are not supported");
            }
            let field = if kind == "count" && v["star"].as_bool() == Some(true) {
                None
            } else if !v["this"].is_null() {
                Some(self.column(&v["this"])?)
            } else {
                return fail("the aggregate needs a field");
            };
            let signature = format!("{kind}:{}", field.as_deref().unwrap_or("*"));
            return Ok(Some(Agg { kind, field, signature }));
        }
        Ok(None)
    }

    fn group_value(&mut self, e: &Value) -> R<Value> {
        if let Some(agg) = self.aggregate(e)? {
            if let Some(slot) = self.aggregates.iter().find(|a| a.signature == agg.signature) {
                return Ok(slot.reference.clone());
            }
            let slot = format!("a{}", self.aggregates.len());
            let reference_field = agg.field.as_ref().map(|f| Value::String(format!("${f}")));
            let mut defaults = Map::new();
            defaults.insert(slot.clone(), if agg.kind == "count" { json!(0) } else { Value::Null });
            let mut reference = Value::String(format!("${slot}"));
            if agg.kind == "count" {
                let counted = match &reference_field {
                    None => json!(1),
                    Some(r) => json!({ "$cond": [non_null(r.clone()), 1, 0] }),
                };
                self.group.insert(slot.clone(), json!({ "$sum": counted }));
            } else {
                let r = reference_field.clone().unwrap_or(Value::Null);
                self.group.insert(slot.clone(), obj([(format!("${}", agg.kind), json!({ "$ifNull": [r, null] }))]));
                if agg.kind == "sum" {
                    let r = reference_field.unwrap_or(Value::Null);
                    self.group.insert(format!("{slot}n"), json!({ "$sum": { "$cond": [non_null(r), 1, 0] } }));
                    defaults.insert(format!("{slot}n"), json!(0));
                    reference = json!({ "$cond": [{ "$gt": [format!("${slot}n"), 0] }, format!("${slot}"), null] });
                }
            }
            self.aggregates.push(AggSlot { signature: agg.signature, reference: reference.clone(), defaults });
            return Ok(reference);
        }
        let field = self.column(e)?;
        match self.groups.iter().position(|g| *g == field) {
            Some(i) => Ok(Value::String(format!("$_id.g{i}"))),
            None => fail(format!("field {field} must be in GROUP BY")),
        }
    }

    fn value(&mut self, e: &Value, after_group: bool) -> R<Value> {
        if is(e, "column") || AGGREGATES.iter().any(|k| is(e, k)) {
            if after_group {
                if is(e, "column") && at(e, &["column", "table"]).is_null() {
                    let name = s(e, &["column", "name", "name"]).unwrap_or_default();
                    if let Some(o) = self.outputs.iter().find(|o| o.name == name) {
                        let source = o.source.clone();
                        return self.group_value(&source);
                    }
                }
                return self.group_value(e);
            }
            return Ok(Value::String(format!("${}", self.column(e)?)));
        }
        Ok(json!({ "$literal": literal(e)? }))
    }

    fn predicate(&mut self, e: &Value, after_group: bool, negated: bool) -> R<Value> {
        if is(e, "paren") {
            return self.predicate(at(e, &["paren", "this"]), after_group, negated);
        }
        if is(e, "not") {
            return self.predicate(at(e, &["not", "this"]), after_group, !negated);
        }
        for kind in ["and", "or"] {
            if let Some(node) = e.get(kind) {
                let op = match (negated, kind) {
                    (true, "and") => "$or",
                    (true, _) => "$and",
                    (false, k) => if k == "and" { "$and" } else { "$or" },
                };
                let left = self.predicate(&node["left"], after_group, negated)?;
                let right = self.predicate(&node["right"], after_group, negated)?;
                return Ok(obj([(op.to_string(), json!([left, right]))]));
            }
        }
        if let Some(node) = e.get("is_null") {
            let not = node["not"].as_bool().unwrap_or(false);
            let op = if not != negated { "$ne" } else { "$eq" };
            let v = self.value(&node["this"], after_group)?;
            return Ok(obj([(op.to_string(), json!([{ "$ifNull": [v, null] }, null]))]));
        }
        if let Some(node) = e.get("in") {
            if present(&node["query"]) || present(&node["unnest"]) || present(&node["global"]) || items(&node["expressions"]).is_empty() {
                return fail("IN needs a list of literals");
            }
            let list = items(&node["expressions"]).iter().map(literal).collect::<R<Vec<_>>>()?;
            let invert = node["not"].as_bool().unwrap_or(false) != negated;
            if invert && list.iter().any(Value::is_null) {
                return Ok(Value::Bool(false));
            }
            let r = self.value(&node["this"], after_group)?;
            let kept: Vec<Value> = list.into_iter().filter(|v| !v.is_null()).collect();
            let membership = json!({ "$in": [r.clone(), { "$literal": kept }] });
            let test = if invert { json!({ "$not": [membership] }) } else { membership };
            return Ok(json!({ "$and": [non_null(r), test] }));
        }
        for (kind, inverse) in [("eq", "ne"), ("neq", "eq"), ("gt", "lte"), ("gte", "lt"), ("lt", "gte"), ("lte", "gt")] {
            let Some(node) = e.get(kind) else { continue };
            let left = self.value(&node["left"], after_group)?;
            let right = self.value(&node["right"], after_group)?;
            let op = if negated { inverse } else if kind == "neq" { "ne" } else { kind };
            return Ok(json!({ "$and": [non_null(left.clone()), non_null(right.clone()), obj([(format!("${op}"), json!([left, right]))])] }));
        }
        fail("unsupported predicate; use comparisons, AND/OR/NOT, IN or IS NULL")
    }

    /// Native `$match` for equality and `list_contains`; the rest as `$expr`.
    fn native_match(&mut self, e: &Value) -> R<Value> {
        if is(e, "paren") {
            return self.native_match(at(e, &["paren", "this"]));
        }
        for kind in ["and", "or"] {
            if let Some(node) = e.get(kind) {
                let left = self.native_match(&node["left"])?;
                let right = self.native_match(&node["right"])?;
                return Ok(obj([(format!("${kind}"), json!([left, right]))]));
            }
        }
        if let Some(node) = e.get("eq") {
            let (left, right) = (&node["left"], &node["right"]);
            let field = if is(left, "column") { Some(left) } else if is(right, "column") { Some(right) } else { None };
            if let Some(field) = field {
                let constant = if std::ptr::eq(field, left) { right } else { left };
                if !is(constant, "column") {
                    let item = literal(constant)?;
                    if !item.is_null() {
                        return Ok(obj([(self.column(field)?, json!({ "$eq": item }))]));
                    }
                }
            }
        }
        if let Some(node) = e.get("function")
            && s(node, &["name"]).is_some_and(|n| n.eq_ignore_ascii_case("list_contains"))
        {
            let args = items(&node["args"]);
            if args.len() != 2 || present(&node["distinct"]) {
                return fail("list_contains needs a field and a literal");
            }
            let field = self.column(&args[0])?;
            let item = literal(&args[1]).or_else(|_| fail("list_contains needs a field and a literal"))?;
            if item.is_null() {
                return Ok(json!({ "$expr": false }));
            }
            return Ok(obj([(field, json!({ "$elemMatch": { "$eq": item } }))]));
        }
        Ok(json!({ "$expr": self.predicate(e, false, false)? }))
    }
}

fn translate_select(ast: &Value, default_database: Option<&str>, mongo_match: bool) -> R<Value> {
    let Some(select) = ast.get("select") else { return fail("the CTE must hold a SELECT") };
    if present(&select["with"]) && !items(&select["joins"]).is_empty() {
        return translate_latest_join(ast, default_database, mongo_match);
    }
    const ALLOWED: [&str; 9] =
        ["expressions", "from", "where_clause", "group_by", "having", "order_by", "limit", "leading_comments", "post_select_comments"];
    for (key, value) in select.as_object().into_iter().flatten() {
        if !ALLOWED.contains(&key.as_str()) && present(value) {
            return fail(format!("clause {key} is not supported"));
        }
    }
    let sources = items(at(select, &["from", "expressions"]));
    if sources.len() != 1 || !is(&sources[0], "table") {
        return fail("FROM must name one collection, without joins or subqueries");
    }
    let table = &sources[0]["table"];
    if present(&table["catalog"])
        || present(&table["when"])
        || present(&table["only"])
        || present(&table["final_"])
        || present(&table["column_aliases"])
        || present(&table["hints"])
    {
        return fail("unsupported data source");
    }
    let Some(database) = s(table, &["schema", "name"]).or(default_database) else {
        return fail("name the database in FROM db.collection or in the connection");
    };
    let collection = s(table, &["name", "name"]).unwrap_or_default().to_string();
    let qualifier = s(table, &["alias", "name"]).unwrap_or(&collection).to_string();
    let mut tr = Tr { qualifier: qualifier.clone(), outputs: vec![], groups: vec![], group: Map::new(), aggregates: vec![] };

    for e in items(&select["expressions"]) {
        let aliased = is(e, "alias");
        if aliased && present(at(e, &["alias", "column_aliases"])) {
            return fail("multi-column aliases are not supported");
        }
        let source = if aliased { e["alias"]["this"].clone() } else { e.clone() };
        let agg = tr.aggregate(&source)?;
        let name = if aliased {
            identifier(s(e, &["alias", "alias", "name"]).unwrap_or_default())?
        } else if is(&source, "column") {
            tr.column(&source)?
        } else if let Some(a) = &agg {
            format!("{}({})", a.kind.to_uppercase(), a.field.as_deref().unwrap_or("*"))
        } else {
            "*".to_string()
        };
        if aliased && name.contains('.') {
            return fail("an output alias cannot contain a dot");
        }
        tr.outputs.push(Output { source, agg, name });
    }
    let mut names: Vec<&str> = tr.outputs.iter().map(|o| o.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    if tr.outputs.is_empty() || names.len() != tr.outputs.len() {
        return fail("empty or duplicate output fields");
    }
    let star = tr.outputs.len() == 1 && is(&tr.outputs[0].source, "star");
    if star {
        if tr.outputs[0].name != "*" {
            return fail("SELECT * takes no output alias");
        }
        let opts = &tr.outputs[0].source["star"];
        if present(&opts["except"])
            || present(&opts["replace"])
            || present(&opts["rename"])
            || s(opts, &["table", "name"]).is_some_and(|t| t != qualifier)
        {
            return fail("SELECT * with modifiers is not supported");
        }
    } else if tr.outputs.iter().any(|o| is(&o.source, "star") || (o.agg.is_none() && !is(&o.source, "column"))) {
        return fail("select fields or COUNT/SUM/AVG/MIN/MAX aggregates");
    }
    let group_by = &select["group_by"];
    tr.groups = items(&group_by["expressions"]).iter().map(|e| tr.column(e)).collect::<R<_>>()?;
    if !group_by["all"].is_null() || present(&group_by["totals"]) {
        return fail("GROUP BY ALL/TOTALS is not supported");
    }
    let grouped = !tr.groups.is_empty() || tr.outputs.iter().any(|o| o.agg.is_some()) || !select["having"].is_null();
    if grouped && star {
        return fail("SELECT * cannot be used with aggregates");
    }
    let mut pipeline: Vec<Value> = vec![];
    let id = if tr.groups.is_empty() {
        Value::Null
    } else {
        obj(tr.groups.iter().enumerate().map(|(i, f)| (format!("g{i}"), json!({ "$ifNull": [format!("${f}"), null] }))))
    };
    tr.group.insert("_id".into(), id);

    let filter = match select["where_clause"].get("this") {
        Some(w) if mongo_match => tr.native_match(w)?,
        Some(w) => json!({ "$expr": tr.predicate(w, false, false)? }),
        None => json!({}),
    };
    if !select["where_clause"].is_null() {
        pipeline.push(json!({ "$match": filter }));
    }
    let mut projection = Map::new();
    projection.insert("_id".into(), json!(0));
    if !star {
        for i in 0..tr.outputs.len() {
            let source = tr.outputs[i].source.clone();
            let v = if grouped { tr.group_value(&source)? } else { json!({ "$ifNull": [format!("${}", tr.column(&source)?), null] }) };
            projection.insert(tr.outputs[i].name.clone(), v);
        }
    }
    let having = match select["having"].get("this") {
        Some(h) => Some(json!({ "$expr": tr.predicate(h, true, false)? })),
        None => None,
    };
    let mut sort = Map::new();
    let mut sort_stages = vec![];
    for (i, ordered) in items(at(select, &["order_by", "expressions"])).iter().enumerate() {
        if !ordered["nulls_first"].is_null() {
            return fail("explicit NULLS FIRST/LAST is not supported");
        }
        let mut expression = ordered["this"].clone();
        if is(&expression, "column") && at(&expression, &["column", "table"]).is_null() {
            let name = s(&expression, &["column", "name", "name"]).unwrap_or_default();
            if let Some(o) = tr.outputs.iter().find(|o| o.name == name) {
                expression = o.source.clone();
            }
        }
        let direction = if ordered["desc"].as_bool() == Some(true) { json!(-1) } else { json!(1) };
        if grouped {
            let slot = format!("s{i}");
            sort_stages.push(json!({ "$set": obj([(slot.clone(), tr.group_value(&expression)?)]) }));
            sort.insert(slot, direction);
        } else {
            sort.insert(tr.column(&expression)?, direction);
        }
    }
    if grouped {
        if !tr.groups.is_empty() {
            pipeline.push(json!({ "$group": tr.group }));
        } else {
            // A global SQL aggregate returns one row even when the input is empty.
            let mut defaults = Map::new();
            defaults.insert("_id".into(), Value::Null);
            for a in &tr.aggregates {
                defaults.extend(a.defaults.clone());
            }
            pipeline.push(json!({ "$facet": { "rows": [{ "$group": tr.group }] } }));
            pipeline.push(json!({ "$replaceRoot": { "newRoot": { "$ifNull": [{ "$arrayElemAt": ["$rows", 0] }, { "$literal": defaults }] } } }));
        }
        if let Some(h) = having {
            pipeline.push(json!({ "$match": h }));
        }
    }
    pipeline.extend(sort_stages);
    if !sort.is_empty() {
        pipeline.push(json!({ "$sort": sort }));
    }
    let mut limit = None;
    if let Some(l) = select["limit"].get("this") {
        let n = literal(l)?;
        match n.as_i64() {
            Some(n) if n >= 0 => {
                limit = Some(n);
                pipeline.push(if n == 0 { json!({ "$match": { "$expr": false } }) } else { json!({ "$limit": n }) });
            }
            _ => return fail("LIMIT must be a non-negative integer"),
        }
    }
    if !star {
        pipeline.push(json!({ "$project": projection }));
    }
    let plain = !grouped
        && limit.is_none()
        && tr.outputs.iter().all(|o| is(&o.source, "column") && tr.column(&o.source).is_ok_and(|c| c == o.name));
    if plain || (star && !grouped && limit.is_none()) {
        let mut query = Map::new();
        query.insert("database".into(), json!(database));
        query.insert("collection".into(), json!(collection));
        query.insert("operation".into(), json!("find"));
        query.insert("filter".into(), filter);
        if !star {
            let mut fields: Map<String, Value> = tr.outputs.iter().map(|o| (o.name.clone(), json!(1))).collect();
            // Keep an explicitly selected _id instead of mixing inclusion/exclusion.
            if !fields.contains_key("_id") {
                fields.insert("_id".into(), json!(0));
            }
            query.insert("projection".into(), Value::Object(fields));
        }
        if !sort.is_empty() {
            query.insert("sort".into(), Value::Object(sort));
        }
        return Ok(Value::Object(query));
    }
    Ok(json!({ "database": database, "collection": collection, "operation": "aggregate", "pipeline": pipeline }))
}

/// Selects the latest keys first, then recovers every matching document.
fn translate_latest_join(ast: &Value, default_database: Option<&str>, mongo_match: bool) -> R<Value> {
    let select = &ast["select"];
    let with = &select["with"];
    let ctes = items(&with["ctes"]);
    let joins = items(&select["joins"]);
    let sources = items(at(select, &["from", "expressions"]));
    let (Some(cte), Some(join), Some(source)) = (ctes.first(), joins.first(), sources.first()) else {
        return fail("use one non-recursive CTE and an INNER JOIN on equalities");
    };
    if present(&with["recursive"])
        || ctes.len() != 1
        || present(&cte["columns"])
        || !cte["materialized"].is_null()
        || joins.len() != 1
        || join["kind"] != "Inner"
        || present(&join["using"])
        || join["on"].is_null()
        || present(&join["directed"])
        || present(&join["deferred_condition"])
        || at(join, &["nesting_group"]).as_u64().unwrap_or(0) != 0
        || !is(source, "table")
        || !is(&join["this"], "table")
    {
        return fail("use one non-recursive CTE and an INNER JOIN on equalities");
    }
    let joined = &join["this"]["table"];
    let cte_name = s(cte, &["alias", "name"]).unwrap_or_default();
    if s(joined, &["name", "name"]) != Some(cte_name)
        || present(&joined["schema"])
        || present(&joined["catalog"])
        || present(&joined["column_aliases"])
        || present(&joined["hints"])
        || present(&joined["when"])
        || present(&joined["only"])
        || present(&joined["final_"])
    {
        return fail("the JOIN must reference the CTE");
    }
    let inner_select = &cte["this"]["select"];
    let one = match inner_select["limit"].get("this") {
        Some(l) => literal(l)? == json!(1),
        None => false,
    };
    if !is(&cte["this"], "select") || !one || items(at(inner_select, &["order_by", "expressions"])).is_empty() {
        return fail("the joined CTE needs ORDER BY and LIMIT 1");
    }
    let inner = translate_select(&cte["this"], default_database, mongo_match)?;
    let mut outer_select = select.clone();
    outer_select["with"] = Value::Null;
    outer_select["joins"] = json!([]);
    let outer = translate_select(&json!({ "select": outer_select }), default_database, mongo_match)?;
    if inner["database"] != outer["database"] || inner["collection"] != outer["collection"] {
        return fail("the CTE and the JOIN must use the same database and collection");
    }
    let base_alias = s(source, &["table", "alias", "name"]).or(s(source, &["table", "name", "name"])).unwrap_or_default();
    let cte_alias = s(joined, &["alias", "name"]).or(s(joined, &["name", "name"])).unwrap_or_default();
    if base_alias == cte_alias {
        return fail("the collection and CTE aliases must differ");
    }
    let available: Vec<&str> = items(&inner_select["expressions"])
        .iter()
        .map(|e| {
            s(e, &["alias", "alias", "name"]).or_else(|| s(e, &["column", "name", "name"])).unwrap_or("*")
        })
        .collect();
    let mut variables = Map::new();
    let mut conditions = vec![];
    fn equality(
        e: &Value,
        base: &str,
        cte: &str,
        available: &[&str],
        variables: &mut Map<String, Value>,
        conditions: &mut Vec<Value>,
    ) -> R<()> {
        if is(e, "paren") {
            return equality(at(e, &["paren", "this"]), base, cte, available, variables, conditions);
        }
        if let Some(node) = e.get("and") {
            equality(&node["left"], base, cte, available, variables, conditions)?;
            return equality(&node["right"], base, cte, available, variables, conditions);
        }
        let Some(node) = e.get("eq") else {
            return fail("ON must hold equalities between collection and CTE fields, combined with AND");
        };
        let (mut left, mut right) = (&node["left"], &node["right"]);
        if s(left, &["column", "table", "name"]) == Some(cte) {
            std::mem::swap(&mut left, &mut right);
        }
        if !is(left, "column")
            || !is(right, "column")
            || s(left, &["column", "table", "name"]) != Some(base)
            || s(right, &["column", "table", "name"]) != Some(cte)
            || at(left, &["column", "join_mark"]).as_bool() == Some(true)
            || at(right, &["column", "join_mark"]).as_bool() == Some(true)
        {
            return fail("qualify the ON fields with the collection and CTE aliases");
        }
        let field = identifier(s(left, &["column", "name", "name"]).unwrap_or_default())?;
        let key = identifier(s(right, &["column", "name", "name"]).unwrap_or_default())?;
        if !available.contains(&"*") && !available.contains(&key.as_str()) {
            return fail("the JOIN field is not selected by the CTE");
        }
        let variable = format!("k{}", conditions.len());
        variables.insert(variable.clone(), json!({ "$ifNull": [format!("${key}"), null] }));
        conditions.push(json!({ "$and": [
            { "$ne": [{ "$ifNull": [format!("${field}"), null] }, null] },
            { "$ne": [format!("$${variable}"), null] },
            { "$eq": [format!("${field}"), format!("$${variable}")] },
        ] }));
        Ok(())
    }
    equality(&join["on"], base_alias, cte_alias, &available, &mut variables, &mut conditions)?;
    let tail: Vec<Value> = match outer.get("pipeline") {
        Some(p) => items(p).to_vec(),
        None => {
            let mut t = vec![];
            if outer["filter"].as_object().is_some_and(|f| !f.is_empty()) {
                t.push(json!({ "$match": outer["filter"] }));
            }
            if outer["sort"].as_object().is_some_and(|f| !f.is_empty()) {
                t.push(json!({ "$sort": outer["sort"] }));
            }
            if outer.get("projection").is_some() {
                t.push(json!({ "$project": outer["projection"] }));
            }
            t
        }
    };
    let collection = inner["collection"].clone();
    let mut pipeline = items(&inner["pipeline"]).to_vec();
    pipeline.push(json!({ "$lookup": {
        "from": collection,
        "let": variables,
        "pipeline": [{ "$match": { "$expr": { "$and": conditions } } }],
        "as": "__omni_join",
    } }));
    pipeline.push(json!({ "$unwind": "$__omni_join" }));
    pipeline.push(json!({ "$replaceRoot": { "newRoot": "$__omni_join" } }));
    pipeline.extend(tail);
    Ok(json!({ "database": inner["database"], "collection": collection, "operation": "aggregate", "pipeline": pipeline }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(sql: &str, db: Option<&str>) -> Value {
        serde_json::from_str(&mongo_sql_to_native(sql, db, false).unwrap_or_else(|e| panic!("{sql}: {e}"))).unwrap()
    }

    fn plan(filter: &str) -> R<Value> {
        let sql = format!("SELECT * FROM base_laudos.padronizacao WHERE {filter}");
        Ok(serde_json::from_str::<Value>(&mongo_sql_to_native(&sql, None, true)?).unwrap()["filter"].clone())
    }

    #[test]
    fn command_prefix() {
        assert_eq!(mongo_command_sql("  /mongo\nselect 1"), Some("select 1"));
        assert_eq!(mongo_command_sql("/MONGO select 1"), Some("select 1"));
        assert_eq!(mongo_command_sql("/mongodb select 1"), None);
        assert_eq!(mongo_command_sql("select 1"), None);
    }

    #[test]
    fn simple_select_becomes_find() {
        let q = convert("SELECT id_guia, status FROM base_laudos.padronizacao WHERE id_guia = '52712827' ORDER BY status DESC", None);
        assert_eq!(q["database"], "base_laudos");
        assert_eq!(q["collection"], "padronizacao");
        assert_eq!(q["operation"], "find");
        assert_eq!(serde_json::to_string(&q["projection"]).unwrap(), r#"{"id_guia":1,"status":1,"_id":0}"#);
        assert_eq!(q["sort"], json!({ "status": -1 }));
        assert_eq!(convert("SELECT * FROM items", Some("test"))["database"], "test");
        assert_eq!(convert("SELECT _id FROM items", Some("test"))["projection"], json!({ "_id": 1 }));
        assert_eq!(convert(r#"SELECT * FROM "db"."dot.collection""#, None)["collection"], "dot.collection");
    }

    #[test]
    fn aliases_and_limit_become_aggregate() {
        let q = convert("SELECT i.status AS situacao FROM db.items i WHERE i.flag = TRUE ORDER BY situacao LIMIT 5", None);
        assert_eq!(q["operation"], "aggregate");
        let p = q["pipeline"].as_array().unwrap();
        assert_eq!(serde_json::to_string(&p[p.len() - 1]).unwrap(), r#"{"$project":{"_id":0,"situacao":{"$ifNull":["$status",null]}}}"#);
        assert_eq!(p[p.len() - 2], json!({ "$limit": 5 }));
        assert_eq!(p[p.len() - 3], json!({ "$sort": { "status": 1 } }));
        let zero = convert("SELECT * FROM db.items LIMIT 0", None);
        assert_eq!(zero["pipeline"].as_array().unwrap().last().unwrap(), &json!({ "$match": { "$expr": false } }));
    }

    #[test]
    fn group_by_with_accumulators_having_and_aliases() {
        let q = convert(
            "SELECT status, tipo AS categoria, COUNT(*) AS total, SUM(valor) AS soma, AVG(valor) AS media, MIN(valor) AS minimo, MAX(valor) AS maximo FROM db.items WHERE valor >= -2 GROUP BY status, tipo HAVING COUNT(*) > 1 AND SUM(valor) IS NOT NULL ORDER BY total DESC LIMIT 10",
            None,
        );
        let p = q["pipeline"].as_array().unwrap();
        let group = &p.iter().find(|s| s.get("$group").is_some()).unwrap()["$group"];
        assert_eq!(group["_id"], json!({ "g0": { "$ifNull": ["$status", null] }, "g1": { "$ifNull": ["$tipo", null] } }));
        assert_eq!(group["a0"], json!({ "$sum": 1 }));
        assert_eq!(group["a1"], json!({ "$sum": { "$ifNull": ["$valor", null] } }));
        assert_eq!(group["a2"], json!({ "$avg": { "$ifNull": ["$valor", null] } }));
        assert!(p.iter().any(|s| s.get("$set").is_some()));
        let project = &p.last().unwrap()["$project"];
        assert_eq!(project["status"], "$_id.g0");
        assert_eq!(project["categoria"], "$_id.g1");
        assert_eq!(project["total"], "$a0");
    }

    #[test]
    fn null_semantics() {
        assert_eq!(convert("SELECT * FROM db.items WHERE x NOT IN (1, NULL)", None)["filter"], json!({ "$expr": false }));
        let agg = convert("SELECT COUNT(*) AS total, COUNT(valor) AS n, SUM(valor) AS soma FROM db.items WHERE valor <> NULL", None);
        let p = agg["pipeline"].as_array().unwrap();
        assert!(p.iter().any(|s| s.get("$facet").is_some()));
        assert!(p.iter().any(|s| s.get("$replaceRoot").is_some()));
        let q = convert("SELECT * FROM db.items WHERE NOT (x = 1 OR y IS NULL) AND z IN (2, 3)", None);
        let f = q["filter"].to_string();
        assert!(f.contains("$ifNull") && f.contains("\"$ne\""), "{f}");
    }

    #[test]
    fn native_match_pushes_equality_and_membership() {
        assert_eq!(plan("id_guia = '52712827'").unwrap(), json!({ "id_guia": { "$eq": "52712827" } }));
        assert_eq!(plan("'52712827' = id_guia").unwrap(), json!({ "id_guia": { "$eq": "52712827" } }));
        assert_eq!(plan("list_contains(id_guia, '52712827')").unwrap(), json!({ "id_guia": { "$elemMatch": { "$eq": "52712827" } } }));
        assert_eq!(
            plan("(id_guia = '52712827' OR id_guia = '789') AND status = 'ok'").unwrap(),
            json!({ "$and": [{ "$or": [{ "id_guia": { "$eq": "52712827" } }, { "id_guia": { "$eq": "789" } }] }, { "status": { "$eq": "ok" } }] })
        );
        assert!(plan("list_contains(id_guia, other_field)").unwrap_err().contains("literal"));
    }

    #[test]
    fn latest_row_cte_joins_back() {
        let sql = "WITH busca_ultima AS (SELECT id_guia, data_evento FROM base_laudos.padronizacao ORDER BY data_evento DESC LIMIT 1) SELECT id_guia, data_evento, exames FROM base_laudos.padronizacao p JOIN busca_ultima bu ON p.id_guia = bu.id_guia AND p.data_evento = bu.data_evento WHERE p.status = 'ok'";
        let q = convert(sql, None);
        assert_eq!(q["operation"], "aggregate");
        let p = q["pipeline"].as_array().unwrap();
        assert_eq!(p[0], json!({ "$sort": { "data_evento": -1 } }));
        assert_eq!(p[1], json!({ "$limit": 1 }));
        let lookup = &p[3]["$lookup"];
        assert_eq!(lookup["from"], "padronizacao");
        assert_eq!(lookup["let"], json!({ "k0": { "$ifNull": ["$id_guia", null] }, "k1": { "$ifNull": ["$data_evento", null] } }));
        assert_eq!(p[4], json!({ "$unwind": "$__omni_join" }));
        assert!(p[6].get("$match").is_some());
        assert_eq!(serde_json::to_string(p.last().unwrap()).unwrap(), r#"{"$project":{"id_guia":1,"data_evento":1,"exames":1,"_id":0}}"#);
        for bad in [
            sql.replace("LIMIT 1", "LIMIT 2"),
            sql.replace("JOIN busca_ultima", "LEFT JOIN busca_ultima"),
            sql.replace("bu.id_guia", "bu.missing"),
            sql.replace("AND p.data_evento", "OR p.data_evento"),
            sql.replace("SELECT id_guia, data_evento, exames FROM", "SELECT bu.id_guia FROM"),
            sql.replace("FROM base_laudos.padronizacao ORDER", "FROM other.padronizacao ORDER"),
        ] {
            assert!(mongo_sql_to_native(&bad, None, false).is_err(), "{bad}");
        }
        assert_eq!(convert(&sql.replace("p.id_guia = bu.id_guia", "bu.id_guia = p.id_guia"), None)["operation"], "aggregate");
    }

    #[test]
    fn unsupported_sql_fails_instead_of_guessing() {
        for sql in [
            "DELETE FROM db.items",
            "SELECT * FROM db.items; SELECT * FROM db.items",
            "SELECT * FROM a JOIN b ON a.id=b.id",
            "SELECT * FROM (SELECT * FROM db.items) x",
            "WITH x AS (SELECT * FROM db.items) SELECT * FROM x",
            "SELECT DISTINCT status FROM db.items",
            "SELECT * FROM db.items OFFSET 2",
            "SELECT * FROM db.items FOR UPDATE",
            "SELECT * INTO other FROM db.items",
            "SELECT ABS(x) FROM db.items",
            "SELECT COUNT(DISTINCT x) FROM db.items",
            "SELECT status, COUNT(*) FROM db.items",
            "SELECT * FROM db.items WHERE x IN (SELECT x FROM other)",
            "SELECT * FROM db.items WHERE x LIKE 'a%'",
            "SELECT * FROM db.items ORDER BY x NULLS FIRST",
            "SELECT * FROM db.items LIMIT -1",
            "SELECT * FROM db.items WHERE x=9007199254740993",
            "SELECT * FROM items",
            "SELECT a.x FROM db.items",
            r#"SELECT x AS "$out" FROM db.items"#,
            "SELECT x, x FROM db.items",
        ] {
            let r = mongo_sql_to_native(sql, None, false);
            assert!(r.as_ref().is_err_and(|e| e.starts_with("SQL → MongoDB")), "{sql}: {r:?}");
        }
    }
}

