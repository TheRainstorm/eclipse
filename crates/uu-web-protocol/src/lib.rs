//! Thin WASM bridge: use the same native Rust transcript logic and SPAKE2
//! primitive. Ed25519 also supports single-use browser identities when WebCrypto
//! lacks the algorithm. Sockets, media and persistent keys stay in the browser.
use anyhow::{ensure, Result};
use hmac::Mac;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde_json::Value;
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use subtle::ConstantTimeEq;
use uu_proto::auth;
use wasm_bindgen::prelude::*;
use zeroize::{Zeroize, Zeroizing};

fn js(error: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&error.to_string())
}
fn parse(json: &str, max: usize) -> Result<Value> {
    ensure!(json.len() <= max, "protocol message too large");
    Ok(serde_json::from_str(json)?)
}
fn bytes(hex: &str, len: usize) -> Result<Vec<u8>> {
    ensure!(hex.len() == len * 2, "invalid cryptographic value size");
    Ok(hex::decode(hex)?)
}

#[wasm_bindgen]
pub fn device_id(public_key: &str) -> std::result::Result<String, JsValue> {
    Ok(hex::encode(Sha256::digest(
        bytes(public_key, 32).map_err(js)?,
    )))
}

#[wasm_bindgen]
pub struct EphemeralSigningKey(Zeroizing<[u8; 32]>);

#[wasm_bindgen]
impl EphemeralSigningKey {
    #[wasm_bindgen(constructor)]
    pub fn new(seed: &mut [u8]) -> std::result::Result<Self, JsValue> {
        let key: [u8; 32] = (&*seed).try_into().map_err(|_| js("invalid Ed25519 seed length"))?;
        seed.zeroize();
        Ok(Self(Zeroizing::new(key)))
    }

    pub fn public_key(&self) -> std::result::Result<String, JsValue> {
        Ok(hex::encode(self.pair()?.public_key().as_ref()))
    }

    pub fn sign(&self, message: &[u8]) -> std::result::Result<String, JsValue> {
        if message.len() > 32 * 1024 {
            return Err(js("device signature transcript too large"));
        }
        Ok(hex::encode(self.pair()?.sign(message).as_ref()))
    }
}

impl EphemeralSigningKey {
    fn pair(&self) -> std::result::Result<Ed25519KeyPair, JsValue> {
        Ed25519KeyPair::from_seed_unchecked(self.0.as_ref()).map_err(js)
    }
}

#[wasm_bindgen]
pub fn verify_device_signature(
    public_key: &str,
    message: &[u8],
    proof: &str,
) -> std::result::Result<bool, JsValue> {
    let key = bytes(public_key, 32).map_err(js)?;
    let proof = bytes(proof, 64).map_err(js)?;
    Ok(message.len() <= 32 * 1024 && UnparsedPublicKey::new(&ED25519, key).verify(message, &proof).is_ok())
}
#[wasm_bindgen]
pub fn bootstrap_binding(
    session: &str,
    offer: &str,
    answer: &str,
) -> std::result::Result<String, JsValue> {
    (|| -> Result<String> {
        Ok(hex::encode(auth::bootstrap_binding(
            session,
            &parse(offer, 256 * 1024)?,
            &parse(answer, 256 * 1024)?,
        )?))
    })()
    .map_err(js)
}
#[wasm_bindgen]
pub fn device_context(
    binding: &str,
    viewer: &str,
    host: &str,
    viewer_nonce: &str,
    host_nonce: &str,
    method: &str,
    salt: Option<String>,
) -> std::result::Result<String, JsValue> {
    (|| -> Result<String> {
        let base = auth::device_context(
            &bytes(binding, 32)?,
            &parse(viewer, 8192)?,
            &parse(host, 8192)?,
            viewer_nonce,
            host_nonce,
        )?;
        Ok(hex::encode(auth::method_context(
            base,
            method,
            salt.as_deref(),
        )?))
    })()
    .map_err(js)
}
#[wasm_bindgen]
pub fn device_proof(
    context: &str,
    host: bool,
    permissions: Option<String>,
) -> std::result::Result<Vec<u8>, JsValue> {
    (|| -> Result<Vec<u8>> {
        let permissions = permissions
            .as_deref()
            .map(|json| parse(json, 8192))
            .transpose()?;
        auth::device_proof(&bytes(context, 32)?, host, permissions.as_ref())
    })()
    .map_err(js)
}
#[wasm_bindgen]
pub fn enrollment_proof(nonce: &str, email: &str, device: &str, bearer: &str) -> Vec<u8> {
    auth::enrollment_proof(nonce, email, device, bearer)
}
#[wasm_bindgen]
pub fn signal_proof(nonce: &str, service: &str, device: &str, bearer: &str) -> Vec<u8> {
    auth::signal_proof(nonce, service, device, bearer)
}
#[wasm_bindgen]
pub fn account_bearer(root: &[u8]) -> std::result::Result<String, JsValue> {
    auth::bearer(root).map_err(js)
}
#[wasm_bindgen]
pub fn assistance_confirmation(
    key: &[u8],
    context: &str,
    host: bool,
) -> std::result::Result<String, JsValue> {
    (|| -> Result<String> {
        Ok(hex::encode(
            auth::assistance_confirmation(key, &bytes(context, 32)?, host)?
                .finalize()
                .into_bytes(),
        ))
    })()
    .map_err(js)
}
#[wasm_bindgen]
pub fn verify_tag(expected: &str, received: &str) -> bool {
    match (bytes(expected, 32), bytes(received, 32)) {
        (Ok(a), Ok(b)) => bool::from(a.ct_eq(&b)),
        _ => false,
    }
}

