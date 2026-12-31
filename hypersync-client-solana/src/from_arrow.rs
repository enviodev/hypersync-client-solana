//! Decode Arrow `RecordBatch`es into the typed structs in [`simple_types`].
//!
//! Column lookup is by name. Every column is optional (`opt_col`): with
//! `field_selection` any column can be projected away, and a projected query
//! must still decode, leaving the absent fields `None`. A column that IS
//! present but holds malformed data (an id of the wrong length, an unknown code)
//! errors loudly: that is corruption, not projection.
//!
//! The columns have the types of [`hypersync_solana_schema::layout2`].

use anyhow::{anyhow, Result};
use arrow::array::{
    Array, BinaryArray, BooleanArray, FixedSizeBinaryArray, Int64Array, ListArray, StringArray,
    UInt16Array, UInt32Array, UInt64Array, UInt8Array,
};
use arrow::record_batch::RecordBatch;

use crate::simple_types::{
    AccountActivity, Address, Block, InstructionCall, Log, LogKind, Reward, TokenState, Transaction,
};

// ---------- column accessor helpers ----------

fn opt_col<'a, T: 'static>(batch: &'a RecordBatch, name: &str) -> Result<Option<&'a T>> {
    match batch.column_by_name(name) {
        None => Ok(None),
        Some(arr) => {
            Ok(Some(arr.as_any().downcast_ref::<T>().ok_or_else(|| {
                anyhow!("column {} has unexpected arrow type", name)
            })?))
        }
    }
}

fn get_u64(arr: &UInt64Array, i: usize) -> Option<u64> {
    (!arr.is_null(i)).then(|| arr.value(i))
}

fn get_u16(arr: &UInt16Array, i: usize) -> Option<u16> {
    (!arr.is_null(i)).then(|| arr.value(i))
}

fn get_u32(arr: &UInt32Array, i: usize) -> Option<u32> {
    (!arr.is_null(i)).then(|| arr.value(i))
}

fn get_i64(arr: &Int64Array, i: usize) -> Option<i64> {
    (!arr.is_null(i)).then(|| arr.value(i))
}

fn get_u8(arr: &UInt8Array, i: usize) -> Option<u8> {
    (!arr.is_null(i)).then(|| arr.value(i))
}

fn get_bool(arr: &BooleanArray, i: usize) -> Option<bool> {
    (!arr.is_null(i)).then(|| arr.value(i))
}

fn get_str(arr: &StringArray, i: usize) -> Option<String> {
    (!arr.is_null(i)).then(|| arr.value(i).to_owned())
}

/// An address, hash or signature. The wrong length is corruption and errors
/// loudly rather than passing through.
fn get_id<T: From<[u8; N]>, const N: usize>(
    arr: &FixedSizeBinaryArray,
    i: usize,
    column: &str,
) -> Result<Option<T>> {
    if arr.is_null(i) {
        return Ok(None);
    }
    let bytes = arr.value(i);
    <[u8; N]>::try_from(bytes)
        .map(|bytes| Some(T::from(bytes)))
        .map_err(|_| anyhow!("column {column} row {i}: {} bytes, not {N}", bytes.len()))
}

/// Unpack an `instruction_address`: each place is a little-endian `u16` holding
/// the index plus one, and the unused ones at the end are 0.
fn get_path(arr: &FixedSizeBinaryArray, i: usize) -> Option<Vec<u32>> {
    let path = arr
        .value(i)
        .chunks_exact(2)
        .map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])))
        .take_while(|place| *place != 0)
        .map(|place| place - 1);
    (!arr.is_null(i)).then(|| path.collect())
}

fn version_text(code: u8) -> String {
    match code {
        hypersync_solana_schema::layout2::LEGACY_VERSION => "legacy".to_owned(),
        number => number.to_string(),
    }
}

fn get_fixed_bytes(arr: &FixedSizeBinaryArray, i: usize) -> Option<Vec<u8>> {
    (!arr.is_null(i)).then(|| arr.value(i).to_vec())
}

fn get_bytes(arr: &BinaryArray, i: usize) -> Option<Vec<u8>> {
    (!arr.is_null(i)).then(|| arr.value(i).to_vec())
}

/// Where the entries of row `i` are in the list's values. Reading them there
/// saves making an array per row.
fn list_range(arr: &ListArray, i: usize) -> Result<std::ops::Range<usize>> {
    let offsets = arr.value_offsets();
    Ok(usize::try_from(offsets[i])?..usize::try_from(offsets[i + 1])?)
}

