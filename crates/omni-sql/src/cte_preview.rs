//! Preview of one CTE: `WITH <every CTE up to it> SELECT * FROM <it>`.
//! Earlier CTEs are kept as written, which resolves chained dependencies;
//! RECURSIVE, column lists and MATERIALIZED are kept. The query after the
//! CTE list is never read: it is often incomplete while the user types.

use std::fmt;

use omni_core::Dialect;

use crate::dialect::SqlDialect;
use crate::lexer::{tokenize, Token};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CtePreview {
    /// Name as written (quotes included).
    pub name: String,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtePreviewError {
    NoCte,
    Incomplete,
    /// PostgreSQL SEARCH/CYCLE: the preview would change the CTE's columns.
    Unsupported,
    /// The CTE (or one before it) writes data; PostgreSQL runs it even unreferenced.
    DataModifying(String),
}

impl fmt::Display for CtePreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CtePreviewError::NoCte => write!(f, "Place the cursor on a CTE of a WITH clause to preview it."),
            CtePreviewError::Incomplete => write!(f, "The CTE under the cursor is not complete yet."),
            CtePreviewError::Unsupported => write!(f, "CTEs with SEARCH or CYCLE cannot be previewed."),
            CtePreviewError::DataModifying(name) => write!(f, "{name} changes data, so it is not run as a preview."),
        }
    }
}

struct Cte {
    name: std::ops::Range<usize>,
    /// Byte offset just after the body's closing parenthesis.
    end: usize,
    modifying: bool,
}

/// Index (into `t`) just after the `)` matching the `(` at `open`.
fn match_paren(t: &[&Token], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, tok) in t.iter().enumerate().skip(open) {
        if tok.is_punct("(") {
            depth += 1;
        } else if tok.is_punct(")") {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
    }
    None
}

fn word(tok: Option<&&Token>, w: &str) -> bool {
    tok.is_some_and(|t| t.is_name() && !t.quoted() && t.text.eq_ignore_ascii_case(w))
}

/// `name [(cols)] AS` at `i`: the index after AS.
fn header(t: &[&Token], i: usize) -> Option<usize> {
    if !t.get(i)?.is_name() {
        return None;
    }
    let mut j = i + 1;
    if t.get(j).is_some_and(|x| x.is_punct("(")) {
        j = match_paren(t, j)?;
    }
    word(t.get(j), "AS").then_some(j + 1)
}

fn definition(t: &[&Token], i: usize) -> Option<Cte> {
    let mut j = header(t, i)?;
    if word(t.get(j), "NOT") {
        j += 1;
    }
    if word(t.get(j), "MATERIALIZED") {
        j += 1;
    }
    if !t.get(j)?.is_punct("(") {
        return None;
    }
    let after = match_paren(t, j)?;
    let mut previous = String::new();
    let mut modifying = false;
    for tok in &t[j..after] {
        if !tok.is_name() || tok.quoted() {
            continue;
        }
        let w = tok.text.to_ascii_uppercase();
        // FOR UPDATE / FOR NO KEY UPDATE lock rows; they do not change data.
        if matches!(w.as_str(), "INSERT" | "DELETE" | "MERGE") || (w == "UPDATE" && previous != "FOR" && previous != "KEY") {
            modifying = true;
        }
        previous = w;
    }
    Some(Cte { name: t[i].start..t[i].end, end: t[after - 1].end, modifying })
}

/// The CTE list of a statement: offset of WITH, CTEs, incomplete, unsupported.
/// The first top-level WITH followed by a CTE header wins, so `CREATE VIEW v
/// AS WITH …` works while `WITH (NOLOCK)` or `WITH TIME ZONE` are skipped.
fn clause(t: &[&Token]) -> Option<(usize, Vec<Cte>, bool, bool)> {
    let mut depth = 0i32;
    for (w, tok) in t.iter().enumerate() {
        if tok.is_punct("(") {
            depth += 1;
        } else if tok.is_punct(")") {
            depth -= 1;
        }
        if depth != 0 || !word(Some(tok), "WITH") {
            continue;
        }
        let mut i = w + 1;
        if word(t.get(i), "RECURSIVE") {
            i += 1;
        }
        if header(t, i).is_none() {
            continue;
        }
        let mut ctes = vec![];
        loop {
            let Some(cte) = definition(t, i) else { return Some((tok.start, ctes, true, false)) };
            let next = t.iter().position(|x| x.start >= cte.end).unwrap_or(t.len());
            ctes.push(cte);
            if word(t.get(next), "SEARCH") || word(t.get(next), "CYCLE") {
                return Some((tok.start, ctes, false, true));
            }
            if !t.get(next).is_some_and(|x| x.is_punct(",")) {
                return Some((tok.start, ctes, false, false));
            }
            i = next + 1;
        }
    }
    None
}

