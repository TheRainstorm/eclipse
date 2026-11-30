//! wlroots gamma control owns restoration; KMS verifies that blanking happens
//! after composition. A compositor advertising the protocol can still reject a head.
#[path = "linux/kms.rs"]
mod kms;
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeMap,
    fs::File,
    os::fd::{AsFd, AsRawFd, FromRawFd},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, OnceLock, Weak,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use wayland_client::{
    protocol::{wl_callback, wl_output, wl_registry},
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols_wlr::gamma_control::v1::client::{
    zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1 as Manager,
    zwlr_gamma_control_v1::{self, ZwlrGammaControlV1 as Control},
};

struct Head {
    output: wl_output::WlOutput,
    name: String,
    control: Option<Control>,
    size: u32,
    sent: bool,
    verified_blob: Option<u64>,
}
#[derive(Default)]
struct State {
    heads: BTreeMap<u32, Head>,
    manager: Option<(u32, Manager)>,
    screencopy: Option<u32>,
    sync: bool,
    failed: bool,
    changed: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        s: &mut Self,
        reg: &wl_registry::WlRegistry,
        e: wl_registry::Event,
        _: &(),
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        match e {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_output" => {
                let output = reg.bind(name, version.min(4), q, name);
                s.heads.insert(
                    name,
                    Head {
                        output,
                        name: String::new(),
                        control: None,
                        size: 0,
                        sent: false,
                        verified_blob: None,
                    },
                );
                s.changed = true;
            }
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == Manager::interface().name => {
                s.manager = Some((name, reg.bind(name, 1, q, ())));
            }
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == "zwlr_screencopy_manager_v1" => {
                s.screencopy = Some(name);
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(head) = s.heads.remove(&name) {
                    if let Some(c) = head.control {
                        c.destroy();
                    }
                    if head.output.version() >= 3 {
                        head.output.release();
                    }
                    s.changed = true;
                }
                if s.manager.as_ref().is_some_and(|(id, _)| *id == name)
                    || s.screencopy == Some(name)
                {
                    s.failed = true;
                }
            }
            _ => {}
        }
    }
}
impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        s: &mut Self,
        _: &wl_output::WlOutput,
        e: wl_output::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = e {
            if let Some(head) = s.heads.get_mut(id) {
                head.name = name;
                s.changed = true;
            }
        }
    }
}
impl Dispatch<Control, u32> for State {
    fn event(
        s: &mut Self,
        _: &Control,
        e: zwlr_gamma_control_v1::Event,
        id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(head) = s.heads.get_mut(id) {
            match e {
                zwlr_gamma_control_v1::Event::GammaSize { size } => head.size = size,
                zwlr_gamma_control_v1::Event::Failed => s.failed = true,
                _ => {}
            }
        }
    }
}
impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        s: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        s.sync = true;
    }
}
wayland_client::delegate_noop!(State: ignore Manager);

