//! Turns driver rows into Arrow batches pushed into a `ResultSet`.

use std::collections::HashMap;
use std::sync::Arc;

use arrow::array::{ArrayRef, BinaryBuilder, BooleanBuilder, Float64Builder, Int64Builder, StringBuilder};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use omni_core::ResultSet;

pub const BATCH_ROWS: usize = 2048;

/// Arrow storage chosen for a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Bool,
    Int,
    Float,
    Text,
    Bytes,
}

impl Kind {
    fn data_type(self) -> DataType {
        match self {
            Kind::Bool => DataType::Boolean,
            Kind::Int => DataType::Int64,
            Kind::Float => DataType::Float64,
            Kind::Text => DataType::Utf8,
            Kind::Bytes => DataType::Binary,
        }
    }
}

/// A driver value before it lands in Arrow.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl Val {
    fn into_text(self) -> Option<String> {
        match self {
            Val::Null => None,
            Val::Bool(b) => Some(b.to_string()),
            Val::Int(i) => Some(i.to_string()),
            Val::Float(f) => Some(f.to_string()),
            Val::Text(s) => Some(s),
            Val::Bytes(b) => Some(String::from_utf8(b).unwrap_or_else(|e| {
                format!("0x{}", e.as_bytes().iter().map(|x| format!("{x:02x}")).collect::<String>())
            })),
        }
    }
}

enum Col {
    Bool(BooleanBuilder),
    Int(Int64Builder),
    Float(Float64Builder),
    Text(StringBuilder),
    Bytes(BinaryBuilder),
}

impl Col {
    fn new(kind: Kind) -> Self {
        match kind {
            Kind::Bool => Col::Bool(BooleanBuilder::new()),
            Kind::Int => Col::Int(Int64Builder::new()),
            Kind::Float => Col::Float(Float64Builder::new()),
            Kind::Text => Col::Text(StringBuilder::new()),
            Kind::Bytes => Col::Bytes(BinaryBuilder::new()),
        }
    }

    /// Appends with best-effort coercion: a value of another type is
    /// converted (or becomes NULL when it can't be represented).
    fn append(&mut self, v: Val) {
        match self {
            Col::Bool(b) => b.append_option(match v {
                Val::Bool(x) => Some(x),
                Val::Int(i) => Some(i != 0),
                Val::Text(s) => s.parse().ok(),
                _ => None,
            }),
            Col::Int(b) => b.append_option(match v {
                Val::Int(i) => Some(i),
                Val::Bool(x) => Some(x as i64),
                Val::Float(f) if f.fract() == 0.0 => Some(f as i64),
                Val::Text(s) => s.trim().parse().ok(),
                _ => None,
            }),
            Col::Float(b) => b.append_option(match v {
                Val::Float(f) => Some(f),
                Val::Int(i) => Some(i as f64),
                Val::Text(s) => s.trim().parse().ok(),
                _ => None,
            }),
            Col::Text(b) => b.append_option(v.into_text()),
            Col::Bytes(b) => match v {
                Val::Null => b.append_null(),
                Val::Bytes(x) => b.append_value(x),
                other => b.append_option(other.into_text().map(String::into_bytes)),
            },
        }
    }

    fn finish(&mut self) -> ArrayRef {
        match self {
            Col::Bool(b) => Arc::new(b.finish()),
            Col::Int(b) => Arc::new(b.finish()),
            Col::Float(b) => Arc::new(b.finish()),
            Col::Text(b) => Arc::new(b.finish()),
            Col::Bytes(b) => Arc::new(b.finish()),
        }
    }
}

/// Column description from the driver: name, database type name and the
/// Arrow storage to use.
#[derive(Debug, Clone)]
pub struct ColSpec {
    pub name: String,
    pub db_type: String,
    pub kind: Kind,
}

/// Large values end a batch early, so the result's limits are seen in time.
const BATCH_BYTES: usize = 8 << 20;

pub struct BatchWriter<'a> {
    out: &'a ResultSet,
    schema: SchemaRef,
    cols: Vec<Col>,
    kinds: Vec<Kind>,
    rows: usize,
    /// Text and binary data since the last flush.
    bytes: usize,
    full: bool,
}

impl<'a> BatchWriter<'a> {
    pub fn new(out: &'a ResultSet, specs: &[ColSpec]) -> Self {
        let fields: Vec<Field> = specs
            .iter()
            .map(|s| {
                Field::new(&s.name, s.kind.data_type(), true)
                    .with_metadata(HashMap::from([("db_type".to_string(), s.db_type.clone())]))
            })
            .collect();
        let schema = Arc::new(Schema::new(fields));
        out.set_schema(schema.clone());
        let kinds: Vec<Kind> = specs.iter().map(|s| s.kind).collect();
        Self { out, schema, cols: kinds.iter().map(|k| Col::new(*k)).collect(), kinds, rows: 0, bytes: 0, full: false }
    }

    pub fn kinds(&self) -> &[Kind] {
        &self.kinds
    }

    /// Appends one row (values in column order). Returns false when the
    /// result budget is full and the caller should stop reading.
    pub fn push_row(&mut self, row: impl IntoIterator<Item = Val>) -> bool {
        for (col, v) in self.cols.iter_mut().zip(row) {
            self.bytes += match &v {
                Val::Text(s) => s.len(),
                Val::Bytes(b) => b.len(),
                _ => 0,
            };
            col.append(v);
        }
        self.rows += 1;
        if self.rows >= BATCH_ROWS || self.bytes >= BATCH_BYTES {
            self.flush();
        }
        !self.full
    }

    pub fn flush(&mut self) {
        if self.rows == 0 {
            return;
        }
        let arrays = self.cols.iter_mut().map(Col::finish).collect();
        self.rows = 0;
        self.bytes = 0;
        match RecordBatch::try_new(self.schema.clone(), arrays) {
            Ok(batch) => {
                if !self.out.push(batch) {
                    self.full = true;
                }
            }
            Err(e) => self.out.add_message(format!("internal batch error: {e}")),
        }
    }

    pub fn is_full(&self) -> bool {
        self.full
    }
}

impl Drop for BatchWriter<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coerces_and_batches() {
        let rs = ResultSet::new("t");
        {
            let mut w = BatchWriter::new(
                &rs,
                &[
                    ColSpec { name: "n".into(), db_type: "INTEGER".into(), kind: Kind::Int },
                    ColSpec { name: "s".into(), db_type: "TEXT".into(), kind: Kind::Text },
                ],
            );
            for i in 0..5000 {
                w.push_row([Val::Text(i.to_string()), Val::Int(i)]);
            }
            w.push_row([Val::Text("x".into()), Val::Null]);
        }
        assert_eq!(rs.row_count(), 5001);
        assert_eq!(rs.cell_text(4999, 0).as_deref(), Some("4999"));
        assert_eq!(rs.cell_text(4999, 1).as_deref(), Some("4999"));
        assert_eq!(rs.cell_text(5000, 0), None, "unparseable int becomes NULL");
        assert_eq!(rs.columns()[0].data_type, "INTEGER");
    }
}
