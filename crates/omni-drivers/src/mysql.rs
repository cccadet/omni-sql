//! MySQL and MariaDB through mysql_async. Cancel (and stopping a result at
//! the budget) sends `KILL QUERY` on a second connection.

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::prelude::*;
use mysql_async::{Opts, OptsBuilder, SslOpts, Value};
use omni_core::*;

use crate::batch::{BatchWriter, ColSpec, Kind, Val};
use crate::endpoint::parse_host_endpoint;

pub struct MySqlDriver;

fn opts(p: &ConnectParams) -> Result<Opts> {
    let c = &p.config;
    let endpoint = c.endpoint.trim();
    let mut b = if endpoint.starts_with("mysql://") || endpoint.starts_with("mariadb://") {
        OptsBuilder::from_opts(Opts::from_url(&endpoint.replacen("mariadb://", "mysql://", 1)).context("invalid MySQL URL")?)
    } else {
        let e = parse_host_endpoint(endpoint);
        OptsBuilder::default().ip_or_hostname(e.host).tcp_port(e.port.unwrap_or(3306)).db_name(e.database)
    };
    if !c.user.is_empty() {
        b = b.user(Some(c.user.clone()));
    }
    if let Some(pw) = p.password.as_deref() {
        b = b.pass(Some(pw.to_string()));
    }
    if c.option_bool("ssl").unwrap_or(false) {
        let verify = c.option_bool("rejectUnauthorized").unwrap_or(false);
        b = b.ssl_opts(Some(
            SslOpts::default().with_danger_accept_invalid_certs(!verify).with_danger_skip_domain_validation(!verify),
        ));
    }
    // Report matched rows, like the previous app (mysql2's FOUND_ROWS):
    // grid edits check that exactly one row matched its key.
    Ok(b.prefer_socket(false).client_found_rows(true).into())
}

#[async_trait]
impl Driver for MySqlDriver {
    async fn connect(&self, p: &ConnectParams) -> Result<Box<dyn Connection>> {
        let opts = opts(p)?;
        let mut conn = mysql_async::Conn::new(opts.clone()).await.map_err(|e| server_error(e.into()))?;
        conn.query_drop("SET NAMES utf8mb4").await?;
        Ok(Box::new(MySqlConnection { conn, opts }))
    }
}

pub struct MySqlConnection {
    conn: mysql_async::Conn,
    opts: Opts,
}

fn kind_of(col: &mysql_async::Column) -> Kind {
    use ColumnType::*;
    let binary = col.flags().contains(ColumnFlags::BINARY_FLAG) && col.character_set() == 63;
    match col.column_type() {
        MYSQL_TYPE_TINY | MYSQL_TYPE_SHORT | MYSQL_TYPE_LONG | MYSQL_TYPE_LONGLONG | MYSQL_TYPE_INT24 | MYSQL_TYPE_YEAR => {
            if col.column_type() == MYSQL_TYPE_LONGLONG && col.flags().contains(ColumnFlags::UNSIGNED_FLAG) {
                Kind::Text // u64 does not fit i64
            } else {
                Kind::Int
            }
        }
        MYSQL_TYPE_FLOAT | MYSQL_TYPE_DOUBLE => Kind::Float,
        MYSQL_TYPE_BLOB | MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_STRING
        | MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR | MYSQL_TYPE_GEOMETRY | MYSQL_TYPE_BIT
            if binary || col.column_type() == MYSQL_TYPE_GEOMETRY || col.column_type() == MYSQL_TYPE_BIT =>
        {
            Kind::Bytes
        }
        _ => Kind::Text,
    }
}

fn type_name(col: &mysql_async::Column) -> String {
    format!("{:?}", col.column_type()).trim_start_matches("MYSQL_TYPE_").trim_start_matches("NEW").to_ascii_lowercase()
}

fn val(v: Value) -> Val {
    match v {
        Value::NULL => Val::Null,
        Value::Int(i) => Val::Int(i),
        Value::UInt(u) => i64::try_from(u).map(Val::Int).unwrap_or_else(|_| Val::Text(u.to_string())),
        Value::Float(f) => Val::Float(f as f64),
        Value::Double(f) => Val::Float(f),
        Value::Bytes(b) => match String::from_utf8(b) {
            Ok(s) => Val::Text(s),
            Err(e) => Val::Bytes(e.into_bytes()),
        },
        Value::Date(y, mo, d, h, mi, s, us) => Val::Text(if (h, mi, s, us) == (0, 0, 0, 0) {
            format!("{y:04}-{mo:02}-{d:02}")
        } else if us == 0 {
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
        } else {
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{us:06}")
        }),
        Value::Time(neg, d, h, mi, s, us) => {
            let h = d * 24 + h as u32;
            let sign = if neg { "-" } else { "" };
            Val::Text(if us == 0 {
                format!("{sign}{h:02}:{mi:02}:{s:02}")
            } else {
                format!("{sign}{h:02}:{mi:02}:{s:02}.{us:06}")
            })
        }
    }
}

