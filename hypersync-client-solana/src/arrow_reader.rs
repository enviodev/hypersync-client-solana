use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::sync::Arc;

use anyhow::{anyhow, ensure, Context, Result};
use arrow::datatypes::Schema;
use arrow::ipc::reader::StreamReader;
use arrow::record_batch::RecordBatch;

use crate::types::{ArrowResponseData, QueryResponse};

/// Largest body a response may decompress to. The largest real ones are a few
/// hundred MB; this only stops a broken or hostile one from eating all memory.
const MAX_DECOMPRESSED_BYTES: u64 = 1 << 30;

/// Decode a layout 2 response from the server into a `QueryResponse`.
///
/// The body is one zstd frame around one or more bundles, back to back until
/// the end of the data. Each covers the complete slots from the previous one's
/// `next_slot` (the query's `from_slot` for the first) up to its own:
/// ```text
/// [next_slot: u64 LE][guard_len: u32 LE][guard: JSON, guard_len bytes]
/// [num_tables: u32 LE]
/// For each table:
///   [name_len: u32 LE][name: UTF-8][ipc_len: u64 LE][ipc_data: Arrow IPC stream]
/// ```
///
/// `guard_len` is 0 when the server has no rollback guard to attach (its
/// in-memory window is empty). A table missing from a bundle has no rows there.
/// The columns are those of [`hypersync_solana_schema::layout2`].
///
/// The bundles come back as one response: the last `next_slot`, the latest
/// guard, and each table's rows in order. A body that ends anywhere but after a
/// whole bundle is an error.
pub fn decode_response(body: &[u8]) -> Result<QueryResponse> {
    let data = decompress(body, MAX_DECOMPRESSED_BYTES)?;
    let mut rest = Rest(&data);
    ensure!(!rest.0.is_empty(), "response holds no data");

    let mut next_slot = 0;
    let mut rollback_guard = None;
    let mut batches: BTreeMap<&str, Vec<RecordBatch>> = BTreeMap::new();
    while !rest.0.is_empty() {
        let bundle_next_slot = rest.u64("next slot")?;
        ensure!(
            bundle_next_slot >= next_slot,
            "next slot goes back from {next_slot} to {bundle_next_slot}"
        );
        next_slot = bundle_next_slot;
        let guard_len = rest.u32("rollback guard length")?;
        let guard = rest.take(guard_len, "rollback guard")?;
        if !guard.is_empty() {
            rollback_guard = Some(serde_json::from_slice(guard).context("parse rollback guard")?);
        }
        for _ in 0..rest.u32("table count")? {
            let name_len = rest.u32("table name length")?;
            let name = std::str::from_utf8(rest.take(name_len, "table name")?)
                .context("invalid table name")?;
            let ipc_len = usize::try_from(rest.u64("IPC length")?).context("IPC length")?;
            let ipc_data = rest.take(ipc_len, "IPC data")?;
            let table = batches.entry(name).or_default();
            let reader = StreamReader::try_new(Cursor::new(ipc_data), None)
                .with_context(|| format!("open IPC stream of {name}"))?;
            for batch in reader {
                let batch = batch.with_context(|| format!("read IPC stream of {name}"))?;
                if batch.num_rows() > 0 {
                    table.push(batch);
                }
            }
        }
    }

    let tables = batches
        .into_iter()
        .map(|(name, batches)| {
            let static_name: &'static str = hypersync_solana_schema::TABLE_NAMES
                .iter()
                .find(|&&n| n == name)
                .copied()
                .unwrap_or_else(|| Box::leak(name.to_owned().into_boxed_str()));
            let batch = join(name, batches).with_context(|| format!("join batches of {name}"))?;
            Ok((static_name, batch))
        })
        .collect::<Result<_>>()?;

    Ok(QueryResponse {
        next_slot,
        rollback_guard,
        data: ArrowResponseData { tables },
        response_bytes: body.len(),
    })
}

/// A table's batches as one, copied once however many there are.
fn join(table: &str, mut batches: Vec<RecordBatch>) -> Result<RecordBatch> {
    if batches.len() == 1 {
        return Ok(batches.remove(0));
    }
    let Some(first) = batches.first() else {
        let schema = hypersync_solana_schema::layout2::schema_for_table(table)
            .unwrap_or_else(|| Arc::new(Schema::empty()));
        return Ok(RecordBatch::new_empty(schema));
    };
    let schema = first.schema();
    // Columns are joined by position, so another order would mix them up.
    ensure!(
        batches
            .iter()
            .all(|b| b.schema().fields() == schema.fields()),
        "the bundles have different columns"
    );
    Ok(arrow::compute::concat_batches(&schema, &batches)?)
}

/// What is left to read of the decompressed data.
struct Rest<'a>(&'a [u8]);

impl<'a> Rest<'a> {
    fn take(&mut self, len: usize, what: &str) -> Result<&'a [u8]> {
        ensure!(len <= self.0.len(), "truncated {what}");
        let (taken, left) = self.0.split_at(len);
        self.0 = left;
        Ok(taken)
    }

    fn u32(&mut self, what: &str) -> Result<usize> {
        let bytes = self.take(4, what)?.try_into()?;
        Ok(u32::from_le_bytes(bytes) as usize)
    }

    fn u64(&mut self, what: &str) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8, what)?.try_into()?))
    }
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
