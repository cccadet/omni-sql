//! Spike 4: can polyglot-sql replace the Calcite sidecar (ScopeResolver +
//! QueryEditabilityAnalyzer)? Same contracts, same test cases (tests/).
use polyglot_sql::expressions::{Expression, Select};
use polyglot_sql::{analyze_query, parse_one, AnalyzeQueryOptions, DialectType};

// ---------- CTE scope (port of CteTextScanner + ScopeResolver) ----------

#[derive(Debug, PartialEq)]
pub struct CteInfo {
    pub name: String,
    pub columns: Vec<String>,
}

struct CteBlock {
    name: String,
    explicit_columns: Option<Vec<String>>,
    body: String,
}

struct Scanner {
    s: Vec<char>,
    i: usize,
}

impl Scanner {
    fn new(sql: &str) -> Self {
        Self { s: sql.chars().collect(), i: 0 }
    }
    fn n(&self) -> usize {
        self.s.len()
    }
    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }
    fn is_ident(c: char) -> bool {
        c.is_alphanumeric() || matches!(c, '_' | '$' | '#')
    }
    fn find(&self, from: usize, pat: &str) -> Option<usize> {
        let p: Vec<char> = pat.chars().collect();
        (from..self.n()).find(|&k| self.s[k..].starts_with(&p))
    }
    fn skip_comment(&self, j: usize) -> Option<usize> {
        let (c, d) = (self.s[j], self.s.get(j + 1).copied());
        match (c, d) {
            ('-', Some('-')) => Some(self.find(j, "\n").map_or(self.n(), |k| k + 1)),
            ('/', Some('*')) => Some(self.find(j + 2, "*/").map_or(self.n(), |k| k + 2)),
            _ => None,
        }
    }
    fn skip_trivia(&mut self) {
        while self.i < self.n() {
            if self.s[self.i].is_whitespace() {
                self.i += 1;
            } else if let Some(k) = self.skip_comment(self.i) {
                self.i = k;
            } else {
                return;
            }
        }
    }
    fn keyword_at(&self, pos: usize, kw: &str) -> bool {
        let k: Vec<char> = kw.chars().collect();
        if pos + k.len() > self.n() {
            return false;
        }
        let ok = self.s[pos..pos + k.len()]
            .iter()
            .zip(&k)
            .all(|(a, b)| a.eq_ignore_ascii_case(b));
        ok && self.s.get(pos + k.len()).is_none_or(|c| !Self::is_ident(*c))
    }
    fn quote_end(&self, from: usize, q: char) -> usize {
        let mut j = from + 1;
        while j < self.n() {
            if self.s[j] == q {
                if self.s.get(j + 1) == Some(&q) {
                    j += 2;
                    continue;
                }
                return j;
            }
            j += 1;
        }
        self.n()
    }
    fn ident(&mut self) -> Option<String> {
        let c = self.peek()?;
        if c == '"' {
            let close = self.quote_end(self.i, '"');
            let text: String = self.s[self.i + 1..close.min(self.n())].iter().collect();
            self.i = close + 1;
            return Some(text.replace("\"\"", "\""));
        }
        if !(c.is_alphabetic() || c == '_') {
            return None;
        }
        let start = self.i;
        while self.i < self.n() && Self::is_ident(self.s[self.i]) {
            self.i += 1;
        }
        Some(self.s[start..self.i].iter().collect())
    }
    fn paren_body(&mut self) -> Option<String> {
        if self.peek() != Some('(') {
            return None;
        }
        let start = self.i + 1;
        let (mut depth, mut j) = (1, start);
        while j < self.n() && depth > 0 {
            match self.s[j] {
                '(' => { depth += 1; j += 1 }
                ')' => { depth -= 1; j += 1 }
                q @ ('\'' | '"') => j = self.quote_end(j, q) + 1,
                _ => j = self.skip_comment(j).unwrap_or(j + 1),
            }
        }
        if depth != 0 {
            return None;
        }
        self.i = j;
        Some(self.s[start..j - 1].iter().collect())
    }
    fn scan(mut self) -> Vec<CteBlock> {
        self.skip_trivia();
        if !self.keyword_at(self.i, "with") {
            return vec![];
        }
        self.i += 4;
        let mut out = vec![];
        loop {
            self.skip_trivia();
            let Some(name) = self.ident() else { break };
            self.skip_trivia();
            let mut explicit_columns = None;
            if self.peek() == Some('(') {
                let Some(cols) = self.paren_body() else { break };
                explicit_columns = Some(
                    cols.split(',').map(|c| c.trim().trim_matches('"').to_string()).filter(|c| !c.is_empty()).collect(),
                );
                self.skip_trivia();
            }
            if !self.keyword_at(self.i, "as") {
                break;
            }
            self.i += 2;
            self.skip_trivia();
            let Some(body) = self.paren_body() else { break };
            out.push(CteBlock { name, explicit_columns, body });
            self.skip_trivia();
            if self.peek() == Some(',') {
                self.i += 1;
                continue;
            }
            break;
        }
        out
    }
}