/// Where the name of each complete CTE is, in every statement of `text`
/// (for a "Preview" link beside it).
pub fn cte_names(text: &str, dialect: Dialect) -> Vec<std::ops::Range<usize>> {
    let d = SqlDialect::get(dialect);
    crate::split::split(text, d)
        .into_iter()
        .flat_map(|s| {
            let sql = &text[s.range.clone()];
            let tokens = tokenize(sql, d);
            let t: Vec<&Token> = tokens.iter().filter(|t| !t.is_trivia()).collect();
            let names: Vec<_> = clause(&t).map(|(_, ctes, _, _)| ctes.into_iter().map(|c| c.name).collect()).unwrap_or_default();
            names.into_iter().map(move |r: std::ops::Range<usize>| s.range.start + r.start..s.range.start + r.end)
        })
        .collect()
}

/// The preview of the CTE at `offset` in `sql` (one statement).
pub fn cte_preview(sql: &str, offset: usize, dialect: Dialect) -> Result<CtePreview, CtePreviewError> {
    let tokens = tokenize(sql, SqlDialect::get(dialect));
    let t: Vec<&Token> = tokens.iter().filter(|t| !t.is_trivia()).collect();
    let (start, ctes, incomplete, unsupported) = clause(&t).ok_or(CtePreviewError::NoCte)?;
    let Some(index) = ctes.iter().position(|c| offset >= c.name.start && offset <= c.end) else {
        if unsupported {
            return Err(CtePreviewError::Unsupported);
        }
        if incomplete && offset > ctes.last().map_or(start, |c| c.end) {
            return Err(CtePreviewError::Incomplete);
        }
        return Err(CtePreviewError::NoCte);
    };
    // SEARCH/CYCLE after the target would be cut off and change its columns.
    if unsupported && index == ctes.len() - 1 {
        return Err(CtePreviewError::Unsupported);
    }
    if let Some(m) = ctes[..=index].iter().find(|c| c.modifying) {
        return Err(CtePreviewError::DataModifying(sql[m.name.clone()].to_string()));
    }
    let target = &ctes[index];
    let name = sql[target.name.clone()].to_string();
    Ok(CtePreview { sql: format!("{}\nSELECT * FROM {name}", &sql[start..target.end]), name })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQL: &str = "WITH RECURSIVE a(x) AS (SELECT 1), \"B c\" AS MATERIALIZED (SELECT x FROM a WHERE x = ')')\nSELECT * FROM \"B c\" JOIN";

    #[test]
    fn previews_the_cte_under_the_cursor_with_the_ones_before_it() {
        let at = |needle: &str| SQL.find(needle).unwrap();
        let a = cte_preview(SQL, at("a(x)"), Dialect::Postgres).unwrap();
        assert_eq!(a, CtePreview { name: "a".into(), sql: "WITH RECURSIVE a(x) AS (SELECT 1)\nSELECT * FROM a".into() });
        let b = cte_preview(SQL, at("x FROM a"), Dialect::Postgres).unwrap();
        assert_eq!(b.name, "\"B c\"");
        assert_eq!(
            b.sql,
            "WITH RECURSIVE a(x) AS (SELECT 1), \"B c\" AS MATERIALIZED (SELECT x FROM a WHERE x = ')')\nSELECT * FROM \"B c\""
        );
        // The main query is not a CTE.
        assert_eq!(cte_preview(SQL, at("JOIN"), Dialect::Postgres), Err(CtePreviewError::NoCte));
    }

    #[test]
    fn refuses_what_it_cannot_preview() {
        assert_eq!(cte_preview("SELECT 1", 0, Dialect::Postgres), Err(CtePreviewError::NoCte));
        assert_eq!(cte_preview("SELECT * FROM t WITH (NOLOCK)", 20, Dialect::SqlServer), Err(CtePreviewError::NoCte));
        assert_eq!(cte_preview("WITH a AS (SELECT 1), b AS (SELECT", 30, Dialect::Postgres), Err(CtePreviewError::Incomplete));
        let modifying = "WITH d AS (DELETE FROM t RETURNING *), s AS (SELECT * FROM d) SELECT 1";
        assert_eq!(cte_preview(modifying, 50, Dialect::Postgres), Err(CtePreviewError::DataModifying("d".into())));
        let locking = "WITH l AS (SELECT * FROM t FOR UPDATE) SELECT 1";
        assert!(cte_preview(locking, 6, Dialect::Postgres).is_ok());
        let cycle = "WITH RECURSIVE r AS (SELECT 1) CYCLE id SET c USING p SELECT 1";
        assert_eq!(cte_preview(cycle, 16, Dialect::Postgres), Err(CtePreviewError::Unsupported));
    }

    #[test]
    fn lists_cte_names_in_every_statement() {
        let text = "SELECT 1;\nWITH a AS (SELECT 1), b AS (SELECT 2) SELECT 3;\nWITH c AS (SELECT";
        let names: Vec<&str> = cte_names(text, Dialect::Postgres).into_iter().map(|r| &text[r]).collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[test]
    fn finds_the_clause_after_create_view() {
        let sql = "CREATE VIEW v AS WITH a AS (SELECT 1) SELECT * FROM a";
        assert_eq!(cte_preview(sql, 23, Dialect::Postgres).unwrap().sql, "WITH a AS (SELECT 1)\nSELECT * FROM a");
    }
}