/// Decode a list of ids at row `i`. A null row decodes as `None`; a null or
/// malformed ENTRY is an error (the positional layout of these lists is
/// meaningful, so a hole is corruption).
fn get_id_list<T: From<[u8; N]>, const N: usize>(
    arr: &ListArray,
    i: usize,
    column: &str,
) -> Result<Option<Vec<T>>> {
    if arr.is_null(i) {
        return Ok(None);
    }
    let ids = arr
        .values()
        .as_any()
        .downcast_ref::<FixedSizeBinaryArray>()
        .ok_or_else(|| anyhow!("column {column}: expected byte list values"))?;
    let range = list_range(arr, i)?;
    let start = range.start;
    range
        .map(|j| {
            get_id(ids, j, column)?.ok_or_else(|| {
                let place = j - start;
                anyhow!("column {column} row {i}: null entry at position {place}")
            })
        })
        .collect::<Result<_>>()
        .map(Some)
}

/// Decode `ListArray<UInt32>` at row `i` into a `Vec<u32>`. A null row decodes
/// as `None`; a null entry is an error (positions are meaningful).
fn get_u32_list(arr: &ListArray, i: usize, column: &str) -> Result<Option<Vec<u32>>> {
    if arr.is_null(i) {
        return Ok(None);
    }
    let u32s = arr
        .values()
        .as_any()
        .downcast_ref::<UInt32Array>()
        .ok_or_else(|| anyhow!("column {column}: expected UInt32 list values"))?;
    let range = list_range(arr, i)?;
    if let Some(j) = range.clone().find(|j| u32s.is_null(*j)) {
        let place = j - range.start;
        return Err(anyhow!(
            "column {column} row {i}: null entry at position {place}"
        ));
    }
    Ok(Some(u32s.values()[range].to_vec()))
}

// ---------- per-table decoders ----------

pub fn blocks_from_arrow(batch: &RecordBatch) -> Result<Vec<Block>> {
    let n = batch.num_rows();
    if n == 0 {
        return Ok(Vec::new());
    }
    let slot = opt_col::<UInt64Array>(batch, "slot")?;
    let blockhash = opt_col::<FixedSizeBinaryArray>(batch, "blockhash")?;
    let parent_slot = opt_col::<UInt64Array>(batch, "parent_slot")?;
    let parent_blockhash = opt_col::<FixedSizeBinaryArray>(batch, "parent_blockhash")?;
    let block_time = opt_col::<Int64Array>(batch, "block_time")?;
    let block_height = opt_col::<UInt64Array>(batch, "block_height")?;

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(Block {
            slot: slot.and_then(|a| get_u64(a, i)),
            blockhash: blockhash
                .map(|a| get_id(a, i, "blocks.blockhash"))
                .transpose()?
                .flatten(),
            parent_slot: parent_slot.and_then(|a| get_u64(a, i)),
            parent_blockhash: parent_blockhash
                .map(|a| get_id(a, i, "blocks.parent_blockhash"))
                .transpose()?
                .flatten(),
            block_time: block_time.and_then(|a| get_i64(a, i)),
            block_height: block_height.and_then(|a| get_u64(a, i)),
        });
    }
    Ok(out)
}

