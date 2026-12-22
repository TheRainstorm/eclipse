//! Atomic replacement for local account state. Temporary files are private
//! from creation and remain on the destination filesystem for atomic rename.
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

/// Protect configuration-scoped IPC and state files before creating them.
pub(crate) fn private_directory(path: &Path) -> anyhow::Result<()> {
    use anyhow::ensure;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "{}", uu_i18n::format!("本机通信目录无效"));
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::{ffi::OsStrExt,fs::MetadataExt};
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::{
                Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SetFileSecurityW, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
            },
        };
        fs::create_dir_all(path)?;
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_dir() && meta.file_attributes() & 0x400 == 0,
            "{}", uu_i18n::format!("本机通信目录无效"));
        // Inside the Windows background service (SYSTEM), match the service's
        // protected DACL (SYSTEM + Administrators) so service upgrades verify
        // the directory cleanly. Ordinary user profiles use Owner Rights only.
        // https://learn.microsoft.com/windows/win32/secauthz/security-descriptor-string-format
        let is_system = crate::service_admin::windows::process_user(unsafe {
            windows_sys::Win32::System::Threading::GetCurrentProcess()
        })
        .is_ok_and(|sid| sid == "S-1-5-18");
        let sddl = if is_system {
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0"
        } else {
            "D:P(A;OICI;FA;;;OW)\0"
        };
        let descriptor: Vec<u16> = sddl.encode_utf16().collect();
        let mut raw = std::ptr::null_mut();
        ensure!(
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    descriptor.as_ptr(),
                    1,
                    &mut raw,
                    std::ptr::null_mut(),
                )
            } != 0,
            "{}", uu_i18n::format!("无法保护本机通信目录"));
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let ok = unsafe {
            SetFileSecurityW(
                wide.as_ptr(),
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                raw,
            )
        };
        unsafe {
            LocalFree(raw);
        }
        ensure!(
            ok != 0,
            "{}", uu_i18n::format!("无法设置本机通信目录权限：{}",
            std::io::Error::last_os_error()));
    }
    Ok(())
}

struct PendingFile(PathBuf);
impl Drop for PendingFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if path.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "account state needs a file name",
        ));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_file_name(format!(".uu-account-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    // Construct the guard only after create_new succeeds: a collision must
    // never delete another file that this call did not create.
    let temporary = PendingFile(temporary);
    let written = (|| {
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    written?;
    // The standard library also handles Windows POSIX rename semantics for
    // files still held by concurrent readers. A bare MoveFileExW does not.
    // https://doc.rust-lang.org/std/fs/fn.rename.html
    fs::rename(&temporary.0, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn account_write_failure_preserves_destination_and_removes_private_temporary_file() {
        let root = std::env::temp_dir().join(format!("uu-private-write-{}", uuid::Uuid::new_v4()));
        let destination = root.join("existing-directory");
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("sentinel"), b"preserve").unwrap();
        let result = write_atomic(&destination, b"new state");
        assert!(result.is_err());
        assert_eq!(fs::read(destination.join("sentinel")).unwrap(), b"preserve");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
