//! SQL Server through Microsoft's mssql-rs / mssql-tds. Rows are read
//! straight off the TDS stream; cancel sends ATTENTION.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use mssql_rs::row::RowSchema;
use mssql_rs::{AuthMethod, Client, ColumnType, ColumnValues, Config, EncryptionLevel, Row};
use mssql_tds::connection::tds_client::{ExecuteOptions, ResultSet as _, StatementResult};
use mssql_tds::core::CancelHandle;
use omni_core::*;

use crate::batch::{BatchWriter, ColSpec, Kind, Val};
use crate::endpoint::parse_host_endpoint;

pub struct MssqlDriver;

fn config(p: &ConnectParams) -> Config {
    let c = &p.config;
    let e = parse_host_endpoint(&c.endpoint);
    let mut cfg = Config::new();
    // host\instance
    let (host, instance) = match e.host.split_once('\\') {
        Some((h, i)) => (h.to_string(), Some(i.to_string())),
        None => (e.host.clone(), None),
    };
    cfg.host(host).application_name("omni-sql");
    if let Some(i) = instance {
        cfg.instance_name(i);
    }
    if let Some(port) = e.port {
        cfg.port(port);
    } else if cfg.get_addr().is_empty() {
        cfg.port(1433);
    }
    if let Some(db) = e.database {
        cfg.database(db);
    }
    if c.option_bool("integratedSecurity").unwrap_or(false) || c.user.is_empty() && p.password.is_none() {
        cfg.authentication(AuthMethod::integrated());
    } else {
        cfg.authentication(AuthMethod::sql_server(c.user.clone(), p.password.clone().unwrap_or_default()));
    }
    cfg.encryption(if c.option_bool("encrypt").unwrap_or(true) { EncryptionLevel::Required } else { EncryptionLevel::Off });
    if c.option_bool("trustServerCertificate").unwrap_or(false) {
        cfg.trust_cert();
    }
    if let Some(name) = c.option_str("serverName").map(str::trim).filter(|s| !s.is_empty()) {
        cfg.host_name_in_certificate(name);
    }
    cfg
}

/// The last ones are Windows' own names (SChannel).
static CERTIFICATE_ERROR: &[&str] =
    &["certificate", "self signed", "self-signed", "unable to verify", "UnknownIssuer", "SEC_E_UNTRUSTED_ROOT", "SEC_E_WRONG_PRINCIPAL", "SEC_E_CERT_"];

#[async_trait]
impl Driver for MssqlDriver {
    async fn connect(&self, p: &ConnectParams) -> Result<Box<dyn Connection>> {
        let client = Client::connect(&config(p)).await.map_err(|e| {
            let msg = e.to_string();
            let trusts = p.config.option_bool("trustServerCertificate").unwrap_or(false);
            if !trusts && CERTIFICATE_ERROR.iter().any(|w| msg.to_lowercase().contains(&w.to_lowercase())) {
                anyhow::anyhow!(
                    "{msg} — the server certificate could not be validated; enable \"Trust server certificate\" in the connection settings if you trust this server."
                )
            } else {
                anyhow::anyhow!(msg)
            }
        })?;
        Ok(Box::new(MssqlConnection { client }))
    }
}

pub struct MssqlConnection {
    client: Client,
}

fn kind_of(t: ColumnType) -> Kind {
    use ColumnType::*;
    match t {
        Bit => Kind::Bool,
        Int1 | Int2 | Int4 | Int8 => Kind::Int,
        Float4 | Float8 => Kind::Float,
        Binary | VarBinary | Image | BigVarBin | Geography | Geometry | Udt => Kind::Bytes,
        _ => Kind::Text,
    }
}

fn type_name(t: ColumnType) -> String {
    use ColumnType::*;
    match t {
        Int1 => "tinyint",
        Int2 => "smallint",
        Int4 => "int",
        Int8 => "bigint",
        Float4 => "real",
        Float8 => "float",
        Bit => "bit",
        Decimaln => "decimal",
        Numericn => "numeric",
        Money => "money",
        Money4 => "smallmoney",
        Datetime => "datetime",
        Datetime2 => "datetime2",
        Datetime4 => "smalldatetime",
        DatetimeOffset => "datetimeoffset",
        Date => "date",
        Time => "time",
        Guid => "uniqueidentifier",
        NVarchar => "nvarchar",
        Varchar => "varchar",
        NChar => "nchar",
        Char => "char",
        NText => "ntext",
        Text => "text",
        Binary => "binary",
        VarBinary | BigVarBin => "varbinary",
        Image => "image",
        Xml => "xml",
        Json => "json",
        Vector => "vector",
        Geography => "geography",
        Geometry => "geometry",
        _ => "sql_variant",
    }
    .to_string()
}

