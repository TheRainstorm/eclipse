//! Local physical desktop surfaces used for one-click stream placement.
use anyhow::Result;
use eframe::egui;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LocalMonitor {
    /// Opaque monitor-interface identity (or set of interfaces in clone mode).
    pub id: String,
    pub primary: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
}

pub(crate) fn inventory(ctx: &egui::Context) -> Result<Vec<LocalMonitor>> {
    #[cfg(windows)]
    {
        let window = eframe::viewport_window(ctx)
            .ok_or_else(|| anyhow::anyhow!(uu_i18n::text("本地窗口尚未就绪")))?;
        Ok(windows::monitors(&window)?
            .into_iter()
            .map(|(info, _)| info)
            .collect())
    }
    #[cfg(not(windows))]
    {
        let _ = ctx;
        anyhow::bail!(uu_i18n::text("当前平台不支持自动匹配本地显示器"))
    }
}

#[derive(Debug)]
pub(crate) struct FullscreenPlacement {
    #[cfg(windows)]
    target: LocalMonitor,
    #[cfg(windows)]
    started: Option<std::time::Instant>,
    #[cfg(windows)]
    next: Option<std::time::Instant>,
}

impl FullscreenPlacement {
    pub(crate) fn new(target: &LocalMonitor) -> Self {
        #[cfg(not(windows))]
        let _ = target;
        Self {
            #[cfg(windows)]
            target: target.clone(),
            #[cfg(windows)]
            started: None,
            #[cfg(windows)]
            next: None,
        }
    }

    /// Complete only after a later native readback on the intended HWND.
    pub(crate) fn apply(&mut self, ctx: &egui::Context) -> Result<bool> {
        #[cfg(windows)]
        {
            use std::time::{Duration, Instant};
            let now = Instant::now();
            let started = *self.started.get_or_insert(now);
            if let Some(until) = self.next.filter(|&t| t > now) {
                ctx.request_repaint_after(until - now);
                return Ok(false);
            }
            let expired = now.saturating_duration_since(started) >= Duration::from_secs(5);
            if let Some(window) = eframe::viewport_window(ctx) {
                if windows::place(&window, &self.target, !expired)? {
                    return Ok(true);
                }
            }
            anyhow::ensure!(
                !expired,
                uu_i18n::text("串流窗口未能在指定的本地显示器上进入全屏")
            );
            let interval = Duration::from_millis(100);
            self.next = Some(now + interval);
            ctx.request_repaint_after(interval);
            Ok(false)
        }
        #[cfg(not(windows))]
        {
            let _ = ctx;
            anyhow::bail!(uu_i18n::text("当前平台不支持自动匹配本地显示器"))
        }
    }
}

#[cfg(any(windows, test))]
#[derive(Debug)]
struct Target {
    interface: String,
    source: (i32, u32, u32),
    size: [u32; 2],
    position: (i32, i32),
    rate: (u32, u32),
}

/// Duplicate outputs share one source surface, so only one local window fits.
/// A changed enumeration order cannot rename a clone group.
#[cfg(any(windows, test))]
fn surface(
    mut targets: Vec<Target>,
    bounds: (i32, i32, i32, i32),
    primary: bool,
) -> Result<LocalMonitor> {
    use sha2::{Digest, Sha256};
    let (x, y, right, bottom) = bounds;
    let mode = super::consistent_source_mode(
        targets
            .iter()
            .map(|t| (t.source, t.size, t.rate.0, t.rate.1)),
    )
    .ok_or_else(|| {
        anyhow::anyhow!(uu_i18n::text(
            "无法确定本地显示器的活动模式，请检查复制显示器的刷新率"
        ))
    })?;
    let [width, height] = mode.size.unwrap();
    anyhow::ensure!(
        i64::from(right) - i64::from(x) == i64::from(width)
            && i64::from(bottom) - i64::from(y) == i64::from(height)
            && targets.iter().all(|t| t.position == (x, y)),
        uu_i18n::text("本地显示器布局已变化，请重试")
    );
    targets.sort_by(|a, b| a.interface.cmp(&b.interface));
    anyhow::ensure!(
        targets.iter().all(|t| !t.interface.is_empty())
            && targets
                .windows(2)
                .all(|pair| pair[0].interface != pair[1].interface),
        uu_i18n::text("无法唯一识别本地显示器")
    );
    let mut hash = Sha256::new();
    for target in targets {
        hash.update(target.interface.as_bytes());
        hash.update([0]);
    }
    Ok(LocalMonitor {
        id: format!("{:x}", hash.finalize()),
        primary,
        x,
        y,
        width,
        height,
        refresh_millihz: mode.refresh_millihz.unwrap(),
    })
}