struct Session {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    outputs: BTreeMap<String, kms::Output>,
}
impl Session {
    fn discover() -> Result<Self> {
        ensure!(
            std::env::var_os("WAYLAND_DISPLAY").is_some(),
            "display blanking requires a native Wayland session"
        );
        let connection = Connection::connect_to_env()?;
        let queue = connection.new_event_queue();
        connection.display().get_registry(&queue.handle(), ());
        let mut s = Self {
            connection,
            queue,
            state: State::default(),
            outputs: BTreeMap::new(),
        };
        s.sync()?;
        s.sync()?;
        s.inventory()?;
        Ok(s)
    }
    fn inventory(&mut self) -> Result<()> {
        ensure!(
            self.state.screencopy.is_some() && self.state.manager.is_some(),
            "compositor lacks native screencopy or gamma control"
        );
        self.outputs = kms::outputs()?;
        ensure!(
            self.outputs.len() == self.state.heads.len(),
            "Wayland outputs differ from active DRM connectors"
        );
        let names: std::collections::BTreeSet<_> =
            self.state.heads.values().map(|h| &h.name).collect();
        ensure!(
            names.len() == self.outputs.len()
                && self.outputs.keys().all(|name| names.contains(name)),
            "cannot match all Wayland displays to KMS"
        );
        for h in self.state.heads.values().filter(|h| h.control.is_none()) {
            ensure!(
                self.outputs[&h.name].blob()? == 0,
                "display already has a custom gamma table"
            );
        }
        self.state.changed = false;
        Ok(())
    }
    fn step(&mut self) -> Result<()> {
        self.queue.dispatch_pending(&mut self.state)?;
        self.connection.flush()?;
        if let Some(read) = self.queue.prepare_read() {
            let mut fd = libc::pollfd {
                fd: read.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let n = unsafe { libc::poll(&mut fd, 1, 60) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    return Err(err.into());
                }
            }
            if n > 0 {
                read.read()?;
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        ensure!(
            !self.state.failed,
            "compositor revoked or rejected hardware gamma control"
        );
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        self.state.sync = false;
        self.connection.display().sync(&self.queue.handle(), ());
        let until = Instant::now() + Duration::from_secs(2);
        while !self.state.sync {
            ensure!(Instant::now() < until, "compositor did not respond");
            self.step()?;
        }
        Ok(())
    }
    fn apply(&mut self) -> Result<()> {
        self.inventory()?;
        let manager = &self
            .state
            .manager
            .as_ref()
            .context("gamma control unavailable")?
            .1;
        for (id, h) in self
            .state
            .heads
            .iter_mut()
            .filter(|(_, h)| h.control.is_none())
        {
            h.control = Some(manager.get_gamma_control(&h.output, &self.queue.handle(), *id));
        }
        self.sync()?;
        ensure!(
            !self.state.changed,
            "display topology changed during gamma acquisition"
        );
        for head in self.state.heads.values_mut().filter(|h| !h.sent) {
            ensure!(
                (2..=1_048_576).contains(&head.size),
                "invalid or unsupported gamma table size"
            );
            let fd =
                unsafe { libc::memfd_create(c"eclipse-display-blank".as_ptr(), libc::MFD_CLOEXEC) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let file = unsafe { File::from_raw_fd(fd) };
            file.set_len(u64::from(head.size) * 6)?; // A new sparse memfd reads as three zero-filled u16 arrays.
            head.control
                .as_ref()
                .context("missing gamma control")?
                .set_gamma(file.as_fd());
            head.sent = true;
        }
        self.sync()?;
        ensure!(
            !self.state.changed,
            "output changed before the gamma commit"
        );
        // A request/roundtrip alone is not proof that a KMS commit occurred.
        let until = Instant::now() + Duration::from_secs(1);
        while !self.black()? {
            ensure!(
                Instant::now() < until,
                "physical displays did not commit a black hardware LUT"
            );
            self.step()?;
            ensure!(
                !self.state.changed,
                "displays changed during hardware verification"
            );
        }
        Ok(())
    }
    fn black(&mut self) -> Result<bool> {
        ensure!(
            !self.state.heads.is_empty(),
            "display has no active outputs"
        );
        for h in self.state.heads.values_mut() {
            let out = self.outputs.get(&h.name).context("unverified output")?;
            let blob = out.blob()?;
            if h.verified_blob != Some(blob) {
                if !out.is_black(blob)? {
                    return Ok(false);
                }
                h.verified_blob = Some(blob);
            }
        }
        Ok(true)
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let touched: Vec<_> = self
            .state
            .heads
            .values()
            .filter(|h| h.sent)
            .map(|h| h.name.clone())
            .collect();
        for h in self.state.heads.values_mut() {
            if let Some(control) = h.control.take() {
                control.destroy();
            }
        }
        let _ = self.connection.flush();
        // Release is compositor-owned even on client death. On a normal close,
        // wait briefly for the hardware commit before reporting the lease gone.
        if !touched.is_empty() {
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                if touched.iter().all(|name| {
                    self.outputs.get(name).is_none_or(|out| {
                        out.blob().and_then(|v| out.is_default(v)).unwrap_or(false)
                    })
                }) {
                    break;
                }
                if Instant::now() >= deadline {
                    tracing::warn!(
                        "original display gamma not observed after releasing compositor control"
                    );
                    break;
                }
                thread::sleep(Duration::from_millis(16));
            }
        }
    }
}
pub(super) struct Surface {
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}
impl Surface {
    pub(super) fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}
impl Drop for Surface {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
fn current() -> &'static Mutex<Weak<Surface>> {
    static CURRENT: OnceLock<Mutex<Weak<Surface>>> = OnceLock::new();
    CURRENT.get_or_init(Default::default)
}
pub(super) fn supported() -> bool {
    if current()
        .lock()
        .unwrap()
        .upgrade()
        .is_some_and(|v| v.active())
    {
        return true;
    }
    Session::discover().is_ok()
}
pub(super) fn acquire() -> Result<Arc<Surface>> {
    let mut current = current().lock().unwrap();
    if let Some(s) = current.upgrade().filter(|s| s.active()) {
        return Ok(s);
    }
    let active = Arc::new(AtomicBool::new(false));
    let running = active.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let cancelled = stop.clone();
    let (ready, receive) = mpsc::sync_channel(1);
    let thread = thread::Builder::new()
        .name("physical display gamma".into())
        .spawn(move || {
            let run = || -> Result<()> {
                let mut s = Session::discover()?;
                s.apply()?;
                running.store(true, Ordering::Release);
                ready
                    .send(Ok(()))
                    .map_err(|_| anyhow::anyhow!("privacy owner closed"))?;
                let mut check = Instant::now();
                while !cancelled.load(Ordering::Acquire) {
                    s.step()?;
                    if s.state.changed {
                        running.store(false, Ordering::Release);
                        s.sync()?;
                        s.apply()?;
                        running.store(true, Ordering::Release);
                    }
                    if check.elapsed() >= Duration::from_millis(500) {
                        ensure!(s.black()?, "physical gamma changed");
                        check = Instant::now();
                    }
                }
                Ok(())
            };
            if let Err(error) = run() {
                if running.load(Ordering::Acquire) {
                    tracing::warn!(%error,"physical display blanking ended");
                }
                let _ = ready.try_send(Err(error));
            }
            running.store(false, Ordering::Release);
        })?;
    match receive
        .recv()
        .context("privacy worker stopped before startup")?
    {
        Ok(()) => {
            let surface = Arc::new(Surface {
                active,
                stop,
                thread: Some(thread),
            });
            *current = Arc::downgrade(&surface);
            Ok(surface)
        }
        Err(e) => {
            let _ = thread.join();
            Err(e)
        }
    }
}