fn money(v: i64) -> String {
    let sign = if v < 0 { "-" } else { "" };
    let a = v.unsigned_abs();
    format!("{sign}{}.{:04}", a / 10_000, a % 10_000)
}

fn val(row: &Row, i: usize) -> Val {
    let Some(raw) = row.raw_value(i) else { return Val::Null };
    match raw {
        ColumnValues::Null => Val::Null,
        ColumnValues::TinyInt(v) => Val::Int(*v as i64),
        ColumnValues::SmallInt(v) => Val::Int(*v as i64),
        ColumnValues::Int(v) => Val::Int(*v as i64),
        ColumnValues::BigInt(v) => Val::Int(*v),
        ColumnValues::Real(v) => Val::Float(*v as f64),
        ColumnValues::Float(v) => Val::Float(*v),
        ColumnValues::Bit(b) => Val::Bool(*b),
        ColumnValues::Decimal(d) | ColumnValues::Numeric(d) => Val::Text(d.to_string()),
        ColumnValues::Money(m) => Val::Text(money(((m.msb_part as i64) << 32) | (m.lsb_part as u32 as i64))),
        ColumnValues::SmallMoney(m) => Val::Text(money(m.int_val as i64)),
        ColumnValues::Bytes(b) => Val::Bytes(b.clone()),
        ColumnValues::Uuid(u) => Val::Text(u.to_string().to_uppercase()),
        ColumnValues::Date(_) => row.get::<chrono::NaiveDate, _>(i).map_or(Val::Null, |d| Val::Text(d.to_string())),
        ColumnValues::Time(_) => row.get::<chrono::NaiveTime, _>(i).map_or(Val::Null, |t| Val::Text(t.to_string())),
        ColumnValues::DateTime(_) | ColumnValues::SmallDateTime(_) | ColumnValues::DateTime2(_) => row
            .get::<chrono::NaiveDateTime, _>(i)
            .map_or(Val::Null, |t| Val::Text(t.format("%Y-%m-%d %H:%M:%S%.f").to_string())),
        ColumnValues::DateTimeOffset(_) => row
            .get::<chrono::DateTime<chrono::FixedOffset>, _>(i)
            .map_or(Val::Null, |t| Val::Text(t.format("%Y-%m-%d %H:%M:%S%.f %:z").to_string())),
        other => row
            .get::<String, _>(i)
            .map(Val::Text)
            .unwrap_or_else(|| Val::Text(format!("{other:?}"))),
    }
}

impl MssqlConnection {
    async fn rows(&mut self, sql: &str) -> Result<Vec<Row>> {
        Ok(self.client.simple_query(sql).await?.into_first_result())
    }

    fn s(row: &Row, i: usize) -> String {
        row.get::<String, _>(i).unwrap_or_default()
    }

    fn os(row: &Row, i: usize) -> Option<String> {
        row.get::<String, _>(i)
    }
}

fn find<'a>(out: &'a mut [SchemaMeta], schema: &str, table: &str) -> Option<&'a mut RelationMeta> {
    out.iter_mut().find(|x| x.name == schema)?.relations.iter_mut().find(|r| r.name == table)
}

fn lit(s: &str) -> String {
    format!("N'{}'", s.replace('\'', "''"))
}

#[async_trait]
impl Connection for MssqlConnection {
    async fn ping(&mut self) -> Result<()> {
        self.client.ping().await?;
        Ok(())
    }

