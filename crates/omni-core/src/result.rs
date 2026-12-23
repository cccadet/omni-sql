//! Query results kept in the core as Arrow batches. The grid reads only the
//! cells it draws; nothing is copied or serialized for the UI.

use std::sync::Arc;
use std::time::Duration;

use arrow::array::{Array, ArrayRef};
use arrow::datatypes::{DataType, SchemaRef};
use arrow::record_batch::RecordBatch;
use arrow::util::display::{ArrayFormatter, FormatOptions};
use parking_lot::RwLock;

/// Default memory budget for one result; past it the stream stops and the
/// result is marked as having more rows available.
pub const DEFAULT_RESULT_BUDGET_BYTES: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum ResultState {
    Running,
    Done,
    /// Stopped at the memory/row budget; the server has more rows.
    Truncated,
    Cancelled,
    Failed(String),
}

impl ResultState {
    pub fn is_finished(&self) -> bool {
        !matches!(self, ResultState::Running)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResultColumn {
    pub name: String,
    pub data_type: String,
    pub numeric: bool,
}

#[derive(Debug)]
struct Inner {
    schema: Option<SchemaRef>,
    batches: Vec<RecordBatch>,
    /// starts[i] = global row index of the first row of batches[i]
    starts: Vec<usize>,
    rows: usize,
    bytes: usize,
    state: ResultState,
    rows_affected: Option<u64>,
    elapsed: Duration,
    messages: Vec<String>,
    /// MongoDB: the documents behind the rows, as returned.
    documents: Option<Arc<Vec<DocValue>>>,
    /// The schema the session read the statement's only table from.
    source_schema: Option<String>,
}

/// A MongoDB value as returned, for the read-only document view.
#[derive(Debug, Clone, PartialEq)]
pub enum DocValue {
    /// Display text (strings quoted, as JSON) and the BSON type name.
    Scalar { text: String, kind: &'static str },
    Object(Vec<(String, DocValue)>),
    Array(Vec<DocValue>),
}

/// Takes each batch instead of the result keeping it; returns false to stop
/// the producer. May block, which slows the producer down.
pub type BatchSink = Arc<dyn Fn(RecordBatch) -> bool + Send + Sync>;

/// One statement's result. Shared between the query task (writer) and the
/// UI (reader); cheap to clone.
#[derive(Clone)]
pub struct ResultSet {
    inner: Arc<RwLock<Inner>>,
    pub sql: Arc<str>,
    sink: Option<BatchSink>,
    budget_bytes: usize,
    max_rows: usize,
}

impl std::fmt::Debug for ResultSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResultSet").field("sql", &self.sql).field("rows", &self.row_count()).field("state", &self.state()).finish()
    }
}

impl ResultSet {
    pub fn new(sql: impl Into<Arc<str>>) -> Self {
        Self::with_budget(sql, DEFAULT_RESULT_BUDGET_BYTES, usize::MAX)
    }

    pub fn with_budget(sql: impl Into<Arc<str>>, budget_bytes: usize, max_rows: usize) -> Self {
        Self {
            inner: Arc::new(RwLock::new(Inner {
                schema: None,
                batches: Vec::new(),
                starts: Vec::new(),
                rows: 0,
                bytes: 0,
                state: ResultState::Running,
                rows_affected: None,
                elapsed: Duration::ZERO,
                messages: Vec::new(),
                documents: None,
                source_schema: None,
            })),
            sql: sql.into(),
            sink: None,
            budget_bytes,
            max_rows,
        }
    }

    /// A result that hands its batches to `sink` as they arrive (streaming
    /// imports), keeping only the schema and the counts.
    pub fn streaming(sql: impl Into<Arc<str>>, sink: BatchSink) -> Self {
        Self { sink: Some(sink), ..Self::with_budget(sql, usize::MAX, usize::MAX) }
    }

    // ───────── writer side

    pub fn set_schema(&self, schema: SchemaRef) {
        self.inner.write().schema = Some(schema);
    }

    /// Appends a batch. Returns false once the budget is reached; the
    /// producer should stop fetching and the state becomes `Truncated`.
    pub fn push(&self, batch: RecordBatch) -> bool {
        let mut g = self.inner.write();
        if g.schema.is_none() {
            g.schema = Some(batch.schema());
        }
        if batch.num_rows() == 0 {
            return true;
        }
        if let Some(sink) = &self.sink {
            g.rows += batch.num_rows();
            drop(g);
            return sink(batch);
        }
        let room = self.max_rows.saturating_sub(g.rows);
        let batch = if batch.num_rows() > room { batch.slice(0, room) } else { batch };
        let start = g.rows;
        g.rows += batch.num_rows();
        g.bytes += batch_bytes(&batch);
        g.starts.push(start);
        g.batches.push(batch);
        let within = g.bytes < self.budget_bytes && g.rows < self.max_rows;
        if !within {
            g.state = ResultState::Truncated;
        }
        within
    }

    /// For producers that stop on a limit of their own (e.g. a document
    /// buffer): more rows existed than the result holds.
    pub fn mark_truncated(&self) {
        self.inner.write().state = ResultState::Truncated;
    }

