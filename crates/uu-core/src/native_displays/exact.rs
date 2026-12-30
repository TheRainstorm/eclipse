//! Optional Windows desktop-mode inventory and capture confirmation. The v1
//! display catalog also serves scaled video dimensions and cannot prove a mode.
use super::*;
use std::time::{Duration, Instant};

const REQUEST: &str = "x-eclipse-exact-mode-request";
const REPLY: &str = "x-eclipse-exact-mode-confirmed";
const FRESH: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExactMode {
    pub id: i32,
    pub source: String,
    pub monitor_id: String,
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
    pub primary: bool,
}

pub(crate) fn monitor_id(interface: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(interface.to_ascii_lowercase().as_bytes()))
}

impl ExactMode {
    fn observed(id: i32, monitor: &CaptureMonitor) -> Option<Self> {
        let (monitor_id, refresh_millihz) = monitor.exact_mode.as_ref()?;
        Some(Self {
            id,
            source: monitor.name.clone(),
            monitor_id: monitor_id.clone(),
            width: monitor.width,
            height: monitor.height,
            refresh_millihz: *refresh_millihz,
            primary: monitor.primary,
        })
    }
    fn valid(&self) -> bool {
        self.id >= 0
            && valid_source(&self.source, false)
            && self.monitor_id.len() == 64
            && self.monitor_id.bytes().all(|c| c.is_ascii_hexdigit())
            && self.width > 0
            && self.height > 0
            && self.refresh_millihz > 0
    }
    /// Capture identity and physical mode remain stable across catalog reordering.
    pub fn same_output_mode(&self, other: &Self) -> bool {
        self.monitor_id == other.monitor_id
            && self.source == other.source
            && self.width == other.width
            && self.height == other.height
            && self.refresh_millihz == other.refresh_millihz
    }
    pub(crate) fn add(&self, sdp: &mut RTCSessionDescription) -> Result<()> {
        add_initial(sdp, REPLY, self)
    }
}

fn valid_catalog(modes: &[ExactMode]) -> bool {
    modes.len() <= MAX_DISPLAYS
        && modes.iter().enumerate().all(|(i, m)| {
            m.valid()
                && !modes[..i]
                    .iter()
                    .any(|p| p.id == m.id || p.source == m.source || p.monitor_id == m.monitor_id)
        })
}

