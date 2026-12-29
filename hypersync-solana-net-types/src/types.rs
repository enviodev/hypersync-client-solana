//! Shared value types for the Solana HyperSync wire surface.
//!
//! The byte newtypes ([`Address`], [`Hash`], [`Signature`]) hold the decoded
//! bytes; base58 is presentation-only (`Display` / `FromStr` / serde), so the
//! JSON wire is unchanged from the plain-string era while Rust code gets type
//! safety, inline storage, and cheap comparisons.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Error parsing a base58 value into one of the fixed-size byte newtypes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseBase58Error {
    /// The type being parsed, e.g. "Address".
    pub ty: &'static str,
    /// Expected byte length after decoding.
    pub expected_len: usize,
    kind: ParseBase58ErrorKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParseBase58ErrorKind {
    Decode,
    Len(usize),
}

impl fmt::Display for ParseBase58Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ParseBase58ErrorKind::Decode => {
                write!(f, "{}: invalid base58", self.ty)
            }
            ParseBase58ErrorKind::Len(got) => write!(
                f,
                "{}: decoded to {} bytes, expected {}",
                self.ty, got, self.expected_len
            ),
        }
    }
}

impl std::error::Error for ParseBase58Error {}

/// Decodes any base58 text, to say why `five8` refused it: `five8` doesn't
/// report how many bytes a text of the wrong length holds.
#[cold]
fn decode_any_length<const N: usize>(
    s: &str,
    ty: &'static str,
) -> Result<[u8; N], ParseBase58Error> {
    let mut bytes = [0u8; N];
    let kind = match bs58::decode(s).onto(&mut bytes[..]) {
        Ok(written) if written == N => return Ok(bytes),
        Ok(written) => ParseBase58ErrorKind::Len(written),
        Err(bs58::decode::Error::BufferTooSmall) => ParseBase58ErrorKind::Len(usize::MAX),
        Err(_) => ParseBase58ErrorKind::Decode,
    };
    Err(ParseBase58Error {
        ty,
        expected_len: N,
        kind,
    })
}

macro_rules! base58_newtype {
    ($(#[$doc:meta])* $name:ident, $len:literal, $encode:path, $decode:path, $max_text_len:path) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub [u8; $len]);

        impl $name {
            pub const LEN: usize = $len;

            pub fn as_bytes(&self) -> &[u8; $len] {
                &self.0
            }
        }

        impl From<[u8; $len]> for $name {
            fn from(bytes: [u8; $len]) -> Self {
                Self(bytes)
            }
        }

        impl AsRef<[u8]> for $name {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut text = [0u8; $max_text_len];
                let len = usize::from($encode(&self.0, &mut text));
                f.write_str(std::str::from_utf8(&text[..len]).expect("base58 is ASCII"))
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self)
            }
        }

        impl FromStr for $name {
            type Err = ParseBase58Error;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                let mut bytes = [0u8; $len];
                match $decode(s, &mut bytes) {
                    Ok(()) => Ok(Self(bytes)),
                    Err(_) => decode_any_length(s, stringify!($name)).map(Self),
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let s = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
                s.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

base58_newtype!(
    /// A 32-byte Solana account address (pubkey), base58 on the wire.
    Address,
    32,
    five8::encode_32,
    five8::decode_32,
    five8::BASE58_ENCODED_32_MAX_LEN
);
base58_newtype!(
    /// A 32-byte hash (blockhash / recent_blockhash), base58 on the wire.
    Hash,
    32,
    five8::encode_32,
    five8::decode_32,
    five8::BASE58_ENCODED_32_MAX_LEN
);
base58_newtype!(
    /// A 64-byte ed25519 transaction signature (also the transaction id),
    /// base58 on the wire.
    Signature,
    64,
    five8::encode_64,
    five8::decode_64,
    five8::BASE58_ENCODED_64_MAX_LEN
);

/// Reorg guard attached to query responses: the server's current in-memory
/// head window (its last block, plus the first slot of the window and that
/// slot's parent hash), so a consumer can detect a fork and unwind before
/// committing. Absent when the server has no complete window to describe.
///
/// Shape mirrors the EVM `RollbackGuard` field-for-field with Solana naming
/// (`slot_number` vs `block_number`, `blockhash` vs `hash`,
/// `first_previous_blockhash` vs `first_parent_hash`).
// No deny_unknown_fields: this is a RESPONSE type, so an old client must
// tolerate fields a newer server adds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackGuard {
    /// The last slot in the server's in-memory window.
    pub slot_number: u64,
    /// Timestamp of the last block.
    pub timestamp: i64,
    /// Blockhash of the last block.
    pub blockhash: Hash,
    /// The first slot in the server's in-memory window.
    pub first_slot_number: u64,
    /// Previous blockhash of the first block in the window.
    pub first_previous_blockhash: Hash,
}

/// Classification of a log line, as stored in the `logs.kind` column.
///
/// Source caveat: SQD-ingested ranges and default (canonical-fidelity) RPC
/// ranges only carry the semantic kinds `log` / `data` / `other`; the framing
/// `invoke` / `success` / `failed` / `consumed` lines are dropped for
/// cross-source row parity (see the server's solana-rpc-sqd-log-parity doc).
/// Consumers must not assume every invocation has an `invoke` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogKind {
    /// "Program <id> invoke [<depth>]"
    Invoke,
    /// "Program <id> success"
    Success,
    /// "Program <id> failed: <err>"
    Failed,
    /// "Program <id> consumed <n> of <m> compute units"
    Consumed,
    /// "Program log: <msg>" (message stored with the prefix stripped)
    Log,
    /// "Program data: <base64>" (message stored with the prefix stripped)
    Data,
    /// Any line the normalizer did not recognize, kept verbatim (e.g.
    /// "Program return: <id> <data>").
    Other,
}

impl LogKind {
    /// All kinds, in declaration order.
    pub const ALL: &'static [LogKind] = &[
        LogKind::Invoke,
        LogKind::Success,
        LogKind::Failed,
        LogKind::Consumed,
        LogKind::Log,
        LogKind::Data,
        LogKind::Other,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            LogKind::Invoke => "invoke",
            LogKind::Success => "success",
            LogKind::Failed => "failed",
            LogKind::Consumed => "consumed",
            LogKind::Log => "log",
            LogKind::Data => "data",
            LogKind::Other => "other",
        }
    }

    /// Parse a stored kind string, folding anything unrecognized into
    /// [`LogKind::Other`] so a future server-side kind cannot break old
    /// clients (the raw line survives in `message`, so nothing is lost).
    pub fn from_stored(s: &str) -> Self {
        match s {
            "invoke" => LogKind::Invoke,
            "success" => LogKind::Success,
            "failed" => LogKind::Failed,
            "consumed" => LogKind::Consumed,
            "log" => LogKind::Log,
            "data" => LogKind::Data,
            _ => LogKind::Other,
        }
    }
}