    pub fn set_rows_affected(&self, n: u64) {
        self.inner.write().rows_affected = Some(n);
    }

    /// The documents behind the rows (one per row, in order), for a document view.
    pub fn set_documents(&self, docs: Vec<DocValue>) {
        self.inner.write().documents = Some(Arc::new(docs));
    }

    /// Where the session resolved the table of a single-table SELECT: the
    /// session may have changed schema or database (`SET search_path`, `USE`).
    pub fn set_source_schema(&self, schema: impl Into<String>) {
        self.inner.write().source_schema = Some(schema.into());
    }

    pub fn add_message(&self, msg: impl Into<String>) {
        self.inner.write().messages.push(msg.into());
    }

    pub fn finish(&self, state: ResultState, elapsed: Duration) {
        let mut g = self.inner.write();
        // A truncated result stays truncated even when the producer ends normally.
        if !(g.state == ResultState::Truncated && state == ResultState::Done) {
            g.state = state;
        }
        g.elapsed = elapsed;
    }

    // ───────── reader side

    pub fn state(&self) -> ResultState {
        self.inner.read().state.clone()
    }
    pub fn row_count(&self) -> usize {
        self.inner.read().rows
    }
    pub fn rows_affected(&self) -> Option<u64> {
        self.inner.read().rows_affected
    }
    pub fn elapsed(&self) -> Duration {
        self.inner.read().elapsed
    }
    pub fn bytes(&self) -> usize {
        self.inner.read().bytes
    }
    pub fn documents(&self) -> Option<Arc<Vec<DocValue>>> {
        self.inner.read().documents.clone()
    }
    pub fn source_schema(&self) -> Option<String> {
        self.inner.read().source_schema.clone()
    }
    /// Rows the result keeps at most (the Row limit); `usize::MAX` for all.
    pub fn max_rows(&self) -> usize {
        self.max_rows
    }
    pub fn messages(&self) -> Vec<String> {
        self.inner.read().messages.clone()
    }
    pub fn has_columns(&self) -> bool {
        self.inner.read().schema.as_ref().is_some_and(|s| !s.fields().is_empty())
    }
    pub fn schema(&self) -> Option<SchemaRef> {
        self.inner.read().schema.clone()
    }

