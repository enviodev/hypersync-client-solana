//! Round-trip tests: build synthetic Arrow `RecordBatch`es matching the
//! `hypersync_solana_schema::layout2` shapes, decode them with `from_arrow`, assert the
//! resulting structs match the inputs.

use std::sync::Arc;

use arrow::array::{
    BinaryArray, BooleanArray, FixedSizeBinaryArray, Int64Array, ListArray, StringArray,
    UInt16Array, UInt32Array, UInt64Array, UInt8Array,
};
use arrow::buffer::OffsetBuffer;
use arrow::datatypes::{DataType, Field};
use arrow::record_batch::RecordBatch;

use hypersync_client_solana::from_arrow::*;
use hypersync_client_solana::simple_types::{Address, Hash, LogKind, Signature, TokenState};
use hypersync_solana_schema as schema;

fn addr(n: u8) -> Address {
    Address([n; 32])
}

fn hash(n: u8) -> Hash {
    Hash([n; 32])
}

fn sig(n: u8) -> Signature {
    Signature([n; 64])
}

fn ids<const N: usize>(values: Vec<impl Into<Option<[u8; N]>>>) -> FixedSizeBinaryArray {
    let values = values.into_iter().map(Into::into);
    FixedSizeBinaryArray::try_from_sparse_iter_with_size(values, N as i32).unwrap()
}

/// `instruction_address` values, packed by hand.
fn paths(values: Vec<&[u8]>) -> FixedSizeBinaryArray {
    let values = values.into_iter().map(|used| {
        let mut packed = [0u8; 18];
        packed[..used.len()].copy_from_slice(used);
        packed
    });
    ids(values.collect())
}

fn id_list<const N: usize>(values: Vec<Vec<[u8; N]>>) -> ListArray {
    let lengths: Vec<usize> = values.iter().map(Vec::len).collect();
    let inner = ids(values.into_iter().flatten().map(Some).collect());
    let field = Field::new("item", DataType::FixedSizeBinary(N as i32), true);
    ListArray::new(
        Arc::new(field),
        OffsetBuffer::from_lengths(lengths),
        Arc::new(inner),
        None,
    )
}

fn make_u32_list(values: Vec<Vec<u32>>) -> ListArray {
    let mut all = Vec::new();
    let mut offsets = vec![0i32];
    for inner in &values {
        for n in inner {
            all.push(Some(*n));
        }
        offsets.push(all.len() as i32);
    }
    let field = Arc::new(Field::new("item", DataType::UInt32, true));
    let inner = Arc::new(UInt32Array::from(all));
    ListArray::new(field, OffsetBuffer::new(offsets.into()), inner, None)
}

#[test]
fn blocks_round_trip() {
    let batch = RecordBatch::try_new(
        schema::layout2::schema_for_table("blocks").unwrap(),
        vec![
            Arc::new(UInt64Array::from(vec![100u64, 101])),
            Arc::new(ids(vec![[1; 32], [2; 32]])),
            Arc::new(UInt64Array::from(vec![Some(99u64), None])),
            Arc::new(ids(vec![Some([3; 32]), None])),
            Arc::new(Int64Array::from(vec![Some(1_700_000_000i64), None])),
            Arc::new(UInt64Array::from(vec![Some(50u64), Some(51)])),
        ],
    )
    .unwrap();
    let blocks = blocks_from_arrow(&batch).unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].slot, Some(100));
    assert_eq!(blocks[0].blockhash, Some(hash(1)));
    assert_eq!(blocks[0].parent_slot, Some(99));
    assert_eq!(blocks[0].parent_blockhash, Some(hash(3)));
    assert_eq!(blocks[0].block_time, Some(1_700_000_000));
    assert_eq!(blocks[1].parent_slot, None);
    assert_eq!(blocks[1].parent_blockhash, None);
    assert_eq!(blocks[1].block_height, Some(51));
}

