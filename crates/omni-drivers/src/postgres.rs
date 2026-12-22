//! PostgreSQL through tokio-postgres (binary protocol). TLS follows libpq's
//! sslmode semantics; cancel uses the protocol's CancelRequest.

use std::error::Error as StdError;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use futures::{pin_mut, TryStreamExt};
use omni_core::*;
use postgres_native_tls::MakeTlsConnector;
use tokio_postgres::config::SslMode;
use tokio_postgres::types::{FromSql, Kind as PgKind, Type};

use crate::batch::{BatchWriter, ColSpec, Kind, Val};
use crate::endpoint::parse_host_endpoint;

pub struct PostgresDriver;

fn tls(verify: bool) -> Result<MakeTlsConnector> {
    let connector = native_tls::TlsConnector::builder()
        .danger_accept_invalid_certs(!verify)
        .danger_accept_invalid_hostnames(!verify)
        .build()?;
    Ok(MakeTlsConnector::new(connector))
}

fn build_config(p: &ConnectParams) -> Result<(tokio_postgres::Config, bool)> {
    let c = &p.config;
    let endpoint = c.endpoint.trim();
    let mut cfg: tokio_postgres::Config = if endpoint.starts_with("postgres://")
        || endpoint.starts_with("postgresql://")
        || endpoint.contains('=')
    {
        endpoint.parse().context("invalid PostgreSQL connection string")?
    } else {
        let e = parse_host_endpoint(endpoint);
        let mut cfg = tokio_postgres::Config::new();
        cfg.host(&e.host).port(e.port.unwrap_or(5432)).dbname(e.database.as_deref().unwrap_or("postgres"));
        cfg
    };
    if !c.user.is_empty() {
        cfg.user(&c.user);
    }
    if let Some(pw) = p.password.as_deref().filter(|p| !p.is_empty()) {
        cfg.password(pw);
    }
    cfg.application_name("omni-sql");
    cfg.connect_timeout(std::time::Duration::from_secs(15));
    let mode = c
        .option_str("sslmode")
        .map(str::to_string)
        .or_else(|| c.option_bool("ssl").map(|b| if b { "require".into() } else { "disable".into() }))
        .unwrap_or_else(|| "prefer".into());
    let verify = matches!(mode.as_str(), "verify-ca" | "verify-full");
    cfg.ssl_mode(match mode.as_str() {
        "disable" => SslMode::Disable,
        "require" | "verify-ca" | "verify-full" => SslMode::Require,
        _ => SslMode::Prefer,
    });
    Ok((cfg, verify))
}

#[async_trait]
impl Driver for PostgresDriver {
    async fn connect(&self, p: &ConnectParams) -> Result<Box<dyn Connection>> {
        let (cfg, verify) = build_config(p)?;
        let connector = tls(verify)?;
        let (client, conn) = cfg.connect(connector.clone()).await.map_err(describe)?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        // Show timestamps in the user's time zone, as psql would.
        let _ = client.batch_execute("SET DateStyle = 'ISO'").await;
        Ok(Box::new(PgConnection { client, connector }))
    }
}

/// tokio-postgres hides the server message behind "db error"; surface it.
fn describe(e: tokio_postgres::Error) -> anyhow::Error {
    if let Some(db) = e.as_db_error() {
        let mut msg = format!("{}: {}", db.severity(), db.message());
        if let Some(detail) = db.detail() {
            msg.push_str(&format!("\nDETAIL: {detail}"));
        }
        if let Some(hint) = db.hint() {
            msg.push_str(&format!("\nHINT: {hint}"));
        }
        if let Some(tokio_postgres::error::ErrorPosition::Original(pos)) = db.position() {
            msg.push_str(&format!("\nPOSITION: {pos}"));
        }
        return anyhow::anyhow!("{msg} (SQLSTATE {})", db.code().code());
    }
    let mut msg = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        msg.push_str(&format!(": {s}"));
        src = s.source();
    }
    anyhow::anyhow!(msg)
}

pub struct PgConnection {
    client: tokio_postgres::Client,
    connector: MakeTlsConnector,
}

// ───────── value decoding

