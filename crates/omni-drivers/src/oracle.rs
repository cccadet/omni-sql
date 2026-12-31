//! Oracle through the official thin driver (`oracledb`, pinned beta). The
//! driver is blocking, so calls run on blocking threads.
//!
//! Cancel sends an interrupt marker on the connection, like node-oracledb's
//! `break()` (the driver is patched for that, see `vendor/oracledb`): the
//! statement ends with ORA-01013 and the session stays. If the server has not
//! stopped within 2 s (TLS, or a call such as `dbms_session.sleep` that does
//! not check), cancel asks the server from a second session (`ALTER SYSTEM
//! CANCEL SQL`, needs ALTER SYSTEM) and abandons the busy session; the next
//! call reconnects.

use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use omni_core::*;
use oracledb::{Connection as OraConn, Metadata};

use crate::batch::{BatchWriter, ColSpec, Kind, Val};

pub struct OracleDriver;

fn ora_config(p: &ConnectParams) -> Result<oracledb::Config> {
    let password = p.password.clone().unwrap_or_default();
    oracledb::Config::default()
        .set_credentials(&p.config.user, &password)
        .set_connect_string(p.config.endpoint.trim())
        .context("invalid Oracle connect string (host[:port]/service)")?
        .set_program("omni-sql")
        .context("invalid program name")
}

fn open(cfg: oracledb::Config) -> Result<(OraConn, String)> {
    let c = oracledb::connect(cfg).map_err(ora_err)?;
    let session = format!("{}, {}", c.session_id().map_err(ora_err)?, c.serial_num().map_err(ora_err)?);
    Ok((c, session))
}

#[async_trait]
impl Driver for OracleDriver {
    async fn connect(&self, p: &ConnectParams) -> Result<Box<dyn Connection>> {
        let cfg = ora_config(p)?;
        let c = cfg.clone();
        let (conn, session) = tokio::task::spawn_blocking(move || open(c)).await??;
        Ok(Box::new(OracleConnection { cfg, live: Some(Live::new(conn, session)) }))
    }
}

struct Live {
    conn: Arc<Mutex<OraConn>>,
    /// `sid, serial#` of the session, for server-side cancel.
    session: String,
    /// Interrupts the running call (node-oracledb's `break()`); `None`
    /// under TLS.
    brk: Option<oracledb::BreakHandle>,
}

impl Live {
    fn new(conn: OraConn, session: String) -> Self {
        let brk = conn.break_handle().ok();
        Live { conn: Arc::new(Mutex::new(conn)), session, brk }
    }
}

pub struct OracleConnection {
    cfg: oracledb::Config,
    /// `None` after a cancel abandoned the session.
    live: Option<Live>,
}

fn ora_err(e: oracledb::Error) -> anyhow::Error {
    anyhow!("{e}")
}

/// Oracle messages rarely name the object; the error offset points at it.
fn sql_err(e: oracledb::Error, sql: &str) -> anyhow::Error {
    let offset = match e.kind() {
        oracledb::ErrorKind::DbError(db) => db.offset(),
        _ => 0,
    };
    // Something missing at the end: the offset is past the text.
    let offset = offset.min(sql.trim_end().len());
    if offset == 0 || !sql.is_char_boundary(offset) {
        return ora_err(e);
    }
    let before = &sql[..offset];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    let token: String = sql[offset..]
        .chars()
        .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '$' | '#' | '.' | '"'))
        .collect();
    if token.is_empty() {
        anyhow!("{e} (line {line}, column {column})")
    } else {
        anyhow!("{e} at {token} (line {line}, column {column})")
    }
}

impl OracleConnection {
    async fn live(&mut self) -> Result<&Live> {
        if self.live.is_none() {
            let cfg = self.cfg.clone();
            let (conn, session) = tokio::task::spawn_blocking(move || open(cfg)).await??;
            self.live = Some(Live::new(conn, session));
        }
        Ok(self.live.as_ref().expect("just opened"))
    }

