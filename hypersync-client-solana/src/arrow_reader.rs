use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::Arc;

use anyhow::{Context, Result};
use arrow::array::new_null_array;
use arrow::datatypes::Schema;
use arrow::ipc::reader::FileReader;
use arrow::record_batch::RecordBatch;

use crate::types::{ArrowResponseData, QueryResponse};

/// Decode a binary Arrow IPC bundle from the server into a `QueryResponse`.
///
/// Wire format:
/// ```text
/// [next_slot: u64 LE][guard_len: u32 LE][guard: JSON, guard_len bytes]
/// [num_tables: u32 LE]
/// For each table:
///   [name_len: u32 LE][name: UTF-8][ipc_len: u64 LE][ipc_data: Arrow IPC file bytes]
/// ```
///
/// `guard_len` is 0 when the server has no rollback guard to attach (its
/// in-memory window is empty). The guard segment was added in the Wave 2 API
/// lock, together with the response-table renames; there is no back-compat
/// parse of the pre-guard framing.
pub fn decode_response(data: &[u8]) -> Result<QueryResponse> {
    let mut pos = 0;
    let response_bytes = data.len();

    anyhow::ensure!(data.len() >= 16, "data too short for header");

    let next_slot = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
    pos += 8;
    let guard_len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;
    let rollback_guard = if guard_len == 0 {
        None
    } else {
        anyhow::ensure!(pos + guard_len <= data.len(), "truncated rollback guard");
        let guard =
            serde_json::from_slice(&data[pos..pos + guard_len]).context("parse rollback guard")?;
        pos += guard_len;
        Some(guard)
    };
    anyhow::ensure!(pos + 4 <= data.len(), "truncated table count");
    let num_tables = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;

    let mut tables = BTreeMap::new();

    for _ in 0..num_tables {
        anyhow::ensure!(pos + 4 <= data.len(), "truncated table name length");
        let name_len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;

        anyhow::ensure!(pos + name_len <= data.len(), "truncated table name");
        let name = std::str::from_utf8(&data[pos..pos + name_len]).context("invalid table name")?;
        pos += name_len;

        anyhow::ensure!(pos + 8 <= data.len(), "truncated IPC length");
        let ipc_len = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap()) as usize;
        pos += 8;

        anyhow::ensure!(pos + ipc_len <= data.len(), "truncated IPC data");
        let ipc_data = &data[pos..pos + ipc_len];
        pos += ipc_len;

        let cursor = Cursor::new(ipc_data);
        let reader = FileReader::try_new(cursor, None)
            .with_context(|| format!("open IPC reader for {}", name))?;

        let mut combined: Option<RecordBatch> = None;
        for batch_result in reader {
            let batch = batch_result.with_context(|| format!("read IPC batch for {}", name))?;
            if batch.num_rows() == 0 {
                continue;
            }
            combined = Some(match combined {
                None => batch,
                Some(prev) => arrow::compute::concat_batches(&prev.schema(), &[prev, batch])
                    .with_context(|| format!("concat batches for {}", name))?,
            });
        }

        let static_name: &'static str = hypersync_solana_schema::TABLE_NAMES
            .iter()
            .find(|&&n| n == name)
            .copied()
            .unwrap_or_else(|| Box::leak(name.to_owned().into_boxed_str()));

        if let Some(batch) = combined {
            tables.insert(static_name, batch);
        } else {
            let schema = hypersync_solana_schema::schema_for_table(name).unwrap_or_else(|| {
                arrow::datatypes::SchemaRef::new(arrow::datatypes::Schema::empty())
            });
            tables.insert(static_name, RecordBatch::new_empty(schema));
        }
    }

    Ok(QueryResponse {
        next_slot,
        rollback_guard,
        data: ArrowResponseData { tables },
        response_bytes,
    })
}

/// Appends `b` to `a`, matching columns by name and null-filling a column that
/// only one of them has.
///
/// A server leaves out a column that its stored files predate, so the pages of
/// one query can differ. `concat_batches` alone matches by position: it would
/// drop the extra column or panic on the missing one.
pub(crate) fn merge_batches(a: &RecordBatch, b: &RecordBatch) -> Result<RecordBatch> {
    if a.schema().fields() == b.schema().fields() {
        return Ok(arrow::compute::concat_batches(&a.schema(), [a, b])?);
    }
    let schema = Arc::new(Schema::try_merge([
        a.schema().as_ref().clone(),
        b.schema().as_ref().clone(),
    ])?);
    let align = |batch: &RecordBatch| {
        let columns = schema
            .fields()
            .iter()
            .map(|field| match batch.column_by_name(field.name()) {
                Some(column) => column.clone(),
                None => new_null_array(field.data_type(), batch.num_rows()),
            })
            .collect();
        RecordBatch::try_new(schema.clone(), columns)
    };
    let (a, b) = (align(a)?, align(b)?);
    Ok(arrow::compute::concat_batches(&schema, [&a, &b])?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Array, ArrayRef, UInt64Array};

    #[test]
    fn merge_keeps_a_column_only_one_page_has() {
        let column = |values: Vec<Option<u64>>| Arc::new(UInt64Array::from(values)) as ArrayRef;
        let old = RecordBatch::try_from_iter_with_nullable([("slot", column(vec![Some(1)]), true)])
            .unwrap();
        let new = RecordBatch::try_from_iter_with_nullable([
            ("slot", column(vec![Some(2)]), true),
            ("priority_fee", column(vec![Some(5000)]), true),
        ])
        .unwrap();
        for (a, b, slots, fees) in [
            (&old, &new, [1, 2], [None, Some(5000)]),
            (&new, &old, [2, 1], [Some(5000), None]),
        ] {
            let merged = merge_batches(a, b).unwrap();
            let read = |name: &str| {
                let c = merged.column_by_name(name).unwrap();
                let c = c.as_any().downcast_ref::<UInt64Array>().unwrap();
                c.iter().collect::<Vec<_>>()
            };
            assert_eq!(read("slot"), slots.map(Some));
            assert_eq!(read("priority_fee"), fees);
        }
    }
}
