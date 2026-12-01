//! Shared, platform-independent transcript encoding for native and Web peers.
//! Neither transport, OS identity storage nor desktop authorization belongs here.
use anyhow::{ensure, Result};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Object key order is explicit even if a consumer enables serde_json's
/// preserve_order feature. String values (including SDP line endings) are
/// unchanged, since the proof binds the exact exchanged message.
pub fn canonical_json(value: &Value) -> Result<Vec<u8>> {
    fn ordered(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort_unstable();
                Value::Object(
                    keys.into_iter()
                        .map(|key| (key.clone(), ordered(&map[key])))
                        .collect(),
                )
            }
            Value::Array(values) => Value::Array(values.iter().map(ordered).collect()),
            _ => value.clone(),
        }
    }
    Ok(serde_json::to_vec(&ordered(value))?)
}

fn digest(value: Value) -> Result<Vec<u8>> {
    Ok(Sha256::digest(canonical_json(&value)?).to_vec())
}

pub fn bootstrap_binding(session: &str, offer: &Value, answer: &Value) -> Result<Vec<u8>> {
    digest(json!({"domain":"eclipse-bootstrap-v2","session":session,"offer":offer,"answer":answer}))
}

pub fn device_context(
    binding: &[u8],
    viewer: &Value,
    host: &Value,
    viewer_nonce: &str,
    host_nonce: &str,
) -> Result<Vec<u8>> {
    ensure!(
        binding.len() == 32,
        "missing authenticated transport binding"
    );
    digest(
        json!({"domain":"eclipse-device-auth-v2","binding":hex::encode(binding),
        "viewer":viewer,"host":host,"viewer_nonce":viewer_nonce,"host_nonce":host_nonce}),
    )
}

pub fn method_context(base: Vec<u8>, method: &str, salt: Option<&str>) -> Result<Vec<u8>> {
    match method {
        "code" | "public_key" => return Ok(base),
        "temporary_code" => ensure!(salt.is_none(), "invalid temporary pairing parameters"),
        "password" => ensure!(
            salt.is_some_and(|s| s.len() == 32 && hex::decode(s).is_ok()),
            "invalid password pairing salt"
        ),
        _ => anyhow::bail!("invalid pairing method"),
    }
    digest(
        json!({"domain":"eclipse-device-auth-method-v1","context":hex::encode(base),"method":method,"salt":salt}),
    )
}

pub fn device_proof(context: &[u8], host: bool, permissions: Option<&Value>) -> Result<Vec<u8>> {
    canonical_json(&json!({"context":hex::encode(context),"host":host,"permissions":permissions}))
}

pub fn confirmation(
    key: &[u8],
    context: &[u8],
    viewer_share: &[u8],
    host_share: &[u8],
    host: bool,
) -> Result<Hmac<Sha256>> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key)?;
    mac.update(b"eclipse-pair-confirm-v2\0");
    mac.update(context);
    mac.update(viewer_share);
    mac.update(host_share);
    mac.update(&[u8::from(host)]);
    Ok(mac)
}

pub fn assistance_confirmation(key: &[u8], context: &[u8], host: bool) -> Result<Hmac<Sha256>> {
    ensure!(key.len() == 16, "invalid assistance key");
    let mut mac = Hmac::<Sha256>::new_from_slice(key)?;
    mac.update(b"eclipse-assist-proof-v1\0");
    mac.update(context);
    mac.update(&[u8::from(host)]);
    Ok(mac)
}

pub fn enrollment_proof(nonce: &str, email: &str, device_id: &str, bearer: &str) -> Vec<u8> {
    format!(
        "eclipse-account-enroll-v1\n{nonce}\n{}\n{device_id}\n{bearer}",
        email.trim().to_ascii_lowercase()
    )
    .into_bytes()
}

pub fn bearer(root: &[u8]) -> Result<String> {
    ensure!(root.len() == 32, "invalid device root");
    let mut mac = Hmac::<Sha256>::new_from_slice(root)?;
    mac.update(b"eclipse-account-wss-bearer-v1");
    Ok(hex::encode(mac.finalize().into_bytes()))
}

pub fn signal_proof(nonce: &str, service: &str, device: &str, bearer: &str) -> Vec<u8> {
    format!("eclipse-browser-auth-v1\n{nonce}\n{service}\n{device}\n{bearer}").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_object_keys_and_sdp_line_endings_are_stable() {
        let a: Value =
            serde_json::from_str(r#"{"z":{"sdp":"x\r\ny","type":"offer"},"a":1}"#).unwrap();
        let b: Value =
            serde_json::from_str(r#"{"a":1,"z":{"type":"offer","sdp":"x\r\ny"}}"#).unwrap();
        assert_eq!(canonical_json(&a).unwrap(), canonical_json(&b).unwrap());
        assert_eq!(
            canonical_json(&a).unwrap(),
            br#"{"a":1,"z":{"sdp":"x\r\ny","type":"offer"}}"#
        );
        assert_eq!(bootstrap_binding("session", &a, &b).unwrap().len(), 32);
        assert_ne!(
            bootstrap_binding("session", &a, &b).unwrap(),
            bootstrap_binding("other", &a, &b).unwrap()
        );
    }
}
