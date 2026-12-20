//! Lossless DOM character data and its scalar-value projection for layout.
//!
//! DOMString holds arbitrary UTF-16 code units, including lone surrogates.
//! UTF-8 callers keep their compact representation; UTF-16 data is converted
//! lossily only when a scalar consumer requests `as_str_lossy()`.
//! The cached projection never changes the authoritative code units.

use std::{borrow::Cow, sync::OnceLock};

#[derive(Clone, Debug)]
pub struct DomString(Repr);

#[derive(Clone, Debug)]
enum Repr {
    Utf8(String),
    Utf16 {
        units: Vec<u16>,
        scalar: OnceLock<String>,
    },
}

impl DomString {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_utf16(units: Vec<u16>) -> Self {
        Self(Repr::Utf16 {
            units,
            scalar: OnceLock::new(),
        })
    }

    /// Original DOM code units, never the layout projection.
    pub fn to_utf16(&self) -> Cow<'_, [u16]> {
        match &self.0 {
            Repr::Utf8(s) => Cow::Owned(s.encode_utf16().collect()),
            Repr::Utf16 { units, .. } => Cow::Borrowed(units),
        }
    }

    /// Original code units without materializing a UTF-16 projection.
    pub fn utf16_units(&self) -> impl Iterator<Item = u16> + '_ {
        enum Units<'a> {
            Utf8(std::str::EncodeUtf16<'a>),
            Utf16(std::iter::Copied<std::slice::Iter<'a, u16>>),
        }
        impl Iterator for Units<'_> {
            type Item = u16;
            fn next(&mut self) -> Option<u16> {
                match self {
                    Self::Utf8(units) => units.next(),
                    Self::Utf16(units) => units.next(),
                }
            }
        }
        match &self.0 {
            Repr::Utf8(text) => Units::Utf8(text.encode_utf16()),
            Repr::Utf16 { units, .. } => Units::Utf16(units.iter().copied()),
        }
    }

    /// Scalar-value UTF-8 for layout/byte consumers. Lone surrogates become U+FFFD.
    pub fn as_str_lossy(&self) -> &str {
        match &self.0 {
            Repr::Utf8(s) => s,
            Repr::Utf16 { units, scalar } => scalar.get_or_init(|| String::from_utf16_lossy(units)),
        }
    }

    pub fn is_empty(&self) -> bool {
        match &self.0 {
            Repr::Utf8(s) => s.is_empty(),
            Repr::Utf16 { units, .. } => units.is_empty(),
        }
    }

    /// Scan a space-separated HTML token list without allocating a scalar projection.
    pub fn contains_ascii_token(&self, keyword: &str) -> bool {
        if keyword.is_empty() || !keyword.is_ascii() {
            return false;
        }
        match &self.0 {
            Repr::Utf8(text) => text
                .split_ascii_whitespace()
                .any(|token| token.eq_ignore_ascii_case(keyword)),
            Repr::Utf16 { units, .. } => units
                .split(|unit| u8::try_from(*unit).is_ok_and(|byte| byte.is_ascii_whitespace()))
                .any(|token| {
                    token.len() == keyword.len()
                        && token.iter().zip(keyword.bytes()).all(|(&unit, expected)| {
                            u8::try_from(unit)
                                .is_ok_and(|byte| byte.eq_ignore_ascii_case(&expected))
                        })
                }),
        }
    }

    /// Constant-time upper bound on code units, without creating a projection.
    pub fn utf16_len_bound(&self) -> usize {
        match &self.0 {
            Repr::Utf8(s) => s.len(),
            Repr::Utf16 { units, .. } => units.len(),
        }
    }

    /// Heap payload retained by a mutation record, including any cached view.
    pub fn retained_bytes(&self) -> usize {
        match &self.0 {
            Repr::Utf8(s) => s.capacity(),
            Repr::Utf16 { units, scalar } => units
                .capacity()
                .saturating_mul(2)
                .saturating_add(scalar.get().map_or(0, String::capacity)),
        }
    }

    pub fn push_str(&mut self, text: &str) {
        match &mut self.0 {
            Repr::Utf8(s) => s.push_str(text),
            Repr::Utf16 { units, scalar } => {
                units.extend(text.encode_utf16());
                scalar.take();
            }
        }
    }

    /// Concatenate code units, including surrogate pairs split across nodes.
    pub fn push_dom(&mut self, text: &Self) {
        match &text.0 {
            Repr::Utf8(s) => self.push_str(s),
            Repr::Utf16 { units, .. } => self.push_units(units),
        }
    }

    pub fn push_units(&mut self, text: &[u16]) {
        if text.is_empty() {
            return;
        }
        if let Repr::Utf8(s) = &self.0 {
            self.0 = Repr::Utf16 {
                units: s.encode_utf16().collect(),
                scalar: OnceLock::new(),
            };
        }
        if let Repr::Utf16 { units, scalar } = &mut self.0 {
            units.extend_from_slice(text);
            scalar.take();
        }
    }

    pub fn push(&mut self, c: char) {
        self.push_str(c.encode_utf8(&mut [0; 4]));
    }
}

