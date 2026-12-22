//! Statement boundaries: `;`, Oracle `/` and T-SQL `GO` alone on a line.
//! Routine bodies (PL/SQL blocks, T-SQL CREATE PROCEDURE…) are not split at
//! their inner semicolons.

use std::ops::Range;

use crate::dialect::SqlDialect;
use crate::lexer::{tokenize, Token, TokenKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// Byte range of the statement text, trimmed of surrounding whitespace
    /// and of the terminator.
    pub range: Range<usize>,
}

fn alone_on_line(input: &str, tokens: &[Token], idx: usize) -> bool {
    // Walks outwards from the token and stops at the line's ends: a script
    // may have thousands of statements.
    let mut from = tokens[idx].start;
    for o in tokens[..idx].iter().rev() {
        if input[o.end..from].contains('\n') || (o.is_trivia() && input[o.start..o.end].contains('\n')) {
            break;
        }
        if !o.is_trivia() {
            return false;
        }
        from = o.start;
    }
    let mut to = tokens[idx].end;
    for o in &tokens[idx + 1..] {
        if input[to..o.start].contains('\n') {
            break;
        }
        if !o.is_trivia() {
            return false;
        }
        if input[o.start..o.end].contains('\n') {
            break;
        }
        to = o.end;
    }
    true
}

/// Whether a statement starting with these tokens is a routine body whose
/// inner semicolons do not end it.
fn is_block(sig: &[&Token], d: &SqlDialect) -> bool {
    let words: Vec<String> = sig.iter().take(6).map(|t| t.text.to_ascii_uppercase()).collect();
    let w = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
    let routine = |s: &str| matches!(s, "PROCEDURE" | "PROC" | "FUNCTION" | "PACKAGE" | "TRIGGER" | "TYPE");
    if d.slash_separator {
        return matches!(w(0), "DECLARE" | "BEGIN")
            || (w(0) == "CREATE" && (routine(w(1)) || (w(1) == "OR" && w(2) == "REPLACE" && (routine(w(3)) || w(3) == "EDITIONABLE" && routine(w(4))))));
    }
    if d.batch_go {
        return matches!(w(0), "CREATE" | "ALTER") && (routine(w(1)) || (w(1) == "OR" && w(2) == "ALTER" && routine(w(3))));
    }
    false
}

/// Byte ranges of the statement terminators in `input`.
fn terminators(input: &str, tokens: &[Token], d: &SqlDialect) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut block: Option<bool> = None;
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        if block.is_none() && !t.is_trivia() {
            let sig: Vec<&Token> = tokens[i..].iter().filter(|t| !t.is_trivia()).take(6).collect();
            block = Some(is_block(&sig, d));
        }
        let ends = if t.is_punct(";") {
            !block.unwrap_or(false)
        } else if (d.slash_separator && t.kind == TokenKind::Operator && t.text == "/") || (d.batch_go && t.is_kw("GO")) {
            alone_on_line(input, tokens, i)
        } else {
            false
        };
        if ends {
            out.push(t.start..t.end);
            block = None;
        }
        i += 1;
    }
    out
}

pub fn split(input: &str, d: &SqlDialect) -> Vec<Statement> {
    let tokens = tokenize(input, d);
    let mut spans = Vec::new();
    let mut from = 0;
    for t in terminators(input, &tokens, d) {
        spans.push(from..t.start);
        from = t.end;
    }
    spans.push(from..input.len());
    // Tokens and spans are both in order: one pass over the tokens.
    let mut next = 0;
    spans
        .into_iter()
        .filter_map(|span| {
            let mut range: Option<Range<usize>> = None;
            while let Some(t) = tokens.get(next).filter(|t| t.end <= span.end) {
                if !t.is_trivia() && t.start >= span.start {
                    range = Some(range.map_or(t.start, |r| r.start)..t.end);
                }
                next += 1;
            }
            range.map(|range| Statement { range })
        })
        .collect()
}

/// The text span (between terminators, untrimmed) that contains `cursor`.
/// Used by completion, where the statement may be incomplete.
pub fn span_at(input: &str, cursor: usize, d: &SqlDialect) -> Range<usize> {
    let tokens = tokenize(input, d);
    let mut start = 0;
    for t in terminators(input, &tokens, d) {
        if t.start >= cursor {
            return start..t.start;
        }
        start = t.end;
    }
    start..input.len()
}

/// The statement under the cursor (or the one just before it, when the
/// cursor sits after its terminator on the same line or in blank space).
pub fn statement_at(input: &str, cursor: usize, d: &SqlDialect) -> Option<Statement> {
    let all = split(input, d);
    if let Some(s) = all.iter().find(|s| s.range.start <= cursor && cursor <= s.range.end) {
        return Some(s.clone());
    }
    all.iter().rev().find(|s| s.range.end <= cursor).or_else(|| all.first()).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_core::Dialect;

    fn texts(sql: &str, d: Dialect) -> Vec<&str> {
        split(sql, SqlDialect::get(d)).into_iter().map(|s| &sql[s.range]).collect()
    }

    /// Quadratic work here froze the window for minutes on a 1 MB script.
    #[test]
    fn a_large_script_splits_in_linear_time() {
        let started = std::time::Instant::now();
        for (d, line) in [(Dialect::Postgres, "select a, 'x;y' from t where b = 1;\n"), (Dialect::Oracle, "select a/b from t\n/\n"), (Dialect::SqlServer, "select a from t\ngo\n")] {
            assert_eq!(split(&line.repeat(20_000), SqlDialect::get(d)).len(), 20_000, "{d:?}");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "{:?}", started.elapsed());
    }

    #[test]
    fn splits_by_dialect() {
        assert_eq!(texts("select 1; select ';' ;\n-- c\nselect 3", Dialect::Postgres), vec!["select 1", "select ';'", "select 3"]);
        assert_eq!(texts("select 1\nGO\nselect 2\n  go  \n", Dialect::SqlServer), vec!["select 1", "select 2"]);
        assert_eq!(texts("select a/b from t\n/\nselect 2 from dual", Dialect::Oracle), vec!["select a/b from t", "select 2 from dual"]);
        assert_eq!(
            texts("create or replace procedure p as begin null; null; end;\n/\nselect 1 from dual;", Dialect::Oracle),
            vec!["create or replace procedure p as begin null; null; end;", "select 1 from dual"]
        );
        assert_eq!(
            texts("create procedure p as begin select 1; select 2; end\ngo\nexec p", Dialect::SqlServer),
            vec!["create procedure p as begin select 1; select 2; end", "exec p"]
        );
    }

    #[test]
    fn finds_statement_at_cursor() {
        let sql = "select 1;\nselect 2;\n\n";
        let d = SqlDialect::get(Dialect::Postgres);
        assert_eq!(&sql[statement_at(sql, 3, d).unwrap().range], "select 1");
        assert_eq!(&sql[statement_at(sql, 12, d).unwrap().range], "select 2");
        assert_eq!(&sql[statement_at(sql, sql.len(), d).unwrap().range], "select 2");
    }
}