fn columns_of_body(body: &str, dialect: DialectType) -> Option<Vec<String>> {
    let a = analyze_query(body, AnalyzeQueryOptions { dialect, ..Default::default() }).ok()?;
    if a.projections.iter().any(|p| p.is_star) {
        return None;
    }
    a.projections.into_iter().map(|p| p.name).collect()
}

/// Never fails: unresolvable CTEs are left out.
pub fn resolve_ctes(sql: &str, dialect: DialectType) -> Vec<CteInfo> {
    Scanner::new(sql)
        .scan()
        .into_iter()
        .filter_map(|b| {
            let columns = match b.explicit_columns {
                Some(c) if !c.is_empty() => c,
                _ => columns_of_body(&b.body, dialect)?,
            };
            Some(CteInfo { name: b.name, columns })
        })
        .collect()
}

// ---------- Editability (port of QueryEditabilityAnalyzer) ----------

#[derive(Debug, PartialEq)]
pub struct EditableTable {
    pub schema: Option<String>,
    pub name: String,
}

#[derive(Debug)]
pub struct QueryEditability {
    pub editable: bool,
    pub reason: Option<String>,
    pub table: Option<EditableTable>,
    pub select_star: bool,
    /// Real source column, or None for an expression.
    pub columns: Vec<Option<String>>,
}

fn not_editable(reason: &str) -> QueryEditability {
    QueryEditability { editable: false, reason: Some(reason.into()), table: None, select_star: false, columns: vec![] }
}

fn unalias(e: &Expression) -> &Expression {
    match e {
        Expression::Alias(a) => &a.this,
        other => other,
    }
}

fn has_window(e: &Expression) -> bool {
    // Debug output is a cheap, dependency-free structural probe for the spike.
    format!("{e:?}").contains("WindowFunction")
}

pub fn analyze_editability(sql: &str, dialect: DialectType) -> QueryEditability {
    let sql = sql.trim_end().trim_end_matches(';');
    let Ok(stmt) = parse_one(sql, dialect) else {
        return not_editable("Não foi possível analisar a consulta.");
    };
    let select: &Select = match &stmt {
        Expression::Select(s) => s,
        Expression::Union(_) | Expression::Intersect(_) | Expression::Except(_) => {
            return not_editable("Consultas com UNION/INTERSECT/EXCEPT não podem ser editadas.");
        }
        _ => return not_editable("A consulta não é um SELECT simples."),
    };
    if select.distinct || select.distinct_on.is_some() {
        return not_editable("SELECT DISTINCT não pode ser editado.");
    }
    if select.group_by.is_some() || select.having.is_some() {
        return not_editable("Consultas com GROUP BY/HAVING não podem ser editadas.");
    }
    if select.windows.is_some() || select.expressions.iter().any(has_window) {
        return not_editable("Funções de janela (OVER) não são suportadas para edição.");
    }
    if !select.joins.is_empty() {
        return not_editable("Consultas com JOIN não podem ser editadas.");
    }
    let Some(from) = &select.from else {
        return not_editable("A consulta não referencia nenhuma tabela.");
    };
    if from.expressions.len() != 1 {
        return not_editable("Consultas com JOIN não podem ser editadas.");
    }
    let table = match unalias(&from.expressions[0]) {
        Expression::Table(t) => EditableTable {
            schema: t.schema.as_ref().map(|s| s.name.clone()),
            name: t.name.name.clone(),
        },
        Expression::Subquery(_) => return not_editable("Subconsultas na cláusula FROM não podem ser editadas."),
        _ => return not_editable("Não foi possível identificar uma única tabela de origem."),
    };
    let stars = select.expressions.iter().filter(|e| matches!(e, Expression::Star(_))).count();
    if stars > 0 && stars != select.expressions.len() {
        return not_editable("SELECT * combinado com outras colunas não pode ser mapeado com segurança.");
    }
    if stars > 0 {
        return QueryEditability { editable: true, reason: None, table: Some(table), select_star: true, columns: vec![] };
    }
    let columns = select
        .expressions
        .iter()
        .map(|e| match unalias(e) {
            Expression::Column(c) => Some(c.name.name.clone()),
            _ => None,
        })
        .collect();
    QueryEditability { editable: true, reason: None, table: Some(table), select_star: false, columns }
}
