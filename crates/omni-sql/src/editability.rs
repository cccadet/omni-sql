//! Whether a result can be edited in the grid, decided by `polyglot-sql`
//! (replaces the Calcite `QueryEditabilityAnalyzer`; spike 4). Only a plain
//! SELECT over one table qualifies; the caller then checks the table and its
//! primary key against the catalog.

use omni_core::Dialect;
use polyglot_sql::expressions::{Expression, Select};
use polyglot_sql::parse_one;

use crate::dialect::{Folding, SqlDialect};
use crate::scope::polyglot_dialect;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceTable {
    /// Database of a three-part name (`db.schema.table`).
    pub catalog: Option<String>,
    /// Schema and table as the server reads them (unquoted names folded).
    pub schema: Option<String>,
    pub name: String,
    /// The name must match the catalog exactly, case included.
    pub exact: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Editability {
    Editable {
        table: SourceTable,
        /// `SELECT *`: result columns are the table's columns.
        select_star: bool,
        /// Per result column, the table column it shows unchanged (`None` for
        /// expressions). Empty with `select_star`.
        columns: Vec<Option<String>>,
    },
    NotEditable(NotEditableReason),
}

/// Why the query's rows cannot be edited. A type rather than a text, so the
/// app can show each reason in its own language; `Display` is the English.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotEditableReason {
    Unparsed,
    SetOperation,
    NotSelect,
    Distinct,
    Grouped,
    Window,
    Join,
    NoTable,
    ManyTables,
    Subquery,
    NotSingleTable,
    StarMixed,
}

impl NotEditableReason {
    pub fn message(self) -> &'static str {
        match self {
            Self::Unparsed => "The query could not be parsed.",
            Self::SetOperation => "Queries with UNION, INTERSECT or EXCEPT cannot be edited.",
            Self::NotSelect => "Only a plain SELECT can be edited.",
            Self::Distinct => "SELECT DISTINCT cannot be edited.",
            Self::Grouped => "Queries with GROUP BY or HAVING cannot be edited.",
            Self::Window => "Window functions (OVER) cannot be edited.",
            Self::Join => "Queries with JOIN cannot be edited.",
            Self::NoTable => "The query reads no table.",
            Self::ManyTables => "Queries over more than one table cannot be edited.",
            Self::Subquery => "Subqueries in FROM cannot be edited.",
            Self::NotSingleTable => "The query does not read from a single table.",
            Self::StarMixed => "SELECT * mixed with other columns cannot be mapped safely.",
        }
    }
}

impl std::fmt::Display for NotEditableReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

fn no(reason: NotEditableReason) -> Editability {
    Editability::NotEditable(reason)
}

fn unalias(e: &Expression) -> &Expression {
    match e {
        Expression::Alias(a) => &a.this,
        other => other,
    }
}

fn has_window(e: &Expression) -> bool {
    // polyglot has no visitor for this; the debug form names every node.
    format!("{e:?}").contains("WindowFunction")
}

pub fn analyze_editability(sql: &str, dialect: Dialect) -> Editability {
    let sql = sql.trim().trim_end_matches(';').trim();
    let Ok(stmt) = parse_one(sql, polyglot_dialect(dialect)) else {
        return no(NotEditableReason::Unparsed);
    };
    let select: &Select = match &stmt {
        Expression::Select(s) => s,
        Expression::Union(_) | Expression::Intersect(_) | Expression::Except(_) => {
            return no(NotEditableReason::SetOperation);
        }
        _ => return no(NotEditableReason::NotSelect),
    };
    if select.distinct || select.distinct_on.is_some() {
        return no(NotEditableReason::Distinct);
    }
    if select.group_by.is_some() || select.having.is_some() {
        return no(NotEditableReason::Grouped);
    }
    if select.windows.is_some() || select.expressions.iter().any(has_window) {
        return no(NotEditableReason::Window);
    }
    if !select.joins.is_empty() {
        return no(NotEditableReason::Join);
    }
    let Some(from) = &select.from else {
        return no(NotEditableReason::NoTable);
    };
    if from.expressions.len() != 1 {
        return no(NotEditableReason::ManyTables);
    }
    let table = match unalias(&from.expressions[0]) {
        Expression::Table(t) => {
            // A CTE hides the real table of the same name.
            if t.schema.is_none()
                && select.with.as_ref().is_some_and(|w| w.ctes.iter().any(|c| c.alias.name.eq_ignore_ascii_case(&t.name.name)))
            {
                return no(NotEditableReason::NotSingleTable);
            }
            let d = SqlDialect::get(dialect);
            SourceTable {
                catalog: t.catalog.as_ref().map(|c| c.name.clone()),
                schema: t.schema.as_ref().map(|s| d.output_name(&s.name, s.quoted)),
                name: d.output_name(&t.name.name, t.name.quoted),
                exact: d.folding != Folding::None,
            }
        }
        Expression::Subquery(_) => return no(NotEditableReason::Subquery),
        _ => return no(NotEditableReason::NotSingleTable),
    };
    let stars = select.expressions.iter().filter(|e| matches!(e, Expression::Star(_))).count();
    if stars > 0 && stars != select.expressions.len() {
        return no(NotEditableReason::StarMixed);
    }
    if stars > 0 {
        return Editability::Editable { table, select_star: true, columns: vec![] };
    }
    let columns = select
        .expressions
        .iter()
        .map(|e| match unalias(e) {
            Expression::Column(c) => Some(c.name.name.clone()),
            _ => None,
        })
        .collect();
    Editability::Editable { table, select_star: false, columns }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editable(sql: &str) -> (SourceTable, bool, Vec<Option<String>>) {
        match analyze_editability(sql, Dialect::Postgres) {
            Editability::Editable { table, select_star, columns } => (table, select_star, columns),
            Editability::NotEditable(r) => panic!("{sql}: {r}"),
        }
    }

    #[test]
    fn plain_selects_are_editable() {
        let (t, star, cols) = editable("select id, name as n, price * 2 from public.items where id > 3 order by id;");
        assert_eq!(t, SourceTable { catalog: None, schema: Some("public".into()), name: "items".into(), exact: true });
        assert!(!star);
        assert_eq!(cols, [Some("id".into()), Some("name".into()), None]);
        let (t, star, _) = editable("select * from items i");
        assert_eq!(t.name, "items");
        assert!(star);
    }

    #[test]
    fn names_are_read_as_the_server_reads_them() {
        assert_eq!(editable("select * from Orders").0.name, "orders");
        assert_eq!(editable("select * from \"Orders\"").0.name, "Orders");
        let sql = "with orders as (select 1 as id) select * from orders";
        assert!(matches!(analyze_editability(sql, Dialect::Postgres), Editability::NotEditable(_)), "the CTE hides the table");
    }

    #[test]
    fn shapes_that_cannot_map_back_are_rejected() {
        for sql in [
            "select a from t join u on t.id = u.id",
            "select distinct a from t",
            "select a, count(*) from t group by a",
            "select a, row_number() over (order by a) from t",
            "select a from t union select a from u",
            "select * from (select a from t) x",
            "select *, a from t",
            "select 1",
            "update t set a = 1",
            "select from where (",
        ] {
            assert!(matches!(analyze_editability(sql, Dialect::Postgres), Editability::NotEditable(_)), "{sql}");
        }
    }
}