pub fn transactions_from_arrow(batch: &RecordBatch) -> Result<Vec<Transaction>> {
    let n = batch.num_rows();
    if n == 0 {
        return Ok(Vec::new());
    }
    let slot = opt_col::<UInt64Array>(batch, "slot")?;
    let tx_index = opt_col::<UInt32Array>(batch, "transaction_index")?;
    let transaction_id = opt_col::<FixedSizeBinaryArray>(batch, "transaction_id")?;
    let signatures = opt_col::<ListArray>(batch, "signatures")?;
    let fee_payer = opt_col::<FixedSizeBinaryArray>(batch, "fee_payer")?;
    let success = opt_col::<BooleanArray>(batch, "success")?;
    let err = opt_col::<StringArray>(batch, "err")?;
    let fee = opt_col::<UInt64Array>(batch, "fee")?;
    let compute = opt_col::<UInt64Array>(batch, "compute_units_consumed")?;
    let account_keys = opt_col::<ListArray>(batch, "account_keys")?;
    let recent_blockhash = opt_col::<FixedSizeBinaryArray>(batch, "recent_blockhash")?;
    let version = opt_col::<UInt8Array>(batch, "version")?;
    let loaded_w = opt_col::<ListArray>(batch, "loaded_addresses_writable")?;
    let loaded_r = opt_col::<ListArray>(batch, "loaded_addresses_readonly")?;
    let dropped_logs = opt_col::<BooleanArray>(batch, "has_dropped_log_messages")?;
    let priority_fee = opt_col::<UInt64Array>(batch, "priority_fee")?;
    let cu_limit = opt_col::<UInt32Array>(batch, "compute_unit_limit")?;
    let data_size_limit = opt_col::<UInt32Array>(batch, "loaded_accounts_data_size_limit")?;
    let heap_size = opt_col::<UInt32Array>(batch, "heap_size")?;

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(Transaction {
            slot: slot.and_then(|a| get_u64(a, i)),
            transaction_index: tx_index.and_then(|a| get_u32(a, i)),
            transaction_id: transaction_id
                .map(|a| get_id(a, i, "transactions.transaction_id"))
                .transpose()?
                .flatten(),
            signatures: signatures
                .map(|a| get_id_list(a, i, "transactions.signatures"))
                .transpose()?
                .flatten(),
            fee_payer: fee_payer
                .map(|a| get_id(a, i, "transactions.fee_payer"))
                .transpose()?
                .flatten(),
            success: success.and_then(|a| get_bool(a, i)),
            err: err.and_then(|a| get_str(a, i)),
            fee: fee.and_then(|a| get_u64(a, i)),
            compute_units_consumed: compute.and_then(|a| get_u64(a, i)),
            account_keys: account_keys
                .map(|a| get_id_list(a, i, "transactions.account_keys"))
                .transpose()?
                .flatten(),
            recent_blockhash: recent_blockhash
                .map(|a| get_id(a, i, "transactions.recent_blockhash"))
                .transpose()?
                .flatten(),
            version: version.and_then(|a| get_u8(a, i)).map(version_text),
            loaded_addresses_writable: loaded_w
                .map(|a| get_id_list(a, i, "transactions.loaded_addresses_writable"))
                .transpose()?
                .flatten(),
            loaded_addresses_readonly: loaded_r
                .map(|a| get_id_list(a, i, "transactions.loaded_addresses_readonly"))
                .transpose()?
                .flatten(),
            has_dropped_log_messages: dropped_logs.and_then(|a| get_bool(a, i)),
            priority_fee: priority_fee.and_then(|a| get_u64(a, i)),
            compute_unit_limit: cu_limit.and_then(|a| get_u32(a, i)),
            loaded_accounts_data_size_limit: data_size_limit.and_then(|a| get_u32(a, i)),
            heap_size: heap_size.and_then(|a| get_u32(a, i)),
        });
    }
    Ok(out)
}

