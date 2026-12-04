//! Human-readable assistance locators and the compact half of the password.
//! The short locator is never a device identity or a permission.
use anyhow::{ensure, Result};
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const LOCATOR_LEN: usize = 10;
const ROUTING_LEN: usize = 8;
pub(super) const SEED_BYTES: usize = 10;
const SEED_LEN: usize = SEED_BYTES * 8 / 5;

fn digit(byte: u8) -> Option<u8> {
    ALPHABET.iter().position(|&v| v == byte.to_ascii_uppercase()).map(|v| v as u8)
}

pub fn short_id(full_id: &str) -> Option<String> {
    if !super::account_client::valid_device(full_id) { return None; }
    let bytes = hex::decode(&full_id[..14]).ok()?;
    let value = bytes.into_iter().fold(0u64, |a, b| a << 8 | b as u64) >> 6;
    Some((0..LOCATOR_LEN).rev().map(|i| ALPHABET[((value >> (i * 5)) & 31) as usize] as char).collect())
}

pub fn is_short_id(id: &str) -> bool {
    id.len() == LOCATOR_LEN && id.bytes().all(|b| digit(b).is_some())
}

pub fn target(id: &str) -> Option<String> {
    let id = id.trim();
    if is_short_id(id) { return Some(id.to_ascii_uppercase()); }
    let id = id.to_ascii_lowercase();
    super::account_client::valid_device(&id).then_some(id)
}

pub(super) fn resolve_short<'a>(id: &str, devices: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    if !is_short_id(id) { return None; }
    let mut matches = devices.filter(|device| short_id(device).is_some_and(|short| short.eq_ignore_ascii_case(id)));
    let only = matches.next()?;
    matches.next().is_none().then_some(only)
}

pub(super) fn routing_code() -> String {
    let mut bytes = [0u8; ROUTING_LEN];
    OsRng.fill_bytes(&mut bytes);
    std::iter::once('c').chain(bytes.into_iter().map(|b| ALPHABET[(b & 31) as usize] as char)).collect()
}

pub(super) fn is_compact_code(code: &str) -> bool {
    code.len() == 1 + ROUTING_LEN && code.starts_with('c')
        && code.as_bytes()[1..].iter().all(|b| ALPHABET.contains(b))
}

pub(super) fn key(seed: &[u8]) -> Zeroizing<Vec<u8>> {
    debug_assert_eq!(seed.len(), SEED_BYTES);
    let hash = Sha256::new().chain_update(b"eclipse-assist-compact-proof-v1\0").chain_update(seed).finalize();
    Zeroizing::new(hash[..16].to_vec())
}

pub(super) fn format(code: &str, seed: &[u8]) -> String {
    debug_assert!(is_compact_code(code));
    debug_assert_eq!(seed.len(), SEED_BYTES);
    let value = seed.iter().fold(0u128, |a, &b| a << 8 | b as u128);
    let mut password = code[1..].to_owned();
    password.extend((0..SEED_LEN).rev().map(|i| ALPHABET[((value >> (i * 5)) & 31) as usize] as char));
    password
}

pub(super) fn parse(password: &str) -> Result<(Zeroizing<String>, Zeroizing<Vec<u8>>)> {
    ensure!(password.len() == ROUTING_LEN + SEED_LEN && password.bytes().all(|b| digit(b).is_some()),
        "{}", uu_i18n::text("远程协助密码格式无效"));
    let code = Zeroizing::new(format!("c{}", password[..ROUTING_LEN].to_ascii_uppercase()));
    let value = password.as_bytes()[ROUTING_LEN..].iter().fold(0u128, |a, &b| a << 5 | digit(b).unwrap() as u128);
    let mut seed = Zeroizing::new([0u8; SEED_BYTES]);
    seed.copy_from_slice(&value.to_be_bytes()[16 - SEED_BYTES..]);
    Ok((code, key(seed.as_slice())))
}

#[test]
fn compact_locator_and_password_roundtrip_without_special_chars() {
    let full = "0123456789abcdef".repeat(4);
    let short = short_id(&full).unwrap();
    assert_eq!(short.len(), 10);
    assert_eq!(target(&short.to_ascii_lowercase()), Some(short.clone()));
    assert_eq!(resolve_short(&short, [full.as_str()].into_iter()), Some(full.as_str()));
    let collision = format!("{}{}", &full[..14], "e".repeat(50));
    assert!(resolve_short(&short, [full.as_str(), collision.as_str()].into_iter()).is_none());
    assert_eq!(target(&full.to_ascii_uppercase()), Some(full));
    let seed = [0, 0, 1, 2, 3, 4, 5, 6, 7, 255];
    let code = routing_code();
    let password = format(&code, &seed);
    assert_eq!(password.len(), 24);
    assert!(password.bytes().all(|b| b.is_ascii_alphanumeric()));
    let (decoded, proof) = parse(&password.to_ascii_lowercase()).unwrap();
    assert_eq!(decoded.as_str(), code);
    assert_eq!(*proof, *key(&seed));
    assert!(parse(&format!("{password}!")).is_err());
}