impl MySqlConnection {
    async fn kill_query(opts: Opts, id: u32) {
        if let Ok(mut c) = mysql_async::Conn::new(opts).await {
            let _ = c.query_drop(format!("KILL QUERY {id}")).await;
            let _ = c.disconnect().await;
        }
    }
}

/// The message once: mysql_async repeats it for each of its own layers.
fn server_error(e: anyhow::Error) -> anyhow::Error {
    match e.downcast_ref::<mysql_async::Error>() {
        Some(mysql_async::Error::Server(s)) => anyhow::anyhow!("{s}"),
        Some(mysql_async::Error::Io(_)) => anyhow::anyhow!("connection error: {}", e.root_cause()),
        _ => e,
    }
}

fn q(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
}

#[async_trait]
impl Connection for MySqlConnection {
    async fn ping(&mut self) -> Result<()> {
        self.conn.ping().await?;
        Ok(())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        let id = self.conn.id();
        let opts = self.opts.clone();
        let stop = CancellationToken::new();
        let watcher = {
            let (cancel, stop) = (cancel.clone(), stop.clone());
            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = stop.cancelled() => {}
                }
                MySqlConnection::kill_query(opts, id).await;
            })
        };
        let res: Result<()> = async {
            let mut result = self.conn.query_iter(sql).await?;
            let mut writer: Option<BatchWriter> = None;
            let mut affected = 0u64;
            loop {
                let cols = result.columns();
                match cols {
                    Some(cols) if !cols.is_empty() && writer.is_none() => {
                        let specs: Vec<ColSpec> = cols
                            .iter()
                            .map(|c| ColSpec { name: c.name_str().into_owned(), db_type: type_name(c), kind: kind_of(c) })
                            .collect();
                        let kinds: Vec<Kind> = specs.iter().map(|s| s.kind).collect();
                        let mut w = BatchWriter::new(out, &specs);
                        while let Some(row) = result.next().await? {
                            let vals = row.unwrap().into_iter().zip(&kinds).map(|(v, k)| match (val(v), k) {
                                (Val::Text(s), Kind::Bytes) => Val::Bytes(s.into_bytes()),
                                (v, _) => v,
                            });
                            if !w.push_row(vals) {
                                stop.cancel();
                                break;
                            }
                        }
                        writer = Some(w);
                    }
                    _ => {
                        affected += result.affected_rows();
                    }
                }
                // Drain the rest of this result set and move to the next one.
                while !result.is_empty() {
                    if result.next().await?.is_none() {
                        break;
                    }
                }
                if result.is_empty() {
                    break;
                }
            }
            drop(result);
            if writer.is_none() {
                out.set_rows_affected(affected);
            }
            Ok(())
        }
        .await;
        if !stop.is_cancelled() {
            watcher.abort();
        }
        match res {
            Err(_) if cancel.is_cancelled() => anyhow::bail!("query cancelled"),
            Err(_) if stop.is_cancelled() => Ok(()),
            r => r.map_err(server_error),
        }
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        Ok(self
            .conn
            .query(
                "SELECT schema_name FROM information_schema.schemata
                 WHERE schema_name NOT IN ('information_schema','performance_schema','mysql','sys') ORDER BY schema_name",
            )
            .await?)
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let schemas = if schemas.is_empty() { self.list_schemas().await? } else { schemas.to_vec() };
        if schemas.is_empty() {
            return Ok(vec![]);
        }
        let list = schemas.iter().map(|s| q(s)).collect::<Vec<_>>().join(",");
        let cols: Vec<(String, String, String, Option<String>, Option<String>, String, String, Option<String>, Option<String>, String)> = self
            .conn
            .query(format!(
                "SELECT t.table_schema, t.table_name, t.table_type, NULLIF(t.table_comment, ''),
                        c.column_name, c.column_type, c.is_nullable, c.column_default, NULLIF(c.column_comment, ''), COALESCE(c.column_key, '')
                 FROM information_schema.tables t
                 LEFT JOIN information_schema.columns c ON c.table_schema = t.table_schema AND c.table_name = t.table_name
                 WHERE t.table_schema IN ({list})
                 ORDER BY t.table_schema, t.table_name, c.ordinal_position"
            ))
            .await?;
        let keys: Vec<(String, String, String, String, Option<String>, Option<String>, Option<String>)> = self
            .conn
            .query(format!(
                "SELECT k.table_schema, k.table_name, k.constraint_name, k.column_name,
                        k.referenced_table_schema, k.referenced_table_name, k.referenced_column_name
                 FROM information_schema.key_column_usage k
                 WHERE k.table_schema IN ({list}) ORDER BY k.table_schema, k.table_name, k.constraint_name, k.ordinal_position"
            ))
            .await?;
        let uniques: Vec<(String, String, String, String)> = self
            .conn
            .query(format!(
                "SELECT table_schema, table_name, constraint_name, constraint_type FROM information_schema.table_constraints
                 WHERE table_schema IN ({list})"
            ))
            .await?;
        let funcs: Vec<(String, String, String, Option<String>)> = self
            .conn
            .query(format!(
                "SELECT routine_schema, routine_name, routine_type, NULLIF(dtd_identifier, '') FROM information_schema.routines
                 WHERE routine_schema IN ({list}) ORDER BY routine_schema, routine_name"
            ))
            .await?;

        let mut out: Vec<SchemaMeta> =
            schemas.iter().map(|s| SchemaMeta { name: s.clone(), relations: vec![], functions: vec![] }).collect();
        for (schema, table, ttype, tcomment, col, ctype, nullable, default, comment, key) in cols {
            let Some(s) = out.iter_mut().find(|s| s.name == schema) else { continue };
            if s.relations.last().is_none_or(|r| r.name != table) {
                s.relations.push(RelationMeta {
                    name: table,
                    kind: if ttype.contains("VIEW") { RelationKind::View } else { RelationKind::Table },
                    description: tcomment,
                    columns: vec![],
                    constraints: vec![],
                });
            }
            if let Some(name) = col {
                s.relations.last_mut().unwrap().columns.push(ColumnMeta {
                    name,
                    data_type: ctype,
                    nullable: nullable == "YES",
                    is_primary_key: key == "PRI",
                    default_value: default,
                    description: comment,
                    foreign_key_to: None,
                    fields: vec![],
                });
            }
        }
        for (schema, table, cname, ctype) in uniques {
            let kind = match ctype.as_str() {
                "PRIMARY KEY" => ConstraintKind::Primary,
                "FOREIGN KEY" => ConstraintKind::Foreign,
                "UNIQUE" => ConstraintKind::Unique,
                _ => continue,
            };
            let columns: Vec<String> = keys
                .iter()
                .filter(|k| k.0 == schema && k.1 == table && k.2 == cname)
                .map(|k| k.3.clone())
                .collect();
            let Some(rel) = out.iter_mut().find(|s| s.name == schema).and_then(|s| s.relations.iter_mut().find(|r| r.name == table)) else {
                continue;
            };
            if kind == ConstraintKind::Foreign {
                for k in keys.iter().filter(|k| k.0 == schema && k.1 == table && k.2 == cname) {
                    if let (Some(rs), Some(rt), Some(rc)) = (&k.4, &k.5, &k.6)
                        && let Some(c) = rel.columns.iter_mut().find(|c| c.name == k.3) {
                            c.foreign_key_to = Some(ColumnRef { schema: rs.clone(), table: rt.clone(), column: rc.clone() });
                        }
                }
            }
            rel.constraints.push(ConstraintMeta { name: cname, kind, columns });
        }
        for (schema, name, rtype, ret) in funcs {
            if let Some(s) = out.iter_mut().find(|s| s.name == schema) {
                s.functions.push(FunctionMeta {
                    name,
                    signature: String::new(),
                    return_type: ret,
                    kind: if rtype == "PROCEDURE" { FunctionKind::Procedure } else { FunctionKind::Function },
                });
            }
        }
        Ok(out)
    }

    async fn indexes(&mut self, schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        let rows: Vec<(String, i64, String)> = self
            .conn
            .exec(
                "SELECT index_name, non_unique, column_name FROM information_schema.statistics
                 WHERE table_schema = ? AND table_name = ? ORDER BY index_name, seq_in_index",
                (schema, table),
            )
            .await?;
        let mut out: Vec<IndexMeta> = Vec::new();
        for (name, non_unique, col) in rows {
            match out.last_mut() {
                Some(i) if i.name == name => i.columns.push(col),
                _ => out.push(IndexMeta { primary: name == "PRIMARY", unique: non_unique == 0, name, columns: vec![col] }),
            }
        }
        Ok(out)
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        let target = format!("{}.{}", Dialect::MySql.quote_ident(schema), Dialect::MySql.quote_ident(name));
        let (what, col) = match kind {
            DefinitionKind::Table => ("TABLE", 1),
            DefinitionKind::View => ("VIEW", 1),
            DefinitionKind::Function => ("FUNCTION", 2),
            DefinitionKind::Procedure => ("PROCEDURE", 2),
        };
        let row: Option<mysql_async::Row> = self.conn.query_first(format!("SHOW CREATE {what} {target}")).await?;
        let row = row.with_context(|| format!("{target} not found"))?;
        let text: Option<String> = row.get(col);
        Ok(format!("{};", text.unwrap_or_default()))
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        // Prepared, never a text query: the server refuses a second
        // statement, which a text query would run.
        let rows: Vec<String> = self.conn.exec(format!("EXPLAIN FORMAT=JSON {sql}"), ()).await.map_err(|e| server_error(e.into()))?;
        Ok(Plan { format: PlanFormat::Json, text: rows.join("\n") })
    }
}
