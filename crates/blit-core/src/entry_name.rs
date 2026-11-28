//! manifest-key-display-text (D-2026-11-24-1: a display string is never an
//! identity): the one key a transfer knows an entry by, from its manifest to
//! its outcome.
//!
//! An entry's name is its exact text and, where it is not text, its exact
//! bytes (contract v7, `FileHeader.raw_relative_path`). Two names that are
//! not valid UTF-8 can show as one text (`x\x80` and `x\x81` are both
//! `x\u{FFFD}`); keyed by that text, they were one entry, and the second was
//! refused at the destination's manifest intake. [`EntryName`] is equal to
//! another, and hashes, by the name's EXACT BYTES alone ([`EntryName::exact`]):
//! its raw bytes where it has them, its text's otherwise. Raw bytes are
//! present only for a name that is not valid UTF-8, so no raw name's bytes
//! are ever a text's, and two names are the same entry exactly where they
//! are the same name on a filesystem that keeps names as bytes.
//!
//! The common case — every name valid text — pays nothing for it: the key
//! holds the text and no bytes, hashes the text's bytes as the `String` key
//! did, and a map of it is looked up by the borrowed bytes
//! (`Borrow<[u8]>`), so no lookup allocates.

use std::borrow::Borrow;
use std::hash::{Hash, Hasher};

use crate::generated::FileHeader;

/// The exact name an entry is known by: its text, and its bytes where its
/// name is not text (contract v7, D-F). Equal, ordered and hashed by
/// [`Self::exact`] — never by the text shown for it.
#[derive(Debug, Clone, Default)]
pub struct EntryName {
    /// The text of the name: exact where the name is text, the text nearest
    /// it (lossy) where it is not. For people, and the identity only where
    /// `raw` is absent.
    pub text: String,
    /// The name's exact bytes, `/`-separated, present only where the name
    /// is not valid UTF-8.
    pub raw: Option<Vec<u8>>,
}

impl EntryName {
    /// The name of `text` with the bytes `raw` where it has them. Bytes that
    /// are the text's own are no second form of it and are dropped.
    pub fn of(text: &str, raw: Option<&[u8]>) -> Self {
        Self {
            text: text.to_string(),
            raw: raw
                .filter(|raw| *raw != text.as_bytes())
                .map(<[u8]>::to_vec),
        }
    }

    /// [`Self::of`], taking both owned.
    pub fn owned(text: String, raw: Option<Vec<u8>>) -> Self {
        let raw = raw.filter(|raw| raw.as_slice() != text.as_bytes());
        Self { text, raw }
    }

    /// A name that is text.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            raw: None,
        }
    }

    /// The name a manifest header gives its entry.
    pub fn of_header(header: &FileHeader) -> Self {
        Self::of(&header.relative_path, header.raw_relative_path.as_deref())
    }

    /// The name a wire message gives an entry in a non-optional `bytes`
    /// field, where empty means "the name is text".
    pub fn from_wire(text: &str, raw: &[u8]) -> Self {
        Self::of(text, (!raw.is_empty()).then_some(raw))
    }

    /// The name a data-plane record gives an entry: its exact bytes — the
    /// text's where they are valid UTF-8, the name's own otherwise (its text
    /// then the nearest; the destination takes the text its manifest gave).
    pub fn from_exact(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(text) => Self { text, raw: None },
            Err(error) => {
                let bytes = error.into_bytes();
                Self {
                    text: String::from_utf8_lossy(&bytes).into_owned(),
                    raw: Some(bytes),
                }
            }
        }
    }

    /// The name's exact bytes: its raw bytes where it has them, its text's
    /// otherwise. The identity.
    pub fn exact(&self) -> &[u8] {
        exact_of(&self.text, self.raw.as_deref())
    }

    /// The name's bytes where it is not text.
    pub fn raw(&self) -> Option<&[u8]> {
        self.raw.as_deref()
    }

    /// The name's bytes where it is not text, for a wire `bytes` field
    /// (empty where the name is text).
    pub fn raw_or_empty(&self) -> Vec<u8> {
        self.raw.clone().unwrap_or_default()
    }

    /// Whether this is the name `header` gives its entry.
    pub fn names(&self, header: &FileHeader) -> bool {
        self.exact() == exact_of_header(header)
    }

    /// How the name is shown to a person — never an identity.
    pub fn shown(&self) -> &str {
        crate::transfers::failures::shown_path(&self.text)
    }
}