pub fn instruction_calls_from_arrow(batch: &RecordBatch) -> Result<Vec<InstructionCall>> {
    let n = batch.num_rows();
    if n == 0 {
        return Ok(Vec::new());
    }
    let slot = opt_col::<UInt64Array>(batch, "slot")?;
    let tx_index = opt_col::<UInt32Array>(batch, "transaction_index")?;
    let inst_addr = opt_col::<FixedSizeBinaryArray>(batch, "instruction_address")?;
    let executing_account = opt_col::<FixedSizeBinaryArray>(batch, "executing_account")?;
    let executing_account_index = opt_col::<UInt32Array>(batch, "executing_account_index")?;
    let account_arguments = opt_col::<ListArray>(batch, "account_arguments")?;
    let account_index_arguments = opt_col::<ListArray>(batch, "account_index_arguments")?;
    let data = opt_col::<BinaryArray>(batch, "data")?;
    let d1 = opt_col::<FixedSizeBinaryArray>(batch, "d1")?;
    let d2 = opt_col::<FixedSizeBinaryArray>(batch, "d2")?;
    let d4 = opt_col::<FixedSizeBinaryArray>(batch, "d4")?;
    let d8 = opt_col::<FixedSizeBinaryArray>(batch, "d8")?;
    let a = [
        opt_col::<FixedSizeBinaryArray>(batch, "a0")?,
        opt_col::<FixedSizeBinaryArray>(batch, "a1")?,
        opt_col::<FixedSizeBinaryArray>(batch, "a2")?,
        opt_col::<FixedSizeBinaryArray>(batch, "a3")?,
        opt_col::<FixedSizeBinaryArray>(batch, "a4")?,
        opt_col::<FixedSizeBinaryArray>(batch, "a5")?,
        opt_col::<FixedSizeBinaryArray>(batch, "a6")?,
        opt_col::<FixedSizeBinaryArray>(batch, "a7")?,
        opt_col::<FixedSizeBinaryArray>(batch, "a8")?,
        opt_col::<FixedSizeBinaryArray>(batch, "a9")?,
    ];
    let is_inner = opt_col::<BooleanArray>(batch, "is_inner")?;
    let tx_success = opt_col::<BooleanArray>(batch, "tx_success")?;
    let error = opt_col::<StringArray>(batch, "error")?;
    let compute = opt_col::<UInt64Array>(batch, "compute_units_consumed")?;

    let ax = |i: usize, pos: usize| -> Result<Option<Address>> {
        a[pos]
            .map(|arr| get_id(arr, i, "instruction_calls.a*"))
            .transpose()
            .map(Option::flatten)
    };

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(InstructionCall {
            slot: slot.and_then(|a| get_u64(a, i)),
            transaction_index: tx_index.and_then(|a| get_u32(a, i)),
            instruction_address: inst_addr.and_then(|a| get_path(a, i)),
            executing_account: executing_account
                .map(|a| get_id(a, i, "instruction_calls.executing_account"))
                .transpose()?
                .flatten(),
            executing_account_index: executing_account_index.and_then(|a| get_u32(a, i)),
            account_arguments: account_arguments
                .map(|a| get_id_list(a, i, "instruction_calls.account_arguments"))
                .transpose()?
                .flatten(),
            account_index_arguments: account_index_arguments
                .map(|a| get_u32_list(a, i, "instruction_calls.account_index_arguments"))
                .transpose()?
                .flatten(),
            data: data.and_then(|a| get_bytes(a, i)),
            d1: d1.and_then(|arr| get_fixed_bytes(arr, i)),
            d2: d2.and_then(|arr| get_fixed_bytes(arr, i)),
            d4: d4.and_then(|arr| get_fixed_bytes(arr, i)),
            d8: d8.and_then(|arr| get_fixed_bytes(arr, i)),
            a0: ax(i, 0)?,
            a1: ax(i, 1)?,
            a2: ax(i, 2)?,
            a3: ax(i, 3)?,
            a4: ax(i, 4)?,
            a5: ax(i, 5)?,
            a6: ax(i, 6)?,
            a7: ax(i, 7)?,
            a8: ax(i, 8)?,
            a9: ax(i, 9)?,
            is_inner: is_inner.and_then(|a| get_bool(a, i)),
            tx_success: tx_success.and_then(|a| get_bool(a, i)),
            error: error.and_then(|a| get_str(a, i)),
            compute_units_consumed: compute.and_then(|a| get_u64(a, i)),
        });
    }
    Ok(out)
}

pub fn logs_from_arrow(batch: &RecordBatch) -> Result<Vec<Log>> {
    let n = batch.num_rows();
    if n == 0 {
        return Ok(Vec::new());
    }
    let slot = opt_col::<UInt64Array>(batch, "slot")?;
    let tx_index = opt_col::<UInt32Array>(batch, "transaction_index")?;
    let inst_addr = opt_col::<FixedSizeBinaryArray>(batch, "instruction_address")?;
    let program_id = opt_col::<FixedSizeBinaryArray>(batch, "program_id")?;
    let kind = opt_col::<StringArray>(batch, "kind")?;
    let message = opt_col::<StringArray>(batch, "message")?;

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(Log {
            slot: slot.and_then(|a| get_u64(a, i)),
            transaction_index: tx_index.and_then(|a| get_u32(a, i)),
            instruction_address: inst_addr.and_then(|a| get_path(a, i)),
            program_id: program_id
                .map(|a| get_id(a, i, "logs.program_id"))
                .transpose()?
                .flatten(),
            // Unknown kinds fold into Other (unknown-tolerant by design).
            kind: kind
                .filter(|a| !a.is_null(i))
                .map(|a| LogKind::from_stored(a.value(i))),
            message: message.and_then(|a| get_str(a, i)),
        });
    }
    Ok(out)
}