#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
enum PlacementStep {
    Wait,
    RestoreMinimized,
    RestoreMaximized,
    EnterFullscreen,
    CorrectBounds,
    Complete,
}

#[cfg(any(windows, test))]
fn placement_step(
    visible: bool,
    minimized: bool,
    maximized: bool,
    fullscreen_on_target: bool,
    exact_bounds: bool,
) -> PlacementStep {
    if minimized {
        PlacementStep::RestoreMinimized
    } else if !visible {
        PlacementStep::Wait
    } else if maximized {
        PlacementStep::RestoreMaximized
    } else if !fullscreen_on_target {
        PlacementStep::EnterFullscreen
    } else if !exact_bounds {
        PlacementStep::CorrectBounds
    } else {
        PlacementStep::Complete
    }
}

#[cfg(windows)]
mod windows {
    use super::super::ccd;
    use super::*;
    use anyhow::{ensure, Context};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::{
        collections::{HashMap, HashSet},
        mem::{size_of, zeroed},
    };
    use windows_sys::Win32::{
        Devices::Display::*,
        Foundation::{POINT, RECT},
        Graphics::Gdi::ClientToScreen,
        UI::WindowsAndMessaging::{
            GetClientRect, IsIconic, IsWindowVisible, SetWindowPos, ShowWindow,
            MONITORINFOF_PRIMARY, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER,
            SW_SHOWNOACTIVATE,
        },
    };
    use winit::{
        monitor::MonitorHandle,
        platform::windows::MonitorHandleExtWindows,
        window::{Fullscreen, Window},
    };

    pub(super) fn monitors(window: &Window) -> Result<Vec<(LocalMonitor, MonitorHandle)>> {
        let _dpi = uu_input::windows_desktop::PhysicalCoordinates::enter()?;
        let config = ccd::Configuration::active()
            .context(uu_i18n::text("无法读取 Windows 活动显示器拓扑"))?;
        let mut paths = HashMap::<Vec<u16>, Vec<Target>>::new();
        for path in &config.paths {
            if path.targetInfo.outputTechnology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL
            {
                continue;
            }
            let source = path.sourceInfo;
            let name =
                ccd::source_name(source).context(uu_i18n::text("无法读取 Windows 显示输出名称"))?;
            let mode = config
                .mode(source)
                .context(uu_i18n::text("本地显示输出没有活动模式"))?;
            let mut target: DISPLAYCONFIG_TARGET_DEVICE_NAME = unsafe { zeroed() };
            target.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            target.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            target.header.adapterId = path.targetInfo.adapterId;
            target.header.id = path.targetInfo.id;
            ensure!(
                unsafe { DisplayConfigGetDeviceInfo(&mut target.header) } == 0,
                uu_i18n::text("无法识别本地显示设备")
            );
            paths.entry(name).or_default().push(Target {
                interface: String::from_utf16(ccd::wide(&target.monitorDevicePath))?
                    .to_ascii_lowercase(),
                source: (
                    source.adapterId.HighPart,
                    source.adapterId.LowPart,
                    source.id,
                ),
                size: [mode.width, mode.height],
                position: (mode.position.x, mode.position.y),
                rate: (
                    path.targetInfo.refreshRate.Numerator,
                    path.targetInfo.refreshRate.Denominator,
                ),
            });
        }
        let mut monitors = Vec::new();
        let mut identities = HashSet::new();
        for handle in window.available_monitors() {
            let info =
                ccd::monitor_info(handle.hmonitor()).context(uu_i18n::text("本地显示器已断开"))?;
            let Some(targets) = paths.remove(ccd::wide(&info.szDevice)) else {
                continue;
            };
            let rect = info.monitorInfo.rcMonitor;
            let primary = info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0;
            let monitor = surface(
                targets,
                (rect.left, rect.top, rect.right, rect.bottom),
                primary,
            )?;
            ensure!(
                identities.insert(monitor.id.clone()),
                uu_i18n::text("无法唯一识别本地显示输出")
            );
            monitors.push((monitor, handle));
        }
        ensure!(
            paths.is_empty(),
            uu_i18n::text("本地显示器布局已变化，请重试")
        );
        ensure!(
            !monitors.is_empty(),
            uu_i18n::text("未检测到活动的本地显示器")
        );
        monitors.sort_by_key(|(m, _)| (!m.primary, m.x, m.y));
        Ok(monitors)
    }