/// The exact bytes of the name `text` with the bytes `raw` where it has
/// them — [`EntryName::exact`] without building the name.
pub fn exact_of<'a>(text: &'a str, raw: Option<&'a [u8]>) -> &'a [u8] {
    raw.unwrap_or(text.as_bytes())
}

/// The exact bytes of the name a manifest header gives its entry.
pub fn exact_of_header(header: &FileHeader) -> &[u8] {
    exact_of(&header.relative_path, header.raw_relative_path.as_deref())
}

/// Anything that names an entry exactly — a name, a manifest header — and
/// a text, which names the entry whose name IS that text. A set or map of
/// [`EntryName`]s is asked by it without building a name.
pub trait Named {
    /// The exact bytes of the name.
    fn exact_name(&self) -> &[u8];
}

impl Named for EntryName {
    fn exact_name(&self) -> &[u8] {
        self.exact()
    }
}

impl Named for FileHeader {
    fn exact_name(&self) -> &[u8] {
        exact_of_header(self)
    }
}

/// A text names the entry whose name is that text — never one whose name
/// is not text and only shows as it.
impl Named for str {
    fn exact_name(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl Named for String {
    fn exact_name(&self) -> &[u8] {
        self.as_bytes()
    }
}

/// Exact bytes name the entry whose name they are.
impl Named for [u8] {
    fn exact_name(&self) -> &[u8] {
        self
    }
}

impl<T: Named + ?Sized> Named for &T {
    fn exact_name(&self) -> &[u8] {
        (**self).exact_name()
    }
}

/// A text is the name of the entry whose name is that text.
impl From<String> for EntryName {
    fn from(text: String) -> Self {
        Self::text(text)
    }
}

impl From<&str> for EntryName {
    fn from(text: &str) -> Self {
        Self::text(text)
    }
}

impl From<&String> for EntryName {
    fn from(text: &String) -> Self {
        Self::text(text.clone())
    }
}

impl From<&EntryName> for EntryName {
    fn from(name: &EntryName) -> Self {
        name.clone()
    }
}

impl PartialEq for EntryName {
    fn eq(&self, other: &Self) -> bool {
        self.exact() == other.exact()
    }
}

impl Eq for EntryName {}

impl Hash for EntryName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // As `[u8]` hashes, so a map keyed by names is looked up by bytes.
        self.exact().hash(state);
    }
}

impl PartialOrd for EntryName {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for EntryName {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.exact().cmp(other.exact())
    }
}

impl Borrow<[u8]> for EntryName {
    fn borrow(&self) -> &[u8] {
        self.exact()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    /// Two names that show as one text are two entries; a name is the same
    /// entry as itself whichever form names it.
    #[test]
    fn two_names_of_one_text_are_two_entries() {
        let first = EntryName::of("x\u{FFFD}", Some(b"x\x80"));
        let second = EntryName::of("x\u{FFFD}", Some(b"x\x81"));
        assert_eq!(first.text, second.text, "they show as one text");
        assert_ne!(first, second, "and are two names");
        let set: HashSet<EntryName> = [first.clone(), second.clone()].into();
        assert_eq!(set.len(), 2);
        // Nor is either the name whose text it shows as.
        assert_ne!(first, EntryName::text("x\u{FFFD}"));
        assert_eq!(first, EntryName::from_exact(b"x\x80".to_vec()));
        assert_eq!(
            EntryName::from_exact(b"x\x80".to_vec()).text,
            "x\u{FFFD}",
            "a record's bytes give the text nearest them"
        );
    }

    /// A map of names is looked up by the bytes alone, as a `String` map was
    /// by the text, and bytes that are the text's own are no second form.
    #[test]
    fn a_map_of_names_is_looked_up_by_the_exact_bytes() {
        let mut map: HashMap<EntryName, u32> = HashMap::new();
        map.insert(EntryName::of("x\u{FFFD}", Some(b"x\x80")), 1);
        map.insert(EntryName::of("x\u{FFFD}", Some(b"x\x81")), 2);
        map.insert(EntryName::text("plain"), 3);
        assert_eq!(map.get(b"x\x80".as_slice()), Some(&1));
        assert_eq!(map.get(b"x\x81".as_slice()), Some(&2));
        assert_eq!(map.get(b"plain".as_slice()), Some(&3));
        assert_eq!(map.get("x\u{FFFD}".as_bytes()), None);
        assert_eq!(EntryName::of("plain", Some(b"plain")).raw, None);
        assert_eq!(EntryName::from_wire("plain", b""), EntryName::text("plain"));
    }
}
