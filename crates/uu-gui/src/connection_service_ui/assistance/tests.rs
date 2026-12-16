use super::*;

#[test]
fn assistance_reminders_are_announced_once_and_release_the_password_panel() {
    let ctx = egui::Context::default();
    let mut incoming = Incoming::default();
    let mut notice = uu_core::device_auth::AssistanceNotice {
        id: uuid::Uuid::new_v4(),
        address: format!(
            "wss://signal.example.invalid/v1/signal?account={}",
            "a".repeat(64)
        ),
        requester: "001234567".into(),
    };
    let frame = |incoming: &mut Incoming,
                 notice: Option<uu_core::device_auth::AssistanceNotice>| {
        let mut announce = false;
        let _ = ctx.run(Default::default(), |ctx| {
            announce |= incoming.show(ctx, None, notice.clone());
        });
        announce
    };
    assert!(frame(&mut incoming, Some(notice.clone())));
    assert!(incoming.panel.is_some());
    assert!(!frame(&mut incoming, Some(notice.clone())));
    incoming.panel = None;
    assert!(!frame(&mut incoming, Some(notice.clone())));
    assert!(incoming.panel.is_none());
    notice.id = uuid::Uuid::new_v4();
    assert!(frame(&mut incoming, Some(notice)));
    assert!(!frame(&mut incoming, None));
    assert!(incoming.panel.is_none());
}

#[test]
fn assistance_dashboard_follows_live_turn_ownership_and_forgets_hidden_passwords() {
    use uu_core::{
        device_internet::EndpointStatus,
        host_runtime::{EndpointIdentity, EndpointSnapshot},
    };
    let ctx = egui::Context::default();
    let mut panel = Assistance::default();
    let mut endpoint = EndpointSnapshot {
        identity: EndpointIdentity::Ip,
        name: "Test".into(),
        status: EndpointStatus::Ready,
    };
    let draw = |panel: &mut Assistance, endpoint: &EndpointSnapshot| {
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                panel.dashboard(
                    ui,
                    None,
                    std::slice::from_ref(endpoint),
                    &Default::default(),
                    &mut Default::default(),
                );
            });
        });
        panel.finish_frame();
    };
    draw(&mut panel, &endpoint);
    assert!(panel.panel.status.is_none() && !panel.panel.revealed);
    let address = format!(
        "wss://signal.example.invalid/v1/signal?account={}",
        "e".repeat(64)
    );
    endpoint.identity = EndpointIdentity::Server {
        id: "fixture".into(),
        address: address.clone(),
    };
    endpoint.status = EndpointStatus::Stopped;
    draw(&mut panel, &endpoint);
    assert!(panel.panel.status.is_none() && !panel.panel.revealed);
    endpoint.status = EndpointStatus::Ready;
    draw(&mut panel, &endpoint);
    assert_eq!(panel.selected, address);
    assert!(!panel.panel.revealed);
    panel.generated(&address);
    draw(&mut panel, &endpoint);
    assert!(panel.panel.status.is_some());
    panel.finish_frame();
    assert!(panel.panel.status.is_none() && !panel.panel.revealed);
    draw(&mut panel, &endpoint);
    endpoint.status = EndpointStatus::Error("offline".into());
    draw(&mut panel, &endpoint);
    assert!(panel.panel.status.is_none() && !panel.panel.revealed);
}

#[test]
fn assistance_countdown_keeps_hours_and_distinguishes_unlimited_from_expired() {
    assert_eq!(countdown(None), "∞");
    assert_eq!(countdown(Some(0)), "0:00");
    assert_eq!(countdown(Some(416)), "6:56");
    assert_eq!(countdown(Some(3599)), "59:59");
    assert_eq!(countdown(Some(3600)), "1:00:00");
    assert_eq!(countdown(Some(43_200)), "12:00:00");
    assert_eq!(countdown(Some(86_400)), "24:00:00");
}

const FIXTURE: &str = "TEST5928";
fn endpoint() -> String {
    format!(
        "wss://signal.example.invalid/v1/signal?account={:014x}{}",
        123456789_u64 << 6,
        "0".repeat(50)
    )
}

struct Screen {
    ctx: egui::Context,
    panel: Panel,
    labels: Vec<(String, egui::Rect)>,
    focused: bool,
}

impl Screen {
    fn new() -> Self {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        ctx.style_mut(|s| s.animation_time = 0.);
        let mut screen = Self {
            ctx,
            panel: Panel::generated(&endpoint()),
            labels: vec![],
            focused: true,
        };
        screen.frame(vec![]);
        screen
    }

