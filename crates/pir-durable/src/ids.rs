//! Branded record identifiers and commit sequences.
//!
//! Upstream (`src/ids.ts`) brands plain numbers with a phantom type. Rust gets
//! the same guarantee from a newtype carrying a zero-sized kind marker: an
//! `EntryId` cannot be passed where a `ConversationId` is expected, while the
//! wire form stays the bare JSON number the TypeScript storage writes.
//!
//! `Id<K>` is `i64` backed rather than `u64`: the upstream value is a JavaScript
//! safe integer (signed) and cursors subtract one from it, so the signed domain
//! keeps the arithmetic identical without extra casts.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::marker::PhantomData;

/// The record family an [`Id`] belongs to.
pub trait IdKind: 'static {
    /// Stable name used in diagnostics.
    const NAME: &'static str;
}

/// A branded numeric identifier. Serializes as its bare number.
///
/// `PhantomData<fn() -> K>` keeps the marker out of the auto-trait surface, so
/// every `Id<K>` is `Send`, `Sync` and `Copy` regardless of `K`. The trait
/// impls are written by hand for the same reason: a derive would add
/// `K: Clone`-style bounds to the generated impls.
pub struct Id<K: IdKind> {
    value: i64,
    _kind: PhantomData<fn() -> K>,
}

impl<K: IdKind> fmt::Debug for Id<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({})", K::NAME, self.value)
    }
}

impl<K: IdKind> Clone for Id<K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K: IdKind> Copy for Id<K> {}

impl<K: IdKind> Default for Id<K> {
    fn default() -> Self {
        Self::from_raw(0)
    }
}

impl<K: IdKind> PartialEq for Id<K> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<K: IdKind> Eq for Id<K> {}

impl<K: IdKind> PartialOrd for Id<K> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: IdKind> Ord for Id<K> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.value.cmp(&other.value)
    }
}

impl<K: IdKind> std::hash::Hash for Id<K> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.value.hash(state);
    }
}

/// The largest integer the wire format carries EXACTLY: JavaScript's
/// `Number.MAX_SAFE_INTEGER` (2^53 − 1).
///
/// IDs and commit sequences cross the JSON boundary as bare numbers, and every
/// JavaScript reader (including the TypeScript session and `JSON.parse`)
/// represents an integer exactly only up to this bound. A larger value would
/// silently change when read back, so the decoding boundary rejects it instead
/// of accepting a number no reader can reproduce.
pub const MAX_WIRE_INTEGER: i64 = (1 << 53) - 1;

/// Reject a decoded number outside ±[`MAX_WIRE_INTEGER`].
fn check_wire_integer<E: serde::de::Error>(value: i64, what: &str) -> Result<i64, E> {
    if (-MAX_WIRE_INTEGER..=MAX_WIRE_INTEGER).contains(&value) {
        Ok(value)
    } else {
        Err(E::custom(format!(
            "{what} {value} is outside the wire-safe integer range ±{MAX_WIRE_INTEGER}"
        )))
    }
}

impl<K: IdKind> Id<K> {
    /// Wrap a trusted numeric allocation or decoding boundary value.
    pub const fn from_raw(value: i64) -> Self {
        Self {
            value,
            _kind: PhantomData,
        }
    }

    /// The underlying number.
    pub const fn as_i64(self) -> i64 {
        self.value
    }

    /// The next identifier in numeric order, or `None` at the wire ceiling.
    ///
    /// The ceiling is [`MAX_WIRE_INTEGER`], not `i64::MAX`. The previous
    /// `saturating_add(1)` silently REPEATED the value once the bound was
    /// reached, so an exhausted allocator handed out a duplicate identifier
    /// instead of failing.
    pub const fn next(self) -> Option<Self> {
        if self.value >= MAX_WIRE_INTEGER {
            None
        } else {
            Some(Self::from_raw(self.value + 1))
        }
    }
}

impl<K: IdKind> fmt::Display for Id<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.value, f)
    }
}

impl<K: IdKind> Serialize for Id<K> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i64(self.value)
    }
}

impl<'de, K: IdKind> Deserialize<'de> for Id<K> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = i64::deserialize(deserializer)?;
        check_wire_integer::<D::Error>(value, "id")?;
        Ok(Self::from_raw(value))
    }
}

/// Apply the erased brand at a trusted numeric allocation or decoding boundary.
pub const fn id_from_number<K: IdKind>(value: i64) -> Id<K> {
    Id::from_raw(value)
}

/// Marker for conversation identifiers.
pub struct ConversationIdKind;
impl IdKind for ConversationIdKind {
    const NAME: &'static str = "conversation";
}

