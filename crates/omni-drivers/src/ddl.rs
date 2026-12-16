//! CREATE TABLE text rebuilt from cached metadata, for servers without a
//! native "show create table".

use omni_core::{ConstraintKind, Dialect, RelationMeta};

pub fn create_table(dialect: Dialect, schema: &str, rel: &RelationMeta) -> String {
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