impl fmt::Display for LogKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// STRICT parse for filter input: an unknown kind is an error (unlike
/// [`LogKind::from_stored`], which folds unknowns into `Other` for response
/// decoding).
impl FromStr for LogKind {
    type Err = UnknownLogKind;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match LogKind::from_stored(s) {
            LogKind::Other if s != "other" => Err(UnknownLogKind(s.to_owned())),
            kind => Ok(kind),
        }
    }
}

/// Error for [`LogKind::from_str`] on an unrecognized kind string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownLogKind(pub String);

impl fmt::Display for UnknownLogKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown log kind {:?}, expected one of invoke/success/failed/consumed/log/data/other",
            self.0
        )
    }
}

impl std::error::Error for UnknownLogKind {}

/// Token-side state of an `account_activity` row, derived at serving time
/// from the presence of the pre/post token columns. When selected it is
/// authoritative, so a consumer never has to infer "is this a token account"
/// from nulls (which under all-Option responses would conflate "not selected"
/// with "not a token account").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenState {
    /// The row has no token side (a native-only lamport change).
    NotAToken,
    /// The token account was created during this transaction (post only).
    Opened,
    /// The token account was closed during this transaction (pre only).
    Closed,
    /// The token account existed before and after (pre and post).
    Persisted,
}

impl TokenState {
    pub fn as_str(&self) -> &'static str {
        match self {
            TokenState::NotAToken => "not_a_token",
            TokenState::Opened => "opened",
            TokenState::Closed => "closed",
            TokenState::Persisted => "persisted",
        }
    }
}