    pub fn columns(&self) -> Vec<ResultColumn> {
        self.inner
            .read()
            .schema
            .as_ref()
            .map(|s| {
                s.fields()
                    .iter()
                    .map(|f| ResultColumn {
                        name: f.name().clone(),
                        data_type: f
                            .metadata()
                            .get("db_type")
                            .cloned()
                            .unwrap_or_else(|| f.data_type().to_string()),
                        numeric: f.data_type().is_numeric(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn locate(g: &Inner, row: usize) -> Option<(usize, usize)> {
        if row >= g.rows {
            return None;
        }
        let b = g.starts.partition_point(|&s| s <= row) - 1;
        Some((b, row - g.starts[b]))
    }

    /// The array holding `col` for `row`, plus the row's index inside it.
    pub fn cell_array(&self, row: usize, col: usize) -> Option<(ArrayRef, usize)> {
        let g = self.inner.read();
        let (b, r) = Self::locate(&g, row)?;
        let batch = &g.batches[b];
        (col < batch.num_columns()).then(|| (batch.column(col).clone(), r))
    }

    /// Display text of one cell (`None` for SQL NULL).
    pub fn cell_text(&self, row: usize, col: usize) -> Option<String> {
        let (array, r) = self.cell_array(row, col)?;
        format_cell(array.as_ref(), r)
    }

    pub fn is_null(&self, row: usize, col: usize) -> bool {
        self.cell_array(row, col).is_none_or(|(a, r)| a.is_null(r))
    }

    /// Typed value of one cell, for editing and parameter binding.
    pub fn cell_value(&self, row: usize, col: usize) -> CellValue {
        let Some((array, r)) = self.cell_array(row, col) else { return CellValue::Null };
        cell_value(array.as_ref(), r)
    }

    /// Runs `f` over consecutive batches (export, analysis import).
    pub fn for_each_batch(&self, mut f: impl FnMut(&RecordBatch) -> anyhow::Result<()>) -> anyhow::Result<()> {
        let batches = self.inner.read().batches.clone();
        for b in &batches {
            f(b)?;
        }
        Ok(())
    }

    pub fn batches(&self) -> Vec<RecordBatch> {
        self.inner.read().batches.clone()
    }
}

/// Plain value of a cell, independent of Arrow.
#[derive(Debug, Clone, PartialEq)]
pub enum CellValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl CellValue {
    pub fn to_display(&self) -> String {
        match self {
            CellValue::Null => "NULL".into(),
            CellValue::Bool(b) => b.to_string(),
            CellValue::Int(i) => i.to_string(),
            CellValue::Float(f) => f.to_string(),
            CellValue::Text(s) => s.clone(),
            CellValue::Bytes(b) => format!("0x{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>()),
        }
    }
}

/// Memory a batch keeps alive. Columns received from a server (Flight SQL) are
/// slices of one message: each allocation counts once, where
/// `get_array_memory_size` would count it again for every column.
fn batch_bytes(batch: &RecordBatch) -> usize {
    fn add(data: &arrow::array::ArrayData, seen: &mut std::collections::HashSet<usize>) -> usize {
        let nulls = data.nulls().map(|n| n.buffer());
        let own: usize = data.buffers().iter().chain(nulls).filter(|b| seen.insert(b.data_ptr().as_ptr() as usize)).map(|b| b.capacity()).sum();
        own + data.child_data().iter().map(|c| add(c, seen)).sum::<usize>()
    }
    let mut seen = Default::default();
    batch.columns().iter().map(|c| add(&c.to_data(), &mut seen)).sum()
}

pub fn format_cell(array: &dyn Array, row: usize) -> Option<String> {
    if array.is_null(row) {
        return None;
    }
    let options = FormatOptions::default().with_display_error(true);
    let formatter = ArrayFormatter::try_new(array, &options).ok()?;
    Some(formatter.value(row).to_string())
}

pub fn cell_value(array: &dyn Array, row: usize) -> CellValue {
    use arrow::array::*;
    if array.is_null(row) {
        return CellValue::Null;
    }
    macro_rules! prim {
        ($t:ty, $v:ident) => {
            array.as_any().downcast_ref::<$t>().map(|a| CellValue::$v(a.value(row) as _))
        };
    }
    let v = match array.data_type() {
        DataType::Boolean => array.as_any().downcast_ref::<BooleanArray>().map(|a| CellValue::Bool(a.value(row))),
        DataType::Int8 => prim!(Int8Array, Int),
        DataType::Int16 => prim!(Int16Array, Int),
        DataType::Int32 => prim!(Int32Array, Int),
        DataType::Int64 => prim!(Int64Array, Int),
        DataType::UInt8 => prim!(UInt8Array, Int),
        DataType::UInt16 => prim!(UInt16Array, Int),
        DataType::UInt32 => prim!(UInt32Array, Int),
        DataType::UInt64 => prim!(UInt64Array, Int),
        DataType::Float32 => prim!(Float32Array, Float),
        DataType::Float64 => prim!(Float64Array, Float),
        DataType::Utf8 => array.as_any().downcast_ref::<StringArray>().map(|a| CellValue::Text(a.value(row).into())),
        DataType::LargeUtf8 => array.as_any().downcast_ref::<LargeStringArray>().map(|a| CellValue::Text(a.value(row).into())),
        DataType::Binary => array.as_any().downcast_ref::<BinaryArray>().map(|a| CellValue::Bytes(a.value(row).to_vec())),
        DataType::LargeBinary => array.as_any().downcast_ref::<LargeBinaryArray>().map(|a| CellValue::Bytes(a.value(row).to_vec())),
        _ => None,
    };
    v.unwrap_or_else(|| format_cell(array, row).map_or(CellValue::Null, CellValue::Text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{Field, Schema};

    fn batch(start: i64, n: i64) -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
        ]));
        let ids = Int64Array::from_iter_values(start..start + n);
        let names = StringArray::from_iter((start..start + n).map(|i| (i % 3 != 0).then(|| format!("n{i}"))));
        RecordBatch::try_new(schema, vec![Arc::new(ids), Arc::new(names)]).unwrap()
    }

    #[test]
    fn reads_cells_across_batches() {
        let rs = ResultSet::new("select");
        assert!(rs.push(batch(0, 10)));
        assert!(rs.push(batch(10, 5)));
        rs.finish(ResultState::Done, Duration::from_millis(3));
        assert_eq!(rs.row_count(), 15);
        assert_eq!(rs.cell_text(12, 0).as_deref(), Some("12"));
        assert_eq!(rs.cell_text(12, 1), None); // 12 % 3 == 0 → NULL
        assert_eq!(rs.cell_value(11, 1), CellValue::Text("n11".into()));
        assert_eq!(rs.cell_text(15, 0), None);
        assert_eq!(rs.columns()[1].name, "name");
        assert_eq!(rs.state(), ResultState::Done);
    }

    #[test]
    fn columns_sharing_an_allocation_count_once() {
        let ids: ArrayRef = Arc::new(Int64Array::from_iter_values(0..1000));
        let names: Vec<String> = (0..50).map(|i| format!("c{i}")).collect();
        let shared = RecordBatch::try_from_iter(names.iter().map(|n| (n, ids.clone()))).unwrap();
        let rs = ResultSet::with_budget("select", 100_000, usize::MAX);
        assert!(rs.push(shared), "8 KB held once, not 50 times: {}", rs.bytes());
        assert!(rs.bytes() >= 8000, "{}", rs.bytes());
    }

    #[test]
    fn stops_at_row_budget_and_stays_truncated() {
        let rs = ResultSet::with_budget("select", usize::MAX, 12);
        assert!(rs.push(batch(0, 10)));
        assert!(!rs.push(batch(10, 10)));
        rs.finish(ResultState::Done, Duration::ZERO);
        assert_eq!(rs.row_count(), 12);
        assert_eq!(rs.state(), ResultState::Truncated);
    }
}
