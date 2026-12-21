//! Confirm that the viewer observes the host pointer even during simultaneous input.
#[cfg(target_os = "linux")]
#[path = "../../../tools/native/owned_display.rs"]
mod owned_display;
#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    use anyhow::{ensure, Context};
    use uu_capture::{Capture, CaptureSource};
    use uu_input::{linux::XTestInjector, InputEvent, InputInjector};
    let mut args = std::env::args().skip(1);
    ensure!(args.next().as_deref() == Some("--x11-display"));
    let display = args.next().context("missing owned display")?;
    owned_display::check(&display)?;
    let mut capture = uu_capture::x11::X11Capture::open(Some(&display), &CaptureSource::Primary)?;
    let cursor = capture.cursor().context("XFixes required")?;
    let mut host = XTestInjector::connect(Some(&display))?;
    let mut remote = XTestInjector::connect(Some(&display))?;
    remote.set_independent_pointer(true)?;
    for (x, y) in [(18, 39), (141, 201), (0, 0)] {
        host.inject(InputEvent::MouseMoveAbsolute { x, y })?;
        remote.inject(InputEvent::MouseMoveAbsolute { x: 310, y: 215 })?;
        capture.next_frame()?;
        let snapshot = cursor.snapshot();
        let shape = snapshot.shape.context("missing cursor image")?;
        ensure!(shape.valid());
        let [left, top] = snapshot.position.context("missing position")?;
        let [hx, hy] = shape.description.hotspot;
        ensure!(
            [left + hx, top + hy] == [x, y],
            "wrong pointer sent to viewer"
        );
    }
    drop(capture);
    ensure!(cursor.snapshot().shape.is_none());
    println!("{{\"input\":\"passed\",\"primary_cursor\":true}}");
    Ok(())
}
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("requires an owned X11 server");
}
