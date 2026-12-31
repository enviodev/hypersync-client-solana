use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString, VariantArray};

/// Per-table field selection: which columns to include in the response.
/// If a table's field list is empty, all columns are returned.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolanaFieldSelection {
    #[serde(default)]
    pub block: Vec<BlockField>,
    #[serde(default)]
    pub transaction: Vec<TransactionField>,
    /// Renamed from `instruction`; legacy key accepted via serde alias.
    #[serde(default, alias = "instruction")]
    pub instruction_call: Vec<InstructionField>,
    #[serde(default)]
    pub log: Vec<LogField>,
    #[serde(default)]
    pub account_activity: Vec<AccountActivityField>,
    #[serde(default)]
    pub reward: Vec<RewardField>,
}

/// Fields that are computed at serving time rather than stored as parquet
/// columns. Excluded from [`SolanaFieldSelection::full_physical`]; every new
/// derived variant must be added here or the schema-coverage tests fail.
const DERIVED_TRANSACTION_FIELDS: &[TransactionField] = &[TransactionField::TransactionId];
const DERIVED_INSTRUCTION_FIELDS: &[InstructionField] = &[];
const DERIVED_ACCOUNT_ACTIVITY_FIELDS: &[AccountActivityField] =
    &[AccountActivityField::TokenState];