    async fn with<T: Send + 'static>(&mut self, f: impl FnOnce(&OraConn) -> Result<T> + Send + 'static) -> Result<T> {
        let conn = self.live().await?.conn.clone();
        tokio::task::spawn_blocking(move || {
            let c = conn.lock().map_err(|_| anyhow!("oracle connection poisoned"))?;
            f(&c)
        })
        .await?
    }

    async fn rows(&mut self, sql: &'static str, params: Vec<String>) -> Result<Vec<Vec<Option<String>>>> {
        self.with(move |c| {
            let binds: Vec<&dyn oracledb::ToDbValue> = params.iter().map(|p| p as &dyn oracledb::ToDbValue).collect();
            let cursor = c.statement(sql).map_err(ora_err)?.fetch_array_size(1000).build().map_err(ora_err)?.query(&binds).map_err(ora_err)?;
            let n = cursor.columns().len();
            let mut out = Vec::new();
            for row in cursor {
                let row = row.map_err(ora_err)?;
                out.push((0..n).map(|i| row.get::<Option<String>>(i).ok().flatten()).collect());
            }
            Ok(out)
        })
        .await
    }
}

/// Oracle rejects a trailing `;` except after a PL/SQL block's `END`.
fn normalize(sql: &str) -> String {
    let t = sql.trim().trim_end_matches(';').trim_end();
    let upper = t.to_ascii_uppercase();
    let plsql = upper.starts_with("BEGIN")
        || upper.starts_with("DECLARE")
        || (upper.starts_with("CREATE OR REPLACE")
            && ["PROCEDURE", "FUNCTION", "PACKAGE", "TRIGGER", "TYPE BODY"].iter().any(|k| upper.contains(k)));
    if plsql {
        return format!("{t};");
    }
    // Before 23ai a SELECT needs a FROM; add DUAL like the old adapter did.
    if upper.starts_with("SELECT") && !has_word(&upper, "FROM") {
        return format!("{t} FROM DUAL");
    }
    t.to_string()
}

fn has_word(upper: &str, word: &str) -> bool {
    let b = upper.as_bytes();
    upper.match_indices(word).any(|(i, _)| {
        let before = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        let j = i + word.len();
        let after = j == b.len() || !(b[j].is_ascii_alphanumeric() || b[j] == b'_');
        before && after
    })
}

fn spec(m: &Metadata) -> ColSpec {
    let ty = m.db_type().name().to_string();
    let kind = match ty.as_str() {
        "DB_TYPE_NUMBER" if m.scale() == 0 && (1..=18).contains(&m.precision()) => Kind::Int,
        "DB_TYPE_BINARY_FLOAT" | "DB_TYPE_BINARY_DOUBLE" => Kind::Float,
        "DB_TYPE_BOOLEAN" => Kind::Bool,
        "DB_TYPE_RAW" | "DB_TYPE_LONG_RAW" | "DB_TYPE_BLOB" => Kind::Bytes,
        // Unconstrained NUMBER and NUMBER(p,s) stay exact as text.
        _ => Kind::Text,
    };
    ColSpec { name: m.name().to_string(), db_type: m.data_type(), kind }
}