impl fmt::Display for TokenState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_round_trips_base58() {
        let s = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
        let a: Address = s.parse().unwrap();
        assert_eq!(a.to_string(), s);
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(json, format!("\"{s}\""));
        let back: Address = serde_json::from_str(&json).unwrap();
        assert_eq!(back, a);
    }

    #[test]
    fn signature_is_64_bytes() {
        // A 64-byte signature encodes to ~87-88 base58 chars.
        let sig = Signature([7u8; 64]);
        let s = sig.to_string();
        let back: Signature = s.parse().unwrap();
        assert_eq!(back, sig);
        // A 32-byte value must NOT parse as a Signature.
        let addr = Address([7u8; 32]).to_string();
        assert!(addr.parse::<Signature>().is_err());
        // And a signature-length value must not parse as an Address.
        assert!(s.parse::<Address>().is_err());
    }

    #[test]
    fn invalid_base58_errors() {
        // '0', 'I', 'O', 'l' are not in the base58 alphabet.
        assert!("0OIl".parse::<Address>().is_err());
    }

    /// `N` bytes to compare with bs58: `1` and `0xff` after every possible
    /// number of leading zeros, all zeros included, and pseudo-random ones.
    fn sample_values<const N: usize>() -> Vec<[u8; N]> {
        let mut values = Vec::new();
        for fill in [1, 0xff] {
            for zeros in 0..=N {
                values.push(std::array::from_fn(|i| if i < zeros { 0 } else { fill }));
            }
        }
        let mut state = 1u64;
        for _ in 0..20_000 {
            values.push(std::array::from_fn(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 56) as u8
            }));
        }
        values
    }

    #[test]
    fn values_convert_as_with_bs58() {
        for bytes in sample_values::<32>() {
            let text = bs58::encode(bytes).into_string();
            assert_eq!(
                (Address(bytes).to_string(), text.parse()),
                (text.clone(), Ok(Address(bytes)))
            );
            assert_eq!(
                (Hash(bytes).to_string(), text.parse()),
                (text, Ok(Hash(bytes)))
            );
        }
        for bytes in sample_values::<64>() {
            let text = bs58::encode(bytes).into_string();
            assert_eq!(
                (Signature(bytes).to_string(), text.parse()),
                (text, Ok(Signature(bytes)))
            );
        }
    }

    /// What parsing `text` as `N` bytes gave when bs58 alone did it.
    fn parse_with_bs58<const N: usize>(text: &str, ty: &str) -> Result<[u8; N], String> {
        let mut bytes = [0u8; N];
        match bs58::decode(text).onto(&mut bytes[..]) {
            Ok(len) if len == N => Ok(bytes),
            Ok(len) => Err(format!("{ty}: decoded to {len} bytes, expected {N}")),
            Err(bs58::decode::Error::BufferTooSmall) => Err(format!(
                "{ty}: decoded to {} bytes, expected {N}",
                usize::MAX
            )),
            Err(_) => Err(format!("{ty}: invalid base58")),
        }
    }

    #[test]
    fn any_text_is_accepted_or_rejected_as_with_bs58() {
        let mut texts: Vec<String> = [
            "",
            "0",
            "O",
            "I",
            "l",
            " ",
            "!",
            "\0",
            "é",
            "1111111111111111111111111111111é",
        ]
        .map(String::from)
        .to_vec();
        // Every length around the valid ones, from the lowest digit, the
        // highest, and one after a leading zero.
        for len in 1..=100 {
            texts.push("1".repeat(len));
            texts.push("z".repeat(len));
            texts.push(format!("1{}", "z".repeat(len)));
            texts.push(format!("{}0", "z".repeat(len)));
        }
        for len in [0, 1, 31, 33, 63, 65, 66] {
            texts.push(bs58::encode(vec![0xff; len]).into_string());
            texts.push(bs58::encode(vec![1; len]).into_string());
        }
        // The first values past 32 and 64 bytes, as long as a valid text.
        for len in [33, 65] {
            let mut bytes = vec![0; len];
            bytes[0] = 1;
            texts.push(bs58::encode(bytes).into_string());
        }
        // A valid text with one character replaced, or space around it.
        for valid in [Address([7; 32]).to_string(), Signature([7; 64]).to_string()] {
            for position in 0..valid.len() {
                let mut text = valid.clone();
                text.replace_range(position..=position, "0");
                texts.push(text);
            }
            texts.push(format!(" {valid}"));
            texts.push(format!("{valid}\n"));
        }

        for text in &texts {
            assert_eq!(
                (
                    text.parse().map(|Address(b)| b).map_err(|e| e.to_string()),
                    text.parse().map(|Hash(b)| b).map_err(|e| e.to_string()),
                    text.parse()
                        .map(|Signature(b)| b)
                        .map_err(|e| e.to_string()),
                ),
                (
                    parse_with_bs58::<32>(text, "Address"),
                    parse_with_bs58::<32>(text, "Hash"),
                    parse_with_bs58::<64>(text, "Signature"),
                ),
                "{text:?}"
            );
        }
        let errors = ["", "0", "1", &"z".repeat(50)]
            .map(|text| text.parse::<Address>().unwrap_err().to_string());
        assert_eq!(
            errors,
            [
                "Address: decoded to 0 bytes, expected 32".to_string(),
                "Address: invalid base58".to_string(),
                "Address: decoded to 1 bytes, expected 32".to_string(),
                format!("Address: decoded to {} bytes, expected 32", usize::MAX),
            ]
        );
    }

    #[test]
    fn log_kind_wire_and_stored_forms() {
        let json = serde_json::to_string(&LogKind::Consumed).unwrap();
        assert_eq!(json, "\"consumed\"");
        assert_eq!(LogKind::from_stored("consumed"), LogKind::Consumed);
        assert_eq!(LogKind::from_stored("brand_new_kind"), LogKind::Other);
        for k in LogKind::ALL {
            assert_eq!(LogKind::from_stored(k.as_str()), *k);
        }
    }

    #[test]
    fn token_state_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&TokenState::NotAToken).unwrap(),
            "\"not_a_token\""
        );
    }
}