    fn frame(&mut self, events: Vec<egui::Event>) -> String {
        let output = self.ctx.run(
            egui::RawInput {
                focused: self.focused,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(500., 640.),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| self.panel.show(ui, None, &endpoint()));
            },
        );
        fn collect(shape: &egui::Shape, labels: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(t) => labels.push((
                    t.galley.text().into(),
                    t.galley.rect.translate(t.pos.to_vec2()),
                )),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, labels)),
                _ => {}
            }
        }
        self.labels.clear();
        for s in &output.shapes {
            collect(&s.shape, &mut self.labels);
        }
        output.platform_output.copied_text
    }

    fn rect(&self, label: &str) -> egui::Rect {
        self.labels
            .iter()
            .find(|(s, _)| s == label)
            .unwrap_or_else(|| panic!("missing {label}"))
            .1
    }

    fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|(s, _)| s == label)
    }

    fn click(&mut self, rect: egui::Rect) -> String {
        let pos = rect.center();
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        self.frame(vec![egui::Event::PointerMoved(pos), button(true)]);
        let copied = self.frame(vec![button(false)]);
        self.frame(vec![]);
        copied
    }

    fn icon(&mut self, tip: &str) -> String {
        let id = egui::Id::new(("assist-icon", tip));
        let rect = self.ctx.data(|d| d.get_temp::<egui::Rect>(id)).unwrap();
        self.click(rect)
    }
}

#[test]
fn assistance_panel_is_masked_and_only_explicit_actions_copy_or_reveal() {
    let mut s = Screen::new();
    assert!(s.has(MASK) && !s.has(FIXTURE));
    assert!(s.has("剩余 6:56") && !s.has("收起本机协助信息"));
    let id = s.rect("123 456 789");
    let password = s.rect(MASK);
    assert!(id.right() < password.left() && (id.center().y - password.center().y).abs() < 1.);
    assert!(s.rect("复制 ID 和密码").top() - password.bottom() < 30.);
    assert_eq!(s.icon("复制 ID"), "123 456 789");
    assert_eq!(s.icon("复制密码"), FIXTURE);
    assert_eq!(
        s.click(s.rect("复制 ID 和密码")),
        format!("123 456 789 {FIXTURE}")
    );
    assert!(!s.has(FIXTURE));
    assert!(s.icon("显示临时密码").is_empty());
    assert!(s.has(FIXTURE) && !s.has(MASK));
    s.icon("隐藏临时密码");
    assert!(s.has(MASK) && !s.has(FIXTURE));
    s.icon("显示临时密码");
    s.focused = false;
    s.frame(vec![]);
    assert!(s.has(MASK) && !s.has(FIXTURE));
}

#[test]
fn assistance_panel_drops_revealed_state_when_the_code_changes_or_expires() {
    let mut s = Screen::new();
    s.icon("显示临时密码");
    for (next, revealed) in [(FIXTURE, true), ("ABCD4589", false)] {
        let mut status = Panel::generated(&endpoint()).status.unwrap();
        status.password = Some(zeroize::Zeroizing::new(next.into()));
        let (tx, rx) = mpsc::channel();
        tx.send(Ok((status, Instant::now()))).unwrap();
        s.panel.pending = Some(rx);
        s.frame(vec![]);
        assert_eq!(s.has(next), revealed);
    }
    s.icon("显示临时密码");
    s.panel.status.as_mut().unwrap().remaining_seconds = Some(0);
    s.frame(vec![]);
    assert!(!s.has("ABCD4589"));
    assert!(s.icon("复制密码").is_empty());
    assert!(s.click(s.rect("复制 ID 和密码")).is_empty());
    s.panel.status.as_mut().unwrap().busy = true;
    s.frame(vec![]);
    assert!(s.has("协助进行中") && !s.has("ABCD4589"));
}

#[test]
fn assistance_rotation_menu_includes_immediate_change_and_the_five_policies() {
    let mut s = Screen::new();
    for mode in [AssistanceLifetime::Once, AssistanceLifetime::Manual] {
        let status = s.panel.status.as_mut().unwrap();
        status.lifetime = mode;
        status.remaining_seconds = None;
        s.frame(vec![]);
        assert!(s.has("剩余 ∞"));
    }
    let rect = s
        .ctx
        .data(|d| d.get_temp(egui::Id::new("assist-rotation")))
        .unwrap();
    s.click(rect);
    s.frame(vec![]);
    for label in [
        "更新临时密码",
        "更新频率",
        "每次远程后",
        "1 小时",
        "12 小时",
        "24 小时",
        "手动",
    ] {
        assert!(s.has(label), "missing menu item {label}");
    }
    assert!(s.has(MASK) && !s.has(FIXTURE));
    s.click(s.rect("12 小时"));
    assert!(!s.has("更新频率"));
}
