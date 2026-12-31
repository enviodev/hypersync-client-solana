//! `collect_arrow` over pages that disagree on columns: a server leaves out a
//! column that its stored files predate.

use std::sync::Arc;

use arrow::array::{Array, ArrayRef, UInt64Array};
use arrow::ipc::writer::StreamWriter;
use arrow::record_batch::RecordBatch;
use hypersync_client_solana::config::{ClientConfig, StreamConfig};
use hypersync_client_solana::Client;
use hypersync_solana_net_types::query::SolanaQuery;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// A response with one transaction at `slot`.
fn page(slot: u64, priority_fee: Option<u64>) -> Vec<u8> {
    let column = |v: u64| Arc::new(UInt64Array::from(vec![Some(v)])) as ArrayRef;
    let mut columns = vec![("slot", column(slot), true)];
    columns.extend(priority_fee.map(|fee| ("priority_fee", column(fee), true)));
    let batch = RecordBatch::try_from_iter_with_nullable(columns).unwrap();
    let mut ipc = Vec::new();
    let mut writer = StreamWriter::try_new(&mut ipc, &batch.schema()).unwrap();
    writer.write(&batch).unwrap();
    writer.finish().unwrap();
    drop(writer);

    let name = "transactions";
    let mut body = (slot + 1).to_le_bytes().to_vec();
    body.extend(0u32.to_le_bytes()); // no rollback guard
    body.extend(1u32.to_le_bytes());
    body.extend((name.len() as u32).to_le_bytes());
    body.extend(name.as_bytes());
    body.extend((ipc.len() as u64).to_le_bytes());
    body.extend(ipc);
    zstd::encode_all(&body[..], 1).unwrap()
}

/// Answers one request per connection, in order.
async fn serve(pages: [Vec<u8>; 2]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        for body in pages {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                assert!(stream.read_buf(&mut request).await.unwrap() > 0);
                let text = String::from_utf8_lossy(&request).to_lowercase();
                let Some((head, sent)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let length = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .unwrap();
                if sent.len() >= length.trim().parse().unwrap() {
                    break;
                }
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nx-hypersync-arrow-layout: 2\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
        }
    });
    url
}

#[tokio::test]
async fn collect_keeps_a_column_only_one_page_has() {
    for fees in [[None, Some(5000)], [Some(5000), None]] {
        let url = serve([page(10, fees[0]), page(11, fees[1])]).await;
        let client = Client::new(ClientConfig {
            url,
            max_num_retries: 0,
            ..Default::default()
        })
        .unwrap();
        let query = SolanaQuery {
            from_slot: 10,
            to_slot: Some(12),
            ..Default::default()
        };
        let config = StreamConfig {
            concurrency: 1,
            ..Default::default()
        };
        let response = Arc::new(client).collect_arrow(query, config).await.unwrap();
        let merged = response.data.tables["transactions"]
            .column_by_name("priority_fee")
            .expect("column survives the merge");
        let merged = merged.as_any().downcast_ref::<UInt64Array>().unwrap();
        assert_eq!(merged.iter().collect::<Vec<_>>(), fees);
    }
}
