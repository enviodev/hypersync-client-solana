//! Reading both Arrow layouts through the public API. The fixtures are one
//! response encoded twice by the server: real rows from two sources (nulls,
//! empty lists, `legacy` and version 1 transactions) and an empty table.

use std::sync::{Arc, Mutex};

use arrow::record_batch::RecordBatch;
use hypersync_client_solana::arrow_reader::decode_response;
use hypersync_client_solana::config::{ClientConfig, StreamConfig};
use hypersync_client_solana::from_arrow;
use hypersync_client_solana::simple_types::SolanaResponse;
use hypersync_client_solana::Client;
use hypersync_solana_net_types::query::SolanaQuery;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const LAYOUT_1: &[u8] = include_bytes!("fixtures/layout1.bin");
const LAYOUT_2: &[u8] = include_bytes!("fixtures/layout2.bin");
/// `next_slot` of both fixtures.
const NEXT_SLOT: u64 = 492_599_153;

/// What the server sends: the layout header, if any, and the body.
type Page = (Option<&'static str>, Vec<u8>);

/// The fixture with another `next_slot`, in the given layout.
fn page(layout: u8, next_slot: u64) -> Page {
    match layout {
        1 => {
            let mut body = LAYOUT_1.to_vec();
            body[..8].copy_from_slice(&next_slot.to_le_bytes());
            (None, body)
        }
        _ => {
            let mut body = zstd::decode_all(LAYOUT_2).unwrap();
            body[..8].copy_from_slice(&next_slot.to_le_bytes());
            (Some("2"), zstd::encode_all(&body[..], 1).unwrap())
        }
    }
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
        max_num_retries: 0,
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

fn expected_tables() -> Vec<(&'static str, RecordBatch)> {
    let tables = decode_response(LAYOUT_1).unwrap().data.tables;
    tables.into_iter().collect()
}

fn assert_rows(got: &SolanaResponse, pages: usize) {
    let tables = decode_response(LAYOUT_1).unwrap().data.tables;
    macro_rules! check {
        ($($field:ident: $decode:ident),*) => {$(
            let expected = from_arrow::$decode(&tables[stringify!($field)]).unwrap();
            assert_eq!(got.$field, vec![expected; pages].concat(), stringify!($field));
        )*};
    }
    check!(
        blocks: blocks_from_arrow,
        transactions: transactions_from_arrow,
        instruction_calls: instruction_calls_from_arrow,
        logs: logs_from_arrow,
        account_activity: account_activity_from_arrow,
        rewards: rewards_from_arrow
    );
    assert!(got.rewards.is_empty() && !got.transactions.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn arrow_users_see_the_same_tables_from_either_layout() {
    for layout in [1, 2] {
        let client = client_of(vec![page(layout, NEXT_SLOT)]).await;
        let resp = client.get_arrow(&query(NEXT_SLOT)).await.unwrap();
        assert_eq!(resp.next_slot, NEXT_SLOT);
        assert_eq!(resp.response_bytes, page(layout, NEXT_SLOT).1.len());
        let tables: Vec<_> = resp.data.tables.into_iter().collect();
        assert_eq!(tables, expected_tables(), "layout {layout}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_rows_are_the_same_from_either_layout() {
    for layout in [1, 2] {
        let client = client_of(vec![page(layout, NEXT_SLOT)]).await;
        assert_rows(&client.get(&query(NEXT_SLOT)).await.unwrap(), 1);
    }
}

/// The server can send any single page in layout 1.
#[tokio::test(flavor = "multi_thread")]
async fn pages_in_different_layouts_merge() {
    let pages = || vec![page(2, 10), page(1, 20), page(2, 30)];
    let bytes: usize = pages().iter().map(|(_, body)| body.len()).sum();
    let config = || StreamConfig {
        concurrency: 1,
        batch_size: 30,
        ..Default::default()
    };

    let client = client_of(pages()).await;
    let rows = client.collect(query(30), config()).await.unwrap();
    assert_eq!((rows.next_slot, rows.response_bytes), (30, bytes));
    assert_rows(&rows, 3);

    let client = client_of(pages()).await;
    let arrow = client.collect_arrow(query(30), config()).await.unwrap();
    for (name, table) in expected_tables() {
        let expected =
            arrow::compute::concat_batches(&table.schema(), [&table, &table, &table]).unwrap();
        assert_eq!(arrow.data.tables[name], expected, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_or_mislabelled_response_is_an_error() {
    let (header, body) = page(2, NEXT_SLOT);
    for bad in [
        (header, body[..body.len() / 2].to_vec()),
        (header, LAYOUT_1.to_vec()),
        (None, body),
    ] {
        let client = client_of(vec![bad]).await;
        assert!(client.get_arrow(&query(NEXT_SLOT)).await.is_err());
    }
}