#[test]
fn transactions_round_trip() {
    let batch = RecordBatch::try_new(
        schema::layout2::schema_for_table("transactions").unwrap(),
        vec![
            Arc::new(UInt64Array::from(vec![200u64])),
            Arc::new(UInt32Array::from(vec![3u32])),
            Arc::new(id_list(vec![vec![[1; 64], [2; 64]]])),
            Arc::new(ids(vec![Some([10; 32])])),
            Arc::new(BooleanArray::from(vec![Some(true)])),
            Arc::new(StringArray::from(vec![None as Option<&str>])),
            Arc::new(UInt64Array::from(vec![Some(5_000u64)])),
            Arc::new(UInt64Array::from(vec![Some(12_345u64)])),
            Arc::new(id_list(vec![vec![[11; 32], [12; 32], [13; 32]]])),
            Arc::new(ids(vec![Some([4; 32])])),
            Arc::new(UInt8Array::from(vec![Some(255)])),
            Arc::new(id_list(vec![vec![[14; 32]]])),
            Arc::new(id_list::<32>(vec![vec![]])),
            Arc::new(BooleanArray::from(vec![Some(true)])),
            Arc::new(UInt64Array::from(vec![Some(7_000u64)])),
            Arc::new(UInt32Array::from(vec![Some(9_961u32)])),
            Arc::new(UInt32Array::from(vec![Some(712_113u32)])),
            Arc::new(UInt32Array::from(vec![None as Option<u32>])),
        ],
    )
    .unwrap();
    let txs = transactions_from_arrow(&batch).unwrap();
    assert_eq!(txs.len(), 1);
    let tx = &txs[0];
    assert_eq!(tx.slot, Some(200));
    assert_eq!(tx.transaction_index, Some(3));
    assert_eq!(tx.signatures, Some(vec![sig(1), sig(2)]));
    assert_eq!(tx.fee_payer, Some(addr(10)));
    assert_eq!(tx.success, Some(true));
    assert_eq!(tx.err, None);
    assert_eq!(tx.fee, Some(5_000));
    assert_eq!(tx.compute_units_consumed, Some(12_345));
    assert_eq!(tx.account_keys, Some(vec![addr(11), addr(12), addr(13)]));
    assert_eq!(tx.recent_blockhash, Some(hash(4)));
    assert_eq!(tx.version.as_deref(), Some("legacy"));
    assert_eq!(tx.loaded_addresses_writable, Some(vec![addr(14)]));
    assert_eq!(tx.loaded_addresses_readonly, Some(vec![]));
    assert_eq!(tx.has_dropped_log_messages, Some(true));
    assert_eq!(tx.priority_fee, Some(7_000));
    assert_eq!(tx.compute_unit_limit, Some(9_961));
    assert_eq!(tx.loaded_accounts_data_size_limit, Some(712_113));
    assert_eq!(tx.heap_size, None);
}

