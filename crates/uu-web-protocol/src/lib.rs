//! Thin WASM bridge: use the same native Rust transcript logic and SPAKE2
//! primitive. Sockets, WebRTC media and secure key storage belong to the web
//! platform; no desktop capture/host or operating system API is in this crate.
use anyhow::{ensure, Result};
use hmac::Mac;
use serde_json::Value;
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use subtle::ConstantTimeEq;
use uu_proto::auth;
use wasm_bindgen::prelude::*;
use zeroize::Zeroizing;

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
#[wasm_bindgen]
impl ViewerPake {
    #[wasm_bindgen(constructor)]
    pub fn new(password: &[u8], viewer: &str, host: &str) -> std::result::Result<Self, JsValue> {
        (|| -> Result<Self> {
            ensure!(
                (8..=256).contains(&password.len()) && viewer != host,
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