fn cell(row: &oracledb::Row, i: usize, kind: Kind, ty: &str) -> Val {
    fn opt<T>(r: Result<Option<T>, oracledb::Error>, f: impl FnOnce(T) -> Val) -> Val {
        match r {
            Ok(Some(v)) => f(v),
            Ok(None) => Val::Null,
            Err(e) => Val::Text(format!("<{e}>")),
        }
    }
    match kind {
        Kind::Int => opt(row.get::<Option<oracledb::OracleNumber>>(i), |n| {
            let s = n.to_string();
            s.parse().map(Val::Int).unwrap_or(Val::Text(s))
        }),
        Kind::Float => opt(row.get::<Option<f64>>(i), Val::Float),
        Kind::Bool => opt(row.get::<Option<bool>>(i), Val::Bool),
        Kind::Bytes => opt(row.get::<Option<Vec<u8>>>(i), Val::Bytes),
        Kind::Text => match ty {
            "DB_TYPE_DATE" | "DB_TYPE_TIMESTAMP" | "DB_TYPE_TIMESTAMP_TZ" | "DB_TYPE_TIMESTAMP_LTZ" => {
                opt(row.get::<Option<oracledb::OracleTimestamp>>(i), |t| Val::Text(t.to_string().replacen('T', " ", 1)))
            }
            "DB_TYPE_INTERVAL_DS" => opt(row.get::<Option<oracledb::OracleIntervalDS>>(i), |v| Val::Text(v.to_string())),
            "DB_TYPE_INTERVAL_YM" => opt(row.get::<Option<oracledb::OracleIntervalYM>>(i), |v| Val::Text(v.to_string())),
            "DB_TYPE_JSON" => opt(row.get::<Option<oracledb::JsonValue>>(i), |v| Val::Text(format!("{v:?}"))),
            "DB_TYPE_VECTOR" => opt(row.get::<Option<oracledb::Vector>>(i), |v| Val::Text(format!("{v:?}"))),
            _ => opt(row.get::<Option<String>>(i), Val::Text),
        },
    }
}

