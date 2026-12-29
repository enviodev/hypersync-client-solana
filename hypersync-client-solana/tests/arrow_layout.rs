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
    let resp = client.collect(query(30), config).await.unwrap();
    assert_eq!((resp.next_slot, resp.response_bytes), (30, bytes));
    let expected: BTreeMap<_, _> = expected_rows()
        .into_iter()
        .map(|(name, rows)| (name, [&rows[..]; 3].concat()))
        .collect();
    assert_eq!(typed_rows(resp), expected);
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
            "turned off",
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
