//! Carry the requested Windows launcher restart across clean UI shutdown.
use std::{cell::RefCell, io, path::PathBuf, process::Command, rc::Rc};

#[derive(Clone, Default)]
pub(super) struct Restart(Rc<RefCell<Option<PathBuf>>>);

impl Restart {
    pub(super) fn request(&self) -> io::Result<()> {
        // An installed Windows package updates this path in place. Start it
        // again after releasing the launcher lock, even if this process still
        // has the previous executable mapped. No commands or flags to replay.
        let executable = std::env::current_exe()?;
        if !executable.is_file() || executable.parent().is_none() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "Eclipse executable is unavailable"));
        }
        *self.0.borrow_mut() = Some(executable);
        Ok(())
    }

    pub(super) fn reopen_after_shutdown(&self) {
        let Some(mut command) = self.take_command() else { return };
        if let Err(error) = command.spawn() {
            let message: Vec<_> = uu_i18n::format!("无法重启 Eclipse：{error}").encode_utf16().chain(Some(0)).collect();
            let title: Vec<_> = crate::brand::NAME.encode_utf16().chain(Some(0)).collect();
            unsafe {
                use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK, MB_TASKMODAL};
                MessageBoxW(std::ptr::null_mut(), message.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR | MB_TASKMODAL);
            }
        }
    }

    fn take_command(&self) -> Option<Command> {
        let executable = self.0.borrow_mut().take()?;
        let mut command = Command::new(&executable);
        command.current_dir(executable.parent().unwrap());
        Some(command)
    }
}

#[test]
fn restart_reopens_the_same_installation_without_args_once() {
    let executable = std::env::current_exe().unwrap();
    let restart = Restart::default();
    assert!(restart.take_command().is_none());
    restart.request().unwrap();
    let command = restart.clone().take_command().unwrap();
    assert_eq!(command.get_program(), executable.as_os_str());
    assert_eq!(command.get_current_dir(), executable.parent());
    assert_eq!(command.get_args().count(), 0);
    assert!(restart.take_command().is_none());
}