#[async_trait]
impl Connection for OracleConnection {
    async fn ping(&mut self) -> Result<()> {
        self.with(|c| c.ping().map_err(ora_err)).await
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        let sql = normalize(sql);
        let live = self.live().await?;
        let conn = live.conn.clone();
        let session = live.session.clone();
        let brk = live.brk.clone();
        let out_c = out.clone();
        let work = tokio::task::spawn_blocking(move || -> Result<()> {
            let c = conn.lock().map_err(|_| anyhow!("oracle connection poisoned"))?;
            let err = |e| sql_err(e, &sql);
            let mut st = c.statement(&sql).map_err(err)?.fetch_array_size(1000).build().map_err(err)?;
            if !st.is_query() {
                let r = st.execute(&[]).map_err(err)?;
                // Same as the old adapter: each statement commits.
                c.commit().map_err(ora_err)?;
                out_c.set_rows_affected(r.rows_affected());
                return Ok(());
            }
            let cursor = st.query(&[]).map_err(err)?;
            let specs: Vec<ColSpec> = cursor.columns().iter().map(spec).collect();
            let types: Vec<String> = cursor.columns().iter().map(|m| m.db_type().name().to_string()).collect();
            let kinds: Vec<Kind> = specs.iter().map(|s| s.kind).collect();
            let mut w = BatchWriter::new(&out_c, &specs);
            for row in cursor {
                let row = row.map_err(err)?;
                let vals: Vec<Val> = (0..kinds.len()).map(|i| cell(&row, i, kinds[i], &types[i])).collect();
                if !w.push_row(vals) {
                    break;
                }
            }
            Ok(())
        });
        let mut work = work;
        tokio::select! {
            r = &mut work => r?,
            () = cancel.cancelled() => {
                // As the old adapter: interrupt the call on the connection
                // itself; the server answers ORA-01013 and the session stays.
                if let Some(brk) = brk {
                    let sent = tokio::task::spawn_blocking(move || brk.send_break()).await;
                    if matches!(sent, Ok(Ok(true)))
                        && tokio::time::timeout(std::time::Duration::from_secs(2), &mut work).await.is_ok()
                    {
                        anyhow::bail!("cancelled")
                    }
                }
                // No break (TLS), or a call that does not check for it (like
                // dbms_session.sleep): ask the server from another
                // session, then leave the busy session behind.
                let cfg = self.cfg.clone();
                let asked = tokio::task::spawn_blocking(move || -> Result<()> {
                    let (side, _) = open(cfg)?;
                    side.execute(&format!("ALTER SYSTEM CANCEL SQL '{session}'"), &[]).map_err(ora_err)?;
                    Ok(())
                })
                .await;
                match asked {
                    Ok(Ok(())) => {}
                    // Usually ORA-01031: the statement keeps running on the
                    // server until it ends; the app is free either way.
                    Ok(Err(e)) => tracing::warn!("oracle: server-side cancel refused: {e:#}"),
                    Err(e) => tracing::warn!("oracle: server-side cancel failed: {e}"),
                }
                self.live = None;
                anyhow::bail!("cancelled")
            }
        }
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let rows = self
            .rows("SELECT username FROM all_users WHERE oracle_maintained = 'N' ORDER BY username", vec![])
            .await?;
        Ok(rows.into_iter().filter_map(|r| r.into_iter().next().flatten()).collect())
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let wanted: Vec<String> = if schemas.is_empty() { self.list_schemas().await? } else { schemas.to_vec() };
        let mut out = Vec::new();
        for schema in wanted {
            let rels = self
                .rows(
                    "SELECT o.object_name, o.object_type, c.comments FROM all_objects o \
                     LEFT JOIN all_tab_comments c ON c.owner = o.owner AND c.table_name = o.object_name \
                     WHERE o.owner = :1 AND o.object_type IN ('TABLE', 'VIEW') AND o.object_name NOT LIKE 'BIN$%' \
                     ORDER BY o.object_name",
                    vec![schema.clone()],
                )
                .await?;
            let cols = self
                .rows(
                    "SELECT c.table_name, c.column_name, \
                       c.data_type || CASE \
                         WHEN c.data_type IN ('VARCHAR2','NVARCHAR2','CHAR','NCHAR','RAW') THEN '(' || c.char_length || ')' \
                         WHEN c.data_type = 'NUMBER' AND c.data_precision IS NOT NULL THEN '(' || c.data_precision || ',' || c.data_scale || ')' \
                       END, c.nullable, c.data_default, cc.comments \
                     FROM all_tab_columns c \
                     LEFT JOIN all_col_comments cc ON cc.owner = c.owner AND cc.table_name = c.table_name AND cc.column_name = c.column_name \
                     WHERE c.owner = :1 ORDER BY c.table_name, c.column_id",
                    vec![schema.clone()],
                )
                .await?;
            let cons = self
                .rows(
                    "SELECT ac.table_name, ac.constraint_name, ac.constraint_type, acc.column_name, \
                       rac.owner, rac.table_name, racc.column_name \
                     FROM all_constraints ac \
                     JOIN all_cons_columns acc ON acc.owner = ac.owner AND acc.constraint_name = ac.constraint_name \
                     LEFT JOIN all_constraints rac ON rac.owner = ac.r_owner AND rac.constraint_name = ac.r_constraint_name \
                     LEFT JOIN all_cons_columns racc ON racc.owner = rac.owner AND racc.constraint_name = rac.constraint_name \
                       AND racc.position = acc.position \
                     WHERE ac.owner = :1 AND ac.constraint_type IN ('P', 'R', 'U') \
                     ORDER BY ac.table_name, ac.constraint_name, acc.position",
                    vec![schema.clone()],
                )
                .await?;
            let funcs = self
                .rows(
                    "SELECT object_name, object_type FROM all_objects \
                     WHERE owner = :1 AND object_type IN ('FUNCTION', 'PROCEDURE') ORDER BY object_name",
                    vec![schema.clone()],
                )
                .await?;
            let s = |r: &Vec<Option<String>>, i: usize| r.get(i).cloned().flatten().unwrap_or_default();
            let mut relations: Vec<RelationMeta> = rels
                .iter()
                .map(|r| RelationMeta {
                    name: s(r, 0),
                    kind: if s(r, 1) == "VIEW" { RelationKind::View } else { RelationKind::Table },
                    description: r.get(2).cloned().flatten(),
                    columns: vec![],
                    constraints: vec![],
                    stats: None,
                })
                .collect();
            let find = |rels: &mut Vec<RelationMeta>, name: &str| rels.iter().position(|r| r.name == name);
            for r in &cols {
                if let Some(ix) = find(&mut relations, &s(r, 0)) {
                    relations[ix].columns.push(ColumnMeta {
                        name: s(r, 1),
                        data_type: s(r, 2),
                        nullable: s(r, 3) != "N",
                        is_primary_key: false,
                        default_value: r.get(4).cloned().flatten().map(|d| d.trim().to_string()),
                        description: r.get(5).cloned().flatten(),
                        foreign_key_to: None,
                        fields: vec![],
                    });
                }
            }
            for r in &cons {
                let Some(ix) = find(&mut relations, &s(r, 0)) else { continue };
                let rel = &mut relations[ix];
                let (name, kind, column) = (s(r, 1), s(r, 2), s(r, 3));
                let kind = match kind.as_str() {
                    "P" => ConstraintKind::Primary,
                    "R" => ConstraintKind::Foreign,
                    _ => ConstraintKind::Unique,
                };
                if let Some(col) = rel.columns.iter_mut().find(|c| c.name == column) {
                    match kind {
                        ConstraintKind::Primary => col.is_primary_key = true,
                        ConstraintKind::Foreign => {
                            col.foreign_key_to = Some(ColumnRef { schema: s(r, 4), table: s(r, 5), column: s(r, 6) })
                        }
                        ConstraintKind::Unique => {}
                    }
                }
                match rel.constraints.iter_mut().find(|c| c.name == name) {
                    Some(c) => c.columns.push(column),
                    None => rel.constraints.push(ConstraintMeta { name, kind, columns: vec![column] }),
                }
            }
            let functions = funcs
                .iter()
                .map(|r| FunctionMeta {
                    name: s(r, 0),
                    signature: String::new(),
                    return_type: None,
                    kind: if s(r, 1) == "PROCEDURE" { FunctionKind::Procedure } else { FunctionKind::Function },
                })
                .collect();
            out.push(SchemaMeta { name: schema, relations, functions });
        }
        Ok(out)
    }

