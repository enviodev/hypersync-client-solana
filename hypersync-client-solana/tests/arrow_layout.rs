//! Reading Arrow layout 2 through the public API. The fixtures are one response
//! encoded twice by the server: `layout2.bin` as this client reads it, and
//! `layout1.bin` in the stored text types, to check the values against. Its rows
//! are real, from two sources (nulls, empty lists, `legacy` and version 1
//! transactions), and one table is empty.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::{Arc, Mutex};

use arrow::datatypes::{DataType, SchemaRef};
use arrow::ipc::reader::FileReader;
use hypersync_client_solana::config::{ClientConfig, StreamConfig};
use hypersync_client_solana::simple_types::SolanaResponse;
use hypersync_client_solana::Client;
use hypersync_solana_net_types::query::SolanaQuery;
use hypersync_solana_schema::layout2::schema_for_table;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const LAYOUT_1: &[u8] = include_bytes!("fixtures/layout1.bin");
const LAYOUT_2: &[u8] = include_bytes!("fixtures/layout2.bin");

/// Columns added after the fixtures were recorded, so they are not in them. The
/// empty `rewards` table comes from the schema and has its newest column.
const NEWER_THAN_FIXTURE: [(&str, &str); 4] = [
    ("transactions", "priority_fee"),
    ("transactions", "compute_unit_limit"),
    ("transactions", "loaded_accounts_data_size_limit"),
    ("transactions", "heap_size"),
];

/// What the server sends: the layout header, if any, and the body.
type Page = (Option<&'static str>, Vec<u8>);

/// The fixture with another `next_slot`.
fn page(next_slot: u64) -> Page {
    let mut body = zstd::decode_all(LAYOUT_2).unwrap();
    body[..8].copy_from_slice(&next_slot.to_le_bytes());
    (Some("2"), zstd::encode_all(&body[..], 1).unwrap())
}

/// Answers the nth request with the nth page.
async fn client_of(pages: Vec<Page>) -> Arc<Client> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let pages = Arc::new(Mutex::new(pages.into_iter()));
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            // Every request here ends in the JSON body's closing brace.
            while !request.ends_with(b"}") {
                let read = stream.read(&mut chunk).await.unwrap();
                request.extend_from_slice(&chunk[..read]);
            }
            let (layout, body) = pages.lock().unwrap().next().expect("a page is left");
            let layout = layout.map_or(String::new(), |v| {
                format!("x-hypersync-arrow-layout: {v}\r\n")
            });
            let head = format!(
                "HTTP/1.1 200 OK\r\n{layout}content-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    let config = ClientConfig {
        url,
        ..Default::default()
    };
    Arc::new(Client::new(config).unwrap())
}

fn query(to_slot: u64) -> SolanaQuery {
    SolanaQuery {
        to_slot: Some(to_slot),
        include_all_blocks: true,
        ..Default::default()
    }
}

fn take<'a>(rest: &mut &'a [u8], len: usize) -> &'a [u8] {
    let (taken, left) = rest.split_at(len);
    *rest = left;
    taken
}

fn number(rest: &mut &[u8], len: usize) -> usize {
    let bytes = take(rest, len).iter().rev();
    bytes.fold(0, |n, b| (n << 8) | usize::from(*b))
}

/// Every table of the text fixture as JSON rows, without nulls.
fn expected_rows() -> BTreeMap<String, Vec<Value>> {
    let mut rest = &LAYOUT_1[12..]; // next_slot, and a guard length of 0
    (0..number(&mut rest, 4))
        .map(|_| {
            let len = number(&mut rest, 4);
            let name = String::from_utf8(take(&mut rest, len).to_vec()).unwrap();
            let len = number(&mut rest, 8);
            let file = FileReader::try_new(Cursor::new(take(&mut rest, len)), None).unwrap();
            let mut json = arrow::json::ArrayWriter::new(Vec::new());
            for batch in file {
                json.write(&batch.unwrap()).unwrap();
            }
            json.finish().unwrap();
            let json = json.into_inner();
            let rows = match json.is_empty() {
                true => Vec::new(),
                false => serde_json::from_slice(&json).unwrap(),
            };
            (name, rows)
        })
        .collect()
}