    async fn execute(&mut self, sql: &str, out: &ResultSet, cancel: &CancellationToken) -> Result<()> {
        let token = cancel.child_token();
        let handle = CancelHandle::from(token.clone());
        let tds = self.client.inner_mut();
        let _ = tds.close_query().await;
        let opts = ExecuteOptions { cancel: Some(&handle), ..ExecuteOptions::new() };
        let mut text = sql.to_string();
        // The editor sends a statement without its `;`, and MERGE needs one.
        if matches!(crate::clickhouse::first_word(sql).as_str(), "MERGE" | "WITH") {
            text.push_str("\n;");
        }
        let first = tds.execute(text, opts).await;
        let mut writer: Option<BatchWriter> = None;
        let mut affected: Option<u64> = None;
        let mut stopped = false;
        let run: Result<()> = async {
            let mut step = first?;
            loop {
                match step {
                    StatementResult::End => break,
                    StatementResult::NoRows { rows_affected } => {
                        if let Some(n) = rows_affected {
                            affected = Some(affected.unwrap_or(0) + n);
                        }
                    }
                    StatementResult::Rows if writer.is_none() => {
                        let meta = tds.get_metadata().clone();
                        let schema = RowSchema::from_metadata(&meta);
                        let specs: Vec<ColSpec> = meta
                            .iter()
                            .map(|m| {
                                let c = mssql_rs::Column::from_tds(m);
                                ColSpec { name: c.name().to_string(), db_type: type_name(c.column_type()), kind: kind_of(c.column_type()) }
                            })
                            .collect();
                        let n = specs.len();
                        let mut w = BatchWriter::new(out, &specs);
                        while let Some(values) = tds.next_row().await? {
                            let row = Row::from_schema(Arc::clone(&schema), values);
                            if !w.push_row((0..n).map(|i| val(&row, i))) {
                                stopped = true;
                                token.cancel();
                                break;
                            }
                        }
                        writer = Some(w);
                        if stopped {
                            break;
                        }
                    }
                    // Later result sets of a batch are read and discarded;
                    // the grid shows the first one.
                    StatementResult::Rows => {}
                }
                step = tds.advance().await?;
            }
            Ok(())
        }
        .await;
        for m in tds.take_info_messages() {
            out.add_message(m.message);
        }
        if run.is_err() || stopped {
            let _ = tds.close_query().await;
        }
        match run {
            Err(_) if cancel.is_cancelled() => anyhow::bail!("query cancelled"),
            Err(e) => Err(e),
            Ok(()) => {
                if writer.is_none() {
                    out.set_rows_affected(affected.unwrap_or(0));
                }
                Ok(())
            }
        }
    }

    async fn list_schemas(&mut self) -> Result<Vec<String>> {
        let rows = self
            .rows(
                "SELECT s.name FROM sys.schemas s WHERE s.name NOT IN ('sys','INFORMATION_SCHEMA','guest')
                   AND s.name NOT LIKE 'db[_]%' ORDER BY s.name",
            )
            .await?;
        Ok(rows.iter().map(|r| Self::s(r, 0)).collect())
    }