impl Host {
    pub(super) fn observe_exact_modes(&self, monitors: &[CaptureMonitor], reusable: &dyn Fn(&str) -> bool) {
        let mut state = self.state.lock().unwrap();
        let modes: Option<Vec<_>> = state
            .catalog
            .screens
            .iter()
            .map(|screen| {
                let monitor = monitors.iter().find(|m| m.name == screen.display_name)?;
                ExactMode::observed(screen.id, monitor)
            })
            .collect();
        state.exact_modes = modes.filter(|modes| valid_catalog(modes)).map(|mut modes| {
            let current = modes.iter().find(|m| m.id == state.catalog.current_id).cloned();
            modes.retain(|m| reusable(&m.monitor_id));
            (Instant::now(), modes, current)
        });
    }
    pub(crate) fn exact_modes(
        &self,
        capture: Option<(&str, u32, u32)>,
    ) -> (Option<Vec<ExactMode>>, Option<ExactMode>) {
        let state = self.state.lock().unwrap();
        let Some((_, modes, current)) = state
            .exact_modes
            .as_ref()
            .filter(|(at, _, _)| at.elapsed() <= FRESH)
        else {
            return (None, None);
        };
        let current = capture
            .and_then(|(interface, width, height)| {
                current.as_ref().filter(|m| {
                    m.monitor_id == monitor_id(interface) && (m.width, m.height) == (width, height)
                })
            })
            .cloned();
        (Some(modes.clone()), current)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ExpectedMode {
    Existing { mode: ExactMode },
    Temporary,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Verification {
    expected: ExpectedMode,
    temporary_spec: Option<crate::virtual_display::Spec>,
}
impl ExpectedMode {
    pub(crate) fn read(
        sdp: &RTCSessionDescription,
        initial: &mut Option<InitialRequest>,
    ) -> Result<Option<Self>> {
        let Some(value) = read_initial::<Verification>(sdp, REQUEST)? else {
            return Ok(None);
        };
        match (&value.expected, value.temporary_spec) {
            (Self::Temporary, Some(spec)) if initial.is_none() => {
                spec.validate()?;
                *initial = Some(InitialRequest::Virtual { spec });
            }
            (Self::Existing { .. }, None) => {}
            _ => anyhow::bail!("{}", uu_i18n::text("精确显示模式与初选请求冲突")),
        }
        value.expected.validate_request(initial.as_ref())?;
        Ok(Some(value.expected))
    }
    fn validate_request(&self, initial: Option<&InitialRequest>) -> Result<()> {
        let valid = match (self, initial) {
            (Self::Existing { mode }, Some(InitialRequest::Existing { source, .. })) => {
                mode.valid() && &mode.source == source
            }
            (Self::Existing { mode }, None) => mode.valid(), // renewal of the same capture
            (Self::Temporary, Some(InitialRequest::Virtual { .. })) => true,
            _ => false,
        };
        ensure!(valid, "{}", uu_i18n::text("精确显示模式与请求的显示器不匹配"));
        Ok(())
    }
    fn check(&self, actual: &ExactMode, spec: Option<crate::virtual_display::Spec>) -> Result<()> {
        let matches = match self {
            Self::Existing { mode } => mode.same_output_mode(actual),
            Self::Temporary => spec.is_some_and(|s| {
                s.width == actual.width
                    && s.height == actual.height
                    && s.refresh_millihz == actual.refresh_millihz
            }),
        };
        ensure!(
            actual.valid() && matches,
            "{}",
            uu_i18n::text("显示器身份、分辨率或刷新率已变化，请刷新后重试")
        );
        Ok(())
    }

    /// Called after opening capture, before answering. Checking the capture's
    /// interface prevents a reused GDI source name from redirecting a stream.
    pub(crate) fn confirm_capture(
        &self,
        catalog: &RemoteScreens,
        mapping: &uu_capture::DesktopMapping,
        initial: Option<&InitialReply>,
    ) -> Result<ExactMode> {
        let current = catalog
            .selected()
            .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::text("没有已选显示器")))?;
        let transient = initial.and_then(|reply| reply.virtual_display.as_ref());
        let lease = transient.map(|display| display.id);
        crate::virtual_display::Manager::shared().read_display_configuration(lease, |eligible| {
            let monitors = crate::native::monitors()?;
            let monitor = monitors
                .iter()
                .find(|m| m.name == current.display_name)
                .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::text("所选显示器已断开")))?;
            let mode = ExactMode::observed(current.id, monitor)
                .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::text("无法读取显示器的精确模式")))?;
            let bounds = mapping.lock();
            ensure!(
                mapping
                    .monitor_interface()
                    .is_some_and(|s| monitor_id(s) == mode.monitor_id)
                    && bounds
                        .0
                        .is_some_and(|r| (r.width, r.height) == (mode.width, mode.height)),
                "{}",
                uu_i18n::text("串流采集的显示器已变化")
            );
            self.check(&mode, transient.map(|display| display.spec))?;
            ensure!(
                initial.is_none() || eligible(&mode.monitor_id),
                "{}",
                uu_i18n::text("串流采集的显示器已变化")
            );
            Ok(mode)
        })?
    }
}

