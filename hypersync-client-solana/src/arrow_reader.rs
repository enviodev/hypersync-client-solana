use std::collections::BTreeMap;
use std::io::{Cursor, Read};

use anyhow::{anyhow, ensure, Context, Result};
use arrow::ipc::reader::StreamReader;
use arrow::record_batch::RecordBatch;

use crate::types::{ArrowResponseData, QueryResponse};

/// Largest body a response may decompress to. The largest real ones are a few
/// hundred MB; this only stops a broken or hostile one from eating all memory.
const MAX_DECOMPRESSED_BYTES: u64 = 1 << 30;

/// Decode a layout 2 response from the server into a `QueryResponse`.
///
/// The body is one zstd frame around:
/// ```text
/// [next_slot: u64 LE][guard_len: u32 LE][guard: JSON, guard_len bytes]
/// [num_tables: u32 LE]
/// For each table:
///   [name_len: u32 LE][name: UTF-8][ipc_len: u64 LE][ipc_data: Arrow IPC stream]
/// ```
///
/// `guard_len` is 0 when the server has no rollback guard to attach (its
/// in-memory window is empty). The columns are those of
/// [`hypersync_solana_schema::layout2`].
pub fn decode_response(body: &[u8]) -> Result<QueryResponse> {
    let response_bytes = body.len();
    let data = &decompress(body, MAX_DECOMPRESSED_BYTES)?[..];
    let mut pos = 0;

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

        let reader = StreamReader::try_new(Cursor::new(ipc_data), None)
            .with_context(|| format!("open IPC stream of {name}"))?;
        let mut batches = reader
            .filter(|batch| !matches!(batch, Ok(b) if b.num_rows() == 0))
            .collect::<Result<Vec<RecordBatch>, _>>()
            .with_context(|| format!("read IPC stream of {name}"))?;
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
            let schema =
                hypersync_solana_schema::layout2::schema_for_table(name).unwrap_or_else(|| {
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

fn decompress(body: &[u8], limit: u64) -> Result<Vec<u8>> {
    let too_large = || anyhow!("response decompresses to more than {limit} bytes");
    let announced = zstd::zstd_safe::get_frame_content_size(body)
        .map_err(|_| anyhow!("response is not zstd"))?
        .unwrap_or(0);
    ensure!(announced <= limit, too_large());
    let mut out = Vec::with_capacity(usize::try_from(announced)?);
    zstd::stream::read::Decoder::with_buffer(body)
        .context("open zstd frame")?
        .take(limit + 1)
        .read_to_end(&mut out)
        .context("decompress response")?;
    ensure!(out.len() as u64 <= limit, too_large());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decompression_is_limited() {
        let data = vec![7u8; 1000];
        // `encode_all` does not announce the size, `bulk::compress` does.
        for body in [
            zstd::encode_all(&data[..], 1).unwrap(),
            zstd::bulk::compress(&data, 1).unwrap(),
        ] {
            assert_eq!(decompress(&body, 1000).unwrap(), data);
            let err = decompress(&body, 999).unwrap_err().to_string();
            assert!(err.contains("more than 999 bytes"), "{err}");
            assert!(decompress(&body[..body.len() - 1], 1000).is_err(), "cut");
        }
        assert!(decompress(&data, 1000).is_err(), "not zstd");
    }
}