/// A typed row in the same form: no nulls, and raw bytes as hex.
fn typed_row(row: impl serde::Serialize) -> Value {
    let Value::Object(mut row) = serde_json::to_value(row).unwrap() else {
        panic!("a row is an object");
    };
    row.retain(|_, v| !v.is_null());
    for name in ["data", "d1", "d2", "d4", "d8"] {
        if let Some(bytes) = row.get_mut(name) {
            let hex = bytes.as_array().unwrap().iter();
            let hex = hex.map(|b| format!("{:02x}", b.as_u64().unwrap()));
            *bytes = hex.collect::<String>().into();
        }
    }
    row.into()
}

fn typed_rows(resp: SolanaResponse) -> BTreeMap<String, Vec<Value>> {
    macro_rules! tables {
        ($($table:ident),*) => {
            [$((
                stringify!($table).to_owned(),
                resp.$table.into_iter().map(typed_row).collect(),
            )),*]
        };
    }
    tables!(
        blocks,
        transactions,
        instruction_calls,
        logs,
        account_activity,
        rewards
    )
    .into()
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_rows_have_the_stored_values() {
    let client = client_of(vec![page(10)]).await;
    let resp = client.get(&query(10)).await.unwrap();
    assert_eq!(
        (resp.next_slot, resp.response_bytes),
        (10, page(10).1.len())
    );
    let expected = expected_rows();
    assert!(expected["rewards"].is_empty() && !expected["transactions"].is_empty());
    assert_eq!(typed_rows(resp), expected);
}

/// The schema crate's types, in the order and with the names it gives them, then
/// the columns the server computes.
#[tokio::test(flavor = "multi_thread")]
async fn arrow_tables_have_the_documented_types() {
    let client = client_of(vec![page(10)]).await;
    let tables = client.get_arrow(&query(10)).await.unwrap().data.tables;
    let types = |schema: SchemaRef| -> Vec<(String, DataType)> {
        let fields = schema.fields().iter();
        fields
            .map(|f| (f.name().clone(), f.data_type().clone()))
            .collect()
    };
    for name in hypersync_solana_schema::TABLE_NAMES {
        let mut expected = types(schema_for_table(name).unwrap());
        expected.retain(|(column, _)| !NEWER_THAN_FIXTURE.contains(&(*name, column.as_str())));
        match *name {
            "transactions" => {
                expected.push(("transaction_id".into(), DataType::FixedSizeBinary(64)))
            }
            "account_activity" => expected.push(("token_state".into(), DataType::UInt8)),
            _ => {}
        }
        assert_eq!(types(tables[name].schema()), expected, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_merge() {
    let pages = || vec![page(10), page(20), page(30)];
    let bytes: usize = pages().iter().map(|(_, body)| body.len()).sum();
    let config = StreamConfig {
        concurrency: 1,
        batch_size: 30,
        ..Default::default()
    };
    let client = client_of(pages()).await;
    let resp = client.collect(query(30), config.clone()).await.unwrap();
    assert_eq!((resp.next_slot, resp.response_bytes), (30, bytes));
    let expected: BTreeMap<_, _> = expected_rows()
        .into_iter()
        .map(|(name, rows)| (name, [&rows[..]; 3].concat()))
        .collect();
    assert_eq!(typed_rows(resp), expected);

    let client = client_of(pages()).await;
    let resp = client.collect_arrow(query(30), config).await.unwrap();
    assert_eq!((resp.next_slot, resp.response_bytes), (30, bytes));
    let body = zstd::encode_all(&bundle(30, &[], |_| true)[..], 1).unwrap();
    let once = hypersync_client_solana::arrow_reader::decode_response(&body).unwrap();
    assert_eq!(resp.data.tables.len(), once.data.tables.len());
    for (name, batch) in once.data.tables {
        let thrice =
            arrow::compute::concat_batches(&batch.schema(), [&batch, &batch, &batch]).unwrap();
        assert_eq!(resp.data.tables[name], thrice, "{name}");
    }
}

/// Only one page is served, so a retry would fail with another error.
#[tokio::test(flavor = "multi_thread")]
async fn another_layout_is_an_error_that_is_not_retried() {
    for layout in [None, Some("1"), Some("3")] {
        let client = client_of(vec![(layout, LAYOUT_1.to_vec())]).await;
        let error = client.get(&query(10)).await.unwrap_err();
        let error = format!("{error:#}");
        for part in [
            "did not answer in Arrow layout 2",
            "older than layout 2",
            "cannot represent",
        ] {
            assert!(error.contains(part), "{layout:?}: {error}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_response_is_an_error() {
    let (layout, mut body) = page(10);
    body.truncate(body.len() / 2);
    let client = client_of(vec![(layout, body)]).await;
    assert!(client.get_arrow(&query(10)).await.is_err());
}

fn guard(slot: u64) -> Vec<u8> {
    let hash = "11111111111111111111111111111111";
    serde_json::to_vec(&serde_json::json!({
        "slot_number": slot,
        "timestamp": 0,
        "blockhash": hash,
        "first_slot_number": 0,
        "first_previous_blockhash": hash,
    }))
    .unwrap()
}

/// The fixture's bundle with another `next_slot`, a guard, and only the tables
/// `keep` names.
fn bundle(next_slot: u64, guard: &[u8], keep: impl Fn(&str) -> bool) -> Vec<u8> {
    let fixture = zstd::decode_all(LAYOUT_2).unwrap();
    let mut rest = &fixture[12..]; // next_slot, and a guard length of 0
    let mut count = 0u32;
    let mut tables = Vec::new();
    for _ in 0..number(&mut rest, 4) {
        let start = rest;
        let len = number(&mut rest, 4);
        let name = std::str::from_utf8(take(&mut rest, len)).unwrap();
        let len = number(&mut rest, 8);
        take(&mut rest, len);
        if keep(name) {
            count += 1;
            tables.extend_from_slice(&start[..start.len() - rest.len()]);
        }
    }
    let mut out = next_slot.to_le_bytes().to_vec();
    out.extend_from_slice(&(guard.len() as u32).to_le_bytes());
    out.extend_from_slice(guard);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&tables);
    out
}

/// One zstd frame as a streaming server writes it: no size announced, and
/// flushed after each part. Also returns the length at each flush.
fn streamed(parts: &[Vec<u8>]) -> (Vec<u8>, Vec<usize>) {
    use std::io::Write;
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
    let mut flushed = Vec::new();
    for part in parts {
        encoder.write_all(part).unwrap();
        encoder.flush().unwrap();
        flushed.push(encoder.get_ref().len());
    }
    let body = encoder.finish().unwrap();
    assert!(matches!(
        zstd::zstd_safe::get_frame_content_size(&body),
        Ok(None)
    ));
    (body, flushed)
}

#[tokio::test(flavor = "multi_thread")]
async fn bundles_in_one_response_are_read_as_one() {
    let parts = [
        bundle(10, &guard(1), |_| true),
        bundle(20, &guard(2), |name| name != "logs"),
        // Slots without rows, and no guard: the earlier one still holds.
        bundle(30, &[], |_| false),
        bundle(30, &[], |_| true),
    ];
    let whole = zstd::bulk::compress(&parts.concat(), 1).unwrap();
    for body in [whole, streamed(&parts).0] {
        let bytes = body.len();
        let client = client_of(vec![(Some("2"), body)]).await;
        let resp = client.get(&query(30)).await.unwrap();
        assert_eq!((resp.next_slot, resp.response_bytes), (30, bytes));
        assert_eq!(resp.rollback_guard.as_ref().unwrap().slot_number, 2);
        let expected: BTreeMap<_, _> = expected_rows()
            .into_iter()
            .map(|(name, rows)| {
                let times = if name == "logs" { 2 } else { 3 };
                (name, vec![rows; times].concat())
            })
            .collect();
        assert_eq!(typed_rows(resp), expected);
    }
}

/// Every way to end early or go wrong is an error, never a partial response.
#[test]
fn incomplete_or_inconsistent_bundles_are_errors() {
    use hypersync_client_solana::arrow_reader::decode_response;
    let error = |body: &[u8]| match decode_response(body) {
        Ok(_) => panic!("read as whole"),
        Err(e) => format!("{e:#}"),
    };
    let zip = |data: &[u8]| zstd::encode_all(data, 1).unwrap();
    let first = bundle(10, &guard(1), |name| name == "blocks");
    let second = bundle(20, &guard(2), |name| name == "blocks");
    let both = [&first[..], &second].concat();
    assert_eq!(decode_response(&zip(&both)).unwrap().next_slot, 20);

    assert_eq!(error(&zip(&[])), "response holds no data");
    for cut in first.len() + 1..both.len() {
        let error = error(&zip(&both[..cut]));
        assert!(error.contains("truncated"), "cut at {cut}: {error}");
    }
    let leftover = [&both[..], b"xyz"].concat();
    assert_eq!(error(&zip(&leftover)), "truncated next slot");
    let back = [&second[..], &first].concat();
    assert_eq!(error(&zip(&back)), "next slot goes back from 20 to 10");

    // Whole bundles, but the zstd frame has not ended.
    let (body, flushed) = streamed(&[first, second]);
    for cut in flushed {
        assert!(error(&body[..cut]).contains("decompress"), "cut at {cut}");
    }
}

/// Bundles are joined by column name: another order must not mix columns up, a
/// column only one has is null in the other, and two types of one are an error.
#[test]
fn bundles_with_different_columns_are_joined_by_name() {
    use arrow::array::{ArrayRef, AsArray, StringArray, UInt64Array};
    use arrow::datatypes::UInt64Type;
    use arrow::ipc::writer::StreamWriter;
    use arrow::record_batch::RecordBatch;
    use hypersync_client_solana::arrow_reader::decode_response;
    let number = |n: u64| Arc::new(UInt64Array::from(vec![n])) as ArrayRef;
    let bundle = |columns: Vec<(&str, ArrayRef)>| {
        let columns = columns.into_iter().map(|(name, c)| (name, c, true));
        let batch = RecordBatch::try_from_iter_with_nullable(columns).unwrap();
        let mut ipc = Vec::new();
        let mut writer = StreamWriter::try_new(&mut ipc, &batch.schema()).unwrap();
        writer.write(&batch).unwrap();
        writer.finish().unwrap();
        drop(writer);
        let mut out = vec![0; 12]; // next_slot, and no guard
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&6u32.to_le_bytes());
        out.extend_from_slice(b"blocks");
        out.extend_from_slice(&(ipc.len() as u64).to_le_bytes());
        out.extend_from_slice(&ipc);
        out
    };
    let decode =
        |parts: [Vec<u8>; 2]| decode_response(&zstd::encode_all(&parts.concat()[..], 1).unwrap());

    let joined = decode([
        bundle(vec![("slot", number(2)), ("parent_slot", number(1))]),
        bundle(vec![
            ("parent_slot", number(2)),
            ("slot", number(3)),
            ("block_height", number(9)),
        ]),
    ])
    .unwrap();
    let values = |name| {
        let column = joined.data.tables["blocks"].column_by_name(name).unwrap();
        column
            .as_primitive::<UInt64Type>()
            .iter()
            .collect::<Vec<_>>()
    };
    assert_eq!(values("slot"), [Some(2), Some(3)]);
    assert_eq!(values("parent_slot"), [Some(1), Some(2)]);
    assert_eq!(values("block_height"), [None, Some(9)]);

    let text = Arc::new(StringArray::from(vec!["2"])) as ArrayRef;
    let error = decode([
        bundle(vec![("slot", number(2))]),
        bundle(vec![("slot", text)]),
    ])
    .err()
    .expect("the types differ");
    assert!(
        format!("{error:#}").contains("merge the columns"),
        "{error:#}"
    );
}
