//! Assistance IDs only locate one online account device. They never grant access.
use crate::internet::account_client::valid_device;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const ID_LEN: usize = 9;
pub const PASSWORD_LEN: usize = 8;

fn number(value: u64) -> String {
    format!("{:09}", value % 1_000_000_000)
}

/// Use the same 50 public bits on all platforms. A collision is ambiguous
/// and must never pick the first online host.
pub fn short_id(full_id: &str) -> Option<String> {
    if !valid_device(full_id) {
        return None;
    }
    Some(number(u64::from_str_radix(&full_id[..14], 16).ok()? >> 6))
}

pub fn target(id: &str) -> Option<String> {
    let id = id.trim();
    if id.len() > 32 || !id.bytes().all(|b| b.is_ascii_digit() || b == b' ') {
        return None;
    }
    let digits = id.replace(' ', "");
    (digits.len() == ID_LEN).then_some(digits)
}

pub fn display_id(id: &str) -> String {
    match target(id) {
        Some(n) => format!("{} {} {}", &n[..3], &n[3..6], &n[6..]),
        None => id.to_owned(),
    }
}

/// Convert only the public locator in a saved device book. The live
/// protocol and the input form both use exactly one ID format.
pub(crate) fn stored_id(id: &str) -> Option<String> {
    if id.len() == 10 {
        let mut value = 0u64;
        for b in id.bytes() {
            value = value << 5 | ALPHABET.iter().position(|&x| x == b)? as u64;
        }
        return Some(number(value));
    }
    short_id(id).or_else(|| target(id))
}

pub(super) fn resolve_short<'a>(id: &str, devices: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let id = target(id)?;
    let mut matched = devices.filter(|d| short_id(d).as_deref() == Some(id.as_str()));
    let only = matched.next()?;
    matched.next().is_none().then_some(only)
}

pub fn is_password(input: &str) -> bool {
    let value = input.trim();
    value.len() == PASSWORD_LEN
        && value.bytes().all(|b| ALPHABET.contains(&b.to_ascii_uppercase()))
        && value.bytes().any(|b| b.is_ascii_digit())
        && value.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Only the two local owners of the host's keyed material (launcher and
/// serving process) can produce the password for a server challenge.
pub(super) fn password(material: &[u8]) -> Zeroizing<Vec<u8>> {
    for counter in 0..=u32::MAX {
        let hash = Sha256::new()
            .chain_update(b"eclipse-assistance-password-v1\0")
            .chain_update(material)
            .chain_update(counter.to_be_bytes())
            .finalize();
        let output: Zeroizing<Vec<u8>> = Zeroizing::new(
            hash[..PASSWORD_LEN].iter().map(|b| ALPHABET[(b & 31) as usize]).collect()
        );
        if output.iter().any(u8::is_ascii_digit) && output.iter().any(u8::is_ascii_alphabetic) {
            return output;
        }
    }
    unreachable!("no mixed password in the derivation space")
}

#[test]
fn assistance_identifiers_are_numeric_and_collision_safe() {
    let full = "0123456789abcdef".repeat(4);
    let short = short_id(&full).unwrap();
    assert_eq!(short.len(), 9);
    assert_eq!(target(&display_id(&short)), Some(short.clone()));
    assert_eq!(display_id("001002003"), "001 002 003");
    assert_eq!(target(" 001 002 003 ").as_deref(), Some("001002003"));
    assert!(target("123 45A 789").is_none());
    assert!(target("0123456789").is_none());
    assert!(target(&full).is_none());
    assert_eq!(stored_id(&full), Some(short.clone()));
    assert_eq!(stored_id("0000000001").as_deref(), Some("000000001"));
    assert_eq!(resolve_short(&short, [full.as_str()].into_iter()), Some(full.as_str()));
    let collision = format!("{}{}", &full[..14], "e".repeat(50));
    assert!(resolve_short(&short, [full.as_str(), collision.as_str()].into_iter()).is_none());
}

#[test]
fn assistance_password_is_always_mixed_and_case_insensitive() {
    for i in 0..100 {
        let secret = password(&[i; 32]);
        let text = std::str::from_utf8(&secret).unwrap();
        assert!(is_password(text) && is_password(&text.to_ascii_lowercase()));
        assert_eq!(text.len(), 8);
        assert_eq!(text, text.to_ascii_uppercase());
        assert_eq!(secret, password(&[i; 32]));
    }
    assert!(!is_password("12345678") && !is_password("ABCDEFGH"));
    assert!(!is_password("A12345678") && !is_password(" A123 4567 "));
}
