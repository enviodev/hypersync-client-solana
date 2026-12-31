use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::sync::Arc;

use anyhow::{anyhow, ensure, Context, Result};
use arrow::array::new_null_array;
use arrow::buffer::Buffer;
use arrow::datatypes::{Schema, SchemaRef};
use arrow::ipc::reader::StreamDecoder;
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
    let mut data = Data::open(body, MAX_DECOMPRESSED_BYTES)?;
    ensure!(!data.at_end()?, "response holds no data");

    let mut next_slot = 0;
    let mut rollback_guard = None;
    let mut batches: BTreeMap<String, Vec<RecordBatch>> = BTreeMap::new();
    while !data.at_end()? {
        let bundle_next_slot = data.u64("next slot")?;
        ensure!(
            bundle_next_slot >= next_slot,
            "next slot goes back from {next_slot} to {bundle_next_slot}"
        );
        next_slot = bundle_next_slot;
        let guard_len = data.u32("rollback guard length")?;
        let guard = data.take(guard_len.into(), "rollback guard")?;
        if !guard.is_empty() {
            rollback_guard = Some(serde_json::from_slice(&guard).context("parse rollback guard")?);
        }
        for _ in 0..data.u32("table count")? {
            let name_len = data.u32("table name length")?;
            let name = String::from_utf8(data.take(name_len.into(), "table name")?)
                .context("invalid table name")?;
            let ipc_len = data.u64("IPC length")?;
            let ipc_data = Buffer::from_vec(data.take(ipc_len, "IPC data")?);
            let read =
                read_ipc_stream(ipc_data).with_context(|| format!("read IPC stream of {name}"))?;
            batches.entry(name).or_default().extend(read);
        }
    }

    let tables = batches
        .into_iter()
        .map(|(name, batches)| {
            let static_name: &'static str = hypersync_solana_schema::TABLE_NAMES
                .iter()
                .find(|&&n| n == name)
                .copied()
                .unwrap_or_else(|| Box::leak(name.clone().into_boxed_str()));
            let batch = join(&name, batches).with_context(|| format!("join batches of {name}"))?;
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

/// The batches of `stream` that have rows, laid over it without copying.
fn read_ipc_stream(mut stream: Buffer) -> Result<Vec<RecordBatch>> {
    let mut decoder = StreamDecoder::new();
    let mut batches = Vec::new();
    while !stream.is_empty() {
        let batch = decoder.decode(&mut stream)?;
        batches.extend(batch.filter(|batch| batch.num_rows() > 0));
    }
    decoder.finish()?;
    Ok(batches)
}

/// A table's batches as one, copied once however many there are.
///
/// Columns are matched by name, and one that only some batches have is null in
/// the others: a server leaves out a column that its stored files predate, so
/// the parts of one query can differ.
pub(crate) fn join(table: &str, mut batches: Vec<RecordBatch>) -> Result<RecordBatch> {
    if batches.len() == 1 {
        return Ok(batches.remove(0));
    }
    let Some(first) = batches.first() else {
        let schema = hypersync_solana_schema::layout2::schema_for_table(table)
            .unwrap_or_else(|| Arc::new(Schema::empty()));
        return Ok(RecordBatch::new_empty(schema));
    };
    let mut schema = first.schema();
    if batches
        .iter()
        .any(|b| b.schema().fields() != schema.fields())
    {
        let schemas = batches.iter().map(|b| b.schema().as_ref().clone());
        schema = Arc::new(Schema::try_merge(schemas).context("merge the columns of the parts")?);
        batches = batches
            .iter()
            .map(|batch| align(batch, &schema))
            .collect::<Result<_>>()?;
    }
    Ok(arrow::compute::concat_batches(&schema, &batches)?)
}

/// `batch` with the columns of `schema`, null where it has none.
fn align(batch: &RecordBatch, schema: &SchemaRef) -> Result<RecordBatch> {
    let columns = schema
        .fields()
        .iter()
        .map(|field| match batch.column_by_name(field.name()) {
            Some(column) => column.clone(),
            None => new_null_array(field.data_type(), batch.num_rows()),
        })
        .collect();
    Ok(RecordBatch::try_new(schema.clone(), columns)?)
}

/// The decompressed data, read piece by piece: every table gets memory of its
/// own, which is free again once that table is dropped.
struct Data<'a> {
    unzipped: BufReader<zstd::stream::read::Decoder<'a, &'a [u8]>>,
    /// Bytes that may still be read before the response counts as broken.
    left: u64,
    limit: u64,
}

impl<'a> Data<'a> {
    fn open(body: &'a [u8], limit: u64) -> Result<Self> {
        let announced = zstd::zstd_safe::get_frame_content_size(body)
            .map_err(|_| anyhow!("response is not zstd"))?;
        ensure!(announced.unwrap_or(0) <= limit, too_large(limit));
        let unzipped = zstd::stream::read::Decoder::with_buffer(body).context("open zstd frame")?;
        Ok(Self {
            unzipped: BufReader::new(unzipped),
            left: limit,
            limit,
        })
    }

    /// Whether everything was read. An error if the zstd frame was cut short.
    fn at_end(&mut self) -> Result<bool> {
        let next = self.unzipped.fill_buf().context("decompress response")?;
        Ok(next.is_empty())
    }

    fn take(&mut self, len: u64, what: &str) -> Result<Vec<u8>> {
        self.left = self
            .left
            .checked_sub(len)
            .ok_or_else(|| too_large(self.limit))
            .with_context(|| format!("read {what}"))?;
        let mut out = Vec::with_capacity(usize::try_from(len)?);
        self.unzipped
            .by_ref()
            .take(len)
            .read_to_end(&mut out)
            .context("decompress response")?;
        ensure!(out.len() as u64 == len, "truncated {what}");
        Ok(out)
    }

    fn u32(&mut self, what: &str) -> Result<u32> {
        let bytes = self.take(4, what)?;
        Ok(u32::from_le_bytes(bytes.as_slice().try_into()?))
    }

    fn u64(&mut self, what: &str) -> Result<u64> {
        let bytes = self.take(8, what)?;
        Ok(u64::from_le_bytes(bytes.as_slice().try_into()?))
    }
}

fn too_large(limit: u64) -> anyhow::Error {
    anyhow!("response decompresses to more than {limit} bytes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decompression_is_limited() {
        let data = vec![7u8; 1000];
        let read = |body: &[u8], limit| Data::open(body, limit)?.take(1000, "all");
        // `encode_all` does not announce the size, `bulk::compress` does.
        for body in [
            zstd::encode_all(&data[..], 1).unwrap(),
            zstd::bulk::compress(&data, 1).unwrap(),
        ] {
            assert_eq!(read(&body, 1000).unwrap(), data);
            let err = format!("{:#}", read(&body, 999).unwrap_err());
            assert!(err.contains("more than 999 bytes"), "{err}");
            let mut cut = Data::open(&body[..body.len() - 1], 1000).unwrap();
            assert!(cut.take(1000, "all").is_err() || cut.at_end().is_err());
        }
        assert!(read(&data, 1000).is_err(), "not zstd");
    }
}
