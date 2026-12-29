use std::collections::BTreeMap;
use std::io::Cursor;

use anyhow::{Context, Result};
use arrow::ipc::reader::{FileReader, StreamReader};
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
    decode_bundle(data, read_ipc_file)
}

pub(crate) fn read_ipc_file(ipc: &[u8]) -> Result<Vec<RecordBatch>> {
    let reader = FileReader::try_new(Cursor::new(ipc), None).context("open IPC file")?;
    collect_rows(reader)
}

pub(crate) fn read_ipc_stream(ipc: &[u8]) -> Result<Vec<RecordBatch>> {
    let reader = StreamReader::try_new(Cursor::new(ipc), None).context("open IPC stream")?;
    collect_rows(reader)
}

/// The batches that have rows.
fn collect_rows(
    reader: impl Iterator<Item = Result<RecordBatch, arrow::error::ArrowError>>,
) -> Result<Vec<RecordBatch>> {
    reader
        .filter(|batch| !matches!(batch, Ok(b) if b.num_rows() == 0))
        .collect::<Result<_, _>>()
        .context("read IPC batch")
}

/// Decode the framing documented on [`decode_response`], reading each table's
/// Arrow data with `read_table`.
pub(crate) fn decode_bundle(
    data: &[u8],
    read_table: impl Fn(&[u8]) -> Result<Vec<RecordBatch>>,
) -> Result<QueryResponse> {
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

        let mut batches = read_table(ipc_data).with_context(|| format!("read {name}"))?;
        // One concat for the whole table: joining batch by batch would copy the
        // earlier rows again each time.
        let combined = match batches.as_slice() {
            [] => None,
            [_] => batches.pop(),
            [first, ..] => Some(
                arrow::compute::concat_batches(&first.schema(), &batches)
                    .with_context(|| format!("concat batches for {}", name))?,
            ),
        };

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