/// Decode the merged `account_activity` table.
pub fn account_activity_from_arrow(batch: &RecordBatch) -> Result<Vec<AccountActivity>> {
    let n = batch.num_rows();
    if n == 0 {
        return Ok(Vec::new());
    }
    let slot = opt_col::<UInt64Array>(batch, "slot")?;
    let tx_index = opt_col::<UInt32Array>(batch, "transaction_index")?;
    let transaction_id = opt_col::<FixedSizeBinaryArray>(batch, "transaction_id")?;
    let account_index = opt_col::<UInt32Array>(batch, "account_index")?;
    let account = opt_col::<FixedSizeBinaryArray>(batch, "account")?;
    let pre_balance = opt_col::<UInt64Array>(batch, "pre_balance")?;
    let post_balance = opt_col::<UInt64Array>(batch, "post_balance")?;
    let is_signer = opt_col::<BooleanArray>(batch, "is_signer")?;
    let is_writable = opt_col::<BooleanArray>(batch, "is_writable")?;
    let is_fee_payer = opt_col::<BooleanArray>(batch, "is_fee_payer")?;
    let from_lookup_table = opt_col::<BooleanArray>(batch, "from_lookup_table")?;
    let mint = opt_col::<FixedSizeBinaryArray>(batch, "mint")?;
    let pre_owner = opt_col::<FixedSizeBinaryArray>(batch, "pre_owner")?;
    let post_owner = opt_col::<FixedSizeBinaryArray>(batch, "post_owner")?;
    let token_decimals = opt_col::<UInt8Array>(batch, "token_decimals")?;
    let pre_token_balance = opt_col::<UInt64Array>(batch, "pre_token_balance")?;
    let post_token_balance = opt_col::<UInt64Array>(batch, "post_token_balance")?;
    let pre_program_id = opt_col::<FixedSizeBinaryArray>(batch, "pre_program_id")?;
    let post_program_id = opt_col::<FixedSizeBinaryArray>(batch, "post_program_id")?;
    let token_state = opt_col::<UInt8Array>(batch, "token_state")?;

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(AccountActivity {
            slot: slot.and_then(|a| get_u64(a, i)),
            transaction_index: tx_index.and_then(|a| get_u32(a, i)),
            transaction_id: transaction_id
                .map(|a| get_id(a, i, "account_activity.transaction_id"))
                .transpose()?
                .flatten(),
            account_index: account_index.and_then(|a| get_u32(a, i)),
            account: account
                .map(|a| get_id(a, i, "account_activity.account"))
                .transpose()?
                .flatten(),
            pre_balance: pre_balance.and_then(|a| get_u64(a, i)),
            post_balance: post_balance.and_then(|a| get_u64(a, i)),
            is_signer: is_signer.and_then(|a| get_bool(a, i)),
            is_writable: is_writable.and_then(|a| get_bool(a, i)),
            is_fee_payer: is_fee_payer.and_then(|a| get_bool(a, i)),
            from_lookup_table: from_lookup_table.and_then(|a| get_bool(a, i)),
            mint: mint
                .map(|a| get_id(a, i, "account_activity.mint"))
                .transpose()?
                .flatten(),
            pre_owner: pre_owner
                .map(|a| get_id(a, i, "account_activity.pre_owner"))
                .transpose()?
                .flatten(),
            post_owner: post_owner
                .map(|a| get_id(a, i, "account_activity.post_owner"))
                .transpose()?
                .flatten(),
            token_decimals: token_decimals.and_then(|a| get_u8(a, i)),
            pre_token_balance: pre_token_balance.and_then(|a| get_u64(a, i)),
            post_token_balance: post_token_balance.and_then(|a| get_u64(a, i)),
            pre_program_id: pre_program_id
                .map(|a| get_id(a, i, "account_activity.pre_program_id"))
                .transpose()?
                .flatten(),
            post_program_id: post_program_id
                .map(|a| get_id(a, i, "account_activity.post_program_id"))
                .transpose()?
                .flatten(),
            token_state: token_state
                .and_then(|a| get_u8(a, i))
                .map(|code| {
                    TokenState::from_code(code)
                        .ok_or_else(|| anyhow!("unknown token_state code {code}"))
                })
                .transpose()?,
        });
    }
    Ok(out)
}

pub fn rewards_from_arrow(batch: &RecordBatch) -> Result<Vec<Reward>> {
    let n = batch.num_rows();
    if n == 0 {
        return Ok(Vec::new());
    }
    let slot = opt_col::<UInt64Array>(batch, "slot")?;
    let pubkey = opt_col::<FixedSizeBinaryArray>(batch, "pubkey")?;
    let lamports = opt_col::<Int64Array>(batch, "lamports")?;
    let post_balance = opt_col::<UInt64Array>(batch, "post_balance")?;
    let reward_type = opt_col::<StringArray>(batch, "reward_type")?;
    let commission = opt_col::<UInt8Array>(batch, "commission")?;
    let commission_bps = opt_col::<UInt16Array>(batch, "commission_bps")?;

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(Reward {
            slot: slot.and_then(|a| get_u64(a, i)),
            pubkey: pubkey
                .map(|a| get_id(a, i, "rewards.pubkey"))
                .transpose()?
                .flatten(),
            lamports: lamports.and_then(|a| get_i64(a, i)),
            post_balance: post_balance.and_then(|a| get_u64(a, i)),
            reward_type: reward_type.and_then(|a| get_str(a, i)),
            commission: commission.and_then(|a| get_u8(a, i)),
            commission_bps: commission_bps.and_then(|a| get_u16(a, i)),
        });
    }
    Ok(out)
}