impl Client {
    pub fn has_exact_modes(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .exact_modes
            .as_ref()
            .is_some_and(|(at, _, _)| at.elapsed() <= FRESH)
    }
    /// Only complete, recently observed inventories from this media connection.
    pub fn exact_modes(&self) -> Option<Vec<ExactMode>> {
        self.state
            .lock()
            .unwrap()
            .exact_modes
            .as_ref()
            .filter(|(at, _, _)| at.elapsed() <= FRESH)
            .map(|(_, v, _)| v.clone())
    }
    /// Includes a session-owned temporary display even though other views may
    /// not claim it as a reusable fixed output.
    pub fn confirmed_mode(&self) -> Option<ExactMode> {
        self.state
            .lock()
            .unwrap()
            .exact_modes
            .as_ref()
            .filter(|(at, _, _)| at.elapsed() <= FRESH)
            .and_then(|(_, _, m)| m.clone())
    }
    pub(crate) fn receive_exact_modes(&self, modes: Option<Vec<ExactMode>>, current: Option<ExactMode>) {
        let valid = current.as_ref().is_none_or(ExactMode::valid);
        self.state.lock().unwrap().exact_modes = modes
            .filter(|m| valid && valid_catalog(m))
            .map(|m| (Instant::now(), m, current));
    }
    pub fn require_exact_mode(&self, mode: ExactMode) -> Result<()> {
        ensure!(mode.valid(), "{}", uu_i18n::text("无效的显示器精确模式"));
        self.require_exact(ExpectedMode::Existing { mode })
    }
    pub fn require_exact_virtual(&self) -> Result<()> {
        self.require_exact(ExpectedMode::Temporary)
    }
    fn require_exact(&self, wanted: ExpectedMode) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        ensure!(
            !state.initial.offer_written && state.initial.exact.as_ref().is_none_or(|v| v == &wanted),
            "{}",
            uu_i18n::text("精确显示模式请求已提交")
        );
        state.initial.exact = Some(wanted);
        Ok(())
    }
}