/// Marker for entry identifiers.
pub struct EntryIdKind;
impl IdKind for EntryIdKind {
    const NAME: &'static str = "entry";
}

/// Marker for task identifiers.
pub struct TaskIdKind;
impl IdKind for TaskIdKind {
    const NAME: &'static str = "task";
}

/// Marker for submission identifiers.
pub struct SubmissionIdKind;
impl IdKind for SubmissionIdKind {
    const NAME: &'static str = "submission";
}

/// Marker for document incarnation identifiers.
pub struct DocumentIdKind;
impl IdKind for DocumentIdKind {
    const NAME: &'static str = "document";
}

/// Identifier of one conversation.
pub type ConversationId = Id<ConversationIdKind>;
/// Identifier of one transcript entry.
pub type EntryId = Id<EntryIdKind>;
/// Identifier of one durable task.
pub type TaskId = Id<TaskIdKind>;
/// Identifier of one admitted submission.
pub type SubmissionId = Id<SubmissionIdKind>;
/// Identifier of one document incarnation.
pub type DocumentId = Id<DocumentIdKind>;

/// The root conversation always uses this reserved identifier.
pub const ROOT_CONVERSATION_ID: ConversationId = ConversationId::from_raw(1);

/// Strictly increasing sequence assigned to one atomic storage commit.
///
/// Gaps are permitted, matching the upstream contract.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Seq(i64);

impl Seq {
    /// Wrap a trusted storage sequence.
    pub const fn from_raw(value: i64) -> Self {
        Self(value)
    }

    /// The underlying number.
    pub const fn as_i64(self) -> i64 {
        self.0
    }

    /// The next sequence in numeric order, or `None` at the wire ceiling.
    ///
    /// A duplicate sequence makes the jsonl log fail recovery forever
    /// ("Commit sequence does not strictly increase"), so exhausting the
    /// sequence space must fail at the allocator, never repeat a value.
    pub const fn next(self) -> Option<Self> {
        if self.0 >= MAX_WIRE_INTEGER {
            None
        } else {
            Some(Self(self.0 + 1))
        }
    }
}

impl fmt::Display for Seq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Serialize for Seq {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i64(self.0)
    }
}

impl<'de> Deserialize<'de> for Seq {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = i64::deserialize(deserializer)?;
        check_wire_integer::<D::Error>(value, "commit sequence")?;
        Ok(Self(value))
    }
}

/// Apply the erased commit-sequence brand at a trusted storage boundary.
pub const fn seq_from_number(value: i64) -> Seq {
    Seq::from_raw(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_stops_at_the_wire_ceiling_instead_of_repeating() {
        assert_eq!(
            Seq::from_raw(MAX_WIRE_INTEGER - 1).next(),
            Some(Seq::from_raw(MAX_WIRE_INTEGER)),
            "the increment below the ceiling must advance"
        );
        assert_eq!(
            Seq::from_raw(MAX_WIRE_INTEGER).next(),
            None,
            "a sequence increment at the ceiling must fail, never repeat the value \
             (a duplicate Seq is unrecoverable)"
        );
        assert_eq!(
            DocumentId::from_raw(MAX_WIRE_INTEGER).next(),
            None,
            "an id increment at the ceiling must fail, never hand out a duplicate"
        );
        assert_eq!(
            DocumentId::from_raw(41).next(),
            Some(DocumentId::from_raw(42))
        );
    }

    #[test]
    fn decoding_rejects_numbers_javascript_cannot_represent_exactly() {
        assert_eq!(MAX_WIRE_INTEGER, 9_007_199_254_740_991);
        assert!(serde_json::from_str::<Seq>(&MAX_WIRE_INTEGER.to_string()).is_ok());
        assert!(serde_json::from_str::<DocumentId>(&MAX_WIRE_INTEGER.to_string()).is_ok());

        let above = (MAX_WIRE_INTEGER + 1).to_string();
        let error = serde_json::from_str::<Seq>(&above).expect_err("sequence above the ceiling");
        assert!(
            error.to_string().contains("wire-safe"),
            "a hostile sequence must fail with the typed bound error, got: {error}"
        );
        let error =
            serde_json::from_str::<DocumentId>(&above).expect_err("id above the ceiling");
        assert!(
            error.to_string().contains("wire-safe"),
            "a hostile id must fail with the typed bound error, got: {error}"
        );
        let below = (-(MAX_WIRE_INTEGER + 1)).to_string();
        assert!(
            serde_json::from_str::<DocumentId>(&below).is_err(),
            "a negative id below the ceiling is rejected too"
        );
    }
}