#[test]
fn instruction_calls_round_trip() {
    let d1_arr = FixedSizeBinaryArray::try_from_sparse_iter_with_size(
        vec![Some(vec![0x0fu8]), None].into_iter(),
        1,
    )
    .unwrap();
    let d2_arr = FixedSizeBinaryArray::try_from_sparse_iter_with_size(
        vec![Some(vec![0x0fu8, 0x00]), None].into_iter(),
        2,
    )
    .unwrap();
    let d4_arr = FixedSizeBinaryArray::try_from_sparse_iter_with_size(
        vec![None::<Vec<u8>>, None].into_iter(),
        4,
    )
    .unwrap();
    let d8_arr = FixedSizeBinaryArray::try_from_sparse_iter_with_size(
        vec![Some(vec![1u8, 2, 3, 4, 5, 6, 7, 8]), None].into_iter(),
        8,
    )
    .unwrap();

    let batch = RecordBatch::try_new(
        schema::layout2::schema_for_table("instruction_calls").unwrap(),
        vec![
            Arc::new(UInt64Array::from(vec![300u64, 301])),
            Arc::new(UInt32Array::from(vec![0u32, 1])),
            Arc::new(paths(vec![&[1, 0], &[2, 0, 1, 0]])),
            Arc::new(ids(vec![[20; 32], [21; 32]])),
            Arc::new(UInt32Array::from(vec![Some(4u32), None])),
            Arc::new(id_list(vec![vec![[30; 32], [31; 32]], vec![]])),
            Arc::new(make_u32_list(vec![vec![0u32, 1], vec![]])),
            Arc::new(BinaryArray::from_opt_vec(vec![
                Some(&[0x0fu8, 0xaa, 0xbb] as &[u8]),
                None,
            ])),
            Arc::new(d1_arr),
            Arc::new(d2_arr),
            Arc::new(d4_arr),
            Arc::new(d8_arr),
            Arc::new(ids(vec![Some([30; 32]), None])),
            Arc::new(ids(vec![Some([31; 32]), None])),
            Arc::new(ids(vec![None::<[u8; 32]>; 2])),
            Arc::new(ids(vec![None::<[u8; 32]>; 2])),
            Arc::new(ids(vec![None::<[u8; 32]>; 2])),
            Arc::new(ids(vec![None::<[u8; 32]>; 2])),
            Arc::new(ids(vec![None::<[u8; 32]>; 2])),
            Arc::new(ids(vec![None::<[u8; 32]>; 2])),
            Arc::new(ids(vec![None::<[u8; 32]>; 2])),
            Arc::new(ids(vec![None::<[u8; 32]>; 2])),
            Arc::new(BooleanArray::from(vec![false, true])),
            Arc::new(BooleanArray::from(vec![true, true])),
            Arc::new(StringArray::from(vec![
                None,
                Some("custom program error: 0x1"),
            ])),
            Arc::new(UInt64Array::from(vec![Some(150u64), None])),
        ],
    )
    .unwrap();

    let ins = instruction_calls_from_arrow(&batch).unwrap();
    assert_eq!(ins.len(), 2);

    let outer = &ins[0];
    assert_eq!(outer.slot, Some(300));
    assert_eq!(outer.transaction_index, Some(0));
    assert_eq!(outer.instruction_address.as_deref(), Some(&[0u32][..]));
    assert_eq!(outer.stack_height(), Some(1));
    assert_eq!(outer.executing_account, Some(addr(20)));
    assert_eq!(outer.executing_account_index, Some(4));
    assert_eq!(outer.account_arguments, Some(vec![addr(30), addr(31)]));
    assert_eq!(
        outer.account_index_arguments.as_deref(),
        Some(&[0u32, 1][..])
    );
    assert_eq!(outer.data.as_deref(), Some(&[0x0f, 0xaa, 0xbb][..]));
    assert_eq!(outer.d1.as_deref(), Some(&[0x0f][..]));
    assert_eq!(outer.d8.as_deref(), Some(&[1u8, 2, 3, 4, 5, 6, 7, 8][..]));
    assert_eq!(outer.a0, Some(addr(30)));
    assert_eq!(outer.a1, Some(addr(31)));
    assert_eq!(outer.is_inner, Some(false));
    assert_eq!(outer.tx_success, Some(true));
    assert_eq!(outer.error, None);
    assert_eq!(outer.compute_units_consumed, Some(150));

    let inner = &ins[1];
    assert_eq!(inner.instruction_address.as_deref(), Some(&[1u32, 0][..]));
    assert_eq!(inner.stack_height(), Some(2));
    assert_eq!(inner.account_arguments, Some(vec![]));
    assert_eq!(inner.data, None);
    assert_eq!(inner.d1, None);
    assert_eq!(inner.is_inner, Some(true));
    assert_eq!(inner.error.as_deref(), Some("custom program error: 0x1"));
    assert_eq!(inner.compute_units_consumed, None);
}

#[test]
fn logs_round_trip() {
    let batch = RecordBatch::try_new(
        schema::layout2::schema_for_table("logs").unwrap(),
        vec![
            Arc::new(UInt64Array::from(vec![400u64, 400])),
            Arc::new(UInt32Array::from(vec![Some(2u32), Some(2)])),
            Arc::new(paths(vec![&[1, 0], &[1, 0]])),
            Arc::new(ids(vec![Some([5; 32]), Some([5; 32])])),
            Arc::new(StringArray::from(vec![Some("data"), Some("brand_new")])),
            Arc::new(StringArray::from(vec![
                Some("cGF5bG9hZA=="),
                Some("mystery line"),
            ])),
        ],
    )
    .unwrap();
    let logs = logs_from_arrow(&batch).unwrap();
    assert_eq!(logs.len(), 2);
    let l = &logs[0];
    assert_eq!(l.slot, Some(400));
    assert_eq!(l.transaction_index, Some(2));
    assert_eq!(l.instruction_address.as_deref(), Some(&[0u32][..]));
    assert_eq!(l.program_id, Some(addr(5)));
    assert_eq!(l.kind, Some(LogKind::Data));
    assert_eq!(l.message.as_deref(), Some("cGF5bG9hZA=="));
    // Unknown stored kinds fold into Other rather than failing the decode.
    assert_eq!(logs[1].kind, Some(LogKind::Other));
}

