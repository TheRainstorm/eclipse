//! Non-activating, click-through host marker. Its window belongs to a separate
//! thread so the input worker remains free to follow desktop changes.
use crate::{windows_desktop, InputError};
use std::{
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread::{self, JoinHandle},
};
use windows_sys::Win32::{
    Foundation::{HWND, POINT},
    Graphics::Gdi::*,
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{HiDpi::GetDpiForSystem, WindowsAndMessaging::*},
};

#[derive(Default)]
struct State {
    stopped: AtomicBool,
    position: Mutex<Option<POINT>>,
}
pub(super) struct Marker {
    state: Arc<State>,
    thread: u32,
    task: Option<JoinHandle<()>>,
}

impl Marker {
    pub(super) fn new() -> Result<Self, InputError> {
        let state = Arc::new(State::default());
        let worker = state.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let task = thread::Builder::new()
            .name("collaboration-cursor".into())
            .spawn(move || {
                if let Err(error) = run(&worker, tx) {
                    tracing::warn!(%error, "collaboration cursor stopped");
                }
                worker.stopped.store(true, Ordering::Release);
            })
            .map_err(|e| InputError::Unavailable(e.to_string()))?;
        let thread = rx.recv().map_err(|_| {
            InputError::Unavailable("could not create the collaboration cursor".into())
        })?;
        Ok(Self {
            state,
            thread,
            task: Some(task),
        })
    }

    pub(super) fn move_to(&self, point: POINT) -> Result<(), InputError> {
        if self.state.stopped.load(Ordering::Acquire) {
            return Err(InputError::Unavailable(
                "collaboration cursor stopped".into(),
            ));
        }
        // At most one wakeup is pending, even on high polling rate mice.
        if self.state.position.lock().unwrap().replace(point).is_none() {
            unsafe {
                PostThreadMessageW(self.thread, WM_APP, 0, 0);
            }
        }
        Ok(())
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        self.state.stopped.store(true, Ordering::Release);
        unsafe {
            PostThreadMessageW(self.thread, WM_NULL, 0, 0);
        }
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}

const CLEAR: u32 = 0xff00ff;

fn run(state: &State, ready: mpsc::SyncSender<u32>) -> anyhow::Result<()> {
    let _pixels = windows_desktop::PhysicalCoordinates::enter()?;
    anyhow::ensure!(
        windows_desktop::ordinary_desktop()
            && matches!(windows_desktop::input_desktop_changed(), Ok(false)),
        "not on the interactive desktop"
    );
    let class_name = windows_sys::core::w!("Eclipse.CollaborationCursor");
    unsafe {
        let module = GetModuleHandleW(ptr::null());
        static CLASS: OnceLock<bool> = OnceLock::new();
        anyhow::ensure!(
            *CLASS.get_or_init(|| {
                let class = WNDCLASSW {
                    hInstance: module,
                    lpszClassName: class_name,
                    lpfnWndProc: Some(paint),
                    ..std::mem::zeroed()
                };
                RegisterClassW(&class) != 0
            }),
            "could not register cursor window"
        );
        let size = (GetDpiForSystem().max(96) / 3) as i32;
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            class_name,
            ptr::null(),
            WS_POPUP,
            0,
            0,
            size,
            size,
            ptr::null_mut(),
            ptr::null_mut(),
            module,
            ptr::null(),
        );
        anyhow::ensure!(!hwnd.is_null(), "could not create cursor window");
        struct Window(HWND);
        impl Drop for Window {
            fn drop(&mut self) {
                unsafe {
                    DestroyWindow(self.0);
                }
            }
        }
        let _window = Window(hwnd);
        anyhow::ensure!(
            SetLayeredWindowAttributes(hwnd, CLEAR, 255, LWA_COLORKEY) != 0,
            "cursor transparency unavailable"
        );
        // Where supported the viewer supplies its own low-latency cursor.
        SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        anyhow::ensure!(
            SetTimer(hwnd, 1, 250, None) != 0,
            "cursor timer unavailable"
        );
        ready.send(GetCurrentThreadId())?;
        let mut msg: MSG = std::mem::zeroed();
        while !state.stopped.load(Ordering::Acquire)
            && GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0
        {
            if msg.message == WM_TIMER || (msg.hwnd.is_null() && msg.message == WM_APP) {
                if msg.message == WM_TIMER
                    && !matches!(windows_desktop::input_desktop_changed(), Ok(false))
                {
                    ShowWindow(hwnd, SW_HIDE);
                    continue;
                }
                let position = state.position.lock().unwrap().take();
                if let Some(position) = position {
                    SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        position.x,
                        position.y,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOSIZE | SWP_SHOWWINDOW,
                    );
                }
            } else {
                DispatchMessageW(&msg);
            }
        }
    }
    Ok(())
}

unsafe extern "system" fn paint(window: HWND, message: u32, w: usize, l: isize) -> isize {
    if message == WM_NCHITTEST {
        return HTTRANSPARENT as isize;
    }
    if message != WM_PAINT {
        return DefWindowProcW(window, message, w, l);
    }
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let dc = BeginPaint(window, &mut ps);
    let bg = CreateSolidBrush(CLEAR);
    FillRect(dc, &ps.rcPaint, bg);
    DeleteObject(bg);
    let size = GetDpiForSystem().max(96) as i32;
    let scale = |n| n * size / 96;
    let points = [(2, 2), (25, 16), (14, 18), (9, 28)].map(|(x, y)| POINT {
        x: scale(x),
        y: scale(y),
    });
    let fill = CreateSolidBrush(0xe57217);
    let edge = CreatePen(PS_SOLID, scale(2), 0xffffff);
    let old_fill = SelectObject(dc, fill);
    let old_edge = SelectObject(dc, edge);
    Polygon(dc, points.as_ptr(), points.len() as i32);
    SelectObject(dc, old_edge);
    SelectObject(dc, old_fill);
    DeleteObject(edge);
    DeleteObject(fill);
    EndPaint(window, &ps);
    0
}
