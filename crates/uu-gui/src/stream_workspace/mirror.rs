//! One captured remote output per local monitor. Only views allocated by this
//! command are retired when the user asks for a different set of monitors.
use super::*;
use crate::window::mirror::{self as local, FullscreenPlacement, LocalMonitor};
use std::{
    collections::HashSet,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use uu_core::{
    native_displays::ExactMode, native_virtual_display::Availability, virtual_display::Spec,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MirrorTarget {
    Existing(ExactMode),
    Temporary,
}

impl MirrorTarget {
    pub(crate) fn require(&self, client: &uu_core::native_displays::Client) -> anyhow::Result<()> {
        match self {
            Self::Existing(mode) => client.require_exact_mode(mode.clone()),
            Self::Temporary => client.require_exact_virtual(),
        }
    }
}

#[derive(Clone)]
pub(super) struct Assignment {
    local_id: String,
    pub(super) primary: bool,
    local_spec: Spec,
    pub(super) target: MirrorTarget,
    created: bool,
}

impl Assignment {
    fn applies_to(&self, local: &LocalMonitor) -> bool {
        self.local_id == local.id
            && match &self.target {
                MirrorTarget::Existing(mode) => match_rank(local, mode).is_some(),
                MirrorTarget::Temporary => self.local_spec == spec(local),
            }
    }
}

pub(super) struct Placement {
    view: u64,
    pub(super) primary: bool,
    native: FullscreenPlacement,
}

pub(super) struct Request {
    device: ConnectionTarget,
    anchor: u64,
    probe: bool,
    monitors: Option<Vec<LocalMonitor>>,
    waiting_since: Option<Instant>,
}

pub(super) struct Cleanup {
    pub(super) anchor: u64,
    children: Vec<u64>,
    started: Instant,
}

fn spec(monitor: &LocalMonitor) -> Spec {
    Spec {
        width: monitor.width,
        height: monitor.height,
        refresh_millihz: monitor.refresh_millihz,
        hdr: false,
    }
}

fn matches(mode: &ExactMode, spec: Spec) -> bool {
    mode.width == spec.width
        && mode.height == spec.height
        && mode.refresh_millihz == spec.refresh_millihz
}

impl App {
    pub(crate) fn offered_clone_refresh(&self) -> Option<uu_core::virtual_display::RefreshAlternative> {
        if !matches!(self.mirror_target, Some(MirrorTarget::Temporary)) || self.exit_requested {
            return None;
        }
        let target = self.stream_target.as_ref()?.connection.virtual_display()?;
        self.displays.refresh_alternative.filter(|offer| !target.persistent && target.spec == offer.requested)
    }

    pub(crate) fn accept_clone_refresh(&mut self) {
        if self.controller.is_some() { return; }
        let Some(offer) = self.offered_clone_refresh() else { return; };
        if let Some(ConnectionTarget::NativeVirtual { virtual_display, .. }) =
            self.stream_target.as_mut().map(|target| &mut target.connection)
        {
            // Keep the same view and launch identity through subsequent reconnects.
            virtual_display.spec = offer.available;
            self.displays = self.displays.for_reconnect();
            self.status = uu_i18n::text("正在连接显示器…").into();
            self.connect_deferred = true;
            self.context.request_repaint();
        }
    }
}

pub(crate) fn same_nominal_refresh(offer: uu_core::virtual_display::RefreshAlternative) -> bool {
    compatible_refresh(
        offer.requested.refresh_millihz,
        offer.available.refresh_millihz,
    )
}

fn compatible_refresh(a: u32, b: u32) -> bool {
    // The smaller rate keeps the 0.05% tolerance symmetric. 59.94 and 60 stay distinct.
    a.min(b) > 0 && u64::from(a.abs_diff(b)) * 2000 <= u64::from(a.min(b))
}

struct Plan {
    local: LocalMonitor,
    target: MirrorTarget,
    view: Option<u64>,
}

/// Order the four reuse classes from weakest to strongest. Test the aspect
/// ratio in physical pixels without rounding, including for rotated displays.
fn match_rank(local: &LocalMonitor, mode: &ExactMode) -> Option<u32> {
    if !compatible_refresh(local.refresh_millihz, mode.refresh_millihz)
        || local.width == 0
        || local.height == 0
        || mode.width == 0
        || mode.height == 0
        || u64::from(local.width) * u64::from(mode.height)
            != u64::from(mode.width) * u64::from(local.height)
    {
        return None;
    }
    let same_size = local.width == mode.width && local.height == mode.height;
    Some(2 * u32::from(same_size) + u32::from(local.refresh_millihz == mode.refresh_millihz))
}

/// Maximum-weight one-to-one assignment (rectangular Hungarian algorithm).
/// Rows are authenticated remote outputs (at most 16). A zero-weight edge or
/// padded column leaves its output unused. Runs in O(outputs² × columns).
fn assign_modes(weights: &[Vec<i64>], locals: usize) -> Vec<Option<usize>> {
    let columns = locals.max(weights.len());
    // Index 0 is the starting column of each alternating path.
    let mut owner = vec![0; columns + 1];
    let mut row_price = vec![0; weights.len() + 1];
    let mut column_price = vec![0; columns + 1];
    let mut predecessor = vec![0; columns + 1];
    for row in 1..=weights.len() {
        owner[0] = row;
        let mut column = 0;
        let mut visited = vec![false; columns + 1];
        let mut distance = vec![i64::MAX; columns + 1];
        loop {
            visited[column] = true;
            let current = owner[column];
            let mut next = 0;
            for candidate in 1..=columns {
                if visited[candidate] {
                    continue;
                }
                let weight = weights[current - 1]
                    .get(candidate - 1)
                    .copied()
                    .unwrap_or(0);
                let cost = -weight - row_price[current] - column_price[candidate];
                if cost < distance[candidate] {
                    distance[candidate] = cost;
                    predecessor[candidate] = column;
                }
                if next == 0 || distance[candidate] < distance[next] {
                    next = candidate;
                }
            }
            let delta = distance[next];
            for index in 0..=columns {
                if visited[index] {
                    row_price[owner[index]] += delta;
                    column_price[index] -= delta;
                } else {
                    distance[index] -= delta;
                }
            }
            column = next;
            if owner[column] == 0 {
                break;
            }
        }
        while column != 0 {
            let previous = predecessor[column];
            owner[column] = owner[previous];
            column = previous;
        }
    }
    (0..locals)
        .map(|index| {
            let output = owner[index + 1].checked_sub(1)?;
            (weights[output][index] > 0).then_some(output)
        })
        .collect()
}

fn plan(
    monitors: &[LocalMonitor],
    modes: &[ExactMode],
    previous: &[(u64, Assignment)],
) -> Vec<Plan> {
    // The authenticated catalog already enforces unique output interfaces.
    let mut outputs: Vec<_> = modes.iter().collect();
    outputs.sort_by_key(|mode| mode.id);
    let old: Vec<_> = monitors
        .iter()
        .map(|local| previous.iter().find(|(_, a)| a.applies_to(local)))
        .collect();

    // Each base digit counts matches, so one higher-class match always wins
    // over every possible lower-class tie. After the four reuse classes,
    // preserve existing real-output assignments, spare reusable temporary
    // leases, then pair primary with primary when all else is equal.
    let base = 1 + monitors.len().min(outputs.len()) as i64;
    let weight = |local: &LocalMonitor, output: &ExactMode, assigned: Option<&MirrorTarget>| {
        let Some(rank) = match_rank(local, output) else {
            return 0;
        };
        let kept =
            matches!(assigned, Some(MirrorTarget::Existing(old)) if old.same_output_mode(output));
        base.pow(3 + rank)
            + base.pow(2) * i64::from(kept)
            + base * i64::from(!matches!(assigned, Some(MirrorTarget::Temporary)))
            + i64::from(output.primary == local.primary)
    };
    let weights: Vec<_> = outputs
        .iter()
        .map(|output| {
            monitors
                .iter()
                .zip(&old)
                .map(|(local, old)| weight(local, output, old.map(|(_, a)| &a.target)))
                .collect()
        })
        .collect();
    let matched = assign_modes(&weights, monitors.len());
    monitors
        .iter()
        .zip(old)
        .zip(matched)
        .map(|((local, old), matched)| {
            let target = matched.map_or(MirrorTarget::Temporary, |i| {
                MirrorTarget::Existing(outputs[i].clone())
            });
            let view = old.and_then(|(id, a)| match (&target, &a.target) {
                (MirrorTarget::Existing(current), MirrorTarget::Existing(old))
                    if current.same_output_mode(old) =>
                {
                    Some(*id)
                }
                (MirrorTarget::Temporary, MirrorTarget::Temporary) => Some(*id),
                _ => None,
            });
            Plan {
                local: local.clone(),
                target,
                view,
            }
        })
        .collect()
}

impl State {
    pub(super) fn begin_mirror(&mut self, mut launch: Launch, requested: Option<u64>) -> bool {
        if !cfg!(windows) || !launch.target.connection.supports_mirror() {
            return false;
        }
        let device = base_key(&launch.target);
        if self.mirrors.iter().any(|request| request.device == device) {
            return true;
        }
        if self.local_desktop {
            self.local_desktop = false;
            self.restore_window = None;
            for window in self.windows.iter_mut().filter(|w| !w.closing) {
                window.resume_local_desktop();
            }
        }
        let existing = self
            .windows
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.closing)
            .flat_map(|(index, w)| {
                w.views
                    .iter()
                    .filter(|v| base_key(&v.launch.target) == device)
                    .filter(|v| !self.mirror_probes.iter().any(|probe| probe.anchor == v.id))
                    .filter(|v| {
                        !w.sessions.iter().any(|s| {
                            s.id == v.id
                                && (s.app.exit_requested
                                    || s.app.controller.closing()
                                    || s.app.native_ui.is_assistance())
                        })
                    })
                    .map(move |v| {
                        (
                            index,
                            v.id,
                            w.sessions.iter().any(|s| {
                                s.id == v.id
                                    && s.app.controller.is_some()
                                    && !s.app.controller.closing()
                                    && !s.app.exit_requested
                            }),
                        )
                    })
            })
            .min_by_key(|(_, id, live)| (!live, Some(*id) != requested))
            .map(|(index, id, _)| (index, id));
        let probe = existing.is_none_or(|(index, id)| {
            self.windows[index].views.iter().any(|view| {
                view.id == id && view.launch.clone_local_displays && view.mirror.is_none()
            })
        });
        let (index, anchor) = existing.unwrap_or_else(|| {
            launch.target.connection = launch.target.connection.base().clone();
            let index = self
                .windows
                .iter()
                .position(|w| {
                    !w.closing
                        && w.views.is_empty()
                        && w.pending.is_empty()
                        && w.sessions.is_empty()
                })
                .unwrap_or_else(|| {
                    let id = self.next;
                    self.next += 1;
                    self.windows.push(Window::new(id, Vec::new(), None));
                    self.windows.len() - 1
                });
            let id = self.windows[index].record_launch(&launch, &mut self.next);
            (index, id)
        });
        let window = &mut self.windows[index];
        window.select(anchor);
        window.focus = true;
        if let Some(session) = window
            .sessions
            .iter_mut()
            .find(|s| s.id == anchor && !s.app.exit_requested)
        {
            if session.app.controller.is_none() {
                session.app.connect_deferred = true;
            } else if session.app.displays.connection_error().is_some() {
                session
                    .app
                    .stop_connection(false, crate::connection::AfterClose::Reconnect);
            }
        }
        self.mirrors.push(Request {
            device,
            anchor,
            probe,
            monitors: None,
            waiting_since: None,
        });
        true
    }

    pub(super) fn advance_mirrors(&mut self, ctx: &egui::Context) {
        for mut request in std::mem::take(&mut self.mirrors) {
            if !self
                .windows
                .iter()
                .any(|w| !w.closing && w.views.iter().any(|v| v.id == request.anchor))
            {
                continue;
            }
            match self.poll_mirror(&mut request, ctx) {
                Ok(false) => self.mirrors.push(request),
                Ok(true) => {}
                Err(error) => {
                    if let Some(anchor) = self
                        .windows
                        .iter_mut()
                        .flat_map(|w| &mut w.sessions)
                        .find(|s| s.id == request.anchor)
                    {
                        let message = uu_i18n::format!("无法克隆多屏：{error}");
                        if request.probe {
                            anchor.app.stop_connection(
                                false,
                                crate::connection::AfterClose::Disconnected,
                            );
                            anchor.app.displays.connection_failed(message);
                        } else {
                            anchor.app.displays.notice = message;
                        }
                        anchor.app.context.request_repaint();
                    }
                }
            }
        }
    }

    fn poll_mirror(&mut self, request: &mut Request, ctx: &egui::Context) -> anyhow::Result<bool> {
        let Some(anchor) = self
            .windows
            .iter()
            .flat_map(|w| &w.sessions)
            .find(|s| s.id == request.anchor)
        else {
            return Ok(false);
        };
        if request.monitors.is_none() {
            let monitors = local::inventory(ctx)?;
            anyhow::ensure!(
                !monitors.is_empty(),
                "{}",
                uu_i18n::text("未找到活动的本地显示器")
            );
            request.monitors = Some(monitors);
        }
        if anchor.app.exit_requested {
            return Ok(true);
        }
        if anchor.app.controller.closing() {
            return Ok(false);
        }
        if !anchor.app.connect_deferred {
            if let Some(error) = anchor.app.displays.connection_error() {
                anyhow::bail!("{error}");
            }
        }
        let Some(handle) = anchor.app.controller.as_ref() else {
            anyhow::ensure!(anchor.app.connect_deferred, "{}", anchor.app.status);
            return Ok(false);
        };
        let control = handle.stats.control_open.load(Ordering::Acquire) != 0;
        if !control && !anchor.app.recorded_connection {
            return Ok(false);
        }
        let wait = request.waiting_since.get_or_insert_with(Instant::now);
        if !control {
            anyhow::ensure!(
                wait.elapsed() < Duration::from_secs(12),
                "{}",
                uu_i18n::text("远端未打开显示器控制通道")
            );
            return Ok(false);
        }
        let Some(modes) = handle.stats.native_displays.exact_modes() else {
            anyhow::ensure!(
                wait.elapsed() < Duration::from_secs(12),
                "{}",
                uu_i18n::text("未收到远端活动屏幕的精确分辨率和刷新率，请确认被控端支持多屏克隆")
            );
            return Ok(false);
        };
        let monitors = request.monitors.as_ref().unwrap();
        let mut previous = Vec::new();
        let mut unconfirmed = HashSet::new();
        for window in self.windows.iter().filter(|w| !w.closing) {
            for view in window
                .views
                .iter()
                .filter(|v| base_key(&v.launch.target) == request.device)
            {
                let Some(assignment) = &view.mirror else {
                    continue;
                };
                if !monitors.iter().any(|local| assignment.applies_to(local)) {
                    continue;
                }
                if let Some(app) = window
                    .sessions
                    .iter()
                    .find(|s| s.id == view.id)
                    .map(|s| &s.app)
                {
                    if app.exit_requested || app.controller.closing() {
                        continue;
                    }
                    if let Some(handle) = app.controller.as_ref() {
                        if let Some(mode) = handle.stats.native_displays.confirmed_mode() {
                            if matches!(&assignment.target, MirrorTarget::Existing(expected)
                                if !expected.same_output_mode(&mode))
                            {
                                continue;
                            }
                        } else if app.recorded_connection && app.displays.ready() {
                            unconfirmed.insert(view.id);
                        }
                    }
                }
                previous.push((view.id, assignment.clone()));
            }
        }
        let plans = plan(monitors, &modes, &previous);
        // A replaced lease need not report its capture again before a better
        // physical output can take over. Wait only for views we will retain.
        if plans
            .iter()
            .any(|plan| plan.view.is_some_and(|id| unconfirmed.contains(&id)))
        {
            anyhow::ensure!(
                wait.elapsed() < Duration::from_secs(12),
                "{}",
                uu_i18n::text("无法核实已有串流的显示模式，请重新连接")
            );
            return Ok(false);
        }
        let needs_virtual = plans
            .iter()
            .any(|p| p.view.is_none() && matches!(p.target, MirrorTarget::Temporary));
        if needs_virtual {
            let availability = handle.stats.virtual_displays.availability();
            if availability == Availability::Connecting && wait.elapsed() < Duration::from_secs(12)
            {
                return Ok(false);
            }
            if let Some(message) = availability.message() {
                anyhow::bail!("{message}");
            }
            anyhow::ensure!(
                handle.stats.native_displays.initial_supported(),
                "{}",
                uu_i18n::text("被控端不支持在连接时创建独立临时屏")
            );
        }
        let target = anchor.app.stream_target.as_ref().unwrap().clone();
        self.apply_mirror_plan(request, &target, plans, ctx)?;
        Ok(true)
    }

    fn apply_mirror_plan(
        &mut self,
        request: &Request,
        base: &StreamTarget,
        plans: Vec<Plan>,
        ctx: &egui::Context,
    ) -> anyhow::Result<()> {
        let mut ready = Vec::new();
        // Validate every requested specification and build launches before
        // moving a working session or asking the host for a temporary lease.
        for mut item in plans {
            let mode = spec(&item.local);
            let mut fresh = None;
            if item.view.is_none() {
                match &item.target {
                    MirrorTarget::Existing(expected) => {
                        item.view = self.reusable_view(&request.device, expected);
                        if item.view.is_none() {
                            fresh = Some(Launch::new(
                                StreamTarget {
                                    connection: ConnectionTarget::NativeDisplay {
                                        connection: Box::new(base.connection.base().clone()),
                                        display: DisplayTarget {
                                            id: expected.id,
                                            source: expected.source.clone(),
                                        },
                                    },
                                    alias: base.alias.clone(),
                                    view_only: base.view_only,
                                },
                                None,
                            )?);
                        }
                    }
                    MirrorTarget::Temporary => {
                        mode.validate()?;
                        fresh = Some(virtual_launch(base, mode, false)?);
                    }
                }
            }
            ready.push((item, fresh));
        }
        let kept: HashSet<_> = ready.iter().filter_map(|(p, _)| p.view).collect();
        let retire_anchor = request.probe
            || self
                .windows
                .iter()
                .flat_map(|w| &w.views)
                .find(|v| v.id == request.anchor)
                .and_then(|v| v.mirror.as_ref())
                .is_some_and(|a| a.created);
        let stale: Vec<_> = self
            .windows
            .iter()
            .flat_map(|w| &w.views)
            .filter(|v| {
                !kept.contains(&v.id)
                    && base_key(&v.launch.target) == request.device
                    && v.mirror.as_ref().is_some_and(|a| a.created)
                    && v.id != request.anchor
            })
            .map(|v| v.id)
            .collect();

        // Dropping undisplayed auto-discovery suggestions prevents selection
        // of an extra stream when its active sibling leaves for a new HWND.
        for window in &mut self.windows {
            window.views.retain(|v| {
                !v.discovered
                    || kept.contains(&v.id)
                    || base_key(&v.launch.target) != request.device
                    || window.sessions.iter().any(|s| s.id == v.id)
                    || window
                        .pending
                        .iter()
                        .any(|p| p.target.key() == v.launch.target.key())
            });
            for v in &mut window.views {
                if !kept.contains(&v.id)
                    && base_key(&v.launch.target) == request.device
                    && v.mirror.take().is_some()
                {
                    if let Some(session) = window.sessions.iter_mut().find(|s| s.id == v.id) {
                        session.app.mirror_target = None;
                    }
                    if window.placement.as_ref().is_some_and(|p| p.view == v.id) {
                        window.placement = None;
                    }
                }
            }
        }
        self.close(&stale, ctx);

        let mut children = Vec::new();
        for (item, fresh) in ready {
            let existing = item.view;
            let monitor = &item.local;
            let (id, index) = if let Some(launch) = fresh {
                let index = self.mirror_window(monitor);
                let window = &mut self.windows[index];
                let id = window.record_launch(&launch, &mut self.next);
                window.select(id);
                (id, index)
            } else {
                let id = item.view.unwrap();
                let old = self
                    .windows
                    .iter()
                    .position(|w| !w.closing && w.views.iter().any(|v| v.id == id))
                    .unwrap();
                let index = if self.windows[old].views.len() == 1 {
                    old
                } else {
                    let new = self.mirror_window(monitor);
                    self.move_view(id, self.windows[new].id, ctx);
                    new
                };
                self.windows[index].select(id);
                (id, index)
            };
            let window = &mut self.windows[index];
            let view = window.views.iter_mut().find(|v| v.id == id).unwrap();
            let created = existing.is_none()
                || request.probe && request.anchor == id
                || view.mirror.as_ref().is_some_and(|a| a.created)
                || !window.sessions.iter().any(|s| s.id == id);
            view.mirror = Some(Assignment {
                local_id: monitor.id.clone(),
                primary: monitor.primary,
                local_spec: spec(monitor),
                target: item.target.clone(),
                created,
            });
            if let Some(session) = window.sessions.iter_mut().find(|s| s.id == id) {
                let app = &mut session.app;
                app.mirror_target = Some(item.target.clone());
                if let MirrorTarget::Existing(mode) = &item.target {
                    app.pin_display_view(DisplayTarget {
                        id: mode.id,
                        source: mode.source.clone(),
                    });
                }
                let retry = app.controller.as_ref().is_some_and(|handle| {
                    app.displays.connection_error().is_some()
                        || matches!(item.target, MirrorTarget::Temporary)
                            && handle
                                .stats
                                .native_displays
                                .confirmed_mode()
                                .is_some_and(|mode| {
                                    let requested = app.stream_target.as_ref()
                                        .and_then(|t| t.connection.virtual_display())
                                        .map_or(spec(monitor), |target| target.spec);
                                    !matches(&mode, requested)
                                })
                });
                if retry {
                    app.stop_connection(false, crate::connection::AfterClose::Reconnect);
                } else if app.controller.is_none() && !app.exit_requested {
                    app.connect_deferred = true;
                }
            }
            window.placement = Some(Placement {
                view: id,
                primary: monitor.primary,
                native: FullscreenPlacement::new(monitor),
            });
            window.focus = monitor.primary;
            ctx.request_repaint_of(window.viewport());
            children.push(id);
        }
        if !kept.contains(&request.anchor) && retire_anchor {
            // Keep the authenticated probe until a replacement has connected.
            self.mirror_probes.push(Cleanup {
                anchor: request.anchor,
                children,
                started: Instant::now(),
            });
        }
        ctx.request_repaint();
        Ok(())
    }

    pub(super) fn retire_mirror_probes(&mut self, ctx: &egui::Context) {
        for cleanup in std::mem::take(&mut self.mirror_probes) {
            let mut pending = false;
            let mut connecting = false;
            let mut connected = false;
            for window in self.windows.iter().filter(|w| !w.closing) {
                for view in window
                    .views
                    .iter()
                    .filter(|v| cleanup.children.contains(&v.id))
                {
                    let Some(app) = window
                        .sessions
                        .iter()
                        .find(|s| s.id == view.id)
                        .map(|s| &s.app)
                    else {
                        pending = true;
                        continue;
                    };
                    if app.exit_requested
                        || app.controller.closing()
                        || app.displays.connection_error().is_some()
                    {
                        continue;
                    }
                    pending |= app.connect_deferred;
                    if let Some(handle) = app
                        .controller
                        .as_ref()
                        .filter(|_| !app.controller.stopped())
                    {
                        connecting = true;
                        connected |= app.recorded_connection
                            || handle.stats.control_open.load(Ordering::Acquire) != 0;
                    }
                }
            }
            // Ending the only authenticated session can trigger the host's
            // configured exit lock. Allow a replacement to establish first.
            if (pending || connecting && !connected)
                && cleanup.started.elapsed() < Duration::from_secs(30)
            {
                self.mirror_probes.push(cleanup);
            } else {
                self.close(&[cleanup.anchor], ctx);
            }
        }
    }

    fn mirror_window(&mut self, monitor: &LocalMonitor) -> usize {
        let id = self.next;
        self.next += 1;
        let mut window = Window::new(id, Vec::new(), None);
        window.origin = Some((monitor.x, monitor.y));
        self.windows.push(window);
        self.windows.len() - 1
    }

    fn reusable_view(&self, device: &ConnectionTarget, expected: &ExactMode) -> Option<u64> {
        self.windows
            .iter()
            .filter(|w| !w.closing)
            .flat_map(|w| {
                w.views.iter().filter_map(|view| {
                    if base_key(&view.launch.target) != *device {
                        return None;
                    }
                    let session = w.sessions.iter().find(|s| s.id == view.id);
                    let valid = if let Some(session) = session {
                        !session.app.exit_requested
                            && !session.app.controller.closing()
                            && session
                                .app
                                .controller
                                .as_ref()?
                                .stats
                                .native_displays
                                .confirmed_mode()
                                .is_some_and(|mode| expected.same_output_mode(&mode))
                    } else {
                        // A manually opened or discovered tab has no verified
                        // capture yet. Only take over an unstarted clone we own.
                        view.mirror.as_ref().is_some_and(|assignment| {
                            assignment.created
                                && matches!(&assignment.target,
                                MirrorTarget::Existing(mode) if mode.same_output_mode(expected))
                        })
                    };
                    let clone_owned = view.mirror.as_ref().is_some_and(|a| a.created);
                    valid.then_some((!clone_owned, session.is_none(), view.id))
                })
            })
            .min()
            .map(|(_, _, id)| id)
    }
}

impl Window {
    pub(super) fn apply_mirror_placement(&mut self, ctx: &egui::Context) {
        let Some(placement) = &mut self.placement else {
            return;
        };
        if placement.view != self.active {
            self.placement = None;
            return;
        }
        if ctx.input(|i| {
            i.viewport().maximized == Some(true) && i.viewport().fullscreen != Some(true)
        }) {
            self.restore_maximized.set(true);
        }
        match placement.native.apply(ctx) {
            Ok(false) => return,
            Ok(true) => {}
            Err(error) => {
                if let Some(session) = self.sessions.iter_mut().find(|s| s.id == self.active) {
                    let message = uu_i18n::format!("多屏克隆的窗口定位失败：{error}");
                    if self
                        .views
                        .iter()
                        .find(|v| v.id == self.active)
                        .and_then(|v| v.mirror.as_ref())
                        .is_some_and(|a| a.created)
                    {
                        session
                            .app
                            .stop_connection(false, crate::connection::AfterClose::Disconnected);
                        session.app.connect_deferred = false;
                        session.app.displays.connection_failed(message);
                    } else {
                        session.app.displays.notice = message;
                    }
                }
            }
        }
        self.placement = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(id: &str, refresh: u32, primary: bool) -> LocalMonitor {
        LocalMonitor {
            id: id.into(),
            x: if primary { 0 } else { -1920 },
            y: 0,
            width: 1920,
            height: 1080,
            refresh_millihz: refresh,
            primary,
        }
    }

    fn remote(id: i32, refresh: u32, primary: bool) -> ExactMode {
        ExactMode {
            id,
            source: format!("output-{id}"),
            monitor_id: format!("{id:064x}"),
            width: 1920,
            height: 1080,
            refresh_millihz: refresh,
            primary,
        }
    }

    #[test]
    fn matching_reserves_each_interface_once_and_keeps_fractional_refresh_distinct() {
        let monitors = [
            local("first", 60_000, true),
            local("second", 60_000, false),
            local("third", 59_940, false),
        ];
        let screen = remote(3, 60_000, true);
        let wrong_size = ExactMode {
            width: 2560,
            ..remote(4, 59_940, false)
        };
        let result = plan(&monitors, &[wrong_size, screen.clone()], &[]);
        assert_eq!(result[0].target, MirrorTarget::Existing(screen.clone()));
        assert_eq!(result[1].target, MirrorTarget::Temporary);
        assert_eq!(result[2].target, MirrorTarget::Temporary);
        let second = Assignment {
            local_id: monitors[1].id.clone(),
            primary: false,
            local_spec: spec(&monitors[1]),
            target: MirrorTarget::Existing(screen.clone()),
            created: true,
        };
        let result = plan(
            &monitors,
            &[screen.clone(), remote(9, 59_940, false)],
            &[(42, second)],
        );
        assert_eq!(result[0].target, MirrorTarget::Temporary);
        assert_eq!(result[1].view, Some(42));
        assert_eq!(result[1].target, MirrorTarget::Existing(screen));
        assert_eq!(
            result[2].target,
            MirrorTarget::Existing(remote(9, 59_940, false))
        );
    }

    fn previous(local: &LocalMonitor, view: u64, target: MirrorTarget) -> (u64, Assignment) {
        (
            view,
            Assignment {
                local_id: local.id.clone(),
                primary: local.primary,
                local_spec: spec(local),
                target,
                created: true,
            },
        )
    }

    #[test]
    fn scales_the_real_16_10_capture_and_keeps_the_1080p_output_native() {
        let laptop = LocalMonitor {
            width: 3072,
            height: 1920,
            ..local("laptop", 60_001, true)
        };
        let external = local("external", 60_000, false);
        let source = ExactMode {
            height: 1200,
            ..remote(0, 60_026, true)
        };
        let source_1080 = remote(1, 60_000, false);
        let modes = [source_1080.clone(), source.clone()];
        let monitors = [laptop.clone(), external];
        let stale_temp = previous(&laptop, 30, MirrorTarget::Temporary);
        let result = plan(&monitors, &modes, &[stale_temp]);
        assert_eq!(result[0].target, MirrorTarget::Existing(source.clone()));
        assert_eq!(result[0].view, None);
        assert_eq!(result[1].target, MirrorTarget::Existing(source_1080));

        let kept = previous(&laptop, 31, result[0].target.clone());
        let reordered_source = ExactMode { id: 4, ..source };
        let resized_laptop = LocalMonitor {
            width: 2560,
            height: 1600,
            ..laptop
        };
        let result = plan(&[resized_laptop], &[reordered_source.clone()], &[kept]);
        assert_eq!(result[0].view, Some(31));
        assert_eq!(result[0].target, MirrorTarget::Existing(reordered_source));
    }

    #[test]
    fn reserves_identical_pixels_before_ratio_and_exact_cadence_before_compatible() {
        let smaller = LocalMonitor {
            width: 1280,
            height: 800,
            ..local("small", 60_000, true)
        };
        let native = LocalMonitor {
            height: 1200,
            ..local("native", 60_026, false)
        };
        let exact_for_smaller = ExactMode {
            height: 1200,
            ..remote(0, 60_000, true)
        };
        let prior = previous(
            &smaller,
            8,
            MirrorTarget::Existing(exact_for_smaller.clone()),
        );
        let result = plan(
            &[smaller, native.clone()],
            &[exact_for_smaller.clone()],
            &[prior],
        );
        assert_eq!(result[0].target, MirrorTarget::Temporary);
        assert_eq!(result[1].target, MirrorTarget::Existing(exact_for_smaller));

        let compatible = LocalMonitor {
            id: "compatible".into(),
            refresh_millihz: 60_000,
            ..native.clone()
        };
        let source = ExactMode {
            height: 1200,
            ..remote(1, 60_026, false)
        };
        let prior = previous(&compatible, 9, MirrorTarget::Existing(source.clone()));
        let result = plan(&[compatible, native], &[source.clone()], &[prior]);
        assert_eq!(result[0].target, MirrorTarget::Temporary);
        assert_eq!(result[1].target, MirrorTarget::Existing(source));
    }

    #[test]
    fn assigns_overlapping_rate_ranges_globally_and_rejects_incompatible_shapes() {
        // The first screen can use either output. The second can only use the
        // primary output, so keeping the first one's old assignment would waste it.
        let monitors = [
            local("flexible", 60_016, true),
            local("limited", 60_052, false),
        ];
        let limited = remote(2, 60_030, true);
        let other = remote(3, 60_000, false);
        let previous = previous(&monitors[0], 8, MirrorTarget::Existing(limited.clone()));
        let result = plan(&monitors, &[limited.clone(), other.clone()], &[previous]);
        assert_eq!(result[0].target, MirrorTarget::Existing(other));
        assert_eq!(result[1].target, MirrorTarget::Existing(limited));

        let small = LocalMonitor {
            width: 1280,
            height: 720,
            ..local("small", 60_000, false)
        };
        assert!(match_rank(&small, &remote(0, 59_940, false)).is_none());
        assert!(match_rank(
            &small,
            &ExactMode {
                height: 1079,
                ..remote(0, 60_000, false)
            }
        )
        .is_none());
        for (a, b, expected) in [
            (60_001, 60_026, true),
            (60_000, 60_030, true),
            (59_999, 60_029, false),
            (59_940, 60_000, false),
            (0, 0, false),
        ] {
            assert_eq!(compatible_refresh(a, b), expected);
            assert_eq!(compatible_refresh(b, a), expected);
        }
    }

    #[test]
    fn pending_manual_view_is_not_reassigned_or_retired_by_clone() {
        let ctx = egui::Context::default();
        let mut state = super::super::tests::owned_state();
        let source = remote(2, 60_000, true);
        let base = StreamTarget {
            connection: ConnectionTarget::NativeDevice(uuid::Uuid::new_v4().to_string()),
            alias: "Generated".into(),
            view_only: false,
        };
        let launch = Launch::new(
            StreamTarget {
                connection: ConnectionTarget::NativeDisplay {
                    connection: Box::new(base.connection.clone()),
                    display: DisplayTarget {
                        id: source.id,
                        source: source.source.clone(),
                    },
                },
                ..base.clone()
            },
            None,
        )
        .unwrap();
        let manual = state.windows[0].record_launch(&launch, &mut state.next);
        state.windows[0].select(manual);
        let request = Request {
            device: base_key(&base),
            anchor: manual,
            probe: false,
            monitors: None,
            waiting_since: None,
        };
        let local = LocalMonitor {
            width: 2560,
            height: 1440,
            ..local("primary", 60_000, true)
        };
        let first = plan(std::slice::from_ref(&local), &[source], &[]);
        state
            .apply_mirror_plan(&request, &base, first, &ctx)
            .unwrap();
        assert!(state.windows[0].views[0].mirror.is_none());
        assert_eq!(state.windows[0].active, manual);
        let clone = &state.windows[1].views[0];
        let previous = [(clone.id, clone.mirror.clone().unwrap())];
        let changed = plan(&[local], &[], &previous);
        state
            .apply_mirror_plan(&request, &base, changed, &ctx)
            .unwrap();
        assert_eq!(state.windows[0].views[0].id, manual);
        assert!(!state.windows[0].closing);
        assert!(state.windows[1].views.is_empty());
        assert_eq!(
            state.windows[2].views[0].mirror.as_ref().unwrap().target,
            MirrorTarget::Temporary
        );
    }

    #[test]
    fn repeated_layout_reuses_two_distinct_pending_leases_and_probe_retires_on_abort() {
        let ctx = egui::Context::default();
        let mut state = super::super::tests::owned_state();
        let base = StreamTarget {
            connection: ConnectionTarget::NativeDevice(uuid::Uuid::new_v4().to_string()),
            alias: "Generated".into(),
            view_only: false,
        };
        let launch = Launch::new(base.clone(), None).unwrap();
        let anchor = state.windows[0].record_launch(&launch, &mut state.next);
        let mut req = Request {
            device: base_key(&base),
            anchor,
            probe: true,
            monitors: None,
            waiting_since: None,
        };
        let monitors = [local("first", 59_940, true), local("second", 59_940, false)];
        let invalid = LocalMonitor {
            width: 16,
            ..monitors[1].clone()
        };
        let before = state.next;
        assert!(state
            .apply_mirror_plan(
                &req,
                &base,
                plan(&[monitors[0].clone(), invalid], &[], &[]),
                &ctx
            )
            .is_err());
        assert_eq!(
            state.next, before,
            "preflight must leave both the original session and its tab intact"
        );
        assert_eq!(state.windows[0].views[0].id, anchor);
        state
            .apply_mirror_plan(&req, &base, plan(&monitors, &[], &[]), &ctx)
            .unwrap();
        let assigned: Vec<_> = state
            .windows
            .iter()
            .flat_map(|w| &w.views)
            .filter_map(|v| v.mirror.clone().map(|a| (v.id, a)))
            .collect();
        assert_eq!(assigned.len(), 2);
        let keys: HashSet<_> = state
            .windows
            .iter()
            .flat_map(|w| &w.views)
            .filter_map(|v| {
                v.launch.target.connection.virtual_display().map(|t| {
                    assert!(!t.persistent);
                    t.id
                })
            })
            .collect();
        assert_eq!(keys.len(), 2);
        assert_eq!(
            state
                .windows
                .iter()
                .filter(|w| w.placement.is_some() && w.views.len() == 1)
                .count(),
            2
        );
        let before = state.next;
        req.anchor = assigned[0].0;
        req.probe = false;
        state
            .apply_mirror_plan(&req, &base, plan(&monitors, &[], &assigned), &ctx)
            .unwrap();
        assert_eq!(state.next, before);
        state.retire_mirror_probes(&ctx);
        assert_eq!(state.mirror_probes.len(), 1);
        state.close(&assigned.iter().map(|v| v.0).collect::<Vec<_>>(), &ctx);
        state.retire_mirror_probes(&ctx);
        assert!(state.mirror_probes.is_empty());
        assert!(state
            .windows
            .iter()
            .all(|w| w.views.is_empty() && w.pending.is_empty()));
    }
}