impl SolanaFieldSelection {
    /// Selection naming every physical column of every table, in
    /// `hypersync-solana-schema` order: the full stored schema, nothing
    /// derived. This is the selection a replication client (e.g. a
    /// hypersync skar-pull follower) needs so no column is projected away.
    ///
    /// Derived wire fields (the `DERIVED_*` consts) are excluded. Since the
    /// Wave 2 API lock, physical parquet names match wire names exactly, so a
    /// field's wire name IS its column name. The variant-to-column mapping is
    /// locked to `hypersync-solana-schema` by this crate's tests, so a field
    /// added to an enum lands here automatically unless it is explicitly
    /// classified as derived.
    pub fn full_physical() -> Self {
        fn physical<T: strum::VariantArray + Copy + PartialEq>(derived: &[T]) -> Vec<T> {
            T::VARIANTS
                .iter()
                .copied()
                .filter(|v| !derived.contains(v))
                .collect()
        }
        Self {
            block: physical(&[]),
            transaction: physical(DERIVED_TRANSACTION_FIELDS),
            instruction_call: physical(DERIVED_INSTRUCTION_FIELDS),
            log: physical(&[]),
            account_activity: physical(DERIVED_ACCOUNT_ACTIVITY_FIELDS),
            reward: physical(&[]),
        }
    }
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    EnumString,
    VariantArray,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum BlockField {
    Slot,
    Blockhash,
    ParentSlot,
    ParentBlockhash,
    BlockTime,
    BlockHeight,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    EnumString,
    VariantArray,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum TransactionField {
    Slot,
    TransactionIndex,
    /// `signatures[0]` (base58) — the canonical Solana transaction id.
    TransactionId,
    Signatures,
    FeePayer,
    Success,
    Err,
    Fee,
    ComputeUnitsConsumed,
    AccountKeys,
    RecentBlockhash,
    Version,
    LoadedAddressesWritable,
    LoadedAddressesReadonly,
    /// True when the validator truncated this transaction's log output.
    HasDroppedLogMessages,
    /// Total priority fee in lamports. Version 1 transactions only.
    PriorityFee,
    /// Requested compute unit limit. Version 1 transactions only.
    ComputeUnitLimit,
    /// Limit on loaded account data, in bytes. Version 1 transactions only.
    LoadedAccountsDataSizeLimit,
    /// Requested heap size, in bytes. Version 1 transactions only.
    HeapSize,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    EnumString,
    VariantArray,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum InstructionField {
    Slot,
    TransactionIndex,
    InstructionAddress,
    /// The invoked program's account. Renamed from `program_id`; the legacy
    /// wire name is still accepted on input via a serde alias.
    #[serde(alias = "program_id")]
    ExecutingAccount,
    /// Index of the executing account within the transaction's resolved key
    /// list. Stored at ingest.
    ExecutingAccountIndex,
    /// The instruction's account arguments (pubkeys). Renamed from `accounts`;
    /// the legacy wire name is still accepted on input via a serde alias.
    #[serde(alias = "accounts")]
    AccountArguments,
    /// Positions of the account arguments in the resolved key list. Stored at
    /// ingest.
    AccountIndexArguments,
    Data,
    D1,
    D2,
    D4,
    D8,
    A0,
    A1,
    A2,
    A3,
    A4,
    A5,
    A6,
    A7,
    A8,
    A9,
    IsInner,
    /// Success of the parent transaction. Renamed from `is_committed`; the
    /// legacy wire name is still accepted on input via a serde alias.
    #[serde(alias = "is_committed")]
    TxSuccess,
    /// Per-invocation failure reason (e.g. "custom program error: 0x1").
    Error,
    /// Per-invocation compute units, when the source recorded them.
    ComputeUnitsConsumed,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    EnumString,
    VariantArray,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum LogField {
    Slot,
    TransactionIndex,
    InstructionAddress,
    ProgramId,
    Kind,
    Message,
}

/// Columns of the unified `account_activity` table: one row per
/// (transaction, account), carrying the native SOL change, the SPL token
/// balance, or both. Variant names must stay spelled exactly like the parquet
/// column names (strum derives snake_case); the schema-coverage test locks
/// this enum to `hypersync_solana_schema::account_activity()`.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    EnumString,
    VariantArray,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum AccountActivityField {
    Slot,
    TransactionIndex,
    TransactionId,
    AccountIndex,
    Account,
    PreBalance,
    PostBalance,
    IsSigner,
    IsWritable,
    IsFeePayer,
    FromLookupTable,
    Mint,
    /// Token-account owner before the tx (split from the old collapsed
    /// `owner` so an in-transaction owner change is visible).
    PreOwner,
    /// Token-account owner after the tx.
    PostOwner,
    TokenDecimals,
    PreTokenBalance,
    PostTokenBalance,
    PreProgramId,
    PostProgramId,
    /// Derived at serving time: authoritative token-side state of the row
    /// (`not_a_token` / `opened` / `closed` / `persisted`).
    TokenState,
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    Display,
    EnumString,
    VariantArray,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RewardField {
    Slot,
    Pubkey,
    Lamports,
    PostBalance,
    RewardType,
    Commission,
    /// Commission in basis points, for sources that report it.
    CommissionBps,
}

/// Lock `full_physical` and the derived-field classification to the parquet
/// schemas in `hypersync-solana-schema`. Every enum variant must either map
/// to a physical column (and appear in `full_physical` at the column's
/// schema position) or be listed in a `DERIVED_*` const: adding a field
/// without classifying it fails here.
#[cfg(test)]
mod schema_coverage {
    use std::fmt::Display;

    use strum::VariantArray;

    use super::*;

    fn column_names(schema: arrow::datatypes::SchemaRef) -> Vec<String> {
        schema.fields().iter().map(|f| f.name().clone()).collect()
    }

    fn assert_table<T>(table: &str, selected: &[T], schema: arrow::datatypes::SchemaRef)
    where
        T: VariantArray + Display + Copy + PartialEq,
    {
        let columns = column_names(schema);
        // Physical names match wire names since the Wave 2 API lock, so a
        // field's wire name is exactly its column name.
        let mapped: Vec<String> = selected.iter().map(|f| f.to_string()).collect();
        assert_eq!(
            mapped, columns,
            "{table}: full_physical must name every physical column in schema order"
        );
        // A variant excluded from full_physical is derived; its wire name
        // must not shadow a physical column (catches "was derived, became
        // physical" without updating the classification).
        for v in T::VARIANTS {
            if !selected.contains(v) {
                let wire = v.to_string();
                assert!(
                    !columns.contains(&wire),
                    "{table}: variant `{v}` is classified derived but `{wire}` is a physical column"
                );
            }
        }
    }

    #[test]
    fn full_physical_matches_schemas() {
        let sel = SolanaFieldSelection::full_physical();
        assert_table("block", &sel.block, hypersync_solana_schema::block());
        assert_table(
            "transaction",
            &sel.transaction,
            hypersync_solana_schema::transaction(),
        );
        assert_table(
            "instruction_call",
            &sel.instruction_call,
            hypersync_solana_schema::instruction_call(),
        );
        assert_table("log", &sel.log, hypersync_solana_schema::log());
        assert_table(
            "account_activity",
            &sel.account_activity,
            hypersync_solana_schema::account_activity(),
        );
        assert_table("reward", &sel.reward, hypersync_solana_schema::reward());
    }
}