/// Accepts every type and turns it into a displayable/storable value.
struct AnyVal(Val);

/// A `json` value as the server wrote it.
struct JsonText(String);

impl<'a> FromSql<'a> for JsonText {
    fn from_sql(_: &Type, raw: &'a [u8]) -> std::result::Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(std::str::from_utf8(raw)?.to_string()))
    }
    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::JSON | Type::TEXT)
    }
}

impl<'a> FromSql<'a> for AnyVal {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> std::result::Result<Self, Box<dyn StdError + Sync + Send>> {
        use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
        let v = match *ty {
            Type::BOOL => Val::Bool(bool::from_sql(ty, raw)?),
            Type::INT2 => Val::Int(i16::from_sql(ty, raw)? as i64),
            Type::INT4 => Val::Int(i32::from_sql(ty, raw)? as i64),
            Type::INT8 => Val::Int(i64::from_sql(ty, raw)?),
            Type::OID => Val::Int(u32::from_sql(ty, raw)? as i64),
            Type::FLOAT4 => Val::Float(f32::from_sql(ty, raw)? as f64),
            Type::FLOAT8 => Val::Float(f64::from_sql(ty, raw)?),
            Type::NUMERIC => Val::Text(numeric_to_string(raw)?),
            Type::BYTEA => Val::Bytes(raw.to_vec()),
            Type::TIMESTAMP => Val::Text(NaiveDateTime::from_sql(ty, raw)?.format("%Y-%m-%d %H:%M:%S%.f").to_string()),
            Type::TIMESTAMPTZ => {
                let t = DateTime::<Utc>::from_sql(ty, raw)?.with_timezone(&chrono::Local);
                Val::Text(t.format("%Y-%m-%d %H:%M:%S%.f%:z").to_string())
            }
            Type::DATE => Val::Text(NaiveDate::from_sql(ty, raw)?.to_string()),
            Type::TIME => Val::Text(NaiveTime::from_sql(ty, raw)?.to_string()),
            Type::UUID => Val::Text(uuid::Uuid::from_sql(ty, raw)?.to_string()),
            Type::JSON | Type::JSONB => Val::Text(serde_json::Value::from_sql(ty, raw)?.to_string()),
            Type::INTERVAL => Val::Text(interval_to_string(raw)?),
            _ => match ty.kind() {
                PgKind::Array(_) => {
                    let items = Vec::<Option<AnyVal>>::from_sql(ty, raw)?;
                    let parts: Vec<String> = items
                        .into_iter()
                        .map(|i| match i {
                            None => "NULL".to_string(),
                            Some(AnyVal(Val::Text(s))) if s.contains([',', ' ', '"', '{', '}']) => {
                                format!("\"{}\"", s.replace('"', "\\\""))
                            }
                            Some(AnyVal(v)) => omni_core::CellValue::from(v).to_display(),
                        })
                        .collect();
                    Val::Text(format!("{{{}}}", parts.join(",")))
                }
                // Text-like and enum/domain types are sent as UTF-8.
                _ => match std::str::from_utf8(raw) {
                    Ok(s) => Val::Text(s.to_string()),
                    Err(_) => Val::Bytes(raw.to_vec()),
                },
            },
        };
        Ok(AnyVal(v))
    }