    async fn indexes(&mut self, schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        let rows = self
            .rows(
                "SELECT ai.index_name, ai.uniqueness, \
                   CASE WHEN ac.constraint_type = 'P' THEN 'Y' ELSE 'N' END, aic.column_name \
                 FROM all_indexes ai \
                 JOIN all_ind_columns aic ON aic.index_owner = ai.owner AND aic.index_name = ai.index_name \
                 LEFT JOIN all_constraints ac ON ac.owner = ai.table_owner AND ac.index_name = ai.index_name AND ac.constraint_type = 'P' \
                 WHERE ai.table_owner = :1 AND ai.table_name = :2 \
                 ORDER BY ai.index_name, aic.column_position",
                vec![schema.to_string(), table.to_string()],
            )
            .await?;
        let mut out: Vec<IndexMeta> = Vec::new();
        for r in rows {
            let name = r[0].clone().unwrap_or_default();
            let column = r[3].clone().unwrap_or_default();
            match out.iter_mut().find(|i| i.name == name) {
                Some(i) => i.columns.push(column),
                None => out.push(IndexMeta {
                    name,
                    unique: r[1].as_deref() == Some("UNIQUE"),
                    primary: r[2].as_deref() == Some("Y"),
                    columns: vec![column],
                }),
            }
        }
        Ok(out)
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        let object = match kind {
            DefinitionKind::Table => "TABLE",
            DefinitionKind::View => "VIEW",
            DefinitionKind::Function => "FUNCTION",
            DefinitionKind::Procedure => "PROCEDURE",
        };
        let rows = self
            .rows(
                "SELECT DBMS_METADATA.GET_DDL(:1, :2, :3) FROM DUAL",
                vec![object.to_string(), name.to_string(), schema.to_string()],
            )
            .await?;
        Ok(rows.into_iter().next().and_then(|r| r.into_iter().next().flatten()).map(|d| d.trim().to_string()).unwrap_or_default())
    }