#[wasm_bindgen]
pub struct ViewerPake {
    state: Option<Spake2<Ed25519Group>>,
    share: Vec<u8>,
}

fn valid_pairing_secret(password: &[u8]) -> bool {
    (password.len() == 4 && password.iter().all(u8::is_ascii_digit))
        || (8..=256).contains(&password.len())
}

#[test]
fn wasm_pairing_accepts_short_numeric_pins_and_legacy_secrets() {
    assert!(valid_pairing_secret(b"0042"));
    assert!(valid_pairing_secret(b"00001234"));
    assert!(valid_pairing_secret(&[255; 32]));
    for bad in [b"042".as_slice(), b"0a42", b"0123456"] {
        assert!(!valid_pairing_secret(bad));
    }
}
#[wasm_bindgen]
impl ViewerPake {
    #[wasm_bindgen(constructor)]
    pub fn new(password: &[u8], viewer: &str, host: &str) -> std::result::Result<Self, JsValue> {
        (|| -> Result<Self> {
            ensure!(
                valid_pairing_secret(password) && viewer != host,
                "invalid pairing parameters"
            );
            let _ = bytes(viewer, 32)?;
            let _ = bytes(host, 32)?;
            let (state, share) = Spake2::<Ed25519Group>::start_a(
                &Password::new(password),
                &Identity::new(viewer.as_bytes()),
                &Identity::new(host.as_bytes()),
            );
            Ok(Self {
                state: Some(state),
                share,
            })
        })()
        .map_err(js)
    }
    pub fn share(&self) -> String {
        hex::encode(&self.share)
    }
    /// Finish once, retain no key. Both confirmation values bind the
    /// exchanged SPAKE2 shares, device cards, nonces and bootstrap SDP.
    pub fn finish(
        &mut self,
        peer_share: &str,
        context: &str,
    ) -> std::result::Result<String, JsValue> {
        (|| -> Result<String> {
            let state = self
                .state
                .take()
                .ok_or_else(|| anyhow::anyhow!("pairing already finished"))?;
            let remote = bytes(peer_share, 33)?;
            let context = bytes(context, 32)?;
            let key = Zeroizing::new(
                state
                    .finish(&remote)
                    .map_err(|_| anyhow::anyhow!("pairing exchange failed"))?,
            );
            let viewer = auth::confirmation(&key, &context, &self.share, &remote, false)?
                .finalize()
                .into_bytes();
            let host = auth::confirmation(&key, &context, &self.share, &remote, true)?
                .finalize()
                .into_bytes();
            Ok(
                serde_json::json!({"viewer_tag":hex::encode(viewer),"host_tag":hex::encode(host)})
                    .to_string(),
            )
        })()
        .map_err(js)
    }
}
