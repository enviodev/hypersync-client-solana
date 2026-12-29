//! Arrow layout 2, the compact form of a response: one zstd frame around the
//! framing of [`arrow_reader`], with each table as an Arrow IPC stream and these
//! columns retyped from `hypersync_solana_schema`:
//!
//! - addresses, blockhashes, signatures: their 32 or 64 bytes, also in lists
//! - `pre_token_balance`, `post_token_balance`: `UInt64`
//! - `instruction_address`: nine little-endian `u16`, each index + 1, unused
//!   places 0
//! - `token_state`: [`TokenState::code`]
//! - `version`: the number, or 255 for `legacy`
//!
//! Only the response header says which layout a body has.

use std::io::Read;
use std::sync::Arc;

use anyhow::{anyhow, bail, ensure, Context, Result};
use arrow::array::{
    Array, ArrayRef, FixedSizeBinaryArray, ListArray, ListBuilder, StringArray, StringBuilder,
    UInt32Builder, UInt64Array, UInt8Array,
};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use hypersync_solana_net_types::{Address, Signature, TokenState};

use crate::arrow_reader::{decode_bundle, read_ipc_stream};
use crate::types::QueryResponse;

/// Header naming the layout, on requests and on layout 2 responses.
pub(crate) const HEADER: &str = "x-hypersync-arrow-layout";
pub(crate) const HEADER_VALUE: &str = "2";

/// Largest body a response may decompress to. The largest real ones are a few
/// hundred MB; this only stops a broken or hostile one from eating all memory.
const MAX_DECOMPRESSED_BYTES: u64 = 1 << 30;

const LEGACY_VERSION: u8 = 255;

/// Decode a layout 2 body, leaving the columns in their layout 2 types.
pub(crate) fn decode_response(body: &[u8]) -> Result<QueryResponse> {
    let mut resp = decode_bundle(&decompress(body, MAX_DECOMPRESSED_BYTES)?, read_ipc_stream)?;
    resp.response_bytes = body.len();
    Ok(resp)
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

pub(crate) fn unpack_path(packed: &[u8]) -> Vec<u32> {
    packed
        .chunks_exact(2)
        .map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])))
        .take_while(|place| *place != 0)
        .map(|place| place - 1)
        .collect()
}

pub(crate) fn version_text(code: u8) -> String {
    match code {
        LEGACY_VERSION => "legacy".to_owned(),
        number => number.to_string(),
    }
}

pub(crate) fn token_state(code: u8) -> Result<TokenState> {
    TokenState::from_code(code).ok_or_else(|| anyhow!("unknown token_state code {code}"))
}

/// Give every column its `hypersync_solana_schema` type again, so users of the
/// raw Arrow tables never see the difference.
pub(crate) fn to_layout_1(resp: &mut QueryResponse) -> Result<()> {
    for (name, batch) in resp.data.tables.iter_mut() {
        *batch = batch_to_layout_1(batch).with_context(|| format!("convert {name}"))?;
    }
    Ok(())
}

fn batch_to_layout_1(batch: &RecordBatch) -> Result<RecordBatch> {
    let schema = batch.schema();
    let mut fields = Vec::with_capacity(schema.fields().len());
    let mut columns = Vec::with_capacity(schema.fields().len());
    for (field, column) in schema.fields().iter().zip(batch.columns()) {
        let column = column_to_layout_1(field.name(), column)
            .with_context(|| format!("column {}", field.name()))?;
        fields.push(Field::new(
            field.name(),
            column.data_type().clone(),
            field.is_nullable(),
        ));
        columns.push(column);
    }
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).context("build batch")
}

fn column_to_layout_1(name: &str, column: &ArrayRef) -> Result<ArrayRef> {
    let any = column.as_any();
    if let Some(bytes) = any.downcast_ref::<FixedSizeBinaryArray>() {
        return Ok(match bytes.value_length() {
            18 => Arc::new(path_lists(bytes)),
            32 | 64 => Arc::new(base58_text(bytes)?),
            _ => column.clone(),
        });
    }
    if let Some(list) = any.downcast_ref::<ListArray>() {
        let Some(bytes) = list.values().as_any().downcast_ref() else {
            return Ok(column.clone());
        };
        let item = Field::new_list_field(DataType::Utf8, true);
        let text = Arc::new(base58_text(bytes)?);
        return Ok(Arc::new(ListArray::try_new(
            Arc::new(item),
            list.offsets().clone(),
            text,
            list.nulls().cloned(),
        )?));
    }
    Ok(match name {
        "pre_token_balance" | "post_token_balance" => {
            let amounts = any.downcast_ref::<UInt64Array>().context("not u64")?;
            let text = amounts.iter().map(|v| v.map(|v| v.to_string()));
            Arc::new(text.collect::<StringArray>())
        }
        "token_state" => {
            let codes = any.downcast_ref::<UInt8Array>().context("not u8")?;
            let states = codes.iter().map(|code| code.map(token_state).transpose());
            let states = states.collect::<Result<Vec<_>>>()?;
            let text = states.iter().map(|s| s.as_ref().map(TokenState::as_str));
            Arc::new(text.collect::<StringArray>())
        }
        "version" => {
            let codes = any.downcast_ref::<UInt8Array>().context("not u8")?;
            let text = codes.iter().map(|code| code.map(version_text));
            Arc::new(text.collect::<StringArray>())
        }
        _ => column.clone(),
    })
}

fn path_lists(packed: &FixedSizeBinaryArray) -> ListArray {
    let mut out = ListBuilder::new(UInt32Builder::new());
    for path in packed {
        if let Some(path) = path {
            out.values().append_slice(&unpack_path(path));
        }
        out.append(path.is_some());
    }
    out.finish()
}

fn base58_text(bytes: &FixedSizeBinaryArray) -> Result<StringArray> {
    let mut out = StringBuilder::with_capacity(bytes.len(), bytes.len() * 44);
    for value in bytes {
        match value {
            None => out.append_null(),
            Some(v) => {
                if let Ok(v) = <[u8; 32]>::try_from(v) {
                    out.append_value(Address(v).to_string());
                } else if let Ok(v) = <[u8; 64]>::try_from(v) {
                    out.append_value(Signature(v).to_string());
                } else {
                    bail!("{} bytes is neither an address nor a signature", v.len());
                }
            }
        }
    }
    Ok(out.finish())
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