    fn from_sql_null(_: &Type) -> std::result::Result<Self, Box<dyn StdError + Sync + Send>> {
        Ok(AnyVal(Val::Null))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

impl From<Val> for omni_core::CellValue {
    fn from(v: Val) -> Self {
        match v {
            Val::Null => CellValue::Null,
            Val::Bool(b) => CellValue::Bool(b),
            Val::Int(i) => CellValue::Int(i),
            Val::Float(f) => CellValue::Float(f),
            Val::Text(s) => CellValue::Text(s),
            Val::Bytes(b) => CellValue::Bytes(b),
        }
    }
}

type BoxErr = Box<dyn StdError + Sync + Send>;

fn be_i16(b: &[u8], at: usize) -> std::result::Result<i16, BoxErr> {
    Ok(i16::from_be_bytes(b.get(at..at + 2).ok_or("short numeric")?.try_into()?))
}

/// Exact text of a binary NUMERIC (base-10000 digits), any precision.
fn numeric_to_string(raw: &[u8]) -> std::result::Result<String, BoxErr> {
    let ndigits = be_i16(raw, 0)? as usize;
    let weight = be_i16(raw, 2)? as i32;
    let sign = be_i16(raw, 4)? as u16;
    let dscale = be_i16(raw, 6)? as usize;
    match sign {
        0xC000 => return Ok("NaN".into()),
        0xD000 => return Ok("Infinity".into()),
        0xF000 => return Ok("-Infinity".into()),
        _ => {}
    }
    let digits: Vec<i16> = (0..ndigits).map(|i| be_i16(raw, 8 + i * 2)).collect::<std::result::Result<_, _>>()?;
    let mut int_part = String::new();
    for i in 0..=weight.max(-1) {
        let d = digits.get(i as usize).copied().unwrap_or(0);
        if int_part.is_empty() {
            if d != 0 || i == weight {
                int_part = d.to_string();
            }
        } else {
            int_part.push_str(&format!("{d:04}"));
        }
    }
    if int_part.is_empty() {
        int_part.push('0');
    }
    let mut frac = String::new();
    let mut i = weight + 1;
    while frac.len() < dscale {
        let d = if i < 0 { 0 } else { digits.get(i as usize).copied().unwrap_or(0) };
        frac.push_str(&format!("{d:04}"));
        i += 1;
    }
    frac.truncate(dscale);
    let neg = if sign == 0x4000 { "-" } else { "" };
    Ok(if dscale > 0 { format!("{neg}{int_part}.{frac}") } else { format!("{neg}{int_part}") })
}

fn interval_to_string(raw: &[u8]) -> std::result::Result<String, BoxErr> {
    if raw.len() != 16 {
        return Err("bad interval".into());
    }
    let micros = i64::from_be_bytes(raw[0..8].try_into()?);
    let days = i32::from_be_bytes(raw[8..12].try_into()?);
    let months = i32::from_be_bytes(raw[12..16].try_into()?);
    let mut parts = Vec::new();
    let (y, m) = (months / 12, months % 12);
    if y != 0 {
        parts.push(format!("{y} year{}", if y.abs() == 1 { "" } else { "s" }));
    }
    if m != 0 {
        parts.push(format!("{m} mon{}", if m.abs() == 1 { "" } else { "s" }));
    }
    if days != 0 {
        parts.push(format!("{days} day{}", if days.abs() == 1 { "" } else { "s" }));
    }
    if micros != 0 || parts.is_empty() {
        let sign = if micros < 0 { "-" } else { "" };
        let us = micros.unsigned_abs();
        let (h, rem) = (us / 3_600_000_000, us % 3_600_000_000);
        let (mi, rem) = (rem / 60_000_000, rem % 60_000_000);
        let (s, frac) = (rem / 1_000_000, rem % 1_000_000);
        let mut t = format!("{sign}{h:02}:{mi:02}:{s:02}");
        if frac != 0 {
            t.push_str(format!(".{frac:06}").trim_end_matches('0'));
        }
        parts.push(t);
    }
    Ok(parts.join(" "))
}

fn kind_of(ty: &Type) -> Kind {
    match *ty {
        Type::BOOL => Kind::Bool,
        Type::INT2 | Type::INT4 | Type::INT8 | Type::OID => Kind::Int,
        Type::FLOAT4 | Type::FLOAT8 => Kind::Float,
        Type::BYTEA => Kind::Bytes,
        _ => Kind::Text,
    }
}

fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[async_trait]
impl Connection for PgConnection {
    async fn ping(&mut self) -> Result<()> {
        self.client.simple_query("SELECT 1").await.map_err(describe)?;
        Ok(())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        let token = self.client.cancel_token();
        let connector = self.connector.clone();
        let local = CancellationToken::new();
        let watcher = {
            let (cancel, local) = (cancel.clone(), local.clone());
            tokio::spawn(async move {
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = local.cancelled() => {}
                }
                let _ = token.cancel_query(connector).await;
            })
        };
        let result = self.run(sql, out, &local).await;
        // `local` also fires when the budget is full, so the server stops
        // sending rows we will not read.
        if !local.is_cancelled() {
            watcher.abort();
        }
        match result {
            Err(_) if cancel.is_cancelled() => anyhow::bail!("query cancelled"),
            Err(_) if local.is_cancelled() => Ok(()),
            r => r,
        }
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let rows = self
            .client
            .query(
                "SELECT nspname FROM pg_namespace
                 WHERE nspname NOT IN ('pg_catalog','information_schema','pg_toast') AND nspname NOT LIKE 'pg_temp_%'
                   AND nspname NOT LIKE 'pg_toast_temp_%' ORDER BY nspname",
                &[],
            )
            .await
            .map_err(describe)?;
        Ok(rows.iter().map(|r| r.get(0)).collect())
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let schemas = if schemas.is_empty() { self.list_schemas().await? } else { schemas.to_vec() };
        let cols = self
            .client
            .query(
                "SELECT n.nspname, c.relname, c.relkind::text, obj_description(c.oid, 'pg_class'),
                        a.attname, format_type(a.atttypid, a.atttypmod), NOT a.attnotnull,
                        pg_get_expr(d.adbin, d.adrelid), col_description(c.oid, a.attnum)
                 FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                 LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum
                 WHERE n.nspname = ANY($1) AND c.relkind IN ('r','v','m','p','f')
                 ORDER BY n.nspname, c.relname, a.attnum",
                &[&schemas],
            )
            .await
            .map_err(describe)?;
        let cons = self
            .client
            .query(
                "SELECT n.nspname, t.relname, con.conname, con.contype::text,
                        ARRAY(SELECT a.attname FROM unnest(con.conkey) WITH ORDINALITY k(n, i)
                              JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.n ORDER BY k.i)::text[],
                        fn.nspname, ft.relname,
                        ARRAY(SELECT a.attname FROM unnest(con.confkey) WITH ORDINALITY k(n, i)
                              JOIN pg_attribute a ON a.attrelid = con.confrelid AND a.attnum = k.n ORDER BY k.i)::text[]
                 FROM pg_constraint con
                 JOIN pg_class t ON t.oid = con.conrelid
                 JOIN pg_namespace n ON n.oid = t.relnamespace
                 LEFT JOIN pg_class ft ON ft.oid = con.confrelid
                 LEFT JOIN pg_namespace fn ON fn.oid = ft.relnamespace
                 WHERE n.nspname = ANY($1) AND con.contype IN ('p','f','u')",
                &[&schemas],
            )
            .await
            .map_err(describe)?;
        let funcs = self
            .client
            .query(
                "SELECT n.nspname, p.proname, pg_get_function_identity_arguments(p.oid),
                        pg_get_function_result(p.oid), p.prokind::text
                 FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                 WHERE n.nspname = ANY($1) ORDER BY n.nspname, p.proname",
                &[&schemas],
            )
            .await
            .map_err(describe)?;

        let mut out: Vec<SchemaMeta> =
            schemas.iter().map(|s| SchemaMeta { name: s.clone(), relations: vec![], functions: vec![] }).collect();
        let idx = |out: &Vec<SchemaMeta>, s: &str| out.iter().position(|x| x.name == s);
        for r in &cols {
            let (schema, rel, kind, rdesc): (String, String, String, Option<String>) = (r.get(0), r.get(1), r.get(2), r.get(3));
            let Some(si) = idx(&out, &schema) else { continue };
            let rels = &mut out[si].relations;
            if rels.last().is_none_or(|l| l.name != rel) {
                rels.push(RelationMeta {
                    name: rel.clone(),
                    kind: if kind == "v" || kind == "m" { RelationKind::View } else { RelationKind::Table },
                    description: rdesc,
                    columns: vec![],
                    constraints: vec![],
                });
            }
            if let Some(name) = r.get::<_, Option<String>>(4) {
                rels.last_mut().unwrap().columns.push(ColumnMeta {
                    name,
                    data_type: r.get(5),
                    nullable: r.get(6),
                    is_primary_key: false,
                    default_value: r.get(7),
                    description: r.get(8),
                    foreign_key_to: None,
                    fields: vec![],
                });
            }
        }
        for r in &cons {
            let (schema, rel, name, ty): (String, String, String, String) = (r.get(0), r.get(1), r.get(2), r.get(3));
            let columns: Vec<String> = r.get(4);
            let Some(si) = idx(&out, &schema) else { continue };
            let Some(relation) = out[si].relations.iter_mut().find(|x| x.name == rel) else { continue };
            let kind = match ty.as_str() {
                "p" => ConstraintKind::Primary,
                "f" => ConstraintKind::Foreign,
                _ => ConstraintKind::Unique,
            };
            if kind == ConstraintKind::Primary {
                for c in relation.columns.iter_mut().filter(|c| columns.contains(&c.name)) {
                    c.is_primary_key = true;
                }
            }
            if kind == ConstraintKind::Foreign && columns.len() == 1 {
                let (fs, ft, fc): (Option<String>, Option<String>, Vec<String>) = (r.get(5), r.get(6), r.get(7));
                if let (Some(fs), Some(ft), Some(fc)) = (fs, ft, fc.into_iter().next())
                    && let Some(c) = relation.columns.iter_mut().find(|c| c.name == columns[0]) {
                        c.foreign_key_to = Some(ColumnRef { schema: fs, table: ft, column: fc });
                    }
            }
            relation.constraints.push(ConstraintMeta { name, kind, columns });
        }
        for r in &funcs {
            let schema: String = r.get(0);
            let Some(si) = idx(&out, &schema) else { continue };
            let kind: String = r.get(4);
            out[si].functions.push(FunctionMeta {
                name: r.get(1),
                signature: r.get(2),
                return_type: r.get(3),
                kind: if kind == "p" { FunctionKind::Procedure } else { FunctionKind::Function },
            });
        }
        Ok(out)
    }

    async fn indexes(&mut self, schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        let rows = self
            .client
            .query(
                "SELECT i.relname, ix.indisunique, ix.indisprimary,
                        ARRAY(SELECT pg_get_indexdef(ix.indexrelid, k + 1, true) FROM generate_subscripts(ix.indkey, 1) k ORDER BY k)::text[]
                 FROM pg_index ix
                 JOIN pg_class t ON t.oid = ix.indrelid
                 JOIN pg_class i ON i.oid = ix.indexrelid
                 JOIN pg_namespace n ON n.oid = t.relnamespace
                 WHERE n.nspname = $1 AND t.relname = $2 ORDER BY i.relname",
                &[&schema, &table],
            )
            .await
            .map_err(describe)?;
        Ok(rows
            .iter()
            .map(|r| IndexMeta { name: r.get(0), unique: r.get(1), primary: r.get(2), columns: r.get(3) })
            .collect())
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        let target = format!("{}.{}", Dialect::Postgres.quote_ident(schema), Dialect::Postgres.quote_ident(name));
        match kind {
            DefinitionKind::View => {
                let row = self
                    .client
                    .query_one(&format!("SELECT pg_get_viewdef({}::regclass, true)", q(&target)), &[])
                    .await
                    .map_err(describe)?;
                Ok(format!("CREATE OR REPLACE VIEW {target} AS\n{}", row.get::<_, String>(0)))
            }
            DefinitionKind::Function | DefinitionKind::Procedure => {
                let rows = self
                    .client
                    .query(
                        "SELECT pg_get_functiondef(p.oid) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                         WHERE n.nspname = $1 AND p.proname = $2",
                        &[&schema, &name],
                    )
                    .await
                    .map_err(describe)?;
                Ok(rows.iter().map(|r| format!("{};", r.get::<_, String>(0).trim_end())).collect::<Vec<_>>().join("\n\n"))
            }
            DefinitionKind::Table => {
                let meta = self.introspect(&[schema.to_string()]).await?;
                let rel = meta
                    .into_iter()
                    .flat_map(|s| s.relations)
                    .find(|r| r.name == name)
                    .with_context(|| format!("table {target} not found"))?;
                Ok(crate::ddl::create_table(Dialect::Postgres, schema, &rel))
            }
        }
    }

    async fn dump_table(&mut self, schema: &str, table: &RelationMeta) -> Result<TableDump> {
        let qi = |s: &str| Dialect::Postgres.quote_ident(s);
        let target = format!("{}.{}", qi(schema), qi(&table.name));
        let oid = format!("{}::regclass", q(&target));
        let mut dump = TableDump { create: crate::ddl::create_table_alone(Dialect::Postgres, schema, table), ..Default::default() };
        // Foreign keys, checks and exclusions as the server writes them.
        let constraints = self
            .client
            .query(
                &format!("SELECT conname::text, contype::text, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = {oid} AND contype IN ('f', 'c', 'x') ORDER BY contype, conname"),
                &[],
            )
            .await
            .map_err(describe)?;
        for r in &constraints {
            let (name, kind, definition): (String, String, String) = (r.get(0), r.get(1), r.get(2));
            if kind == "f" {
                dump.foreign_keys.push((name, definition));
            } else {
                dump.after.push(format!("ALTER TABLE {target} ADD CONSTRAINT {} {definition}", qi(&name)));
            }
        }
        let indexes = self
            .client
            .query(
                &format!("SELECT pg_get_indexdef(i.indexrelid) FROM pg_index i WHERE i.indrelid = {oid} AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = i.indexrelid AND c.contype IN ('p', 'u', 'x')) ORDER BY 1"),
                &[],
            )
            .await
            .map_err(describe)?;
        dump.after.extend(indexes.iter().map(|r| r.get::<_, String>(0)));
        if let Some(text) = &table.description {
            dump.after.push(format!("COMMENT ON TABLE {target} IS {}", q(text)));
        }
        for c in &table.columns {
            if let Some(text) = &c.description {
                dump.after.push(format!("COMMENT ON COLUMN {target}.{} IS {}", qi(&c.name), q(text)));
            }
        }
        // Sequences of serial and identity columns. Servers before 10 cannot
        // answer this; their dump has the tables without them.
        let sequences = self
            .client
            .query(
                &format!(
                    "SELECT a.attname::text, quote_ident(n.nspname) || '.' || quote_ident(s.relname), d.deptype::text, a.attidentity::text, pg_sequence_last_value(s.oid)
                     FROM pg_depend d
                     JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S'
                     JOIN pg_namespace n ON n.oid = s.relnamespace
                     JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
                     WHERE d.refobjid = {oid} AND d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass AND d.deptype IN ('a', 'i')
                     ORDER BY 1"
                ),
                &[],
            )
            .await
            .unwrap_or_default();
        for r in &sequences {
            let (column, sequence, kind, identity, last): (String, String, String, String, Option<i64>) = (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4));
            let place = if kind == "i" {
                let when = if identity == "a" { "ALWAYS" } else { "BY DEFAULT" };
                dump.after.push(format!("ALTER TABLE {target} ALTER COLUMN {} ADD GENERATED {when} AS IDENTITY", qi(&column)));
                format!("pg_get_serial_sequence({}, {})", q(&target), q(&column))
            } else {
                dump.before.push(format!("CREATE SEQUENCE IF NOT EXISTS {sequence}"));
                dump.after.push(format!("ALTER SEQUENCE {sequence} OWNED BY {target}.{}", qi(&column)));
                q(&sequence)
            };
            if let Some(last) = last {
                dump.after_rows.push(format!("SELECT pg_catalog.setval({place}, {last})"));
            }
        }
        Ok(dump)
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        // Prepared, never a simple query: the server refuses a second
        // statement, which a simple query would run.
        let rows = self.client.query(&format!("EXPLAIN (FORMAT JSON) {sql}"), &[]).await.map_err(describe)?;
        let text = rows.iter().map(|r| r.get::<_, JsonText>(0).0).collect::<Vec<_>>().join("\n");
        Ok(Plan { format: PlanFormat::Json, text })
    }
}