impl Default for DomString {
    fn default() -> Self {
        Self(Repr::Utf8(String::new()))
    }
}
impl From<String> for DomString {
    fn from(s: String) -> Self {
        Self(Repr::Utf8(s))
    }
}
impl From<&str> for DomString {
    fn from(s: &str) -> Self {
        s.to_owned().into()
    }
}
impl From<&String> for DomString {
    fn from(s: &String) -> Self {
        s.as_str().into()
    }
}
impl From<&DomString> for DomString {
    fn from(s: &DomString) -> Self {
        s.clone()
    }
}
impl std::fmt::Display for DomString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_str_lossy().fmt(f)
    }
}
impl PartialEq for DomString {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Repr::Utf8(a), Repr::Utf8(b)) => a == b,
            (Repr::Utf16 { units: a, .. }, Repr::Utf16 { units: b, .. }) => a == b,
            (Repr::Utf8(text), Repr::Utf16 { units, .. })
            | (Repr::Utf16 { units, .. }, Repr::Utf8(text)) => {
                text.encode_utf16().eq(units.iter().copied())
            }
        }
    }
}
impl Eq for DomString {}
impl std::hash::Hash for DomString {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.to_utf16().hash(state);
    }
}

impl PartialEq<str> for DomString {
    fn eq(&self, s: &str) -> bool {
        self == &Self::from(s)
    }
}
impl PartialEq<&str> for DomString {
    fn eq(&self, s: &&str) -> bool {
        self == *s
    }
}
impl<'a> FromIterator<&'a DomString> for DomString {
    fn from_iter<T: IntoIterator<Item = &'a DomString>>(iter: T) -> Self {
        let mut out = Self::new();
        for s in iter {
            out.push_dom(s);
        }
        out
    }
}

impl PartialOrd for DomString {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for DomString {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.to_utf16().as_ref().cmp(other.to_utf16().as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::DomString;

    #[test]
    fn scalar_cache_is_invalidated_when_halves_join() {
        let mut s = DomString::from_utf16(vec![0xD83D]);
        assert_eq!(s.as_str_lossy(), "�");
        s.push_units(&[0xDE00]);
        assert_eq!(s.as_str_lossy(), "😀");
        s.push_str("!");
        assert_eq!(s.as_str_lossy(), "😀!");
        assert_eq!(s.to_utf16().as_ref(), [0xD83D, 0xDE00, 33]);
    }

    #[test]
    fn equality_compares_code_units_not_scalar_projections() {
        let hi = DomString::from_utf16(vec![0xD800]);
        let lo = DomString::from_utf16(vec![0xDC00]);
        assert_ne!(hi, lo);
        assert_ne!(hi, DomString::from("�"));
        assert_eq!(
            DomString::from_utf16(vec![0xD83D, 0xDE00]),
            DomString::from("😀")
        );
    }

    #[test]
    fn mixed_equality_matches_exact_units_in_both_directions() {
        for text in ["", "out", "out\0", "é😀", "�"] {
            let utf8 = DomString::from(text);
            for units in [
                vec![],
                vec![0xD800],
                vec![0xDC00],
                vec![0xFFFD],
                "out".encode_utf16().collect(),
                "out\0".encode_utf16().collect(),
                "é😀".encode_utf16().collect(),
            ] {
                let expected = text.encode_utf16().collect::<Vec<_>>() == units;
                let utf16 = DomString::from_utf16(units);
                assert_eq!(utf8 == utf16, expected);
                assert_eq!(utf16 == utf8, expected);
            }
        }
    }

    #[test]
    fn hashing_agrees_across_representations_and_ignores_scalar_cache() {
        use std::hash::{Hash, Hasher};
        fn hash(value: &DomString) -> u64 {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            value.hash(&mut hasher);
            hasher.finish()
        }
        let utf8 = DomString::from("😀");
        let utf16 = DomString::from_utf16(vec![0xD83D, 0xDE00]);
        assert_eq!(hash(&utf8), hash(&utf16));
        let lone = DomString::from_utf16(vec![0xD800]);
        let before = hash(&lone);
        assert_eq!(lone.as_str_lossy(), "�");
        assert_eq!(before, hash(&lone));
        assert_ne!(lone, DomString::from("�"));
    }

    #[test]
    fn retained_size_includes_utf16_and_cached_projection() {
        let s = DomString::from_utf16(vec![0xD800; 100]);
        let before = s.retained_bytes();
        assert!(before >= 200);
        let bytes = s.as_str_lossy().len();
        assert!(s.retained_bytes() >= before + bytes);
    }
}