    async fn dump_table(&mut self, schema: &str, table: &RelationMeta) -> Result<TableDump> {
        // The dump turned DBMS_METADATA's foreign keys off for its session.
        let create = self.definition(DefinitionKind::Table, schema, &table.name).await?;
        let rows = self
            .rows(
                "SELECT c.constraint_name, cc.column_name, r.owner, r.table_name, rc.column_name, \
                   CASE c.delete_rule WHEN 'CASCADE' THEN ' ON DELETE CASCADE' WHEN 'SET NULL' THEN ' ON DELETE SET NULL' END \
                 FROM all_constraints c \
                 JOIN all_cons_columns cc ON cc.owner = c.owner AND cc.constraint_name = c.constraint_name \
                 JOIN all_constraints r ON r.owner = c.r_owner AND r.constraint_name = c.r_constraint_name \
                 JOIN all_cons_columns rc ON rc.owner = r.owner AND rc.constraint_name = r.constraint_name AND rc.position = cc.position \
                 WHERE c.owner = :1 AND c.table_name = :2 AND c.constraint_type = 'R' \
                 ORDER BY c.constraint_name, cc.position",
                vec![schema.to_string(), table.name.clone()],
            )
            .await?;
        let rows = rows.into_iter().map(|r| std::array::from_fn(|i| r[i].clone().unwrap_or_default())).collect();
        let indexes = self.indexes(schema, &table.name).await?;
        let mut after = crate::ddl::create_indexes(Dialect::Oracle, schema, table, &indexes);
        let qi = |s: &str| Dialect::Oracle.quote_ident(s);
        let target = format!("{}.{}", qi(schema), qi(&table.name));
        let text = |s: &str| format!("'{}'", s.replace('\'', "''"));
        after.extend(table.description.iter().map(|t| format!("COMMENT ON TABLE {target} IS {}", text(t))));
        after.extend(table.columns.iter().filter_map(|c| Some(format!("COMMENT ON COLUMN {target}.{} IS {}", qi(&c.name), text(c.description.as_deref()?)))));
        Ok(TableDump { create, after, foreign_keys: crate::ddl::foreign_keys(Dialect::Oracle, rows), ..Default::default() })
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        let sql = normalize(sql);
        // The id is generated here, never user input: EXPLAIN PLAN wants a literal.
        // STATEMENT_ID is VARCHAR2(30).
        let id = format!("omni_{}", &uuid::Uuid::new_v4().simple().to_string()[..20]);
        let explain = format!("EXPLAIN PLAN SET STATEMENT_ID = '{id}' FOR {sql}");
        self.with(move |c| {
            c.execute(&explain, &[]).map_err(ora_err)?;
            let cursor = c
                .query("SELECT plan_table_output FROM TABLE(DBMS_XPLAN.DISPLAY('PLAN_TABLE', :1, 'TYPICAL'))", &[&id])
                .map_err(ora_err)?;
            let mut text = String::new();
            for row in cursor {
                let row = row.map_err(ora_err)?;
                text.push_str(&row.get::<Option<String>>(0).map_err(ora_err)?.unwrap_or_default());
                text.push('\n');
            }
            let _ = c.rollback();
            Ok(Plan { format: PlanFormat::Text, text })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_terminators_and_dual() {
        assert_eq!(normalize("select 1;"), "select 1 FROM DUAL");
        assert_eq!(normalize("SELECT name FROM t;"), "SELECT name FROM t");
        assert_eq!(normalize("select from_date from t"), "select from_date from t");
        assert_eq!(normalize("BEGIN null; END;"), "BEGIN null; END;");
        assert_eq!(normalize("update t set a = 1;"), "update t set a = 1");
    }
}
