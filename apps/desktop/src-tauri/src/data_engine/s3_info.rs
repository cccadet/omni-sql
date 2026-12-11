//! Storage metadata of one S3 table (format, files, partitioning, versions).
//! Each figure is best effort: a metric the table cannot provide is left out
//! and noted, so one unreadable log never hides the rest.

use super::*;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct S3TableInfoRequest {
    pub operation_id: String,
    pub uri: String,
    pub format: S3Format,
    pub table_schema: Option<String>,
    pub table_name: Option<String>,
    pub catalog: Option<DuckLakeCatalog>,
    pub region: String,
    pub endpoint: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
}

#[derive(Debug, Serialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct S3TableInfoColumn {
    pub name: String,
    pub data_type: String,
}

#[derive(Debug, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct S3TableInfo {
    pub location: String,
    pub columns: Vec<S3TableInfoColumn>,
    /// Partition columns, with the transform when it is not the identity (e.g. `day(ts)`).
    pub partition_columns: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_count: Option<u64>,
    /// Delta log version, Iceberg snapshot id or DuckLake snapshot id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format_version: Option<String>,
    pub notes: Vec<String>,
}

fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Runs one metadata query; a failure becomes a note instead of an error.
fn optional_row<T>(remote: &Connection, notes: &mut Vec<String>, what: &str, sql: &str, map: impl FnOnce(&duckdb::Row<'_>) -> duckdb::Result<T>) -> Option<T> {
    match remote.query_row(sql, [], map) {
        Ok(value) => Some(value),
        Err(error) => {
            notes.push(format!("{what}: {}", first_line(&error.to_string())));
            None
        }
    }
}

fn first_line(message: &str) -> &str {
    message.lines().next().unwrap_or(message).trim()
}

fn non_negative(value: Option<i64>) -> Option<u64> {
    value.and_then(|value| u64::try_from(value).ok())
}

/// Hive-style `key=value` directory names shared by every file, in path order.
pub(super) fn hive_partition_keys(paths: &[String]) -> Vec<String> {
    let keys_of = |path: &str| -> Vec<String> {
        let mut segments: Vec<&str> = path.split('/').collect();
        segments.pop();
        segments.into_iter()
            .filter_map(|segment| segment.split_once('=').map(|(key, _)| key))
            .filter(|key| !key.is_empty())
            .map(str::to_string)
            .collect()
    };
    let mut iter = paths.iter();
    let Some(first) = iter.next() else { return Vec::new(); };
    let keys = keys_of(first);
    if iter.all(|path| keys_of(path) == keys) { keys } else { Vec::new() }
}

/// Partition fields of an Iceberg table's current spec, named after their source columns.
pub(super) fn iceberg_partition_fields(metadata: &JsonValue) -> Vec<String> {
    let spec_id = metadata.get("default-spec-id").and_then(JsonValue::as_i64).unwrap_or(0);
    let fields = metadata.get("partition-specs").and_then(JsonValue::as_array)
        .and_then(|specs| specs.iter().find(|spec| spec.get("spec-id").and_then(JsonValue::as_i64) == Some(spec_id)))
        .and_then(|spec| spec.get("fields")).and_then(JsonValue::as_array)
        .or_else(|| metadata.get("partition-spec").and_then(JsonValue::as_array));
    let schema_id = metadata.get("current-schema-id").and_then(JsonValue::as_i64);
    let schema = metadata.get("schemas").and_then(JsonValue::as_array)
        .and_then(|schemas| schemas.iter().find(|schema| schema.get("schema-id").and_then(JsonValue::as_i64) == schema_id))
        .or_else(|| metadata.get("schema"));
    let column_name = |id: i64| schema.and_then(|schema| schema.get("fields")).and_then(JsonValue::as_array)
        .and_then(|fields| fields.iter().find(|field| field.get("id").and_then(JsonValue::as_i64) == Some(id)))
        .and_then(|field| field.get("name")).and_then(JsonValue::as_str).map(str::to_string);
    fields.map(|fields| fields.iter().filter_map(|field| {
        let source = field.get("source-id").and_then(JsonValue::as_i64).and_then(column_name)
            .or_else(|| field.get("name").and_then(JsonValue::as_str).map(str::to_string))?;
        let transform = field.get("transform").and_then(JsonValue::as_str).unwrap_or("identity");
        Some(if transform == "identity" { source } else { format!("{transform}({source})") })
    }).collect()).unwrap_or_default()
}

impl DataEngine {
    pub fn s3_table_info(&self, request: S3TableInfoRequest) -> Result<S3TableInfo, String> {
        let operation_id = request.operation_id.clone();
        self.run_operation(operation_id, || {
            let remote = open_s3_reader(&request.uri, request.format, &request.region, request.endpoint.as_deref(), request.access_key_id.as_deref(), request.secret_access_key.as_deref())?;
            let _remote_guard = self.arm_remote_interrupt(&remote)?;
            let uri = request.uri.trim().trim_end_matches('/');
            // Iceberg sources may point at a metadata file; the table lives above /metadata/.
            let base = uri.split("/metadata/").next().unwrap_or(uri);
            let mut info = S3TableInfo { location: base.to_string(), ..S3TableInfo::default() };
            let notes = &mut info.notes;
            let relation = if matches!(request.format, S3Format::Ducklake) {
                attach_ducklake(&remote, request.catalog.as_ref().ok_or("DuckLake catalog is required")?, "omni_lake")?;
                format!("omni_lake.{}", ducklake_relation(request.table_schema.as_deref(), request.table_name.as_deref())?)
            } else {
                format!("{}({})", s3_scan_function(request.format), literal(uri))
            };
            match remote.prepare(&format!("DESCRIBE SELECT * FROM {relation}"))
                .and_then(|mut statement| statement.query_map([], |row| Ok(S3TableInfoColumn { name: row.get(0)?, data_type: row.get(1)? }))
                    .and_then(Iterator::collect::<duckdb::Result<Vec<_>>>)) {
                Ok(columns) => info.columns = columns,
                Err(error) => notes.push(format!("schema: {}", first_line(&error.to_string()))),
            }
            match request.format {
                S3Format::Csv | S3Format::Parquet => {
                    let pattern = literal(uri);
                    if let Some((files, bytes, modified)) = optional_row(&remote, notes, "files",
                        &format!("SELECT count(*), sum(size)::BIGINT, max(last_modified)::VARCHAR FROM read_blob({pattern})"),
                        |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?, row.get::<_, Option<String>>(2)?))) {
                        info.file_count = non_negative(files);
                        info.total_bytes = non_negative(bytes);
                        info.last_modified = modified;
                    }
                    if let Ok(mut statement) = remote.prepare(&format!("SELECT file FROM glob({pattern}) LIMIT 10000")) {
                        if let Ok(paths) = statement.query_map([], |row| row.get::<_, String>(0)).and_then(Iterator::collect::<duckdb::Result<Vec<_>>>) {
                            info.partition_columns = hive_partition_keys(&paths);
                        }
                    }
                    if matches!(request.format, S3Format::Parquet) {
                        info.row_count = optional_row(&remote, notes, "rows",
                            &format!("SELECT sum(num_rows)::BIGINT FROM parquet_file_metadata({pattern})"),
                            |row| row.get::<_, Option<i64>>(0)).flatten().and_then(|value| u64::try_from(value).ok());
                    }
                }
                S3Format::Delta => {
                    let log = literal(&format!("{base}/_delta_log/*.json"));
                    info.version = optional_row(&remote, notes, "version",
                        &format!("SELECT max(regexp_extract(file, '(\\d+)\\.json$', 1)::BIGINT)::VARCHAR FROM glob({log})"),
                        |row| row.get::<_, Option<String>>(0)).flatten();
                    let partitions = optional_row(&remote, notes, "partitions",
                        &format!("SELECT json_extract_string(json, '$.metaData.partitionColumns') FROM read_ndjson_objects({log}, filename = true) \
                            WHERE json_extract(json, '$.metaData') IS NOT NULL ORDER BY filename DESC LIMIT 1"),
                        |row| row.get::<_, Option<String>>(0)).flatten();
                    info.partition_columns = partitions.and_then(|value| serde_json::from_str::<Vec<String>>(&value).ok()).unwrap_or_default();
                    // Active files are added and not removed later; a checkpoint that dropped early logs makes this unknowable.
                    let complete = optional_row(&remote, notes, "log",
                        &format!("SELECT count(*) FROM glob({})", literal(&format!("{base}/_delta_log/00000000000000000000.json"))),
                        |row| row.get::<_, i64>(0)).is_some_and(|count| count > 0);
                    if complete {
                        if let Some((files, bytes, rows, modified)) = optional_row(&remote, notes, "files", &format!(
                            "WITH log AS (SELECT filename, json FROM read_ndjson_objects({log}, filename = true)), \
                            adds AS (SELECT filename, json_extract_string(json, '$.add.path') AS path, json_extract(json, '$.add.size')::BIGINT AS size, \
                              json_extract(json_extract_string(json, '$.add.stats'), '$.numRecords')::BIGINT AS records, \
                              json_extract(json, '$.add.modificationTime')::BIGINT AS modified FROM log WHERE json_extract(json, '$.add') IS NOT NULL), \
                            removes AS (SELECT filename, json_extract_string(json, '$.remove.path') AS path FROM log WHERE json_extract(json, '$.remove') IS NOT NULL) \
                            SELECT count(*), sum(size)::BIGINT, sum(records)::BIGINT, epoch_ms(max(modified))::VARCHAR FROM adds a \
                            WHERE NOT EXISTS (SELECT 1 FROM removes r WHERE r.path = a.path AND r.filename >= a.filename)"),
                            |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?, row.get::<_, Option<i64>>(2)?, row.get::<_, Option<String>>(3)?))) {
                            info.file_count = non_negative(files);
                            info.total_bytes = non_negative(bytes);
                            info.row_count = non_negative(rows);
                            info.last_modified = modified;
                        }
                    } else {
                        notes.push("files: the Delta log was checkpointed, so active files are not counted".to_string());
                    }
                }
                S3Format::Iceberg => {
                    // A metadata file names the version; a bare table directory needs a version hint.
                    let table = literal(if uri.ends_with(".metadata.json") { uri } else { base });
                    if let Some((count, latest, modified)) = optional_row(&remote, notes, "snapshots",
                        &format!("SELECT count(*), arg_max(snapshot_id, timestamp_ms)::VARCHAR, max(timestamp_ms)::VARCHAR FROM iceberg_snapshots({table})"),
                        |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, Option<String>>(2)?))) {
                        info.snapshot_count = non_negative(count);
                        info.version = latest;
                        info.last_modified = modified;
                    }
                    if let Some((files, rows)) = optional_row(&remote, notes, "files",
                        &format!("SELECT count(*), sum(record_count)::BIGINT FROM iceberg_metadata({table}) WHERE manifest_content = 'DATA' AND status <> 'DELETED'"),
                        |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?))) {
                        info.file_count = non_negative(files);
                        info.row_count = non_negative(rows);
                    }
                    let metadata = optional_row(&remote, notes, "partitions",
                        &format!("SELECT json::VARCHAR FROM read_json_objects({}, filename = true) ORDER BY filename DESC LIMIT 1", literal(&format!("{base}/metadata/*.metadata.json"))),
                        |row| row.get::<_, String>(0)).and_then(|value| serde_json::from_str::<JsonValue>(&value).ok());
                    if let Some(metadata) = metadata {
                        info.partition_columns = iceberg_partition_fields(&metadata);
                        info.format_version = metadata.get("format-version").map(|value| value.to_string());
                    }
                }
                S3Format::Ducklake => {
                    let table = request.table_name.as_deref().unwrap_or_default();
                    let table_id = optional_row(&remote, notes, "files",
                        &format!("SELECT table_id, file_count, file_size_bytes FROM ducklake_table_info('omni_lake') WHERE table_name = {} LIMIT 1", literal(table)),
                        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?, row.get::<_, Option<i64>>(2)?)))
                        .map(|(id, files, bytes)| { info.file_count = non_negative(files); info.total_bytes = non_negative(bytes); id });
                    if let Some((count, latest, modified)) = optional_row(&remote, notes, "snapshots",
                        "SELECT count(*), max(snapshot_id)::VARCHAR, max(snapshot_time)::VARCHAR FROM ducklake_snapshots('omni_lake')",
                        |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, Option<String>>(2)?))) {
                        info.snapshot_count = non_negative(count);
                        info.version = latest;
                        info.last_modified = modified;
                    }
                    if let Some(table_id) = table_id {
                        let sql = format!(
                            "SELECT c.column_name, pc.transform FROM __ducklake_metadata_omni_lake.ducklake_partition_column pc \
                            JOIN __ducklake_metadata_omni_lake.ducklake_partition_info pi ON pi.partition_id = pc.partition_id AND pi.table_id = pc.table_id \
                            JOIN __ducklake_metadata_omni_lake.ducklake_column c ON c.table_id = pc.table_id AND c.column_id = pc.column_id AND c.end_snapshot IS NULL \
                            WHERE pi.end_snapshot IS NULL AND pc.table_id = {table_id} ORDER BY pc.partition_key_index");
                        match remote.prepare(&sql).and_then(|mut statement| statement
                            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)))
                            .and_then(Iterator::collect::<duckdb::Result<Vec<_>>>)) {
                            Ok(rows) => info.partition_columns = rows.into_iter()
                                .map(|(column, transform)| match transform.as_deref() { None | Some("identity") => column, Some(transform) => format!("{transform}({column})") })
                                .collect(),
                            Err(error) => notes.push(format!("partitions: {}", first_line(&error.to_string()))),
                        }
                    }
                }
            }
            Ok(info)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hive_keys_need_every_file_to_agree() {
        let paths = ["s3://b/t/year=2024/month=01/a.parquet", "s3://b/t/year=2025/month=02/b.parquet"].map(String::from);
        assert_eq!(hive_partition_keys(&paths), ["year", "month"]);
        let mixed = ["s3://b/t/year=2024/a.parquet", "s3://b/t/b.parquet"].map(String::from);
        assert!(hive_partition_keys(&mixed).is_empty());
    }

    #[test]
    fn iceberg_partitions_use_current_spec_and_source_names() {
        let metadata = serde_json::json!({
            "format-version": 2,
            "current-schema-id": 1,
            "schemas": [{ "schema-id": 1, "fields": [{ "id": 1, "name": "id" }, { "id": 2, "name": "ts" }, { "id": 3, "name": "region" }] }],
            "default-spec-id": 1,
            "partition-specs": [
                { "spec-id": 0, "fields": [{ "source-id": 1, "transform": "identity", "name": "id" }] },
                { "spec-id": 1, "fields": [{ "source-id": 2, "transform": "day", "name": "ts_day" }, { "source-id": 3, "transform": "identity", "name": "region" }] }
            ]
        });
        assert_eq!(iceberg_partition_fields(&metadata), ["day(ts)", "region"]);
    }

    #[test]
    fn reads_storage_details_of_s3_csv_parquet_delta_and_iceberg_tables() {
        if std::env::var("OMNI_SQL_RUN_S3_INTEGRATION").as_deref() != Ok("1") { return; }
        let engine = DataEngine::open_in_memory().unwrap();
        let info = |format: S3Format, uri: &str| engine.s3_table_info(S3TableInfoRequest {
            operation_id: format!("s3-info-{}", uri.len()), uri: uri.into(), format,
            table_schema: None, table_name: None, catalog: None, region: "us-east-1".into(),
            endpoint: Some(std::env::var("OMNI_SQL_TEST_S3_ENDPOINT").unwrap_or_else(|_| "http://127.0.0.1:9000".into())),
            access_key_id: Some(std::env::var("AWS_ACCESS_KEY_ID").unwrap_or_else(|_| "omni_test".into())),
            secret_access_key: Some(std::env::var("AWS_SECRET_ACCESS_KEY").unwrap_or_else(|_| "omni_test_secret".into())),
        }).unwrap_or_else(|error| panic!("{uri}: {error}"));
        let names = |info: &S3TableInfo| info.columns.iter().map(|column| column.name.as_str()).collect::<Vec<_>>().join(",");

        let csv = info(S3Format::Csv, "s3://omni-test/csv/orders.csv");
        assert_eq!((names(&csv).as_str(), csv.file_count, csv.row_count), ("id,amount", Some(1), None), "{:?}", csv.notes);
        assert!(csv.total_bytes.is_some_and(|bytes| bytes > 0) && csv.partition_columns.is_empty());

        let parquet = info(S3Format::Parquet, "s3://omni-test/parquet/orders.parquet");
        assert_eq!((names(&parquet).as_str(), parquet.file_count, parquet.row_count), ("id,amount", Some(1), Some(3)), "{:?}", parquet.notes);

        let delta = info(S3Format::Delta, "s3://omni-test/delta/orders/");
        assert_eq!(delta.location, "s3://omni-test/delta/orders");
        assert_eq!((names(&delta).as_str(), delta.version.as_deref(), delta.row_count), ("id,amount", Some("0"), Some(3)), "{:?}", delta.notes);
        assert!(delta.file_count.is_some_and(|files| files >= 1) && delta.last_modified.is_some());

        // A metadata file stands for the whole table.
        let iceberg = info(S3Format::Iceberg, "s3://omni-test/iceberg/orders/metadata/current.metadata.json");
        assert_eq!(iceberg.location, "s3://omni-test/iceberg/orders");
        assert_eq!((names(&iceberg).as_str(), iceberg.snapshot_count, iceberg.row_count), ("id,amount", Some(1), Some(3)), "{:?}", iceberg.notes);
        assert!(iceberg.version.is_some() && iceberg.format_version.is_some() && iceberg.partition_columns.is_empty());
    }
}
