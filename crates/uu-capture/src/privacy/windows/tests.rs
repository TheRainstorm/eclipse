//! Interactive diagnostic. Only a small owned color swatch is displayed and sampled.
use super::*;
use crate::{windows::DxgiCapture, CaptureSource};
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Gdi::*;

fn dib_pixel(x: i32, y: i32) -> Result<COLORREF> {
    unsafe {
        let desktop = GetDC(None);
        let dc = CreateCompatibleDC(Some(desktop));
        let bitmap = CreateCompatibleBitmap(desktop, 1, 1);
        let previous = SelectObject(dc, bitmap.into());
        let copy = BitBlt(dc, 0, 0, 1, 1, Some(desktop), x, y, SRCCOPY | CAPTUREBLT);
        let color = GetPixel(dc, 0, 0);
        SelectObject(dc, previous);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        ReleaseDC(None, desktop);
        copy?;
        Ok(color)
    }
}

fn paint(hwnd: HWND, color: COLORREF) {
    unsafe {
        let dc = GetDC(Some(hwnd));
        let brush = CreateSolidBrush(color);
        let bounds = windows::Win32::Foundation::RECT {
            left: 0,
            top: 0,
            right: 48,
            bottom: 32,
        };
        FillRect(dc, &bounds, brush);
        ReleaseDC(Some(hwnd), dc);
        let _ = DeleteObject(brush.into());
        DwmFlush().unwrap();
    }
}

fn sample(hwnd: HWND, monitor: &crate::windows::Monitor, green: bool) -> Result<bool> {
    let local_x = 50;
    let local_y = 48;
    let x = monitor.x + local_x;
    let y = monitor.y + local_y;
    let source = CaptureSource::Monitor(monitor.name.clone());
    let majority = move |r: u8, g: u8, b: u8| {
        if green {
            g > r.saturating_add(40) && g > b.saturating_add(40)
        } else {
            r > g.saturating_add(40) && r > b.saturating_add(40)
        }
    };
    // Delivery through DWM may lag the initial show even after a flush.
    let deadline = Instant::now() + Duration::from_millis(650);
    loop {
        let c = dib_pixel(x, y)?.0;
        if majority(c as u8, (c >> 8) as u8, (c >> 16) as u8) {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "GDI did not see the owned swatch"
        );
        paint(
            hwnd,
            if green {
                COLORREF(0x0010e010)
            } else {
                COLORREF(0x000020ee)
            },
        );
        thread::sleep(Duration::from_millis(16));
    }
    let worker = thread::spawn(move || -> Result<bool> {
        let mut fresh = 0;
        let mut capture = DxgiCapture::open(&source)?;
        let limit = Instant::now() + Duration::from_millis(900);
        while Instant::now() < limit {
            if let Some(frame) = capture.privacy_probe_frame()? {
                fresh += 1;
                let offset = local_y as usize * frame.stride as usize + local_x as usize * 4;
                let pixel = &frame.data[offset..offset + 3];
                if majority(pixel[2], pixel[1], pixel[0]) {
                    return Ok(true);
                }
            }
        }
        ensure!(
            fresh == 0,
            "DXGI returned {fresh} fresh frames without the current swatch"
        );
        Ok(false)
    });
    let mut tick = 0;
    while !worker.is_finished() {
        let shade = 203 + (tick % 30);
        let color = if green {
            (shade << 8) | 0x100010
        } else {
            shade | 0x002000
        };
        paint(hwnd, COLORREF(color));
        tick += 1;
        thread::sleep(Duration::from_millis(16));
    }
    worker.join().unwrap()
}

#[test]
#[ignore = "creates two bounded, nonactivating windows on an interactive Windows desktop"]
fn capture_sees_the_changing_swatch_under_a_small_privacy_window() {
    assert!(supported());
    let _dpi = PhysicalCoordinates::enter().unwrap();
    let monitors = crate::windows::monitors().unwrap();
    assert!(!monitors.is_empty());
    for monitor in monitors {
        let bounds = Bounds {
            x: monitor.x + 32,
            y: monitor.y + 32,
            width: 48,
            height: 32,
        };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                w!("STATIC"),
                w!(""),
                WS_POPUP | WS_DISABLED,
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
                None,
                None,
                None,
                None,
            )
        }
        .unwrap();
        let marker = Window(hwnd);
        marker.show(bounds).unwrap();
        let _ = unsafe { UpdateWindow(hwnd) };
        paint(hwnd, COLORREF(0x000020ee));
        let before = sample(hwnd, &monitor, false).unwrap();
        let overlay = Window::create(bounds).unwrap();
        assert!(unsafe { IsWindowVisible(overlay.0) }.as_bool());
        paint(hwnd, COLORREF(0x0010e010));
        let during = sample(hwnd, &monitor, true).unwrap();
        drop(overlay);
        paint(hwnd, COLORREF(0x000020ee));
        let after = sample(hwnd, &monitor, false).unwrap();
        println!(
            "{} GDI passed; fresh DXGI before/during/after={before}/{during}/{after}",
            monitor.name
        );
        if before {
            assert!(
                during && after,
                "DXGI stopped delivering underneath the privacy overlay"
            );
            break;
        }
    }
}