#[test]
fn account_activity_round_trip() {
    // A merged row (native + token) and a token-only row, so both sides of the
    // de-merge the table represents are decoded.
    let batch = RecordBatch::try_new(
        schema::layout2::schema_for_table("account_activity").unwrap(),
        vec![
            Arc::new(UInt64Array::from(vec![700u64, 700])),
            Arc::new(UInt32Array::from(vec![Some(1u32), Some(1u32)])),
            Arc::new(ids(vec![Some([9; 64]), Some([9; 64])])),
            Arc::new(UInt32Array::from(vec![Some(0u32), Some(3u32)])),
            Arc::new(ids(vec![Some([40; 32]), Some([41; 32])])),
            Arc::new(UInt64Array::from(vec![Some(100u64), None])),
            Arc::new(UInt64Array::from(vec![Some(99u64), None])),
            Arc::new(BooleanArray::from(vec![Some(true), Some(false)])),
            Arc::new(BooleanArray::from(vec![Some(true), Some(true)])),
            Arc::new(BooleanArray::from(vec![Some(true), Some(false)])),
            Arc::new(BooleanArray::from(vec![Some(false), Some(true)])),
            Arc::new(ids(vec![None, Some([42; 32])])),
            Arc::new(ids(vec![None, Some([43; 32])])),
            Arc::new(ids(vec![None, Some([44; 32])])),
            Arc::new(UInt8Array::from(vec![None, Some(6u8)])),
            Arc::new(UInt64Array::from(vec![None, Some(1000)])),
            Arc::new(UInt64Array::from(vec![None, Some(900)])),
            Arc::new(ids(vec![None, Some([6; 32])])),
            Arc::new(ids(vec![None, Some([6; 32])])),
        ],
    )
    .unwrap();
    let rows = account_activity_from_arrow(&batch).unwrap();
    assert_eq!(rows.len(), 2);

    // Native side populated, token side absent.
    let native = &rows[0];
    assert_eq!(native.slot, Some(700));
    assert_eq!(native.transaction_id, Some(sig(9)));
    assert_eq!(native.account_index, Some(0));
    assert_eq!(native.pre_balance, Some(100));
    assert_eq!(native.post_balance, Some(99));
    assert_eq!(native.is_signer, Some(true));
    assert_eq!(native.is_fee_payer, Some(true));
    assert_eq!(native.from_lookup_table, Some(false));
    assert_eq!(native.mint, None);
    assert_eq!(native.token_decimals, None);

    // Token side populated, native side absent. Owner is split pre/post.
    let token = &rows[1];
    assert_eq!(token.account, Some(addr(41)));
    assert_eq!(token.pre_balance, None);
    assert_eq!(token.mint, Some(addr(42)));
    assert_eq!(token.pre_owner, Some(addr(43)));
    assert_eq!(token.post_owner, Some(addr(44)));
    assert_eq!(token.token_decimals, Some(6));
    assert_eq!(token.pre_token_balance, Some(1000));
    assert_eq!(token.post_token_balance, Some(900));
    assert_eq!(token.from_lookup_table, Some(true));
}

/// A projected response carries only the selected columns; the decoder must
/// fill the rest with None rather than failing.
#[test]
fn account_activity_decodes_projected_subset() {
    use arrow::datatypes::Schema;
    let projected = Arc::new(Schema::new(vec![
        Field::new("slot", DataType::UInt64, false),
        Field::new("account", DataType::FixedSizeBinary(32), true),
        Field::new("mint", DataType::FixedSizeBinary(32), true),
    ]));
    let batch = RecordBatch::try_new(
        projected,
        vec![
            Arc::new(UInt64Array::from(vec![800u64])),
            Arc::new(ids(vec![Some([50; 32])])),
            Arc::new(ids(vec![Some([51; 32])])),
        ],
    )
    .unwrap();
    let rows = account_activity_from_arrow(&batch).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].slot, Some(800));
    assert_eq!(rows[0].mint, Some(addr(51)));
    assert_eq!(rows[0].transaction_id, None);
    assert_eq!(rows[0].pre_balance, None);
}