    pub(super) fn place(
        window: &Window,
        wanted: &LocalMonitor,
        allow_changes: bool,
    ) -> Result<bool> {
        let _dpi = uu_input::windows_desktop::PhysicalCoordinates::enter()?;
        let RawWindowHandle::Win32(native) = window.window_handle()?.as_raw() else {
            anyhow::bail!(uu_i18n::text("串流窗口缺少 Windows 句柄"));
        };
        let hwnd = native.hwnd.get() as _;
        let (_, monitor) = monitors(window)?
            .into_iter()
            .find(|(m, _)| m == wanted)
            .context(uu_i18n::text("本地显示器已断开或布局已变化，请重新匹配"))?;
        let desired = Fullscreen::Borderless(Some(monitor.clone()));
        let mut size = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let mut origin = POINT { x: 0, y: 0 };
        if unsafe { GetClientRect(hwnd, &mut size) } == 0
            || unsafe { ClientToScreen(hwnd, &mut origin) } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let on_monitor = window.current_monitor().as_ref() == Some(&monitor);
        let on_target = match window.fullscreen() {
            Some(Fullscreen::Borderless(None)) => on_monitor,
            Some(current) => current == desired,
            None => false,
        };
        let bounds_match = on_monitor
            && (origin.x, origin.y) == (wanted.x, wanted.y)
            && i64::from(size.right) - i64::from(size.left) == i64::from(wanted.width)
            && i64::from(size.bottom) - i64::from(size.top) == i64::from(wanted.height);
        let step = placement_step(
            unsafe { IsWindowVisible(hwnd) } != 0,
            unsafe { IsIconic(hwnd) } != 0,
            window.is_maximized(),
            on_target,
            bounds_match,
        );
        if step == PlacementStep::Complete || !allow_changes {
            return Ok(step == PlacementStep::Complete);
        }
        match step {
            PlacementStep::RestoreMinimized => {
                unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
            }
            PlacementStep::RestoreMaximized => window.set_maximized(false),
            PlacementStep::EnterFullscreen => window.set_fullscreen(Some(desired)),
            PlacementStep::CorrectBounds => {
                // The toolkit already has the requested fullscreen target, but
                // Windows can supersede its last resize during a DPI change.
                if unsafe {
                    SetWindowPos(
                        hwnd,
                        std::ptr::null_mut(),
                        wanted.x,
                        wanted.y,
                        i32::try_from(wanted.width)?,
                        i32::try_from(wanted.height)?,
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    )
                } == 0
                {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            PlacementStep::Wait | PlacementStep::Complete => {}
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn target(interface: &str, rate: (u32, u32)) -> Target {
        Target {
            interface: interface.to_owned(),
            source: (1, 2, 3),
            size: [1440, 2560],
            position: (-1440, -320),
            rate,
        }
    }

    #[test]
    fn reused_and_new_windows_finish_only_after_show_and_exact_native_readback() {
        use PlacementStep::*;
        assert_eq!(placement_step(false, false, false, false, false), Wait);
        assert_eq!(
            placement_step(true, true, false, false, false),
            RestoreMinimized
        );
        assert_eq!(
            placement_step(true, false, true, false, true),
            RestoreMaximized
        );
        assert_eq!(
            placement_step(true, false, false, false, true),
            EnterFullscreen
        );
        assert_eq!(
            placement_step(true, false, false, true, false),
            CorrectBounds
        );
        assert_eq!(placement_step(true, false, false, true, true), Complete);
    }

    #[test]
    fn portrait_clone_keeps_exact_rate_negative_origin_and_stable_identity() {
        let build = |a, b| {
            surface(
                vec![target(a, (60_000, 1001)), target(b, (120_000, 2002))],
                (-1440, -320, 0, 2240),
                false,
            )
            .unwrap()
        };
        let monitor = build("a", "b");
        assert_eq!(monitor, build("b", "a"));
        assert_eq!(
            (monitor.width, monitor.height, monitor.refresh_millihz),
            (1440, 2560, 59_940)
        );
        assert_eq!((monitor.x, monitor.y), (-1440, -320));
        assert_ne!(monitor.id, build("a", "c").id);
    }

    #[test]
    fn refuse_different_clone_rates_ambiguous_interfaces_and_torn_topology() {
        let bounds = (-1440, -320, 0, 2240);
        assert!(surface(
            vec![target("a", (60, 1)), target("b", (120, 1))],
            bounds,
            false
        )
        .is_err());
        assert!(surface(
            vec![target("a", (60, 1)), target("a", (60, 1))],
            bounds,
            false
        )
        .is_err());
        assert!(surface(vec![target("a", (60, 1))], (0, 0, 1440, 2560), true).is_err());
    }
}
