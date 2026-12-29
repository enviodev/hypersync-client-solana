//! Decoding of `/query/arrow` response bodies: batches per table, and buffers
//! compressed or not.

use std::sync::Arc;

use arrow::array::{StringArray, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::ipc::writer::{FileWriter, IpcWriteOptions};
use arrow::ipc::CompressionType;
use arrow::record_batch::RecordBatch;
use hypersync_client_solana::arrow_reader::decode_response;

fn schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("slot", DataType::UInt64, false),
        Field::new("message", DataType::Utf8, true),
    ]))
}

/// `rows` consecutive slots starting at `first`; every third message is null.
fn batch(first: u64, rows: u64) -> RecordBatch {
    let range = first..first + rows;
    RecordBatch::try_new(
        schema(),
        vec![
            Arc::new(UInt64Array::from_iter_values(range.clone())),
            Arc::new(StringArray::from_iter(
                range.map(|s| (s % 3 != 0).then(|| format!("Program log: {s}"))),
            )),
        ],
    )
    .unwrap()
}

/// A response with one `logs` table holding `batches`.
fn response(batches: &[RecordBatch], compression: Option<CompressionType>) -> Vec<u8> {
    let options = IpcWriteOptions::default()
        .try_with_compression(compression)
        .unwrap();
    let mut ipc = Vec::new();
    let mut writer = FileWriter::try_new_with_options(&mut ipc, &schema(), options).unwrap();
    for batch in batches {
        writer.write(batch).unwrap();
    }
    writer.finish().unwrap();
    drop(writer);

    let mut body = Vec::new();
    body.extend_from_slice(&7u64.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&1u32.to_le_bytes());
    body.extend_from_slice(&4u32.to_le_bytes());
    body.extend_from_slice(b"logs");
    body.extend_from_slice(&(ipc.len() as u64).to_le_bytes());
    body.extend_from_slice(&ipc);
    body
}

#[test]
fn compressed_and_uncompressed_responses_decode_to_the_same_rows() {
    // Many small batches, an empty one between them.
    let mut batches: Vec<RecordBatch> = (0..50).map(|i| batch(i * 100, 100)).collect();
    batches.insert(3, batch(0, 0));

    let plain = response(&batches, None);
    let zstd = response(&batches, Some(CompressionType::ZSTD));
    assert!(zstd.len() < plain.len(), "the zstd body is compressed");

    for body in [plain, zstd] {
        let decoded = decode_response(&body).unwrap();
        assert_eq!(decoded.next_slot, 7);
        assert_eq!(decoded.response_bytes, body.len());
        assert_eq!(decoded.data.tables["logs"], batch(0, 5_000));
    }
}

#[test]
fn single_batch_and_empty_tables_decode() {
    for compression in [None, Some(CompressionType::ZSTD)] {
        let one = decode_response(&response(&[batch(0, 10)], compression)).unwrap();
        assert_eq!(one.data.tables["logs"], batch(0, 10));

        let empty = decode_response(&response(&[], compression)).unwrap();
        assert_eq!(empty.data.tables["logs"].num_rows(), 0);
        assert_eq!(
            empty.data.tables["logs"].schema(),
            hypersync_solana_schema::schema_for_table("logs").unwrap()
        );
    }
}