impl PgConnection {
    async fn run(&mut self, sql: &str, out: &ResultSet, stop: &CancellationToken) -> Result<()> {
        let stmt = match self.client.prepare(sql).await {
            Ok(s) => s,
            // Multi-statement scripts and some utility commands cannot be
            // prepared; run them with the simple protocol.
            Err(e) if e.as_db_error().is_some_and(|d| d.code().code() == "42601") || sql.contains(';') => {
                return self.run_simple(sql, out).await;
            }
            Err(e) => return Err(describe(e)),
        };
        if stmt.columns().is_empty() {
            let n = self.client.execute(&stmt, &[]).await.map_err(describe)?;
            out.set_rows_affected(n);
            return Ok(());
        }
        let specs: Vec<ColSpec> = stmt
            .columns()
            .iter()
            .map(|c| ColSpec { name: c.name().to_string(), db_type: c.type_().name().to_string(), kind: kind_of(c.type_()) })
            .collect();
        let n = specs.len();
        let mut w = BatchWriter::new(out, &specs);
        let stream = self.client.query_raw(&stmt, std::iter::empty::<i32>()).await.map_err(describe)?;
        pin_mut!(stream);
        while let Some(row) = stream.try_next().await.map_err(describe)? {
            let vals: Vec<Val> = (0..n).map(|i| row.try_get::<_, AnyVal>(i).map(|v| v.0).unwrap_or(Val::Null)).collect();
            if !w.push_row(vals) {
                stop.cancel();
                break;
            }
        }
        Ok(())
    }

