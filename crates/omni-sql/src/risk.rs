//! Lexical safety checks: destructive statements (confirmation before
//! running) and the fail-closed read-only check used by MCP read access.
//! Database-side read-only transactions back the latter where supported.

use omni_core::Dialect;

use crate::dialect::SqlDialect;
use crate::lexer::{tokenize, Token, TokenKind};
use crate::split::split;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RiskLevel {
    None,
    Warning,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskKind {
    Truncate,
    Drop,
    DeleteWithoutWhere,
    UpdateWithoutWhere,
    AlterDrop,
    MongoUpdate,
    MongoDelete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RiskFinding {
    pub kind: RiskKind,
    pub level: RiskLevel,
    pub statement: String,
    pub start: usize,
    pub object: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RiskAnalysis {
    pub findings: Vec<RiskFinding>,
}

impl RiskAnalysis {
    pub fn level(&self) -> RiskLevel {
        self.findings.iter().map(|f| f.level).max().unwrap_or(RiskLevel::None)
    }
}

fn code(sql: &str, d: &SqlDialect) -> Vec<Token> {
    tokenize(sql, d).into_iter().filter(|t| !t.is_trivia()).collect()
}

/// Upper-case word for bare words only; quoted identifiers are never commands.
fn word(t: Option<&Token>) -> Option<&str> {
    t.filter(|t| matches!(t.kind, TokenKind::Keyword | TokenKind::Ident)).map(|t| t.text.as_str())
}

fn upper(t: &Token) -> String {
    t.text.to_ascii_uppercase()
}

fn object_after(tokens: &[Token], index: usize) -> Option<String> {
    // name ( "." name ){0,2}: a second name without a dot ends the object
    // (`UPDATE orders SET ...` is `orders`, not `orders.SET`).
    let mut parts = Vec::new();
    let mut want_name = true;
    for t in tokens.iter().skip(index + 1) {
        if want_name && t.is_name() && parts.len() < 3 {
            parts.push(t.text.clone());
            want_name = false;
        } else if !want_name && t.is_punct(".") {
            want_name = true;
        } else {
            break;
        }
    }
    (!parts.is_empty()).then(|| parts.join("."))
}

fn object_after_command(tokens: &[Token], mut index: usize) -> Option<String> {
    const OPTIONAL: &[&str] = &["TABLE", "DATABASE", "SCHEMA", "VIEW", "INDEX", "COLUMN", "IF", "EXISTS", "ONLY"];
    while tokens.get(index + 1).is_some_and(|t| OPTIONAL.contains(&upper(t).as_str())) {
        index += 1;
    }
    object_after(tokens, index)
}

fn has_where(tokens: &[Token], op: usize) -> bool {
    let depth_at = |end: usize| tokens[..end].iter().fold(0i32, |d, t| d + t.is_punct("(") as i32 - t.is_punct(")") as i32);
    let base = depth_at(op);
    let mut depth = base;
    for t in &tokens[op + 1..] {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            depth -= 1;
            if depth < base {
                break;
            }
        } else if depth == base && t.is_kw("WHERE") {
            return true;
        }
    }
    false
}

/// The JSON commands of a native MongoDB script, split as the engine runs them.
fn mongo_commands(sql: &str) -> Vec<(std::ops::Range<usize>, serde_json::Value)> {
    split(sql, SqlDialect::get(Dialect::MongoDb))
        .into_iter()
        .filter_map(|s| serde_json::from_str(&sql[s.range.clone()]).ok().map(|v| (s.range, v)))
        .collect()
}

pub fn analyze_risk(sql: &str, dialect: Dialect) -> RiskAnalysis {
    if dialect == Dialect::MongoDb {
        let findings = mongo_commands(sql).into_iter().filter_map(|(range, v)| {
            let op = v.get("operation").and_then(|o| o.as_str()).unwrap_or("");
            let kind = if op.starts_with("delete") {
                RiskKind::MongoDelete
            } else if op.starts_with("update") {
                RiskKind::MongoUpdate
            } else {
                return None;
            };
            Some(RiskFinding {
                kind,
                level: RiskLevel::Critical,
                statement: sql[range.clone()].to_string(),
                start: range.start,
                object: v.get("collection").and_then(|c| c.as_str()).map(str::to_string),
            })
        });
        return RiskAnalysis { findings: findings.collect() };
    }
    let d = SqlDialect::get(dialect);
    let mut findings: Vec<RiskFinding> = Vec::new();
    for st in split(sql, d) {
        let text = &sql[st.range.clone()];
        let tokens = code(text, d);
        let words: Vec<String> = tokens.iter().map(upper).collect();
        let w = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
        let mut add = |kind, level, object| {
            if !findings.iter().any(|f: &RiskFinding| f.kind == kind && f.start == st.range.start) {
                findings.push(RiskFinding { kind, level, statement: text.to_string(), start: st.range.start, object });
            }
        };
        for i in 0..tokens.len() {
            if word(tokens.get(i)).is_none() || (i > 0 && tokens[i - 1].is_punct(".")) {
                continue;
            }
            let prev = if i > 0 { w(i - 1) } else { "" };
            match w(i) {
                "TRUNCATE" => add(RiskKind::Truncate, RiskLevel::Critical, object_after(&tokens, if w(i + 1) == "TABLE" { i + 1 } else { i })),
                "DROP" if !words[..i].iter().any(|x| x == "ALTER") => {
                    add(RiskKind::Drop, RiskLevel::Critical, object_after_command(&tokens, i))
                }
                "DELETE" if prev != "ON" && !has_where(&tokens, i) => add(
                    RiskKind::DeleteWithoutWhere,
                    RiskLevel::Warning,
                    object_after(&tokens, if w(i + 1) == "FROM" { i + 1 } else { i }),
                ),
                "UPDATE" if !matches!(prev, "DO" | "KEY" | "ON" | "FOR") && !has_where(&tokens, i) => {
                    add(RiskKind::UpdateWithoutWhere, RiskLevel::Warning, object_after(&tokens, i))
                }
                "ALTER" if w(i + 1) == "TABLE" && words[i + 2..].iter().any(|x| x == "DROP") => {
                    add(RiskKind::AlterDrop, RiskLevel::Critical, object_after(&tokens, i + 1))
                }
                _ => {}
            }
        }
    }
    RiskAnalysis { findings }
}

/// True when `sql` has a statement that changes the catalog (creates,
/// alters, drops or renames objects), so cached metadata goes stale.
pub fn changes_schema(sql: &str, dialect: Dialect) -> bool {
    if dialect == Dialect::MongoDb {
        return mongo_commands(sql).iter().any(|(_, v)| {
            let op = v.get("operation").and_then(|o| o.as_str()).unwrap_or("").to_ascii_lowercase();
            op.starts_with("create") || op.starts_with("drop") || op.starts_with("rename")
        });
    }
    let d = SqlDialect::get(dialect);
    split(sql, d).iter().any(|st| {
        let tokens = code(&sql[st.range.clone()], d);
        let lead = word(tokens.first()).map(str::to_ascii_uppercase);
        match lead.as_deref() {
            Some("CREATE" | "ALTER" | "DROP" | "RENAME" | "COMMENT" | "ATTACH" | "DETACH") => true,
            Some("EXEC" | "EXECUTE") => tokens.get(1).is_some_and(|t| t.text.to_ascii_lowercase().ends_with("sp_rename")),
            _ => false,
        }
    })
}

const READ_LEADS: &[&str] = &["SELECT", "WITH", "VALUES", "TABLE", "SHOW", "DESCRIBE", "DESC", "EXPLAIN"];
const NON_READ: &[&str] = &[
    "INSERT", "UPDATE", "DELETE", "MERGE", "UPSERT", "REPLACE", "TRUNCATE", "DROP", "CREATE", "ALTER", "RENAME", "GRANT",
    "REVOKE", "CALL", "EXEC", "EXECUTE", "DO", "COPY", "LOCK", "UNLOCK", "VACUUM", "ANALYZE", "ANALYSE", "REINDEX",
    "CLUSTER", "REFRESH", "IMPORT", "LOAD", "INTO", "OUTFILE", "DUMPFILE", "SET", "RESET", "BEGIN", "COMMIT",
    "ROLLBACK", "SAVEPOINT", "RELEASE", "PREPARE", "DEALLOCATE", "LISTEN", "NOTIFY", "UNLISTEN", "DISCARD", "ATTACH",
    "DETACH", "PRAGMA", "INSTALL", "CHECKPOINT", "SHUTDOWN", "KILL", "PURGE", "FLUSH", "HANDLER", "OPTIMIZE", "REPAIR",
    "DECLARE", "UPDLOCK", "XLOCK", "TABLOCKX", "HOLDLOCK",
];

/// `Ok(())` when `sql` is a single statement that only reads.
pub fn check_read_only(sql: &str, dialect: Dialect) -> Result<(), String> {
    if dialect == Dialect::MongoDb {
        let v: serde_json::Value =
            serde_json::from_str(sql).map_err(|_| "MongoDB query must be valid Extended JSON".to_string())?;
        let op = v.get("operation").and_then(|o| o.as_str()).unwrap_or("");
        if !matches!(op, "find" | "aggregate") {
            return Err("Read-only MongoDB access allows only find and aggregate".into());
        }
        let writes = v
            .get("pipeline")
            .and_then(|p| p.as_array())
            .is_some_and(|stages| stages.iter().any(|s| s.get("$out").is_some() || s.get("$merge").is_some()));
        return if writes { Err("Read-only MongoDB access rejects $out and $merge stages".into()) } else { Ok(()) };
    }
    let d = SqlDialect::get(dialect);
    let statements = split(sql, d);
    let st = match statements.as_slice() {
        [] => return Err("SQL is empty".into()),
        [one] => one,
        _ => return Err("Read-only access allows a single statement".into()),
    };
    let tokens = code(&sql[st.range.clone()], d);
    let lead_idx = tokens.iter().position(|t| !t.is_punct("("));
    let lead = lead_idx.and_then(|i| word(tokens.get(i))).map(str::to_ascii_uppercase);
    let Some(lead) = lead.filter(|l| READ_LEADS.contains(&l.as_str())) else {
        return Err(format!(
            "Read-only access does not allow {} statements",
            lead_idx.and_then(|i| word(tokens.get(i))).map(str::to_ascii_uppercase).unwrap_or_else(|| "this".into())
        ));
    };
    if lead == "EXPLAIN" && word(tokens.get(lead_idx.unwrap() + 1)).is_some_and(|w| w.eq_ignore_ascii_case("PLAN")) {
        return Err("EXPLAIN PLAN writes to the plan table; use explain instead".into());
    }
    // Some servers end the number of "1.5into" at the first letter.
    if let Some(t) = tokens.iter().find(|t| t.kind == TokenKind::Number && NON_READ.iter().any(|w| t.text.to_ascii_uppercase().ends_with(w))) {
        return Err(format!("Read-only access does not allow {}: write a space after the number", t.text));
    }
    for i in 0..tokens.len() {
        let Some(cur) = word(tokens.get(i)).map(str::to_ascii_uppercase) else { continue };
        if i > 0 && tokens[i - 1].is_punct(".") {
            continue;
        }
        let next = tokens.get(i + 1);
        if cur == "FOR" && word(next).is_some_and(|w| ["UPDATE", "SHARE", "NO", "KEY"].contains(&w.to_ascii_uppercase().as_str())) {
            return Err("Read-only access does not allow locking clauses".into());
        }
        if !NON_READ.contains(&cur.as_str()) {
            continue;
        }
        if (cur == "REPLACE" || cur == "INSERT") && next.is_some_and(|t| t.is_punct("(")) {
            continue;
        }
        if cur == "SET"
            && i > 0
            && word(tokens.get(i - 1)).is_some_and(|w| w.eq_ignore_ascii_case("CHARACTER") || w.eq_ignore_ascii_case("CHARSET"))
        {
            continue;
        }
        return Err(format!("Read-only access does not allow {cur}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn schema_changes_are_statements_that_create_alter_drop_or_rename() {
        let pg = Dialect::Postgres;
        assert!(changes_schema("SELECT 1; CREATE TABLE t (id int)", pg));
        assert!(changes_schema("alter table t add column x int", pg));
        assert!(changes_schema("DROP VIEW v", pg));
        assert!(changes_schema("EXEC sp_rename 'a', 'b'", Dialect::SqlServer));
        assert!(!changes_schema("SELECT 'create table x'", pg));
        assert!(!changes_schema("INSERT INTO t VALUES (1); UPDATE t SET x = 1", pg));
        assert!(!changes_schema("-- drop table t\nSELECT 1", pg));
        assert!(changes_schema(r#"{"collection":"c","operation":"drop"}"#, Dialect::MongoDb));
        assert!(!changes_schema(r#"{"collection":"c","operation":"find"}"#, Dialect::MongoDb));
    }

    #[test]
    fn names_the_target_object_only() {
        let a = analyze_risk("update orders set total = 0", omni_core::Dialect::Postgres);
        assert_eq!(a.findings[0].object.as_deref(), Some("orders"));
        let a = analyze_risk("delete from public.orders", omni_core::Dialect::Postgres);
        assert_eq!(a.findings[0].object.as_deref(), Some("public.orders"));
    }

    use super::*;

    #[test]
    fn read_only_accepts_reads_and_rejects_writes() {
        for sql in ["select * from t", "with a as (select 1) select * from a", "(select 1)", "select replace(a,'x','y') from t", "select t.comment, \"delete\" from t"] {
            assert_eq!(check_read_only(sql, Dialect::Postgres), Ok(()), "{sql}");
        }
        for sql in [
            "delete from t",
            "select 1; delete from t",
            "select * from t for update",
            "with d as (delete from t returning *) select * from d",
            "select * into x from t",
            "select 1.5into outfile 'x'",
            "",
            "select '\\'; delete from t; --'",
        ] {
            assert!(check_read_only(sql, Dialect::Postgres).is_err(), "{sql}");
        }
        assert_eq!(check_read_only("select E'\\'; delete'", Dialect::Postgres), Ok(()));
        assert!(check_read_only(r#"{"operation":"aggregate","pipeline":[{"$out":"x"}]}"#, Dialect::MongoDb).is_err());
    }

    #[test]
    fn flags_every_write_of_a_mongodb_script() {
        let script = "{\"collection\":\"a\",\"operation\":\"find\",\"filter\":{\"x\":\";\"}};\n{\"collection\":\"b\",\"operation\":\"updateMany\",\"filter\":{},\"update\":{}};\n{\"collection\":\"c\",\"operation\":\"deleteMany\",\"filter\":{}};";
        let r = analyze_risk(script, omni_core::Dialect::MongoDb);
        let found: Vec<_> = r.findings.iter().map(|f| (f.kind, f.object.as_deref())).collect();
        assert_eq!(found, [(RiskKind::MongoUpdate, Some("b")), (RiskKind::MongoDelete, Some("c"))]);
        assert_eq!(r.level(), RiskLevel::Critical);
    }

    #[test]
    fn flags_destructive_statements() {
        let r = analyze_risk("-- drop table x\nselect 'drop table y'; delete from orders; update t set a = 1 where id = 2; drop table if exists s.t", Dialect::Postgres);
        let kinds: Vec<_> = r.findings.iter().map(|f| (f.kind, f.object.clone())).collect();
        assert_eq!(
            kinds,
            vec![(RiskKind::DeleteWithoutWhere, Some("orders".into())), (RiskKind::Drop, Some("s.t".into()))]
        );
        assert_eq!(r.level(), RiskLevel::Critical);
        assert_eq!(analyze_risk("insert into t values (1) on conflict do update set a = 1", Dialect::Postgres).level(), RiskLevel::None);
        assert_eq!(
            analyze_risk("with x as (delete from t returning *) select * from x", Dialect::Postgres).findings[0].kind,
            RiskKind::DeleteWithoutWhere
        );
    }
}
