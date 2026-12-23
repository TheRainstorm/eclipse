//! Per-user, local-machine Generic Credentials. Each target identifies only
//! Eclipse's own exact scoped key.
use super::{Entry, MAX_PASSWORD};
use anyhow::{ensure, Result};
use std::{io, ptr};
use windows_sys::Win32::{
    Foundation::ERROR_NOT_FOUND,
    Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    },
};
use zeroize::{Zeroize, Zeroizing};

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
fn absent(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_NOT_FOUND as i32)
}

struct Credential(*mut CREDENTIALW);
impl Drop for Credential {
    fn drop(&mut self) {
        // CredReadW transfers the whole allocation to us. Clear its secret
        // before releasing it with the matching system API.
        unsafe {
            if let Some(value) = self.0.as_mut() {
                let size = value.CredentialBlobSize as usize;
                if !value.CredentialBlob.is_null() && size <= MAX_PASSWORD {
                    std::slice::from_raw_parts_mut(value.CredentialBlob, size).zeroize();
                }
                CredFree(self.0.cast());
            }
        }
    }
}

pub(super) fn load(entry: &Entry<'_>) -> Result<Option<Zeroizing<String>>> {
    let target = wide(entry.target);
    let mut credential = ptr::null_mut();
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
        let error = io::Error::last_os_error();
        return if absent(&error) {
            Ok(None)
        } else {
            Err(error.into())
        };
    }
    let owned = Credential(credential);
    let value =
        unsafe { owned.0.as_ref() }.ok_or_else(|| anyhow::anyhow!("empty credential response"))?;
    let size = value.CredentialBlobSize as usize;
    ensure!(
        value.Type == CRED_TYPE_GENERIC
            && !value.CredentialBlob.is_null()
            && size > 0
            && size <= MAX_PASSWORD,
        "invalid credential blob"
    );
    let bytes = unsafe { std::slice::from_raw_parts(value.CredentialBlob, size) };
    Ok(Some(Zeroizing::new(std::str::from_utf8(bytes)?.to_owned())))
}

pub(super) fn save(entry: &Entry<'_>, password: &str) -> Result<()> {
    let mut target = wide(entry.target);
    let mut username = wide(entry.username);
    let mut comment = wide(entry.label);
    let mut secret = Zeroizing::new(password.as_bytes().to_vec());
    let mut credential: CREDENTIALW = unsafe { std::mem::zeroed() };
    credential.Type = CRED_TYPE_GENERIC;
    credential.TargetName = target.as_mut_ptr();
    credential.UserName = username.as_mut_ptr();
    credential.Comment = comment.as_mut_ptr();
    credential.CredentialBlob = secret.as_mut_ptr();
    credential.CredentialBlobSize = secret.len() as u32;
    credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
    // The supplied buffers stay live through the synchronous CredWriteW call.
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub(super) fn forget(entry: &Entry<'_>) -> Result<()> {
    let target = wide(entry.target);
    if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
        let error = io::Error::last_os_error();
        if !absent(&error) {
            return Err(error.into());
        }
    }
    Ok(())
}
