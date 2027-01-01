//! Lossless DOMString attribute names in markup5ever's UTF-8 atoms.
//! DOM rejects NUL in attribute names and HTML tokenization replaces it.
//! Escape lone surrogates as NUL plus a private-use scalar. A literal private-use
//! scalar stays unchanged. Lookup strings (including observer filters) need not
//! be valid names, so double their literal NULs to prevent forged matches.
//! https://dom.spec.whatwg.org/#concept-element-attributes-get-by-name
use crate::{DomString, QualName, dom_api::DomError};
use std::borrow::Cow;

pub fn key(name: &DomString) -> Cow<'_, str> {
    let scalar = name.as_str_lossy();
    if !scalar.contains(['\0', '\u{fffd}']) {
        return Cow::Borrowed(scalar);
    }
    let mut key = String::with_capacity(scalar.len());
    for decoded in char::decode_utf16(name.utf16_units()) {
        match decoded {
            Ok('\0') => key.push_str("\0\0"),
            Ok(c) => key.push(c),
            Err(error) => {
                key.push('\0');
                let value = u32::from(error.unpaired_surrogate()) + 0x800;
                key.push(char::from_u32(value).expect("surrogates map to U+E000..U+E7FF"));
            }
        }
    }
    Cow::Owned(key)
}

/// Decode only attribute components, never values, namespace URIs or element names.
pub fn text(key: &str) -> DomString {
    if !key.contains('\0') {
        return key.into();
    }
    let mut units = Vec::with_capacity(key.len());
    let mut chars = key.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\0' {
            match chars.peek() {
                Some('\0') => {
                    chars.next();
                    units.push(0);
                    continue;
                }
                Some(&next @ '\u{e000}'..='\u{e7ff}') => {
                    chars.next();
                    units.push(next as u16 - 0x800);
                    continue;
                }
                _ => {}
            }
        }
        units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
    }
    DomString::from_utf16(units)
}

/// Validate before encoding. The scalar projection preserves all forbidden
/// characters, ASCII delimiters and reserved namespace spellings.
pub fn validate(namespace: &str, qualified: &DomString) -> Result<QualName, DomError> {
    let name = crate::validate_qualified_name(namespace, qualified.as_str_lossy())?;
    let Cow::Owned(encoded) = key(qualified) else {
        return Ok(name);
    };
    let (prefix, local) = encoded
        .split_once(':')
        .map_or((None, encoded.as_str()), |(prefix, local)| {
            (Some(prefix.into()), local)
        });
    Ok(QualName::new(prefix, name.ns, local.into()))
}

/// Size of a stored name component when returned to script. Every NUL in
/// a validated name is an escape marker for exactly one following BMP unit.
pub fn component_units(part: &str) -> usize {
    part.encode_utf16().filter(|&unit| unit != 0).count()
}

pub fn qualified_units(name: &QualName) -> usize {
    component_units(&name.local).saturating_add(
        name.prefix
            .as_deref()
            .map_or(0, |prefix| component_units(prefix) + 1),
    )
}
