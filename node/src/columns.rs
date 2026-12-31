//! Turns the byte and code columns of Arrow layout 2 into what JavaScript users
//! get: base58 strings, decimal strings, index arrays and names.

use std::fmt::Write;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use arrow::array::{
    Array, ArrayRef, FixedSizeBinaryArray, ListArray, ListBuilder, StringArray, StringBuilder,
    UInt32Builder, UInt64Array, UInt8Array,
};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use hypersync_solana_net_types::{Address, Signature, TokenState};

use hypersync_solana_schema::layout2::LEGACY_VERSION;

pub fn readable(batch: &RecordBatch) -> Result<RecordBatch> {
    let schema = batch.schema();
    let mut fields = Vec::with_capacity(schema.fields().len());
    let mut columns = Vec::with_capacity(schema.fields().len());
    for (field, column) in schema.fields().iter().zip(batch.columns()) {
        let column = readable_column(field.name(), column)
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

fn readable_column(name: &str, column: &ArrayRef) -> Result<ArrayRef> {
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
    let text_len = if bytes.value_length() == 64 { 88 } else { 44 };
    let mut out = StringBuilder::with_capacity(bytes.len(), bytes.len() * text_len);
    for value in bytes {
        match value {
            None => out.append_null(),
            Some(v) => {
                if let Ok(v) = <[u8; 32]>::try_from(v) {
                    write!(out, "{}", Address(v))?;
                } else if let Ok(v) = <[u8; 64]>::try_from(v) {
                    write!(out, "{}", Signature(v))?;
                } else {
                    bail!("{} bytes is neither an address nor a signature", v.len());
                }
                // Ends the value just written.
                out.append_value("");
            }
        }
    }
    Ok(out.finish())
}

fn unpack_path(packed: &[u8]) -> Vec<u32> {
    packed
        .chunks_exact(2)
        .map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])))
        .take_while(|place| *place != 0)
        .map(|place| place - 1)
        .collect()
}

fn version_text(code: u8) -> String {
    match code {
        LEGACY_VERSION => "legacy".to_owned(),
        number => number.to_string(),
    }
}

fn token_state(code: u8) -> Result<TokenState> {
    TokenState::from_code(code).ok_or_else(|| anyhow!("unknown token_state code {code}"))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use arrow::ipc::reader::FileReader;
    use hypersync_client_solana::arrow_reader::decode_response;

    /// One response encoded twice by the server. JavaScript must get the same
    /// rows as when the client still read the text columns of layout 1.
    #[test]
    fn rows_are_those_of_the_stored_text_columns() {
        let stored = include_bytes!("../../hypersync-client-solana/tests/fixtures/layout1.bin");
        let sent = include_bytes!("../../hypersync-client-solana/tests/fixtures/layout2.bin");

        let tables = decode_response(sent).unwrap().data.tables;
        let mut rest = &stored[12..]; // next_slot, and a guard length of 0
        let mut take = |len: usize| {
            let (taken, left) = rest.split_at(len);
            rest = left;
            taken
        };
        let number = |bytes: &[u8]| bytes.iter().rev().fold(0, |n, b| (n << 8) | *b as usize);
        let count = number(take(4));
        assert_eq!(count, tables.len());
        for _ in 0..count {
            let len = number(take(4));
            let name = std::str::from_utf8(take(len)).unwrap();
            let len = number(take(8));
            let file = FileReader::try_new(Cursor::new(take(len)), None).unwrap();
            let mut expected = Vec::new();
            for batch in file {
                expected.extend(crate::types::json_rows(&batch.unwrap()).unwrap());
            }
            let rows = crate::types::record_batch_to_rows(&tables[name]).unwrap();
            assert_eq!(rows, expected, "{name}");
            assert_eq!(rows.is_empty(), name == "rewards", "{name}");
        }
    }
}