    async fn introspect(&mut self, schemas: &[String]) -> Result<Vec<SchemaMeta>> {
        let schemas = if schemas.is_empty() { self.list_schemas().await? } else { schemas.to_vec() };
        if schemas.is_empty() {
            return Ok(vec![]);
        }
        let list = schemas.iter().map(|s| lit(s)).collect::<Vec<_>>().join(",");
        let cols = self
            .rows(&format!(
                "SELECT s.name, o.name, o.type, CAST(ep.value AS nvarchar(4000)),
                        c.name,
                        CASE WHEN t.name IN ('varchar','char','varbinary','binary') THEN t.name + '(' + IIF(c.max_length = -1, 'max', CAST(c.max_length AS varchar(10))) + ')'
                             WHEN t.name IN ('nvarchar','nchar') THEN t.name + '(' + IIF(c.max_length = -1, 'max', CAST(c.max_length / 2 AS varchar(10))) + ')'
                             WHEN t.name IN ('decimal','numeric') THEN t.name + '(' + CAST(c.precision AS varchar(5)) + ',' + CAST(c.scale AS varchar(5)) + ')'
                             ELSE t.name END,
                        CAST(c.is_nullable AS int), OBJECT_DEFINITION(c.default_object_id), CAST(cp.value AS nvarchar(4000))
                 FROM sys.objects o
                 JOIN sys.schemas s ON s.schema_id = o.schema_id
                 LEFT JOIN sys.columns c ON c.object_id = o.object_id
                 LEFT JOIN sys.types t ON t.user_type_id = c.user_type_id
                 LEFT JOIN sys.extended_properties ep ON ep.major_id = o.object_id AND ep.minor_id = 0 AND ep.name = 'MS_Description'
                 LEFT JOIN sys.extended_properties cp ON cp.major_id = o.object_id AND cp.minor_id = c.column_id AND cp.name = 'MS_Description'
                 WHERE o.type IN ('U','V') AND s.name IN ({list})
                 ORDER BY s.name, o.name, c.column_id"
            ))
            .await?;
        let keys = self
            .rows(&format!(
                "SELECT s.name, t.name, k.name, k.type, c.name
                 FROM sys.key_constraints k
                 JOIN sys.tables t ON t.object_id = k.parent_object_id
                 JOIN sys.schemas s ON s.schema_id = t.schema_id
                 JOIN sys.index_columns ic ON ic.object_id = k.parent_object_id AND ic.index_id = k.unique_index_id
                 JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
                 WHERE s.name IN ({list}) ORDER BY s.name, t.name, k.name, ic.key_ordinal"
            ))
            .await?;
        let fks = self
            .rows(&format!(
                "SELECT s.name, t.name, fk.name, pc.name, rs.name, rt.name, rc.name
                 FROM sys.foreign_keys fk
                 JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id
                 JOIN sys.tables t ON t.object_id = fk.parent_object_id
                 JOIN sys.schemas s ON s.schema_id = t.schema_id
                 JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id
                 JOIN sys.tables rt ON rt.object_id = fk.referenced_object_id
                 JOIN sys.schemas rs ON rs.schema_id = rt.schema_id
                 JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id
                 WHERE s.name IN ({list}) ORDER BY s.name, t.name, fk.name, fkc.constraint_column_id"
            ))
            .await?;
        let funcs = self
            .rows(&format!(
                "SELECT s.name, o.name, o.type FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id
                 WHERE o.type IN ('P','FN','IF','TF') AND s.name IN ({list}) ORDER BY s.name, o.name"
            ))
            .await?;

        let mut out: Vec<SchemaMeta> =
            schemas.iter().map(|s| SchemaMeta { name: s.clone(), relations: vec![], functions: vec![] }).collect();
        for r in &cols {
            let (schema, rel) = (Self::s(r, 0), Self::s(r, 1));
            let Some(s) = out.iter_mut().find(|x| x.name == schema) else { continue };
            if s.relations.last().is_none_or(|l| l.name != rel) {
                s.relations.push(RelationMeta {
                    name: rel,
                    kind: if Self::s(r, 2).trim() == "V" { RelationKind::View } else { RelationKind::Table },
                    description: Self::os(r, 3),
                    columns: vec![],
                    constraints: vec![],
                    stats: None,
                });
            }
            if let Some(name) = Self::os(r, 4) {
                s.relations.last_mut().unwrap().columns.push(ColumnMeta {
                    name,
                    data_type: Self::s(r, 5),
                    nullable: r.get::<i32, _>(6).unwrap_or(1) != 0,
                    is_primary_key: false,
                    default_value: Self::os(r, 7),
                    description: Self::os(r, 8),
                    foreign_key_to: None,
                    fields: vec![],
                });
            }
        }
        for r in &keys {
            let (schema, table, name, ty, col) = (Self::s(r, 0), Self::s(r, 1), Self::s(r, 2), Self::s(r, 3), Self::s(r, 4));
            let Some(rel) = find(&mut out, &schema, &table) else { continue };
            let kind = if ty.trim() == "PK" { ConstraintKind::Primary } else { ConstraintKind::Unique };
            if kind == ConstraintKind::Primary
                && let Some(c) = rel.columns.iter_mut().find(|c| c.name == col) {
                    c.is_primary_key = true;
                }
            match rel.constraints.iter_mut().find(|c| c.name == name) {
                Some(c) => c.columns.push(col),
                None => rel.constraints.push(ConstraintMeta { name, kind, columns: vec![col] }),
            }
        }
        for r in &fks {
            let (schema, table, name, col) = (Self::s(r, 0), Self::s(r, 1), Self::s(r, 2), Self::s(r, 3));
            let Some(rel) = find(&mut out, &schema, &table) else { continue };
            if let Some(c) = rel.columns.iter_mut().find(|c| c.name == col) {
                c.foreign_key_to = Some(ColumnRef { schema: Self::s(r, 4), table: Self::s(r, 5), column: Self::s(r, 6) });
            }
            match rel.constraints.iter_mut().find(|c| c.name == name) {
                Some(c) => c.columns.push(col),
                None => rel.constraints.push(ConstraintMeta { name, kind: ConstraintKind::Foreign, columns: vec![col] }),
            }
        }
        for r in &funcs {
            let schema = Self::s(r, 0);
            if let Some(s) = out.iter_mut().find(|x| x.name == schema) {
                s.functions.push(FunctionMeta {
                    name: Self::s(r, 1),
                    signature: String::new(),
                    return_type: None,
                    kind: if Self::s(r, 2).trim() == "P" { FunctionKind::Procedure } else { FunctionKind::Function },
                });
            }
        }
        Ok(out)
    }

    async fn indexes(&mut self, schema: &str, table: &str) -> Result<Vec<IndexMeta>> {
        let rows = self
            .rows(&format!(
                "SELECT i.name, CAST(i.is_unique AS int), CAST(i.is_primary_key AS int), c.name
                 FROM sys.indexes i
                 JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
                 JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
                 WHERE i.object_id = OBJECT_ID({}) AND i.name IS NOT NULL AND ic.is_included_column = 0
                 ORDER BY i.name, ic.key_ordinal",
                lit(&format!("{}.{}", Dialect::SqlServer.quote_ident(schema), Dialect::SqlServer.quote_ident(table)))
            ))
            .await?;
        let mut out: Vec<IndexMeta> = Vec::new();
        for r in &rows {
            let name = Self::s(r, 0);
            let col = Self::s(r, 3);
            match out.last_mut() {
                Some(i) if i.name == name => i.columns.push(col),
                _ => out.push(IndexMeta {
                    name,
                    unique: r.get::<i32, _>(1) == Some(1),
                    primary: r.get::<i32, _>(2) == Some(1),
                    columns: vec![col],
                }),
            }
        }
        Ok(out)
    }