/// The Q6 motivation: a grain-only projection of a table whose fields used to
/// be required must decode (this used to fail on `signatures`).
#[test]
fn transactions_decode_grain_only_projection() {
    use arrow::datatypes::Schema;
    let projected = Arc::new(Schema::new(vec![Field::new(
        "slot",
        DataType::UInt64,
        false,
    )]));
    let batch =
        RecordBatch::try_new(projected, vec![Arc::new(UInt64Array::from(vec![900u64]))]).unwrap();
    let txs = transactions_from_arrow(&batch).unwrap();
    assert_eq!(txs.len(), 1);
    assert_eq!(txs[0].slot, Some(900));
    assert_eq!(txs[0].signatures, None);
    assert_eq!(txs[0].success, None);
}

/// token_state is served as a code; known ones decode, unknown ones error (server-controlled closed set).
#[test]
fn account_activity_token_state_decodes() {
    use arrow::datatypes::Schema;
    let projected = Arc::new(Schema::new(vec![
        Field::new("slot", DataType::UInt64, false),
        Field::new("token_state", DataType::UInt8, true),
    ]));
    let batch = RecordBatch::try_new(
        projected.clone(),
        vec![
            Arc::new(UInt64Array::from(vec![1u64, 2, 3, 4])),
            Arc::new(UInt8Array::from(vec![0, 1, 2, 3])),
        ],
    )
    .unwrap();
    let rows = account_activity_from_arrow(&batch).unwrap();
    assert_eq!(
        rows.iter().map(|r| r.token_state).collect::<Vec<_>>(),
        vec![
            Some(TokenState::NotAToken),
            Some(TokenState::Opened),
            Some(TokenState::Closed),
            Some(TokenState::Persisted),
        ]
    );

    let bad = RecordBatch::try_new(
        projected,
        vec![
            Arc::new(UInt64Array::from(vec![1u64])),
            Arc::new(UInt8Array::from(vec![4])),
        ],
    )
    .unwrap();
    assert!(account_activity_from_arrow(&bad).is_err());
}

/// An id of the wrong length, or a column still in its stored text type, must
/// error, not silently pass through.
#[test]
fn malformed_address_errors() {
    use arrow::array::ArrayRef;
    let columns: [ArrayRef; 2] = [
        Arc::new(ids(vec![[1; 31]])),
        Arc::new(StringArray::from(vec!["text"])),
    ];
    for column in columns {
        let batch = RecordBatch::try_from_iter([("account", column)]).unwrap();
        let err = account_activity_from_arrow(&batch).unwrap_err();
        assert!(err.to_string().contains("account"), "{err}");
    }
}

#[test]
fn rewards_round_trip() {
    let batch = RecordBatch::try_new(
        schema::layout2::schema_for_table("rewards").unwrap(),
        vec![
            Arc::new(UInt64Array::from(vec![700u64])),
            Arc::new(ids(vec![Some([60; 32])])),
            Arc::new(Int64Array::from(vec![Some(42i64)])),
            Arc::new(UInt64Array::from(vec![Some(1234u64)])),
            Arc::new(StringArray::from(vec![Some("staking")])),
            Arc::new(UInt8Array::from(vec![Some(10u8)])),
            Arc::new(UInt16Array::from(vec![Some(1_050u16)])),
        ],
    )
    .unwrap();
    let r = rewards_from_arrow(&batch).unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].pubkey, Some(addr(60)));
    assert_eq!(r[0].lamports, Some(42));
    assert_eq!(r[0].commission, Some(10));
    assert_eq!(r[0].commission_bps, Some(1_050));
}

/// All-Option decode: a batch carrying an unrelated subset of columns decodes
/// with every unselected field None (this used to be a hard error for
/// blocks, which required slot + blockhash).
#[test]
fn missing_columns_decode_as_none() {
    let schema = Arc::new(arrow::datatypes::Schema::new(vec![Field::new(
        "blockhash",
        DataType::FixedSizeBinary(32),
        false,
    )]));
    let batch = RecordBatch::try_new(schema, vec![Arc::new(ids(vec![[7; 32]]))]).unwrap();
    let blocks = blocks_from_arrow(&batch).unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].slot, None);
    assert_eq!(blocks[0].blockhash, Some(hash(7)));
}

#[test]
fn empty_batch_returns_empty_vec() {
    let batch = RecordBatch::new_empty(schema::layout2::schema_for_table("blocks").unwrap());
    assert!(blocks_from_arrow(&batch).unwrap().is_empty());
}
