//! The column types of Arrow layout 2, which clients receive. Same tables,
//! columns, order and nullability as the stored schemas; these types differ:
//!
//! | Columns | Stored | Layout 2 |
//! |---|---|---|
//! | addresses and blockhashes | base58 text | `FixedSizeBinary(32)` |
//! | `transaction_id` | base58 text | `FixedSizeBinary(64)` |
//! | `account_arguments`, `account_keys`, `loaded_addresses_*` | list of base58 text | list of `FixedSizeBinary(32)` |
//! | `signatures` | list of base58 text | list of `FixedSizeBinary(64)` |
//! | `pre_token_balance`, `post_token_balance` | decimal text | `UInt64` |
//! | `instruction_address` | list of `UInt32` | `FixedSizeBinary(18)`: nine little-endian `u16`, each index + 1, unused places 0 |
//! | `version` | text | `UInt8`: the number, or [`LEGACY_VERSION`] |
//!
//! The server also computes two columns on request that no schema lists:
//! `transaction_id` on `transactions`, and `token_state` on `account_activity`,
//! a `UInt8` code.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Schema, SchemaRef};

/// The `version` code of a `legacy` transaction.
pub const LEGACY_VERSION: u8 = 255;

/// The layout 2 schema of a table, `None` for an unknown one.
pub fn schema_for_table(table: &str) -> Option<SchemaRef> {
    let stored = crate::schema_for_table(table)?;
    let fields: Vec<Field> = stored
        .fields()
        .iter()
        .map(|f| f.as_ref().clone().with_data_type(column_type(f)))
        .collect();
    Some(Arc::new(Schema::new(fields)))
}

fn column_type(stored: &Field) -> DataType {
    let list = |size| {
        DataType::List(Arc::new(Field::new_list_field(
            DataType::FixedSizeBinary(size),
            true,
        )))
    };
    match stored.name().as_str() {
        "blockhash" | "parent_blockhash" | "recent_blockhash" | "fee_payer"
        | "executing_account" | "a0" | "a1" | "a2" | "a3" | "a4" | "a5" | "a6" | "a7" | "a8"
        | "a9" | "program_id" | "account" | "mint" | "pre_owner" | "post_owner"
        | "pre_program_id" | "post_program_id" | "pubkey" => DataType::FixedSizeBinary(32),
        "transaction_id" => DataType::FixedSizeBinary(64),
        "account_arguments"
        | "account_keys"
        | "loaded_addresses_writable"
        | "loaded_addresses_readonly" => list(32),
        "signatures" => list(64),
        "pre_token_balance" | "post_token_balance" => DataType::UInt64,
        "instruction_address" => DataType::FixedSizeBinary(18),
        "version" => DataType::UInt8,
        _ => stored.data_type().clone(),
    }
}