impl InitialState {
    fn expected(&self) -> Option<ExpectedMode> {
        self.confirmed
            .clone()
            .map(|mode| ExpectedMode::Existing { mode })
            .or_else(|| self.exact.clone())
    }
    pub(super) fn write_exact(&self, sdp: &mut RTCSessionDescription) -> Result<()> {
        if let Some(expected) = self.expected() {
            expected.validate_request((!self.offer_written).then_some(self.request.as_ref()).flatten())?;
            let temporary_spec = if expected == ExpectedMode::Temporary {
                self.request
                    .as_ref()
                    .and_then(InitialRequest::virtual_spec)
                    .map(|v| v.0)
            } else {
                None
            };
            add_initial(
                sdp,
                REQUEST,
                &Verification {
                    expected,
                    temporary_spec,
                },
            )?;
        }
        Ok(())
    }
    pub(super) fn read_exact(
        &mut self,
        sdp: &RTCSessionDescription,
        initial: Option<&InitialReply>,
    ) -> Result<()> {
        let actual: Option<ExactMode> = read_initial(sdp, REPLY)?;
        let Some(expected) = self.expected() else {
            ensure!(actual.is_none(), "{}", uu_i18n::text("未请求显示器精确模式"));
            return Ok(());
        };
        let actual = actual
            .ok_or_else(|| anyhow::anyhow!("{}", uu_i18n::text("被控端未确认精确显示模式，请更新被控端")))?;
        if !self.finished {
            ensure!(
                initial.is_some_and(|reply| reply.source == actual.source),
                "{}",
                uu_i18n::text("被控端未确认所选显示器")
            );
        }
        expected.check(
            &actual,
            self.request
                .as_ref()
                .and_then(InitialRequest::virtual_spec)
                .map(|v| v.0),
        )?;
        self.confirmed = Some(actual);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ExactMode {
        ExactMode {
            id: 4,
            source: "display".into(),
            monitor_id: monitor_id("fixed-interface"),
            width: 2560,
            height: 1440,
            refresh_millihz: 59_940,
            primary: true,
        }
    }
    fn sdp() -> RTCSessionDescription {
        RTCSessionDescription::answer("v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n".into()).unwrap()
    }
    fn existing(source: &str) -> InitialRequest {
        InitialRequest::Existing {
            id: 4,
            source: source.into(),
        }
    }

    #[test]
    fn refresh_advice_is_scoped_to_the_rejected_exact_request_and_cannot_change_it() {
        use crate::virtual_display::{RefreshAlternative, Spec};
        let spec = Spec { width: 1920, height: 1200, refresh_millihz: 60_026, hdr: false };
        let suggestion = RefreshAlternative::nearest_integer(spec).unwrap();
        assert_eq!(suggestion.available.refresh_millihz, 60_000);
        let client = Client::default();
        client.require_exact_virtual().unwrap();
        client.request_initial(InitialRequest::Virtual { spec }).unwrap();
        client.receive_refresh_alternative(Some(suggestion));
        assert!(client.refresh_alternative().is_none());
        client.write_initial_offer(&mut sdp()).unwrap();
        for invalid in [
            RefreshAlternative { requested: Spec { width: 1080, ..spec }, ..suggestion },
            RefreshAlternative { available: Spec { width: 1280, ..suggestion.available }, ..suggestion },
            RefreshAlternative { available: Spec { hdr: true, ..suggestion.available }, ..suggestion },
            RefreshAlternative { available: Spec { refresh_millihz: 30_000, ..spec }, ..suggestion },
        ] {
            client.receive_refresh_alternative(Some(invalid));
            assert!(client.refresh_alternative().is_none());
        }
        client.receive_refresh_alternative(Some(suggestion));
        assert_eq!(client.refresh_alternative(), Some(suggestion));
        assert_eq!(client.initial_request(), Some(InitialRequest::Virtual { spec }));
        assert!(client.request_initial(InitialRequest::Virtual { spec: suggestion.available }).is_err());
        client.receive_refresh_alternative(None); // old host or unrelated error
        assert!(client.refresh_alternative().is_none());

        let ordinary = Client::default();
        ordinary.request_initial(InitialRequest::Virtual { spec }).unwrap();
        ordinary.write_initial_offer(&mut sdp()).unwrap();
        ordinary.receive_refresh_alternative(Some(suggestion));
        assert!(ordinary.refresh_alternative().is_none());
    }

    #[test]
    fn exact_mode_rejects_source_rebinding_integer_rate_and_missing_confirmation() {
        let wanted = sample();
        for actual in [
            None,
            Some(ExactMode {
                refresh_millihz: 60_000,
                ..wanted.clone()
            }),
            Some(ExactMode {
                monitor_id: monitor_id("replacement"),
                ..wanted.clone()
            }),
            Some(ExactMode {
                width: 1280,
                ..wanted.clone()
            }),
        ] {
            let client = Client::default();
            let req = existing(&wanted.source);
            client.require_exact_mode(wanted.clone()).unwrap();
            client.request_initial(req.clone()).unwrap();
            let mut offer = sdp();
            client.write_initial_offer(&mut offer).unwrap();
            let mut initial = InitialRequest::read(&offer).unwrap();
            assert_eq!(
                ExpectedMode::read(&offer, &mut initial).unwrap(),
                Some(ExpectedMode::Existing { mode: wanted.clone() })
            );
            assert_eq!(initial, Some(req.clone()));
            let mut answer = sdp();
            advertise_initial(&mut answer).unwrap();
            InitialReply {
                request: req,
                id: 4,
                source: wanted.source.clone(),
                virtual_display: None,
            }
            .add(&mut answer)
            .unwrap();
            if let Some(mode) = actual {
                mode.add(&mut answer).unwrap();
            }
            assert!(client.read_initial_answer(&answer).is_err());
            assert!(client.take_initial_result().unwrap().is_err());
        }
    }

    #[test]
    fn transient_offer_never_mutates_old_host_and_renewal_only_verifies_existing_capture() {
        use crate::virtual_display::{Display, LeaseId, Owner, Spec};
        let mode = sample();
        let spec = Spec {
            width: mode.width,
            height: mode.height,
            refresh_millihz: mode.refresh_millihz,
            hdr: false,
        };
        let client = Client::default();
        let req = InitialRequest::Virtual { spec };
        client.require_exact_virtual().unwrap();
        client.request_initial(req.clone()).unwrap();
        let mut offer = sdp();
        client.write_initial_offer(&mut offer).unwrap();
        let mut initial = InitialRequest::read(&offer).unwrap();
        assert!(initial.is_none());
        assert_eq!(
            ExpectedMode::read(&offer, &mut initial).unwrap(),
            Some(ExpectedMode::Temporary)
        );
        assert_eq!(initial, Some(req.clone()));
        let display = Display {
            id: LeaseId(uuid::Uuid::new_v4()),
            owner: Owner::Session(uuid::Uuid::new_v4()),
            spec,
            actual: Some(spec),
            name: "new".into(),
            source: mode.source.clone(),
            active: true,
            detached: false,
            enabled: true,
            persistent: false,
            restore_layout: true,
            cleanup_pending: false,
            last_error: None,
            replaced_display: None,
        };
        let mut answer = sdp();
        advertise_initial(&mut answer).unwrap();
        mode.add(&mut answer).unwrap();
        InitialReply {
            request: req,
            id: 4,
            source: mode.source.clone(),
            virtual_display: Some(display),
        }
        .add(&mut answer)
        .unwrap();
        client.read_initial_answer(&answer).unwrap();
        let mut next = sdp();
        client.write_initial_offer(&mut next).unwrap();
        let mut initial = InitialRequest::read(&next).unwrap();
        assert_eq!(
            ExpectedMode::read(&next, &mut initial).unwrap(),
            Some(ExpectedMode::Existing { mode: mode.clone() })
        );
        assert!(initial.is_none());
        let mut changed = sdp();
        ExactMode {
            refresh_millihz: 60_000,
            ..mode
        }
        .add(&mut changed)
        .unwrap();
        assert!(client.read_initial_answer(&changed).is_err());
    }

    #[test]
    fn raw_desktop_modes_ignore_encoder_bounds_and_expose_only_own_live_temporary_capture() {
        let host = Host::default();
        let mode = sample();
        let recorded = CaptureMonitor {
            name: mode.source.clone(),
            friendly_name: None,
            hdr_enabled: None,
            x: 0,
            y: 0,
            width: mode.width,
            height: mode.height,
            primary: true,
            refresh_hz: Some(60),
            exact_mode: Some((mode.monitor_id.clone(), mode.refresh_millihz)),
        };
        let temp = CaptureMonitor {
            name: "leased".into(),
            primary: false,
            exact_mode: Some((monitor_id("transient"), 120_000)),
            ..recorded.clone()
        };
        let monitors = vec![recorded, temp];
        host.prepare_monitors(monitors.clone(), Some("leased")).unwrap();
        host.dimensions(640, 360);
        host.observe_exact_modes(&monitors, &|id| id == mode.monitor_id);
        let (inventory, current) = host.exact_modes(Some(("transient", 2560, 1440)));
        let inventory = inventory.unwrap();
        assert_eq!(inventory.len(), 1);
        assert_eq!(
            (
                inventory[0].width,
                inventory[0].height,
                inventory[0].refresh_millihz
            ),
            (2560, 1440, 59_940)
        );
        assert_eq!(current.as_ref().unwrap().source, "leased");
        assert!(host.exact_modes(Some(("replaced", 2560, 1440))).1.is_none());
        assert!(host.exact_modes(Some(("transient", 640, 360))).1.is_none());
        let client = Client::default();
        client.receive_exact_modes(Some(inventory.clone()), current.clone());
        assert!(client.has_exact_modes());
        assert_eq!(client.confirmed_mode(), current);
        client.receive_exact_modes(Some(vec![inventory[0].clone(), inventory[0].clone()]), None);
        assert!(client.exact_modes().is_none());
        assert!(!client.has_exact_modes());
        client.receive_exact_modes(Some(Vec::new()), None);
        assert!(client.has_exact_modes());
        client.state.lock().unwrap().exact_modes.as_mut().unwrap().0 -= FRESH + Duration::from_secs(1);
        assert!(!client.has_exact_modes());
    }
}
