//! CREATE TABLE text rebuilt from cached metadata, for servers without a
//! native "show create table".

use omni_core::{ConstraintKind, Dialect, IndexMeta, RelationMeta};

pub fn create_table(dialect: Dialect, schema: &str, rel: &RelationMeta) -> String {
    build(dialect, schema, rel, true)
}

/// [`create_table`] without the foreign keys, which a dump adds at the end.
pub fn create_table_alone(dialect: Dialect, schema: &str, rel: &RelationMeta) -> String {
    build(dialect, schema, rel, false)
}

/// CREATE INDEX for the indexes that no constraint of `rel` creates.
pub fn create_indexes(dialect: Dialect, schema: &str, rel: &RelationMeta, indexes: &[IndexMeta]) -> Vec<String> {
    let qi = |s: &str| dialect.quote_ident(s);
    indexes
        .iter()
        .filter(|i| !i.primary && !rel.constraints.iter().any(|c| c.kind != ConstraintKind::Foreign && (c.name == i.name || i.unique && c.columns == i.columns)))
        // Expressions are listed under generated column names: not reproducible here.
        .filter(|i| i.columns.iter().all(|c| rel.columns.iter().any(|x| &x.name == c)))
        .map(|i| {
            let columns = i.columns.iter().map(|c| qi(c)).collect::<Vec<_>>().join(", ");
            format!("CREATE {}INDEX {} ON {}.{} ({columns})", if i.unique { "UNIQUE " } else { "" }, qi(&i.name), qi(schema), qi(&rel.name))
        })
        .collect()
}

/// `FOREIGN KEY (a, b) REFERENCES schema.table (x, y) …` per constraint, from
/// rows of (constraint, column, schema, table, referenced column, actions).
pub fn foreign_keys(dialect: Dialect, rows: Vec<[String; 6]>) -> Vec<(String, String)> {
    let qi = |s: &str| dialect.quote_ident(s);
    let mut grouped: Vec<(String, Vec<[String; 6]>)> = Vec::new();
    for row in rows {
        match grouped.last_mut() {
            Some((name, rows)) if *name == row[0] => rows.push(row),
            _ => grouped.push((row[0].clone(), vec![row])),
        }
    }
    grouped
        .into_iter()
        .map(|(name, rows)| {
            let list = |i: usize| rows.iter().map(|r| qi(&r[i])).collect::<Vec<_>>().join(", ");
            let first = &rows[0];
            let sql = format!("FOREIGN KEY ({}) REFERENCES {}.{} ({}){}", list(1), qi(&first[2]), qi(&first[3]), list(4), first[5]);
            (name, sql)
        })
        .collect()
}

fn build(dialect: Dialect, schema: &str, rel: &RelationMeta, foreign: bool) -> String {
    let qi = |s: &str| dialect.quote_ident(s);
    let mut lines: Vec<String> = rel
        .columns
        .iter()
        .map(|c| {
            let mut l = format!("  {} {}", qi(&c.name), c.data_type);
            if let Some(d) = &c.default_value {
                l.push_str(&format!(" DEFAULT {d}"));
            }
            if !c.nullable {
                l.push_str(" NOT NULL");
            }
            l
        })
        .collect();
    for con in &rel.constraints {
        let cols = con.columns.iter().map(|c| qi(c)).collect::<Vec<_>>().join(", ");
        match con.kind {
            ConstraintKind::Primary => lines.push(format!("  CONSTRAINT {} PRIMARY KEY ({cols})", qi(&con.name))),
            ConstraintKind::Unique => lines.push(format!("  CONSTRAINT {} UNIQUE ({cols})", qi(&con.name))),
            ConstraintKind::Foreign if !foreign => {}
            ConstraintKind::Foreign => {
                let target = rel
                    .columns
                    .iter()
                    .find(|c| con.columns.first() == Some(&c.name))
                    .and_then(|c| c.foreign_key_to.as_ref());
                if let Some(t) = target {
                    lines.push(format!(
                        "  CONSTRAINT {} FOREIGN KEY ({cols}) REFERENCES {}.{} ({})",
                        qi(&con.name),
                        qi(&t.schema),
                        qi(&t.table),
                        qi(&t.column)
                    ));
                }
            }
        }
    }
    format!("CREATE TABLE {}.{} (\n{}\n);", qi(schema), qi(&rel.name), lines.join(",\n"))
}