    async fn definition(&mut self, kind: DefinitionKind, schema: &str, name: &str) -> Result<String> {
        if kind == DefinitionKind::Table {
            let meta = self.introspect(&[schema.to_string()]).await?;
            let rel = meta
                .into_iter()
                .flat_map(|s| s.relations)
                .find(|r| r.name == name)
                .with_context(|| format!("table {schema}.{name} not found"))?;
            return Ok(crate::ddl::create_table(Dialect::SqlServer, schema, &rel));
        }
        let target = format!("{}.{}", Dialect::SqlServer.quote_ident(schema), Dialect::SqlServer.quote_ident(name));
        let rows = self.rows(&format!("SELECT OBJECT_DEFINITION(OBJECT_ID({}))", lit(&target))).await?;
        rows.first().and_then(|r| Self::os(r, 0)).with_context(|| format!("{target} not found"))
    }

    async fn dump_table(&mut self, schema: &str, table: &RelationMeta) -> Result<TableDump> {
        let target = format!("{}.{}", Dialect::SqlServer.quote_ident(schema), Dialect::SqlServer.quote_ident(&table.name));
        let rows = self
            .rows(&format!(
                "SELECT f.name, pc.name, rs.name, rt.name, rc.name,
                        CASE f.delete_referential_action WHEN 1 THEN ' ON DELETE CASCADE' WHEN 2 THEN ' ON DELETE SET NULL' WHEN 3 THEN ' ON DELETE SET DEFAULT' ELSE '' END
                        + CASE f.update_referential_action WHEN 1 THEN ' ON UPDATE CASCADE' WHEN 2 THEN ' ON UPDATE SET NULL' WHEN 3 THEN ' ON UPDATE SET DEFAULT' ELSE '' END
                 FROM sys.foreign_keys f
                 JOIN sys.foreign_key_columns k ON k.constraint_object_id = f.object_id
                 JOIN sys.columns pc ON pc.object_id = k.parent_object_id AND pc.column_id = k.parent_column_id
                 JOIN sys.tables rt ON rt.object_id = k.referenced_object_id
                 JOIN sys.schemas rs ON rs.schema_id = rt.schema_id
                 JOIN sys.columns rc ON rc.object_id = k.referenced_object_id AND rc.column_id = k.referenced_column_id
                 WHERE f.parent_object_id = OBJECT_ID({}) ORDER BY f.name, k.constraint_column_id",
                lit(&target)
            ))
            .await?;
        let rows = rows.iter().map(|r| std::array::from_fn(|i| Self::s(r, i))).collect();
        let indexes = self.indexes(schema, &table.name).await?;
        let mut after = crate::ddl::create_indexes(Dialect::SqlServer, schema, table, &indexes);
        let describe = |text: &str, column: &str| {
            format!(
                "EXEC sys.sp_addextendedproperty N'MS_Description', {}, N'SCHEMA', {}, N'TABLE', {}{column}",
                lit(text),
                lit(schema),
                lit(&table.name)
            )
        };
        after.extend(table.description.iter().map(|t| describe(t, "")));
        after.extend(table.columns.iter().filter_map(|c| Some(describe(c.description.as_deref()?, &format!(", N'COLUMN', {}", lit(&c.name))))));
        Ok(TableDump {
            create: crate::ddl::create_table_alone(Dialect::SqlServer, schema, table),
            after,
            foreign_keys: crate::ddl::foreign_keys(Dialect::SqlServer, rows),
            ..Default::default()
        })
    }

    async fn explain(&mut self, sql: &str) -> Result<Plan> {
        // SHOWPLAN must be the only statement in its batch.
        self.client.simple_query("SET SHOWPLAN_XML ON").await?;
        let res = self.client.simple_query(sql.to_string()).await;
        let _ = self.client.simple_query("SET SHOWPLAN_XML OFF").await;
        let rows = res?.into_first_result();
        let text = rows.iter().filter_map(|r| Self::os(r, 0)).collect::<Vec<_>>().join("\n");
        Ok(Plan { format: PlanFormat::Xml, text })
    }
}