    async fn run_simple(&mut self, sql: &str, out: &ResultSet) -> Result<()> {
        let msgs = self.client.simple_query(sql).await.map_err(describe)?;
        let mut affected = 0u64;
        let mut writer: Option<BatchWriter> = None;
        for m in msgs {
            match m {
                tokio_postgres::SimpleQueryMessage::RowDescription(cols) if writer.is_none() => {
                    let specs: Vec<ColSpec> = cols
                        .iter()
                        .map(|c| ColSpec { name: c.name().to_string(), db_type: "text".into(), kind: Kind::Text })
                        .collect();
                    writer = Some(BatchWriter::new(out, &specs));
                }
                tokio_postgres::SimpleQueryMessage::Row(r) => {
                    if let Some(w) = writer.as_mut() {
                        let vals = (0..r.len()).map(|i| r.get(i).map_or(Val::Null, |s| Val::Text(s.to_string())));
                        w.push_row(vals);
                    }
                }
                tokio_postgres::SimpleQueryMessage::CommandComplete(n) => affected += n,
                _ => {}
            }
        }
        if writer.is_none() {
            out.set_rows_affected(affected);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numeric(ndigits: i16, weight: i16, sign: u16, dscale: i16, digits: &[i16]) -> Vec<u8> {
        let mut v = Vec::new();
        for x in [ndigits, weight, sign as i16, dscale] {
            v.extend_from_slice(&x.to_be_bytes());
        }
        for d in digits {
            v.extend_from_slice(&d.to_be_bytes());
        }
        v
    }

    #[test]
    fn decodes_numeric_exactly() {
        // 12345678901234567890123456789.0123 (beyond rust_decimal's range)
        let raw = numeric(9, 7, 0, 4, &[1, 2345, 6789, 123, 4567, 8901, 2345, 6789, 123]);
        assert_eq!(numeric_to_string(&raw).unwrap(), "12345678901234567890123456789.0123");
        assert_eq!(numeric_to_string(&numeric(1, -1, 0x4000, 3, &[500])).unwrap(), "-0.050");
        assert_eq!(numeric_to_string(&numeric(0, 0, 0, 0, &[])).unwrap(), "0");
        assert_eq!(numeric_to_string(&numeric(1, 1, 0, 0, &[7])).unwrap(), "70000");
    }

    #[test]
    fn formats_intervals() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&(3_723_500_000i64).to_be_bytes());
        raw.extend_from_slice(&2i32.to_be_bytes());
        raw.extend_from_slice(&14i32.to_be_bytes());
        assert_eq!(interval_to_string(&raw).unwrap(), "1 year 2 mons 2 days 01:02:03.5");
    }
}
