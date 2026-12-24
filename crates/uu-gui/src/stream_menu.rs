//! Connection chrome and the optional floating control menu.
use super::ui::{icon, icon_button, icon_label_button, Icon};
use eframe::egui::{self, Color32, Pos2, Rect, RichText, Stroke};

const MENU_WIDTH: f32 = 320.0;
const CONTROL_CENTER_WIDTH: f32 = 372.0;

// A 30-point face has 30.6% less area than the previous 36-point button.
const HANDLE_SIZE: f32 = 30.0;
const DOCK_DISTANCE: f32 = 24.0;
const DOCK_DELAY: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Edge { Right, Left, Top, Bottom }

/// One owner for hover, click, drag and focus transitions. Position describes
/// the complete button; folding only clips its visible/interactive rectangle.
#[derive(Default)]
pub(super) struct FloatingHandle {
    position: Option<Pos2>,
    user_positioned: bool,
    docked: Option<Edge>,
    idle_since: f64,
    pinned: bool,
    blur_since: Option<f64>,
    suppressed: bool,
    appearance: uu_core::client_settings::FloatingMenuAppearance,
}
impl FloatingHandle {
    pub(super) fn set_appearance(
        &mut self,
        appearance: uu_core::client_settings::FloatingMenuAppearance,
    ) {
        let edge_changed = self.appearance.edge != appearance.edge
            || (self.appearance.position - appearance.position).abs() > 0.001;
        self.appearance = appearance;
        if edge_changed {
            self.user_positioned = false;
            self.position = None;
            self.docked = None;
        }
        if !appearance.auto_dock {
            self.docked = None;
        }
    }
    fn default_anchor(&self, screen: Rect, size: egui::Vec2) -> Pos2 {
        use uu_core::client_settings::FloatingMenuEdge;
        let frac = self.appearance.position.clamp(0.05, 0.95);
        match self.appearance.edge {
            FloatingMenuEdge::Right => egui::pos2(screen.right() - size.x, screen.top() + screen.height() * frac),
            FloatingMenuEdge::Left => egui::pos2(screen.left(), screen.top() + screen.height() * frac),
            FloatingMenuEdge::Top => egui::pos2(screen.left() + (screen.width() - size.x).max(0.0) * frac, screen.top()),
        }
    }
    fn owns_input(&self, open: bool) -> bool { open && self.blur_since.is_none() }
    fn size(screen: Rect) -> egui::Vec2 {
        egui::vec2(HANDLE_SIZE.min(screen.width()), HANDLE_SIZE.min(screen.height()))
    }
    fn place(&mut self, screen: Rect) {
        let size = Self::size(screen);
        let default = self.default_anchor(screen, size);
        if !self.user_positioned {
            self.position = Some(default);
        }
        let position = self.position.get_or_insert(default);
        position.x = position.x.clamp(screen.left(), screen.right()-size.x);
        position.y = position.y.clamp(screen.top(), screen.bottom()-size.y);
        match self.docked {
            Some(Edge::Right) => position.x=screen.right()-size.x,
            Some(Edge::Left) => position.x=screen.left(),
            Some(Edge::Top) => position.y=screen.top(),
            Some(Edge::Bottom) => position.y=screen.bottom()-size.y,
            None => {},
        }
    }
    fn nearest_edge(&self, screen: Rect) -> Option<Edge> {
        let rect=Rect::from_min_size(self.position?, Self::size(screen));
        [(Edge::Right,screen.right()-rect.right()), (Edge::Left,rect.left()-screen.left()),
         (Edge::Top,rect.top()-screen.top()), (Edge::Bottom,screen.bottom()-rect.bottom())]
            .into_iter().min_by(|a,b|a.1.total_cmp(&b.1))
            .filter(|(_,distance)|*distance<=DOCK_DISTANCE).map(|(edge,_)|edge)
    }
    fn rectangles(&self, screen: Rect) -> (Rect,Rect) {
        let size=Self::size(screen);
        let mut position=self.position.unwrap();
        match self.docked {
            Some(Edge::Right)=>position.x=screen.right()-size.x/3.0,
            Some(Edge::Left)=>position.x=screen.left()-size.x*2.0/3.0,
            Some(Edge::Top)=>position.y=screen.top()-size.y*2.0/3.0,
            Some(Edge::Bottom)=>position.y=screen.bottom()-size.y/3.0,
            None=>{},
        }
        let full=Rect::from_min_size(position,size);
        (full,full.intersect(screen))
    }
    fn dismiss(&mut self, screen: Rect, open: &mut bool) {
        *open=false;
        self.pinned=false;
        self.blur_since=None;
        self.suppressed=true;
        self.docked = if self.appearance.auto_dock {
            self.nearest_edge(screen)
        } else {
            None
        };
    }
    fn show(&mut self, ctx: &egui::Context, open: &mut bool) -> (Rect,bool) {
        self.show_with_badge(ctx, open, 0)
    }
    fn show_with_badge(&mut self, ctx: &egui::Context, open: &mut bool, unread_messages: u64) -> (Rect,bool) {
        let screen=ctx.screen_rect();
        let now=ctx.input(|i|i.time);
        let first_frame=self.position.is_none();
        if first_frame {self.idle_since=now;self.suppressed=true;}
        self.place(screen);
        // Enter fullscreen already folded when auto-dock is enabled.
        if first_frame && self.appearance.auto_dock {self.docked=self.nearest_edge(screen);}
        self.place(screen);
        let (_,hit)=self.rectangles(screen);
        let (hovered, down, focused)=ctx.input(|i|(
            i.pointer.hover_pos().is_some_and(|p|hit.contains(p)),i.pointer.any_down(),i.focused));
        if !hovered && !down { self.suppressed=false; }
        if !*open { self.pinned=false; self.blur_since=None; }
        if hovered && focused && !down && !self.suppressed {
            self.docked=None;
            *open=true;
        }
        let busy=*open || hovered || down;
        if busy || self.nearest_edge(screen).is_none() || !self.appearance.auto_dock {self.idle_since=now;}
        if self.appearance.auto_dock && self.docked.is_none() && !busy && self.nearest_edge(screen).is_some() {
            let remaining=DOCK_DELAY-(now-self.idle_since);
            if remaining<=0.0 {self.docked=self.nearest_edge(screen);self.place(screen);}
            else {ctx.request_repaint_after(std::time::Duration::from_secs_f64(remaining));}
        }
        let (full,hit)=self.rectangles(screen);
        let opacity = self.appearance.opacity.clamp(0.35, 1.0);
        let response=egui::Area::new("floating-control-handle".into())
            .order(egui::Order::Foreground).constrain(false).movable(false).fixed_pos(hit.min)
            .show(ctx, |ui| {
                let (rect,response)=ui.allocate_exact_size(hit.size(),egui::Sense::click_and_drag());
                let full=full.translate(rect.min-hit.min);
                let painter=ui.painter().with_clip_rect(screen);
                let palette=super::theme::palette(ui.visuals());
                let accent=palette.accent;
                let base_fill=if response.is_pointer_button_down_on(){palette.pressed}else if response.hovered(){palette.hover}else{palette.overlay};
                let alpha = if self.docked.is_some() && !response.hovered() {
                    (opacity * 0.72).clamp(0.28, 0.95)
                } else {
                    opacity
                };
                let fill = base_fill.linear_multiply(alpha);
                let rounding = if self.docked.is_some() { 10.0 } else { HANDLE_SIZE * 0.46 };
                if self.docked.is_none() || response.hovered() || *open {
                    let shadow = egui::epaint::Shadow {
                        offset: egui::vec2(0.0, 2.0),
                        blur: 8.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(if response.hovered() || *open { 85 } else { 50 }),
                    };
                    painter.add(shadow.as_shape(full.shrink(0.75), rounding));
                }
                painter.rect(full.shrink(0.75), rounding, fill,
                    Stroke::new(1.25, if response.hovered() || *open { accent } else { palette.control_border.linear_multiply(alpha) }));
                if let Some(edge) = self.docked {
                    // Subtle accent grip bar on the docked edge tab.
                    let grip_color = if unread_messages > 0 {
                        palette.danger
                    } else {
                        accent.linear_multiply(if response.hovered() { 1.0 } else { 0.85 })
                    };
                    match edge {
                        Edge::Right | Edge::Left => {
                            let x = if edge == Edge::Right { rect.left() + 4.5 } else { rect.right() - 4.5 };
                            let bar = Rect::from_center_size(egui::pos2(x, rect.center().y), egui::vec2(2.8, 13.0));
                            painter.rect_filled(bar, 1.4, grip_color);
                        }
                        Edge::Top | Edge::Bottom => {
                            let y = if edge == Edge::Top { rect.bottom() - 4.5 } else { rect.top() + 4.5 };
                            let bar = Rect::from_center_size(egui::pos2(rect.center().x, y), egui::vec2(13.0, 2.8));
                            painter.rect_filled(bar, 1.4, grip_color);
                        }
                    }
                } else {
                    for y in [-4.0,4.0] {
                        let pill=Rect::from_center_size(full.center()+egui::vec2(0.0,y),egui::vec2(14.0,4.0));
                        painter.rect_stroke(pill,2.0,Stroke::new(1.3,accent));
                        painter.circle_filled(pill.center()+egui::vec2(if y<0.0 {-3.0}else{3.0},0.0),1.3,accent);
                    }
                    if unread_messages > 0 {
                        let dot_pos = egui::pos2(full.right() - 5.5, full.top() + 5.5);
                        painter.circle_filled(dot_pos, 4.0, palette.danger);
                    }
                }
                response.on_hover_cursor(egui::CursorIcon::PointingHand)
            }).inner;
        if response.dragged() {
            self.user_positioned=true;
            let folded=self.docked.take().is_some();
            if folded {
                if let Some(pointer)=response.interact_pointer_pos() {self.position=Some(pointer-Self::size(screen)/2.0);}
            } else {self.position=Some(self.position.unwrap()+response.drag_delta());}
            self.place(screen);
            *open=false;
            self.pinned=false;
            self.blur_since=None;
            self.suppressed=true;
            self.idle_since=now;
            ctx.request_repaint();
        } else if response.clicked() {
            self.docked=None;
            *open=true;
            self.pinned=true;
            self.blur_since=None;
            self.suppressed=false;
            ctx.request_repaint();
        }
        if response.drag_stopped() {self.idle_since=now;}
        (response.rect,response.dragged() || response.drag_stopped())
    }
    fn finish_frame(&mut self, ctx: &egui::Context, open: &mut bool, regions: &[Rect]) {
        if !*open {return;}
        let (now,focused,inside,pressed,escape)=ctx.input(|i|(
            i.time,i.focused,i.pointer.hover_pos().is_some_and(|p|regions.iter().any(|r|r.contains(p))),
            i.pointer.any_pressed(),i.key_pressed(egui::Key::Escape)));
        if escape || (pressed && !inside) {
            if let Some(id)=ctx.memory(|m|m.focused()) {ctx.memory_mut(|m|m.surrender_focus(id));}
            self.dismiss(ctx.screen_rect(),open);return;
        }
        if focused && inside && pressed {self.pinned=true;}
        // Text editing owns keyboard focus even when the pointer leaves. A
        // previously clicked button alone must not keep the menu open forever.
        let editing=editing_in(ctx,regions);
        if focused && (inside || editing) {self.blur_since=None;return;}
        if !self.pinned {
            self.dismiss(ctx.screen_rect(),open);
        } else {
            let since=*self.blur_since.get_or_insert(now);
            let remaining=DOCK_DELAY-(now-since);
            if remaining<=0.0 {self.dismiss(ctx.screen_rect(),open);}
            else {ctx.request_repaint_after(std::time::Duration::from_secs_f64(remaining));}
        }
        if !*open {ctx.request_repaint();}
    }
}

/// Persisted TextEdit state is not proof that a visible menu owns focus.
fn editing_in(ctx: &egui::Context, regions: &[Rect]) -> bool {
    ctx.memory(|m|m.focused()).is_some_and(|id|
        egui::text_edit::TextEditState::load(ctx,id).is_some()
            && ctx.read_response(id).is_some_and(|response|
                regions.iter().any(|rect|rect.contains(response.rect.center()))))
}

fn pointer_in(ctx: &egui::Context, regions: &[Rect]) -> bool {
    ctx.input(|i|i.focused && i.pointer.hover_pos()
        .is_some_and(|p|regions.iter().any(|rect|rect.contains(p))))
}

/// Child panels follow the pointer across their row, panel and narrow bridge.
/// Only an active edit/drag may retain them after the pointer leaves.
fn retain_children(ctx: &egui::Context, regions: &[Rect]) -> bool {
    pointer_in(ctx,regions) || editing_in(ctx,regions) || ctx.is_using_pointer()
}

/// Only the narrow gap between adjacent controls belongs to the menu. This
/// keeps hover navigation continuous without swallowing a large video region.
fn hover_bridge(a: Rect, b: Rect) -> Option<Rect> {
    if a.right()<=b.left() || b.right()<=a.left() {
        let (left,right)=if a.right()<=b.left(){(a.right(),b.left())}else{(b.right(),a.left())};
        let (top,bottom)=(a.top().min(b.top()),a.bottom().max(b.bottom()));
        (bottom>top).then(||Rect::from_min_max(egui::pos2(left,top),egui::pos2(right,bottom)))
    } else {
        let (top,bottom)=if a.bottom()<=b.top(){(a.bottom(),b.top())}else if b.bottom()<=a.top(){(b.bottom(),a.top())}else{return None;};
        let (left,right)=(a.left().min(b.left()),a.right().max(b.right()));
        (right>left).then(||Rect::from_min_max(egui::pos2(left,top),egui::pos2(right,bottom)))
    }
}

fn popup_frame(ui: &mut egui::Ui) -> egui::Frame {
    // Root, children and detail panels use the same density in every theme.
    // Page controls retain their larger touch targets.
    super::theme::compact_menu_style(ui);
    let palette = super::theme::palette(ui.visuals());
    let opacity = ui
        .ctx()
        .data(|d| d.get_temp::<f32>(egui::Id::new("stream-menu-opacity")))
        .unwrap_or(0.92)
        .clamp(0.35, 1.0);
    let fill = Color32::from_rgba_unmultiplied(
        palette.overlay.r(),
        palette.overlay.g(),
        palette.overlay.b(),
        (opacity * 255.0).round() as u8,
    );
    egui::Frame::popup(ui.style())
        .fill(fill)
        .rounding(egui::Rounding::same(12.0))
        .stroke(Stroke::new(1.0, palette.border))
        .inner_margin(egui::Margin::symmetric(6.0, 6.0))
}

pub(super) fn menu_row(
    ui: &mut egui::Ui,
    label: &str,
    kind: Option<Icon>,
    selected: bool,
    arrow: bool,
    hint: &str,
    active: bool,
) -> egui::Response {
    super::theme::menu_control(ui,label,kind,selected,arrow,hint,active)
}
fn menu_toggle(ui:&mut egui::Ui,label:&str,enabled:bool,hint:&str)->egui::Response {
    // Business actions keep their original ownership of the saved preference.
    let mut value=enabled;
    super::theme::menu_toggle_with_hint(ui,&mut value,label,hint)
}
fn separator(ui: &mut egui::Ui) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 9.0), egui::Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0, super::theme::palette(ui.visuals()).border),
    );
}
fn child_position(row: Rect, screen: Rect, width: f32) -> Pos2 {
    let x = if row.right() + width + 9.0 <= screen.right() {
        row.right() + 5.0
    } else {
        row.left() - width - 13.0
    };
    egui::pos2(x.max(screen.left()), row.top() - 4.0)
}
/// The root remains visible while the chosen panel opens beside it.
fn side_submenu<R>(
    ui: &mut egui::Ui,
    blocked: &mut Vec<Rect>,
    kind: Icon,
    label: impl Into<String>,
    body: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<Option<R>> {
    let label = label.into();
    let id = ui.make_persistent_id((ui.ctx().viewport_id(),"side-menu", &label));
    let open = ui.memory(|m| m.is_popup_open(id));
    let response = menu_row(ui, &label, Some(kind), false, true, "", open);
    if response.clicked() || response.hovered() {
        if !open {let key=egui::Id::new((ui.ctx().viewport_id(),"stream-nested-menu"));ui.data_mut(|d|d.remove::<egui::Id>(key));}
        if response.clicked(){ui.memory_mut(|m|m.toggle_popup(id));}else{ui.memory_mut(|m|m.open_popup(id));}
    }
    let mut inner = None;
    if ui.memory(|m| m.is_popup_open(id)) {
        let screen = ui.ctx().screen_rect().shrink(4.0);
        let area = egui::Area::new(id)
            .order(egui::Order::Foreground)
            .fixed_pos(child_position(response.rect, screen, MENU_WIDTH))
            .constrain_to(screen)
            .show(ui.ctx(), |ui| {
                popup_frame(ui).show(ui, |ui| {
                    ui.set_width(MENU_WIDTH);
                    ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                    egui::ScrollArea::vertical()
                        .max_height((screen.height() - 16.0).max(64.0))
                        .show(ui, |ui| {
                            inner = Some(
                                ui.with_layout(
                                    egui::Layout::top_down_justified(egui::Align::Min),
                                    body,
                                )
                                .inner,
                            );
                        });
                });
            });
        blocked.push(response.rect);
        if let Some(bridge)=hover_bridge(response.rect,area.response.rect) {blocked.push(bridge);}
        blocked.push(area.response.rect);
    }
    egui::InnerResponse::new(inner, response)
}
fn menu_heading(ui: &mut egui::Ui, title: &str, status: &str) {
    let p = super::theme::palette(ui.visuals());
    ui.horizontal(|ui| {
        ui.set_min_height(30.);
        ui.add_space(9.);
        ui.label(RichText::new(title).font(super::theme::bold_font(ui, 14.)).color(p.text));
        if !status.is_empty() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(9.);
                ui.add(egui::Label::new(RichText::new(status).size(12.).color(p.accent)).truncate());
            });
        }
    });
}
fn nested_submenu<R>(ui:&mut egui::Ui,blocked:&mut Vec<Rect>,label:&str,status:&str,body:impl FnOnce(&mut egui::Ui)->R)->egui::InnerResponse<Option<R>> {
    let key=egui::Id::new((ui.ctx().viewport_id(),"stream-nested-menu"));let id=ui.make_persistent_id(("nested",label));
    let open=ui.data(|d|d.get_temp::<egui::Id>(key))==Some(id);
    let response=menu_row(ui,label,None,false,true,status,open);
    if response.hovered()||response.clicked(){ui.data_mut(|d|d.insert_temp(key,id));}
    let mut inner=None;
    if ui.data(|d|d.get_temp::<egui::Id>(key))==Some(id) {
        let screen=ui.ctx().screen_rect().shrink(4.);
        let area=egui::Area::new(id).order(egui::Order::Foreground).fixed_pos(child_position(response.rect,screen,MENU_WIDTH)).constrain_to(screen).show(ui.ctx(),|ui|{
            popup_frame(ui).show(ui,|ui|{ui.set_width(MENU_WIDTH);ui.spacing_mut().item_spacing=egui::Vec2::ZERO;
                egui::ScrollArea::vertical().max_height((screen.height()-24.).max(1.)).show(ui,|ui|{inner=Some(ui.with_layout(egui::Layout::top_down_justified(egui::Align::Min),body).inner);});
            });
        });
        blocked.push(response.rect);blocked.push(area.response.rect);if let Some(bridge)=hover_bridge(response.rect,area.response.rect){blocked.push(bridge);}
    }
    egui::InnerResponse::new(inner,response)
}
fn hud_toggle(ui:&mut egui::Ui,enabled:&mut bool,bindings:&uu_core::hotkeys::Bindings)->bool {
    let hint=bindings.label(uu_core::hotkeys::Action::Stats);
    if menu_toggle(ui,uu_i18n::text("启用 HUD"),*enabled,&hint).on_hover_text(uu_i18n::text("开关精简HUD；悬停查看诊断和历史曲线。")).clicked(){*enabled=!*enabled;true}else{false}
}
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum QualityDetail {
    Bitrate,
    Resolution,
    FrameRate,
    CustomFrameRate,
    RateMode,
    Enhance,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum MenuTab {
    #[default]
    Picture,
    Input,
    Security,
    Tools,
}

impl MenuTab {
    const ALL: [Self; 4] = [Self::Picture, Self::Input, Self::Security, Self::Tools];
    fn label(self) -> &'static str {
        match self {
            Self::Picture => uu_i18n::text("画面"),
            Self::Input => uu_i18n::text("输入"),
            Self::Security => uu_i18n::text("安全"),
            Self::Tools => uu_i18n::text("工具"),
        }
    }
    fn icon(self) -> Icon {
        match self {
            Self::Picture => Icon::Picture,
            Self::Input => Icon::Keyboard,
            Self::Security => Icon::Person,
            Self::Tools => Icon::Wrench,
        }
    }
}

pub(super) struct StreamMenu {
    pub visible: bool,
    pub open: bool,
    pub anchor: Pos2,
    pub(super) trigger_rect: Option<Rect>,
    pub(super) quality_detail: Option<(QualityDetail, Rect)>,
    custom_resolution_draft:Option<[u32;2]>,
    pub(super) floating: FloatingHandle,
    active_tab: MenuTab,
    more_res_open: bool,
    more_fps_open: bool,
    enhance_open: bool,
}
impl StreamMenu {
    pub(super) fn with_visibility(visible: bool) -> Self { Self { visible, ..Default::default() } }
    pub(super) fn apply_appearance(&mut self, appearance: uu_core::client_settings::FloatingMenuAppearance) {
        self.floating.set_appearance(appearance);
    }
}
impl Default for StreamMenu {
    fn default() -> Self {
        Self {
            visible: true,
            open: false,
            anchor: Pos2::ZERO,
            trigger_rect: None,
            quality_detail: None,
            custom_resolution_draft:None,
            floating: FloatingHandle::default(),
            active_tab: MenuTab::Picture,
            more_res_open: false,
            more_fps_open: false,
            enhance_open: false,
        }
    }
}

impl StreamMenu {
    /// A clicked menu may remain painted for its two-second dismissal timer.
    /// Once focus leaves, that visual delay must not stall remote input.
    pub(super) fn owns_input(&self, fullscreen: bool) -> bool {
        if fullscreen {self.floating.owns_input(self.open)} else {self.open}
    }
}

impl super::App {
    pub(super) fn connection_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("connection-top")
            .exact_height(super::window::CONNECTION_BAR_HEIGHT)
            .frame(
                egui::Frame::none()
                    .fill(super::theme::palette(&ctx.style().visuals).base)
                    .inner_margin(egui::Margin::symmetric(10.0, 2.0)),
            )
            .show(ctx, |ui| {
                if self.mouse_captured {ui.disable();}
                ui.horizontal_centered(|ui| {
                    let (brand,drag)=ui.allocate_exact_size(egui::vec2(22.0,26.0),egui::Sense::drag());
                    super::ui::logo(ui.painter(),brand);
                    let drag=drag.on_hover_text(super::build_info::version_tooltip(&self.build_label));
                    if drag.drag_started(){ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);}
                    let title = self.stream_target.as_ref()
                        .map(|target|target.alias.as_str())
                        .unwrap_or(uu_i18n::text("远程桌面"));
                    let roomy=ui.available_width()>740.0;
                    let wide=ui.available_width()>1100.0;
                    let compact_settings=ctx.screen_rect().width()<560.0;
                    let settings_width=if compact_settings {30.0} else {40.0+ui.painter().layout_no_wrap(uu_i18n::text("设置").into(),egui::FontId::proportional(14.0),ui.visuals().text_color()).size().x};
                    let audio=self.supports_remote(uu_core::capabilities::Capability::Audio);
                    let has_chat = self.uses_engine_controls();
                    let extra_btns = usize::from(audio) + usize::from(has_chat);
                    let controls_width=90.0+settings_width+(extra_btns as f32)*30.0
                        + ui.spacing().item_spacing.x*(3.0 + extra_btns as f32);
                    if self.workspace_tabs.is_none() && ui.available_width()>520.0 {ui.add_sized([76.0,24.0],egui::Label::new(RichText::new(title).size(12.0)).truncate());}
                    ui.separator();
                    if self.workspace_tabs.is_some() || self.supports_remote(uu_core::capabilities::Capability::Displays){self.display_tabs(ui,controls_width);}
                    if (self.view_only || (self.uses_engine_controls()&&!self.supports_remote(uu_core::capabilities::Capability::Input))) && roomy {
                        let (text, help) = if self.uses_engine_controls() && !self.view_only && self.native_input_available() {
                            let requested = self.controller.as_ref().and_then(|h|h.native_input.as_ref()).is_some_and(|s|s.requested());
                            if requested {(uu_i18n::text("等待控制权"), uu_i18n::text("主机一次允许一个控制端操作；当前控制端释放后会自动重试。"))}
                            else {(uu_i18n::text("控制已暂停"), uu_i18n::text("点击画面或恢复控制可重新申请，快捷键可在输入设置中调整。"))}
                        } else {(uu_i18n::text("仅观看"), uu_i18n::text("当前未启用远端输入；主机需允许控制并具有可用的输入后端。"))};
                        let resume = !self.view_only && self.native_input_available() && !self.input_capture.requested();
                        let text_width = |text: &str, style: egui::TextStyle| ui.painter().layout_no_wrap(text.into(), style.resolve(ui.style()), ui.visuals().text_color()).size().x;
                        let status_width = text_width(text, egui::TextStyle::Body)
                            + if resume {text_width(uu_i18n::text("恢复控制"), egui::TextStyle::Body) + 2.0*ui.spacing().button_padding.x + ui.spacing().item_spacing.x} else {0.0};
                        if ui.available_width() >= controls_width + status_width + 2.0*ui.spacing().item_spacing.x {
                            ui.label(RichText::new(text).color(super::theme::palette(ui.visuals()).muted)).on_hover_text(help);
                            if resume && ui.add(crate::theme::secondary_button(uu_i18n::text("恢复控制")).small()).on_hover_text(uu_i18n::text("重新请求此串流的键鼠控制")).clicked() {
                                self.input_capture.request();
                                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                                self.platform.focus_window();
                            }
                        }
                    }
                    if wide && ui.available_width()>controls_width+164.0 && !self.view_only && self.controller.is_some() && !self.input_ready() && (!self.uses_engine_controls()||self.displays.switching()) {
                        ui.label(
                            RichText::new(if self.displays.switching(){uu_i18n::text("正在切换显示器…")}else{uu_i18n::text("输入连接中…")})
                                .size(12.0)
                                .color(super::theme::palette(ui.visuals()).muted),
                        )
                        .on_hover_text(uu_i18n::text("视频和输入分别建立连接，输入就绪后可操作"));
                    }
                    if let Some(controller) = self.controller.as_ref().filter(|_|roomy && ui.available_width()>controls_width+94.0 && !self.uses_engine_controls()) {
                        ui.label(
                            RichText::new(format!(
                                "{:.1} Mbps",
                                controller
                                    .stats
                                    .bitrate_kbps
                                    .load(std::sync::atomic::Ordering::Relaxed)
                                    as f32
                                    / 1000.0
                            ))
                            .size(11.0)
                            .color(super::theme::palette(ui.visuals()).success),
                        );
                    }
                    let width = (ui.available_width() - controls_width - ui.spacing().item_spacing.x).max(0.0);
                    let (_, drag) =
                        ui.allocate_exact_size(egui::vec2(width, 28.0), egui::Sense::drag());
                    if drag.drag_started() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon_button(ui, Icon::Close, uu_i18n::text("退出串流")).clicked() {
                            if self.workspace_tabs.is_some() {ctx.send_viewport_cmd(egui::ViewportCommand::Close);}else{self.disconnect();}
                        }
                        if icon_button(ui, Icon::Max, uu_i18n::text("最大化 / 还原窗口")).clicked() {
                            self.toggle_maximized(ctx);
                        }
                        if icon_button(ui, Icon::Min, uu_i18n::text("最小化")).clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }
                        let control = if compact_settings {
                            icon_button(ui, Icon::Settings, uu_i18n::text("设置"))
                        } else {
                            icon_label_button(ui, Icon::Settings, uu_i18n::text("设置"))
                        };
                        self.stream_menu.trigger_rect = Some(control.rect);
                        if control.clicked() {
                            self.displays.menu_open=false;
                            self.stream_menu.open = !self.stream_menu.open;
                            if !self.stream_menu.open {
                                ctx.memory_mut(|m| m.close_popup());
                            }
                            self.stream_menu.anchor = control.rect.left_bottom();
                        }
                        self.audio_button(ui);
                        if has_chat {
                            let unread = self
                                .controller
                                .as_ref()
                                .map(|h| h.stats.chat.unread())
                                .unwrap_or(0);
                            let tip = if unread > 0 {
                                uu_i18n::format!("实时消息（{unread} 条未读）")
                            } else {
                                uu_i18n::text("实时消息（与对方文字沟通）").to_owned()
                            };
                            let btn = icon_button(ui, Icon::Chat, &tip);
                            if unread > 0 {
                                let p = super::theme::palette(ui.visuals());
                                let dot = egui::pos2(btn.rect.right() - 4.0, btn.rect.top() + 4.0);
                                ui.painter().circle_filled(dot, 4.0, p.danger);
                            }
                            if btn.clicked() {
                                self.stream_chat.toggle();
                                if self.stream_chat.open {
                                    self.stream_menu.open = false;
                                    self.displays.menu_open = false;
                                }
                            }
                        }
                    });
                });
            });
    }

    fn display_tabs(&mut self, ui: &mut egui::Ui, controls_width: f32) {
        if let Some(tabs)=&self.workspace_tabs {tabs.show_with_controls(ui,controls_width);return;}
        let screens=self.visible_remote_screens();
        if self.is_fixed_display_view() {
            if let Some(screen)=screens.selected(){ui.label(self.screen_label(screen)).on_hover_text(&screen.display_name);}
            return;
        }
        let reserve=if ui.available_width()>660.0{345.0}else{250.0};
        let width=(ui.available_width()-reserve).clamp(75.0,540.0);
        let mut chosen=None;
        let mut reorder=None;
        ui.allocate_ui_with_layout(egui::vec2(width,super::theme::TOOLBAR_HEIGHT),egui::Layout::left_to_right(egui::Align::Center),|ui| {
            egui::ScrollArea::horizontal().id_salt("remote-display-tabs")
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .max_width((width-super::theme::TOOLBAR_HEIGHT).max(60.0)).auto_shrink([true,true]).show(ui,|ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x=2.0;
                        for screen in &screens.screens {
                            let selected=self.displays.selected==Some(screen.id);
                            let label=self.screen_label(screen);
                            let (rect,response)=ui.allocate_exact_size(egui::vec2(140.0,super::theme::TOOLBAR_HEIGHT),egui::Sense::click_and_drag());
                            let face=super::theme::paint_tab(ui,&response,selected,"");
                            response.dnd_set_drag_payload(super::display_layout::DraggedDisplay(screen.id));
                            if response.dragged(){ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);}
                            let after=ui.input(|i|i.pointer.hover_pos().is_some_and(|p|p.x>rect.center().x));
                            if response.dnd_hover_payload::<super::display_layout::DraggedDisplay>().is_some_and(|s|s.0!=screen.id) {
                                let x=if after{rect.right()}else{rect.left()};
                                ui.painter().line_segment([egui::pos2(x,rect.top()+3.0),egui::pos2(x,rect.bottom()-3.0)],egui::Stroke::new(2.0,super::theme::palette(ui.visuals()).text));
                                if let Some(dropped)=response.dnd_release_payload::<super::display_layout::DraggedDisplay>() {reorder=Some((dropped.0,screen.id,after));}
                            }
                            let ink=super::theme::tab_text_color(ui.visuals(),selected);
                            icon(ui.painter(),Rect::from_center_size(face.left_center()+egui::vec2(16.0,0.0),egui::vec2(15.0,15.0)),Icon::Desktop,ink);
                            ui.painter().with_clip_rect(Rect::from_min_max(face.min+egui::vec2(30.0,0.0),face.max-egui::vec2(8.0,0.0))).text(face.left_center()+egui::vec2(30.0,0.0),egui::Align2::LEFT_CENTER,&label,egui::TextStyle::Button.resolve(ui.style()),ink);
                            if response.on_hover_text(uu_i18n::format!("{}{} · {} × {} · {} Hz\n拖动调整标签顺序；编号为本地标记，重连后保留",label,if screen.primary{uu_i18n::text(" · 主屏")}else{""},screen.width,screen.height,screen.refresh_hz)).clicked(){chosen=Some(screen.id);}
                        }
                        if screens.screens.is_empty(){ui.label(uu_i18n::text("等待显示器…"));}
                    });
                });
            let response=ui.add_enabled(!self.server_managed_media(),super::theme::toolbar_button("+",super::theme::ButtonKind::Ghost)).on_hover_text(uu_i18n::text("选择远端显示器"));
            if response.clicked(){self.displays.menu_open=!self.displays.menu_open;self.stream_menu.open=false;self.context.memory_mut(|m|m.close_popup());self.displays.anchor=response.rect.left_bottom();self.release_all_keys();}
        });
        if let Some((source,target,after))=reorder{self.reorder_display_tab(source,target,after);}
        if let Some(id)=chosen{self.select_remote_screen(id);}
    }

    fn display_picker(&mut self,ctx:&egui::Context,blocked:&mut Vec<Rect>) {
        if !self.displays.menu_open || self.fullscreen{return;}
        let screen=ctx.screen_rect().shrink(4.0);
        let anchor=self.displays.anchor;
        let menu=egui::Area::new("remote-display-picker".into()).order(egui::Order::Foreground)
            .fixed_pos(egui::pos2(anchor.x.min(screen.right()-324.0).max(screen.left()),anchor.y))
            .constrain_to(screen).show(ctx,|ui| {
                popup_frame(ui).show(ui,|ui| {
                    ui.set_width(310.0);ui.spacing_mut().item_spacing=egui::Vec2::ZERO;
                    egui::ScrollArea::vertical().max_height((screen.height()-60.0).max(80.0)).show(ui,|ui|self.display_menu(ui));
                });
            });
        blocked.push(menu.response.rect);
        if ctx.input(|i|i.key_pressed(egui::Key::Escape) || (i.pointer.any_pressed() && i.pointer.hover_pos().is_some_and(|p| !menu.response.rect.contains(p) && p.y>super::window::CONNECTION_BAR_HEIGHT))) {
            self.displays.menu_open=false;
        }
    }

    fn display_menu(&mut self, ui: &mut egui::Ui) {
        let screens=self.visible_remote_screens();
        ui.set_min_width(260.0);
        if self.server_managed_media() {
            ui.label(uu_i18n::text("显示器由被控端服务面板控制"));
            for screen in &screens.screens {
                let selected=self.displays.selected==Some(screen.id);
                let label=if selected {uu_i18n::format!("✓ {}",self.screen_label(screen))}else{self.screen_label(screen)};
                ui.add_enabled(false,egui::Label::new(label));
            }
            if !self.displays.notice.is_empty(){separator(ui);ui.label(&self.displays.notice);}
            return;
        }
        if !screens.screens.iter().any(|s|s.kind==uu_core::screen_control::PORTAL_CHOICE_KIND) {
            if let Some(tabs)=self.workspace_tabs.clone() {
                if let Some(group)=tabs.groups.iter().find(|g|g.contains(tabs.active)) {
                    let mut actions=vec![];
                    crate::stream_tabs_ui::display_sources(&tabs,group,ui,&mut actions,false);
                    if !actions.is_empty() {
                        tabs.actions.borrow_mut().extend(actions);
                        self.displays.menu_open=false;self.stream_menu.open=false;ui.close_menu();
                    }
                    return;
                }
            }
        }
        for screen in &screens.screens {
            let response=menu_row(ui,&self.screen_label(screen),None,
                self.displays.selected==Some(screen.id),false,if screen.primary {uu_i18n::text("主屏")}else{""},false)
                .on_hover_text(format!("{} · {} × {} · {} Hz · {}",screen.display_name,screen.width,screen.height,screen.refresh_hz,screen.kind_label()));
            if response.clicked(){self.select_remote_screen(screen.id);ui.close_menu();}
        }
        if screens.screens.is_empty(){ui.add_enabled(false,egui::Label::new(uu_i18n::text("等待远端显示器列表…")));}
        if !self.displays.notice.is_empty(){separator(ui);ui.label(&self.displays.notice);}
        separator(ui);
    }

    fn confirm_quality(&mut self, ui: &mut egui::Ui) {
        self.persist_preferences();
        self.send_capture_settings();
        self.stream_menu.quality_detail = None;
        ui.memory_mut(|m| m.close_popup());
    }

    fn more_menu(&mut self, ui: &mut egui::Ui) {
        use uu_core::hotkeys::Action;
        let ctx=ui.ctx().clone();
        let bindings=&self.preferences.hotkeys;
        let mut requested=None;
        if menu_toggle(ui,Action::Fullscreen.label(),self.fullscreen,&bindings.label(Action::Fullscreen)).clicked() {
            requested=Some(Action::Fullscreen);
        }
        if menu_toggle(ui,Action::ToggleNested.label(),self.nested_passthrough,&bindings.label(Action::ToggleNested)).clicked() {
            requested=Some(Action::ToggleNested);
        }
        if let Some(tabs)=&self.workspace_tabs {
            for action in [Action::NextDisplay,Action::NextComputer] {
                if tabs.navigation_target(action).is_some()
                    && menu_row(ui,action.label(),None,false,false,&bindings.label(action),false).clicked() {
                    requested=Some(action);
                }
            }
        }
        separator(ui);
        let hud_changed=hud_toggle(ui,&mut self.hud,bindings);
        if menu_toggle(ui,uu_i18n::text("隐藏悬浮入口"),!self.stream_menu.visible,&bindings.label(Action::Menu)).clicked() {
            requested=Some(Action::Menu);
        }
        if hud_changed {self.persist_preferences();}
        if let Some(action)=requested {
            self.local_shortcut(action,&ctx);
            if matches!(action,Action::NextDisplay|Action::NextComputer) {
                self.stream_menu.open=false;
                ctx.memory_mut(|m|m.close_popup());
            }
        }
    }

    fn remote_hdr_menu(&mut self, ui: &mut egui::Ui) {
        let Some(handle) = self.controller.as_ref() else { return; };
        let ready = self.displays.ready() && !self.controller.closing();
        let hdr = &handle.stats.remote_hdr;
        if ready { hdr.refresh(); }
        let state = hdr.snapshot();
        let writable = state.color.is_some_and(|color| color.supported && color.writable);
        let enabled = state.color.is_some_and(|color| color.enabled);
        let hint = if !state.available {
            uu_i18n::text("当前连接未提供远端 HDR 控制")
        } else if let Some(error) = state.query_error.as_deref() {
            error
        } else if state.color.is_some_and(|color| !color.supported) {
            uu_i18n::text("Windows 未报告当前显示器支持 HDR")
        } else if state.color.is_some_and(|color| !color.writable) {
            uu_i18n::text("当前会话无权更改远端 HDR")
        } else {
            uu_i18n::text("更改远端当前显示器的 Windows HDR 设置，可能短暂重新准备画面")
        };
        let shortcut = self.preferences.hotkeys.label(uu_core::hotkeys::Action::RemoteHdr);
        if ui.add_enabled_ui(ready && writable && !state.busy, |ui| {
            menu_toggle(ui, uu_i18n::text("远端 Windows HDR"), enabled, &shortcut)
        }).inner.on_disabled_hover_text(hint).on_hover_text(hint).clicked() {
            self.change_remote_hdr(Some(!enabled));
        }
    }

    fn picture_menu(&mut self, ui: &mut egui::Ui) {
        let managed=self.server_managed_media();
        if self.uses_engine_controls() {
            let color=self.stream_color(ui.ctx());
            ui.add_enabled_ui(super::native_ui::HAS_HDR_OUTPUT && !managed,|ui|{
                if menu_toggle(ui,uu_i18n::text("优先 HDR"),self.preferences.hdr,color.label())
                    .on_hover_text(format!("{}\n{}",color.description(),uu_i18n::text("需要两端显示输出、采集和编解码支持；连接时协商，无法使用时回退SDR。"))).clicked() {
                    self.preferences.hdr=!self.preferences.hdr;self.persist_preferences();self.send_capture_settings();
                }
            });
            self.remote_hdr_menu(ui);
            let enhance_hint = if self.preferences.video_enhance.any_enabled() {
                uu_i18n::text("已开启")
            } else {
                uu_i18n::text("关闭")
            };
            let enhance_row = menu_row(
                ui,
                uu_i18n::text("AI 画面增强"),
                None,
                self.preferences.video_enhance.any_enabled(),
                true,
                enhance_hint,
                self.stream_menu
                    .quality_detail
                    .is_some_and(|(kind, _)| kind == QualityDetail::Enhance),
            );
            if enhance_row.hovered() || enhance_row.clicked() {
                self.stream_menu.quality_detail = Some((QualityDetail::Enhance, enhance_row.rect));
            }
            separator(ui);
        }
        if managed {ui.label(uu_i18n::text("画质由被控端服务面板控制"));}
        else {
        if self.stream_menu.quality_detail.is_some_and(|(kind,_)|!matches!(kind,QualityDetail::Resolution|QualityDetail::FrameRate|QualityDetail::CustomFrameRate|QualityDetail::Enhance)) {self.stream_menu.quality_detail=None;}
        let resolution = self.preferences.resolved_bounds(self.local_display())
            .map(|[width, height]| format!("{width} × {height}"))
            .unwrap_or_else(|| uu_i18n::text("远端").to_owned());
        let response=menu_row(ui,uu_i18n::text("分辨率"),Some(Icon::Desktop),false,true,&resolution,false);
        if response.hovered()||response.clicked(){self.stream_menu.quality_detail=Some((QualityDetail::Resolution,response.rect));}
        separator(ui);
        menu_heading(ui, uu_i18n::text("目标帧率"), "");
        let response=menu_row(ui,uu_i18n::text("保持远端帧率"),None,self.preferences.follow_remote_fps&&!self.preferences.follow_local_fps,false,"",false);
        if response.hovered(){self.stream_menu.quality_detail=None;}
        if response.clicked(){self.preferences.follow_remote_fps=true;self.preferences.follow_local_fps=false;self.confirm_quality(ui);}
        let response=menu_row(ui,uu_i18n::text("保持本地帧率"),None,self.preferences.follow_local_fps,false,"",false);
        if response.hovered(){self.stream_menu.quality_detail=None;}
        if response.clicked(){self.preferences.follow_remote_fps=false;self.preferences.follow_local_fps=true;self.confirm_quality(ui);}
        let max_fps=self.client_support.max_fps;
        let manual=!self.preferences.follow_remote_fps&&!self.preferences.follow_local_fps;
        for fps in uu_core::client_settings::COMMON_FRAME_RATES.into_iter().filter(move|fps|*fps<=max_fps) {
            let response=menu_row(ui,&uu_i18n::format!("{fps} 帧"),None,manual&&self.preferences.fps==fps,false,"",false);
            if response.hovered(){self.stream_menu.quality_detail=None;}
            if response.clicked(){self.select_frame_rate(fps);self.confirm_quality(ui);}
        }
        let custom=manual&&!uu_core::client_settings::COMMON_FRAME_RATES.contains(&self.preferences.fps)&&!uu_core::client_settings::OTHER_FRAME_RATES.contains(&self.preferences.fps);
        let response=menu_row(ui,uu_i18n::text("自定义帧数"),None,custom,true,"",false);
        if response.hovered()||response.clicked(){
            if !self.stream_menu.quality_detail.is_some_and(|(kind,_)|kind==QualityDetail::CustomFrameRate){self.fps_draft=self.preferences.fps;}
            self.stream_menu.quality_detail=Some((QualityDetail::CustomFrameRate,response.rect));
        }
        let response=menu_row(ui,uu_i18n::text("其它帧数"),None,manual&&uu_core::client_settings::OTHER_FRAME_RATES.contains(&self.preferences.fps),true,"",false);
        if response.hovered()||response.clicked(){self.stream_menu.quality_detail=Some((QualityDetail::FrameRate,response.rect));}
        separator(ui);
        }
        let response=menu_toggle(ui,uu_i18n::text("垂直同步"),self.preferences.vsync,&self.preferences.hotkeys.label(super::shortcuts::Action::Vsync));
        if response.hovered(){self.stream_menu.quality_detail=None;}
        if response.clicked(){
            self.set_presentation_vsync(ui.ctx(),!self.preferences.vsync);
            self.persist_preferences();ui.close_menu();
        }
    }

    fn encoding_menu(&mut self, ui: &mut egui::Ui) {
        if self.server_managed_media() {ui.label(uu_i18n::text("画质由被控端服务面板控制"));return;}
        if self.stream_menu.quality_detail.is_some_and(|(kind,_)|!matches!(kind,QualityDetail::Bitrate|QualityDetail::RateMode)) {self.stream_menu.quality_detail=None;}
        let options: &[(super::settings::CodecPreference,&str)]=if self.uses_engine_controls() {
            &[(super::settings::CodecPreference::Auto,uu_i18n::text("自动协商")),(super::settings::CodecPreference::H264,"H.264"),
              (super::settings::CodecPreference::Hevc,"H.265 / HEVC"),(super::settings::CodecPreference::Av1,"AV1"),(super::settings::CodecPreference::Pyrowave,uu_i18n::text("PyroWave（实验性 / SDR）"))]
        }else{
            &[(super::settings::CodecPreference::H264,"H.264"),(super::settings::CodecPreference::Hevc,uu_i18n::text("H.265 / HEVC（优先）"))]
        };
        let actual=self.controller.as_ref().map(|h|h.stats.codec.lock().unwrap().trim_start_matches("video/").to_owned()).filter(|v|!v.is_empty());
        if let Some(fallback)=self.controller.as_ref().and_then(|h|*h.stats.native_encoder_fallback.lock().unwrap()) {
            ui.label(super::native_ui::fallback_message(fallback));separator(ui);
        }
        for (codec,label) in options {
            use uu_core::native::VideoCodec as V;
            let wire=match codec {super::settings::CodecPreference::Auto=>None,super::settings::CodecPreference::H264=>Some(V::H264),super::settings::CodecPreference::Hevc=>Some(V::Hevc),super::settings::CodecPreference::Av1=>Some(V::Av1),super::settings::CodecPreference::Pyrowave=>Some(V::Pyrowave)};
            if wire.is_some_and(|value|!self.client_support.codecs.contains(&value)){continue;}
            let selected=self.preferences.codec==*codec || (!self.uses_engine_controls()&&*codec==super::settings::CodecPreference::Hevc
                &&self.preferences.codec==super::settings::CodecPreference::Auto&&self.preferences.hevc_preferred());
            let hint=if *codec==super::settings::CodecPreference::Auto {actual.as_deref().unwrap_or("—")}else{""};
            let response=menu_row(ui,label,None,selected,false,hint,false);
            if response.hovered(){self.stream_menu.quality_detail=None;}
            if response.clicked(){self.preferences.codec=*codec;self.preferences.prefer_hevc=*codec==super::settings::CodecPreference::Hevc;
                if *codec==super::settings::CodecPreference::Pyrowave{self.preferences.rate_control=Some(uu_core::native_quality::RateMode::Cbr);}
                self.confirm_quality(ui);}
        }
        separator(ui);
        if self.controller.as_ref().is_some_and(|h|h.stats.native_rate_response.lock().unwrap().is_some()) {
            let value=match self.preferences.rate_control {None=>uu_i18n::text("跟随主机"),Some(uu_core::native_quality::RateMode::Cbr)=>"CBR",Some(uu_core::native_quality::RateMode::Vbr)=>"VBR"};
            let response=menu_row(ui,uu_i18n::text("编码模式"),None,false,true,value,self.stream_menu.quality_detail.is_some_and(|(v,_)|v==QualityDetail::RateMode));
            if response.hovered()||response.clicked(){self.stream_menu.quality_detail=Some((QualityDetail::RateMode,response.rect));}
            response.on_hover_text(uu_i18n::text("连接偏好：跟随主机、固定码率CBR或可变码率VBR。主机应用后可在HUD查看实际模式。"));
            separator(ui);
        }
        menu_heading(ui,uu_i18n::text("码率"),"");
        let native=!self.client_support.host_managed_bitrate;
        let actual=self.controller.as_ref().map(|h|{let(w,h)=h.stats.res();[w,h]});
        let codec=self.controller.as_ref().map(|h|h.stats.codec.lock().unwrap().clone());
        let mut effective=self.preferences.client.clone();effective.fps=self.native_quality_request().fps;
        let recommended=super::settings::recommended_bitrate(&effective,actual.or_else(||self.preferences.resolved_bounds(self.local_display())),codec.as_deref());
        let order:&[usize]=if native{&[6,5,1,2,3,4]}else{&[0,1,2,3,4]};
        let selected=super::settings::displayed_bitrate_preset(self.bitrate_idx,native);
        for &index in order {
            let label=super::BITRATE_PRESETS[index];
            let label=uu_i18n::text(label);
            let title=if index==6{uu_i18n::text("按总预算自动分配")}else if index==0{uu_i18n::text("原画 · 服务端策略")}else{label};
            let hint=if index==5 {recommended.map_or_else(||uu_i18n::text("自动计算").into(),|kbps|format!("{:.1} Mbps",kbps as f64/1000.))}else if index==4{format!("{} Mbps",self.custom_mbps)}else{String::new()};
            let custom=index==4;
            let response=menu_row(ui,title,None,selected==index,custom,&hint,false);
            if custom&&(response.hovered()||response.clicked()){self.stream_menu.quality_detail=Some((QualityDetail::Bitrate,response.rect));}
            else if response.hovered(){self.stream_menu.quality_detail=None;}
            if !custom&&response.clicked(){self.bitrate_idx=index;self.confirm_quality(ui);}
            response.on_hover_text(match index {
                6=>uu_i18n::text("按当前所有活动屏幕的分辨率和帧率比例分配配置中的预期总带宽；手动码率先扣除。"),
                5=>uu_i18n::text("按当前实际分辨率、帧率和编码计算LAN Quality推荐值，随参数改变。PyroWave需要较高带宽。"),
                0=>uu_i18n::text("跟随主机的画质策略；具体码率由主机决定。可选择推荐码率或自定义目标。"),
                4=>uu_i18n::text("输入自己的目标码率，单位Mbps。设置保存在当前串流偏好中。"),
                _=>uu_i18n::text("固定目标码率；画面复杂度和编码实现会使实际接收码率有所差异。"),
            });
        }
    }

    fn audio_menu(&mut self,ui:&mut egui::Ui){
        use std::sync::atomic::Ordering::Relaxed;
        let audio=self.audio_stats().map(|stats|stats.audio.clone());
        let playback=self.audio_playback();
        let (mut muted,mut volume)=(playback.muted,playback.volume);
        let mut changed=false;
        if menu_toggle(ui,uu_i18n::text("启用声音"),!muted,"").on_hover_text(uu_i18n::text("仅控制本串流窗口的声音播放。")).clicked(){muted=!muted;changed=true;}
        ui.add_space(6.);
        changed|=super::audio_controls::volume_slider(ui,&mut volume);
        if let Some(audio)=&audio {
            let status=audio.status.lock().unwrap().clone();
            if !status.is_empty() {
                ui.add_space(6.);
                ui.horizontal(|ui| {
                    ui.add_space(9.);
                    ui.add(egui::Label::new(RichText::new(status).small().weak()).wrap());
                });
            }
            ui.response().on_hover_text(uu_i18n::format!("播放排队 {} ms · 接收 {} 包",audio.queue_ms.load(Relaxed),audio.packets.load(Relaxed)));
        }
        if changed {
            self.set_audio_playback(muted,volume);
        }
    }
    fn enhance_menu(&mut self, ui: &mut egui::Ui) {
        use uu_core::video_enhance::{
            AutoHdrMethod, EnhancePlacement, FrameGenQuality, SuperResolutionMethod, VENDOR_NVIDIA,
        };
        let client_st = self
            .textures
            .get(&self.selected_track)
            .map(|t| t.enhance_status())
            .unwrap_or_default();
        let host_ans = self
            .controller
            .as_ref()
            .and_then(|h| *h.stats.native_enhance_response.lock().unwrap());
        let mut active_parts: Vec<String> = Vec::new();
        if let Some(sr) = client_st.sr_label() {
            active_parts.push(format!("{}: {sr}", uu_i18n::text("控制端")));
        }
        if let Some(hdr) = client_st.auto_hdr_label() {
            active_parts.push(format!("{}: {hdr}", uu_i18n::text("控制端")));
        }
        if let Some(fg) = client_st.fg_label() {
            active_parts.push(format!("{}: {fg}", uu_i18n::text("控制端")));
        }
        if let Some(ans) = host_ans {
            if ans.host_sr_active {
                active_parts.push(format!("{}: SR", uu_i18n::text("被控端")));
            }
            if ans.host_auto_hdr_active {
                let name = if ans.host_vendor_id == VENDOR_NVIDIA {
                    "RTX Video HDR"
                } else {
                    "Auto HDR (ITM)"
                };
                active_parts.push(format!("{}: {name}", uu_i18n::text("被控端")));
            }
            if ans.host_frame_gen_active {
                active_parts.push(format!("{}: 2× Optical Flow", uu_i18n::text("被控端")));
            }
        }
        let status_text = if active_parts.is_empty() {
            uu_i18n::text("未启用").to_owned()
        } else {
            active_parts.join(" · ")
        };
        menu_heading(ui, uu_i18n::text("AI 画面增强"), &status_text);

        let mut changed = false;
        let enhance = &mut self.preferences.video_enhance;

        // 1) Super Resolution quick toggle + method + sharpness
        let sr_on = enhance.super_resolution.placement.is_enabled();
        if menu_toggle(
            ui,
            uu_i18n::text("实时超分辨率"),
            sr_on,
            enhance.super_resolution.placement.label(),
        )
        .clicked()
        {
            enhance.super_resolution.placement = if sr_on {
                EnhancePlacement::Off
            } else {
                EnhancePlacement::Auto
            };
            changed = true;
        }
        if enhance.super_resolution.placement.is_enabled() {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.add_space(8.0);
                for place in [
                    EnhancePlacement::Auto,
                    EnhancePlacement::Client,
                    EnhancePlacement::Host,
                ] {
                    if crate::theme::radio_value(
                        ui,
                        &mut enhance.super_resolution.placement,
                        place,
                        place.label(),
                    )
                    .changed()
                    {
                        changed = true;
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.add_space(8.0);
                for method in [
                    SuperResolutionMethod::Auto,
                    SuperResolutionMethod::NeuralArtCnn,
                    SuperResolutionMethod::OnnxModel,
                    SuperResolutionMethod::Fsr1,
                    SuperResolutionMethod::Cas,
                ] {
                    if crate::theme::radio_value(
                        ui,
                        &mut enhance.super_resolution.method,
                        method,
                        match method {
                            SuperResolutionMethod::Auto => uu_i18n::text("自动"),
                            SuperResolutionMethod::NeuralArtCnn => "ArtCNN",
                            SuperResolutionMethod::OnnxModel => "ONNX AI",
                            SuperResolutionMethod::Fsr1 => "FSR 1.0",
                            SuperResolutionMethod::Cas => "CAS",
                            _ => method.label(),
                        },
                    )
                    .changed()
                    {
                        changed = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.label(uu_i18n::text("锐化"));
                if crate::theme::slider(
                    ui,
                    egui::Slider::new(&mut enhance.super_resolution.sharpness, 0.0..=1.0)
                        .step_by(0.05)
                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                )
                .changed()
                {
                    changed = true;
                }
            });
        }

        separator(ui);

        // 2) Auto HDR quick toggle + placement + peak nits
        let hdr_on = enhance.auto_hdr.placement.is_enabled();
        if menu_toggle(
            ui,
            uu_i18n::text("自动 HDR"),
            hdr_on,
            enhance.auto_hdr.placement.label(),
        )
        .clicked()
        {
            enhance.auto_hdr.placement = if hdr_on {
                EnhancePlacement::Off
            } else {
                EnhancePlacement::Auto
            };
            changed = true;
        }
        if enhance.auto_hdr.placement.is_enabled() {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.add_space(8.0);
                for place in [
                    EnhancePlacement::Auto,
                    EnhancePlacement::Client,
                    EnhancePlacement::Host,
                ] {
                    if crate::theme::radio_value(
                        ui,
                        &mut enhance.auto_hdr.placement,
                        place,
                        place.label(),
                    )
                    .changed()
                    {
                        changed = true;
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.add_space(8.0);
                for method in AutoHdrMethod::ALL {
                    if crate::theme::radio_value(
                        ui,
                        &mut enhance.auto_hdr.method,
                        method,
                        match method {
                            AutoHdrMethod::Auto => uu_i18n::text("自动"),
                            AutoHdrMethod::NvidiaTrueHdr => "RTX HDR",
                            AutoHdrMethod::InverseToneMap => uu_i18n::text("通用 ITM"),
                        },
                    )
                    .changed()
                    {
                        changed = true;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.label(uu_i18n::text("峰值"));
                if crate::theme::slider(
                    ui,
                    egui::Slider::new(&mut enhance.auto_hdr.peak_nits, 250..=2000)
                        .step_by(50.0)
                        .suffix(" nits"),
                )
                .changed()
                {
                    changed = true;
                }
            });
        }

        separator(ui);

        // 3) Frame Generation quick toggle + placement + quality
        let fg_on = enhance.frame_gen.placement.is_enabled();
        if menu_toggle(
            ui,
            uu_i18n::text("实时光流补帧"),
            fg_on,
            enhance.frame_gen.placement.label(),
        )
        .clicked()
        {
            enhance.frame_gen.placement = if fg_on {
                EnhancePlacement::Off
            } else {
                EnhancePlacement::Auto
            };
            changed = true;
        }
        if enhance.frame_gen.placement.is_enabled() {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.add_space(8.0);
                for place in [
                    EnhancePlacement::Auto,
                    EnhancePlacement::Client,
                    EnhancePlacement::Host,
                ] {
                    if crate::theme::radio_value(
                        ui,
                        &mut enhance.frame_gen.placement,
                        place,
                        place.label(),
                    )
                    .changed()
                    {
                        changed = true;
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.add_space(8.0);
                for quality in FrameGenQuality::ALL {
                    if crate::theme::radio_value(
                        ui,
                        &mut enhance.frame_gen.quality,
                        quality,
                        quality.label(),
                    )
                    .changed()
                    {
                        changed = true;
                    }
                }
            });
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.add(
                egui::Label::new(
                    RichText::new(uu_i18n::text("控制端设置即时生效；切换被控端模式需重连生效。"))
                        .small()
                        .weak(),
                )
                .wrap(),
            );
        });

        if changed {
            self.persist_preferences();
        }
    }

    fn rate_mode_choices(&mut self,ui:&mut egui::Ui) {
        use uu_core::native_quality::RateMode;
        let response=self.controller.as_ref().and_then(|h|*h.stats.native_rate_response.lock().unwrap());
        menu_heading(ui,uu_i18n::text("编码模式"),response.map_or(uu_i18n::text("连接后协商"),|r|r.applied.label()));
        for (mode,label,tip) in [(None,uu_i18n::text("跟随主机"),uu_i18n::text("使用主机启动时保存的默认码率模式。")),(Some(RateMode::Cbr),uu_i18n::text("CBR · 固定码率"),uu_i18n::text("使用固定目标码率控制，适合带宽稳定、重视延迟的串流。PyroWave仅支持CBR。")),(Some(RateMode::Vbr),uu_i18n::text("VBR · 可变码率"),uu_i18n::text("按画面复杂度使用可变码率；具体行为取决于主机编码器。"))]{
            let supported=self.preferences.codec!=super::settings::CodecPreference::Pyrowave || mode==Some(RateMode::Cbr) || (mode.is_none()&&response.is_some_and(|r|r.default==RateMode::Cbr));
            ui.add_enabled_ui(supported,|ui|{if menu_row(ui,label,None,self.preferences.rate_control==mode,false,"",false).on_hover_text(tip).clicked(){self.preferences.rate_control=mode;self.confirm_quality(ui);}}).response.on_disabled_hover_text(uu_i18n::text("PyroWave仅支持固定码率CBR。"));
        }
    }

    fn quality_detail(&mut self, ctx: &egui::Context, blocked: &mut Vec<Rect>) {
        if self.server_managed_media(){self.stream_menu.quality_detail=None;return;}
        let Some((kind, row)) = self.stream_menu.quality_detail else {
            return;
        };
        let screen = ctx.screen_rect().shrink(4.0);
        let mut position = child_position(row, screen, MENU_WIDTH);
        if ctx.memory(|m| m.area_rect(egui::Id::new("stream-control-menu")))
            .is_some_and(|root| root.center().x > row.center().x)
            && row.left() - screen.left() >= MENU_WIDTH+13.
        {
            position.x = row.left() - MENU_WIDTH-13.;
        }
        // Each panel owns its measured geometry; a short custom editor must
        // not constrain a later, scrollable list to the editor's old height.
        let response = egui::Area::new(egui::Id::new(("quality-detail",kind)))
            .default_height(screen.height() * 0.65)
            .order(egui::Order::Foreground)
            .fixed_pos(position)
            .constrain_to(screen)
            .show(ctx, |ui| {
                popup_frame(ui).show(ui, |ui| {
                    ui.set_width(MENU_WIDTH);
                    ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                    egui::ScrollArea::vertical().id_salt(("quality-detail-scroll",kind))
                        .max_height((screen.height()-24.).max(64.)).show(ui,|ui| {
                    ui.with_layout(egui::Layout::top_down_justified(egui::Align::Min), |ui| {
                        match kind {
                            QualityDetail::Enhance => self.enhance_menu(ui),
                            QualityDetail::RateMode => self.rate_mode_choices(ui),
                            QualityDetail::Bitrate => {
                                ui.add_space(5.0);
                                ui.horizontal(|ui| {
                                    ui.label(uu_i18n::text("码率"));
                                    crate::theme::number_input(ui,
                                        egui::DragValue::new(&mut self.custom_mbps)
                                            .range(1..=1000)
                                            .suffix(" Mbps"),
                                    );
                                });
                                ui.add_space(5.0);
                                separator(ui);
                                if menu_row(ui, uu_i18n::text("确认"), None, false, false, "", false).clicked() {
                                    self.bitrate_idx = 4;
                                    self.confirm_quality(ui);
                                }
                            }
                            QualityDetail::FrameRate => {
                                let max_fps=self.client_support.max_fps;
                                for fps in uu_core::client_settings::OTHER_FRAME_RATES.into_iter().filter(move|fps|*fps<=max_fps) {
                                    if menu_row(ui,&uu_i18n::format!("{fps} 帧"),None,!self.preferences.follow_remote_fps&&!self.preferences.follow_local_fps&&self.preferences.fps==fps,false,"",false).clicked() {
                                        self.select_frame_rate(fps);self.confirm_quality(ui);
                                    }
                                }
                            }
                            QualityDetail::CustomFrameRate => {
                                ui.label(uu_i18n::text("自定义帧数"));
                                ui.add_space(5.0);
                                ui.horizontal(|ui| {
                                    ui.label(uu_i18n::text("帧率"));
                                    crate::theme::number_input(ui,
                                        egui::DragValue::new(&mut self.fps_draft)
                                            .range(5..=self.client_support.max_fps.clamp(5,240))
                                            .suffix(" FPS"),
                                    );
                                });
                                ui.add_space(5.0);
                                separator(ui);
                                if menu_row(ui, uu_i18n::text("确认"), None, false, false, "", false).clicked() {
                                    self.select_frame_rate(self.fps_draft);
                                    self.confirm_quality(ui);
                                }
                            }
                            QualityDetail::Resolution => {
                                for (index, label) in [
                                    (0,uu_i18n::text("保持远端桌面分辨率")),
                                    (uu_core::client_settings::LOCAL_RESOLUTION,uu_i18n::text("保持本地分辨率")),
                                    (1,uu_i18n::text("输出 1920 × 1080")),
                                    (2,uu_i18n::text("输出 2560 × 1440")),
                                    (3,uu_i18n::text("输出 3840 × 2160")),
                                ]
                                {
                                    if menu_row(
                                        ui,
                                        label,
                                        None,
                                        self.resolution_idx == index,
                                        false,
                                        "",
                                        false,
                                    )
                                    .clicked()
                                    {
                                        self.resolution_idx = index;
                                        self.stream_menu.custom_resolution_draft=None;
                                        self.confirm_quality(ui);
                                    }
                                }
                                let custom=uu_core::client_settings::CUSTOM_RESOLUTION;
                                let preset=uu_core::client_settings::RESOLUTION_PRESETS.iter().find(|(size,_)|*size==self.preferences.custom_resolution);
                                let preset_selected=self.resolution_idx==custom&&preset.is_some();
                                nested_submenu(ui,blocked,uu_i18n::text("其它分辨率"),if preset_selected {"✓"}else{""},|ui| {
                                    for &(size,label) in uu_core::client_settings::RESOLUTION_PRESETS {
                                        if menu_row(ui,label,None,self.resolution_idx==custom&&self.preferences.custom_resolution==size,false,"",false).clicked() {
                                            self.preferences.custom_resolution=size;self.resolution_idx=custom;
                                            self.stream_menu.custom_resolution_draft=None;self.confirm_quality(ui);
                                        }
                                    }
                                });
                                nested_submenu(ui,blocked,uu_i18n::text("自定义分辨率"),if self.resolution_idx==custom&&!preset_selected {"✓"}else{""},|ui| {
                                    let draft=self.stream_menu.custom_resolution_draft.get_or_insert(self.preferences.custom_resolution);
                                    ui.horizontal(|ui| {
                                        crate::theme::number_input(ui,egui::DragValue::new(&mut draft[0]).range(2..=8192).speed(2.).max_decimals(0));
                                        ui.label("×");
                                        crate::theme::number_input(ui,egui::DragValue::new(&mut draft[1]).range(2..=8192).speed(2.).max_decimals(0));
                                    });
                                    let valid=draft.iter().all(|n|(2..=8192).contains(n)&&n%2==0);
                                    if ui.add_enabled_ui(valid,|ui|menu_row(ui,uu_i18n::text("确认"),None,false,false,"",false)).inner.clicked() {
                                        self.preferences.custom_resolution=*self.stream_menu.custom_resolution_draft.as_ref().unwrap();
                                        self.resolution_idx=custom;self.confirm_quality(ui);
                                    }
                                    if !valid {ui.weak(uu_i18n::text("自定义分辨率的宽高须为 2–8192 之间的偶数"));}
                                });
                                separator(ui);
                                ui.response().on_hover_text(uu_i18n::text("输出尺寸保持宽高比；更改会重新准备媒体，不改变远端桌面显示模式。"));
                            }

                        }
                    });
                    });
                });
            });
        if let Some(bridge)=hover_bridge(row,response.response.rect) {blocked.push(bridge);}
        blocked.push(response.response.rect);
    }

    fn select_frame_rate(&mut self,fps:u32) {
        let fps=fps.clamp(5,self.client_support.max_fps.clamp(5,240));
        self.preferences.follow_remote_fps=false;self.preferences.follow_local_fps=false;
        self.preferences.fps=fps;self.target_fps=fps;self.fps_draft=fps;
    }

    fn cc_card(ui: &mut egui::Ui, body: impl FnOnce(&mut egui::Ui)) {
        let p = super::theme::palette(ui.visuals());
        egui::Frame::none()
            .fill(p.card)
            .rounding(10.0)
            .stroke(Stroke::new(1.0, p.border))
            .inner_margin(egui::Margin::symmetric(10.0, 9.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                body(ui);
            });
    }

    fn cc_section_header(ui: &mut egui::Ui, title: &str, badge: Option<&str>) {
        let p = super::theme::palette(ui.visuals());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(title)
                    .font(super::theme::bold_font(ui, 12.0))
                    .color(p.muted),
            );
            if let Some(b) = badge.filter(|s| !s.is_empty()) {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::Frame::none()
                        .fill(p.tint)
                        .rounding(99.0)
                        .inner_margin(egui::Margin::symmetric(7.0, 1.5))
                        .show(ui, |ui| {
                            ui.label(RichText::new(b).size(10.5).color(p.accent));
                        });
                });
            }
        });
        ui.add_space(5.0);
    }

    fn cc_chip(ui: &mut egui::Ui, label: &str, selected: bool, enabled: bool) -> egui::Response {
        let p = super::theme::palette(ui.visuals());
        let (fill, fg, stroke) = if selected {
            (p.primary, p.primary_text, Stroke::new(1.0, p.primary))
        } else {
            (p.base, p.text, Stroke::new(1.0, p.border))
        };
        ui.add_enabled(
            enabled,
            egui::Button::new(RichText::new(label).size(11.5).color(fg))
                .fill(fill)
                .stroke(stroke)
                .rounding(7.0)
                .min_size(egui::vec2(0.0, 26.0)),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
    }

    fn cc_quick_tile(
        ui: &mut egui::Ui,
        kind: Icon,
        label: &str,
        active: bool,
        enabled: bool,
        badge: Option<&str>,
        tip: &str,
    ) -> bool {
        let p = super::theme::palette(ui.visuals());
        ui.add_enabled_ui(enabled, |ui| {
            let w = ui.available_width().max(48.0);
            let (rect, response) = ui.allocate_exact_size(egui::vec2(w, 48.0), egui::Sense::click());
            let fill = if active {
                p.primary.linear_multiply(0.16)
            } else if response.is_pointer_button_down_on() {
                p.pressed
            } else if response.hovered() {
                p.hover
            } else {
                p.card
            };
            let border = if active {
                p.accent
            } else if response.hovered() {
                p.accent.linear_multiply(0.55)
            } else {
                p.border
            };
            let fg = if !enabled {
                p.muted
            } else if active {
                p.accent
            } else {
                p.text
            };
            ui.painter()
                .rect(rect.shrink(0.5), 10.0, fill, Stroke::new(1.0, border));
            let icon_rect = Rect::from_center_size(
                egui::pos2(rect.center().x, rect.top() + 17.5),
                egui::vec2(17.0, 17.0),
            );
            icon(ui.painter(), icon_rect, kind, fg);
            ui.painter().text(
                egui::pos2(rect.center().x, rect.bottom() - 12.0),
                egui::Align2::CENTER_CENTER,
                label,
                egui::FontId::proportional(11.0),
                fg,
            );
            if let Some(b) = badge {
                let galley = ui.painter().layout_no_wrap(
                    b.to_owned(),
                    egui::FontId::proportional(9.5),
                    Color32::WHITE,
                );
                let bw = (galley.size().x + 8.0).max(16.0);
                let pill = Rect::from_min_size(
                    egui::pos2(rect.right() - bw - 4.0, rect.top() + 4.0),
                    egui::vec2(bw, 14.0),
                );
                ui.painter().rect_filled(pill, 7.0, p.danger);
                ui.painter().galley(
                    pill.center() - galley.size() * 0.5,
                    galley,
                    Color32::WHITE,
                );
            }
            response
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tip)
                .clicked()
        })
        .inner
    }

    fn cc_header_and_quick_actions(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = super::theme::palette(ui.visuals());
        let title = self
            .stream_target
            .as_ref()
            .map(|t| t.alias.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Eclipse")
            .to_owned();

        // Live telemetry chips
        let (connected, res_chip, fps_chip, codec_chip, rtt_chip) =
            if let Some(h) = self.controller.as_ref() {
                let (w, height) = h.stats.res();
                let fps = self
                    .fps
                    .get(&self.selected_track)
                    .copied()
                    .unwrap_or(0.0)
                    .round() as u32;
                let codec = h
                    .stats
                    .codec
                    .lock()
                    .unwrap()
                    .trim_start_matches("video/")
                    .to_ascii_uppercase();
                let rtt = h.stats.rtt_ms.load(std::sync::atomic::Ordering::Relaxed);
                let open = h.stats.control_open.load(std::sync::atomic::Ordering::Acquire) != 0;
                (
                    open,
                    (w > 0 && height > 0).then(|| format!("{w}×{height}")),
                    (fps > 0).then(|| format!("{fps} FPS")),
                    (!codec.is_empty()).then_some(codec),
                    (rtt > 0).then(|| format!("{rtt}ms")),
                )
            } else {
                (false, None, None, None, None)
            };

        // Top Title + Status Strip
        ui.horizontal(|ui| {
            let (dot, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
            ui.painter().circle_filled(
                dot.center(),
                4.0,
                if connected { p.success } else { p.warning },
            );
            ui.add(
                egui::Label::new(
                    RichText::new(title)
                        .font(super::theme::bold_font(ui, 14.0))
                        .color(p.text),
                )
                .truncate(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icon_button(ui, Icon::Close, uu_i18n::text("收起控制中心")).clicked() {
                    self.stream_menu.open = false;
                }
                for chip in [rtt_chip, codec_chip, fps_chip, res_chip].into_iter().flatten() {
                    egui::Frame::none()
                        .fill(p.tint)
                        .rounding(6.0)
                        .inner_margin(egui::Margin::symmetric(5.5, 1.5))
                        .show(ui, |ui| {
                            ui.label(RichText::new(chip).size(10.0).color(p.muted));
                        });
                }
            });
        });

        ui.add_space(8.0);

        // 2x3 Tactile Quick Action Grid
        let has_frame = self
            .textures
            .get(&self.selected_track)
            .is_some_and(|t| !t.size().contains(&0));
        let ft = self.controller.as_ref().map(|h| h.stats.file_transfer.clone());
        let ft_ready = ft.as_ref().is_some_and(|c| c.available());
        let unread = self
            .controller
            .as_ref()
            .map(|h| h.stats.chat.unread())
            .unwrap_or(0);
        let unread_badge = if unread > 99 {
            Some("99+".to_owned())
        } else if unread > 0 {
            Some(unread.to_string())
        } else {
            None
        };

        ui.columns(3, |cols| {
            if Self::cc_quick_tile(
                &mut cols[0],
                Icon::Chat,
                uu_i18n::text("消息"),
                self.stream_chat.open,
                self.uses_engine_controls(),
                unread_badge.as_deref(),
                uu_i18n::text("打开实时消息框，与远端电脑互相发消息"),
            ) {
                self.stream_chat.toggle();
                self.stream_menu.open = false;
                ctx.memory_mut(|m| m.close_popup());
            }
            if Self::cc_quick_tile(
                &mut cols[1],
                Icon::Folder,
                uu_i18n::text("发文件"),
                false,
                ft_ready,
                None,
                uu_i18n::text("选择本地文件发送到远端；也可直接拖入串流窗口"),
            ) {
                if let Some(transfer_client) = ft.clone() {
                    let ctx_clone = ctx.clone();
                    std::thread::spawn(move || {
                        let dialog = rfd::FileDialog::new()
                            .set_title(uu_i18n::text("选择要发送到远端的文件"));
                        if let Some(files) = dialog.pick_files() {
                            for path in files {
                                let _ = transfer_client.send_file(path);
                            }
                            ctx_clone.request_repaint();
                        }
                    });
                    self.stream_menu.open = false;
                    ctx.memory_mut(|m| m.close_popup());
                }
            }
            if Self::cc_quick_tile(
                &mut cols[2],
                Icon::Copy,
                uu_i18n::text("截图"),
                false,
                has_frame,
                None,
                uu_i18n::text("原分辨率截图并复制到剪贴板（保存 PNG 请见「工具」）"),
            ) {
                self.capture_screenshot(ctx, false);
                self.stream_menu.open = false;
                ctx.memory_mut(|m| m.close_popup());
            }
        });

        ui.add_space(6.0);

        ui.columns(3, |cols| {
            if Self::cc_quick_tile(
                &mut cols[0],
                Icon::Eye {
                    hidden: self.view_only,
                },
                uu_i18n::text(if self.view_only { "仅观看" } else { "控制中" }),
                self.view_only,
                true,
                None,
                uu_i18n::text("切换仅观看模式（开启后禁止向远端发送键鼠与手柄输入）"),
            ) {
                self.set_stream_view_only(!self.view_only);
            }
            if Self::cc_quick_tile(
                &mut cols[1],
                Icon::Info,
                uu_i18n::text("性能 HUD"),
                self.hud,
                true,
                None,
                uu_i18n::text("开关实时帧率、延迟与码率悬浮 HUD"),
            ) {
                self.hud = !self.hud;
                self.preferences.hud = self.hud;
                self.persist_preferences();
            }
            if Self::cc_quick_tile(
                &mut cols[2],
                Icon::Max,
                uu_i18n::text(if self.fullscreen { "退出全屏" } else { "全屏" }),
                self.fullscreen,
                true,
                None,
                uu_i18n::text("切换全屏 / 窗口模式"),
            ) {
                self.stream_menu.open = false;
                ctx.memory_mut(|m| m.close_popup());
                self.toggle_fullscreen(ctx);
            }
        });

        // Inline Volume Strip (replaces the old single-purpose Audio submenu)
        ui.add_space(7.0);
        let playback = self.audio_playback();
        let (mut muted, mut volume) = (playback.muted, playback.volume);
        let mut audio_changed = false;
        Self::cc_card(ui, |ui| {
            ui.horizontal(|ui| {
                if icon_button(
                    ui,
                    if muted || volume == 0 {
                        Icon::Muted
                    } else {
                        Icon::Volume
                    },
                    uu_i18n::text(if muted { "取消静音" } else { "静音" }),
                )
                .clicked()
                {
                    muted = !muted;
                    audio_changed = true;
                }
                ui.add_space(2.0);
                let slider_w = (ui.available_width() - 40.0).max(80.0);
                ui.spacing_mut().slider_width = slider_w;
                if super::theme::slider(
                    ui,
                    egui::Slider::new(&mut volume, 0..=100)
                        .show_value(false)
                        .trailing_fill(true),
                )
                .changed()
                {
                    if volume > 0 && muted {
                        muted = false;
                    }
                    audio_changed = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(if muted {
                            uu_i18n::text("静音").to_owned()
                        } else {
                            format!("{volume}%")
                        })
                        .size(11.5)
                        .color(p.muted),
                    );
                });
            });
        });
        if audio_changed {
            self.set_audio_playback(muted, volume);
        }

        // 4-Tab Pill Segmented Switcher
        ui.add_space(8.0);
        egui::Frame::none()
            .fill(p.base)
            .rounding(10.0)
            .stroke(Stroke::new(1.0, p.border))
            .inner_margin(egui::Margin::same(3.0))
            .show(ui, |ui| {
                ui.columns(MenuTab::ALL.len(), |cols| {
                    for (idx, tab) in MenuTab::ALL.into_iter().enumerate() {
                        let selected = self.stream_menu.active_tab == tab;
                        let col = &mut cols[idx];
                        let w = col.available_width().max(40.0);
                        let (rect, resp) =
                            col.allocate_exact_size(egui::vec2(w, 28.0), egui::Sense::click());
                        let bg = if selected {
                            p.card
                        } else if resp.hovered() {
                            p.hover
                        } else {
                            Color32::TRANSPARENT
                        };
                        let fg = if selected { p.accent } else { p.muted };
                        col.painter().rect(
                            rect,
                            7.0,
                            bg,
                            if selected {
                                Stroke::new(1.0, p.border)
                            } else {
                                Stroke::NONE
                            },
                        );
                        let text_galley = col.painter().layout_no_wrap(
                            tab.label().to_owned(),
                            if selected {
                                super::theme::bold_font(col, 12.0)
                            } else {
                                egui::FontId::proportional(12.0)
                            },
                            fg,
                        );
                        let total_w = 14.0 + 4.0 + text_galley.size().x;
                        let start_x = rect.center().x - total_w * 0.5;
                        let icon_rect = Rect::from_center_size(
                            egui::pos2(start_x + 7.0, rect.center().y),
                            egui::vec2(14.0, 14.0),
                        );
                        icon(col.painter(), icon_rect, tab.icon(), fg);
                        col.painter().galley(
                            egui::pos2(
                                start_x + 18.0,
                                rect.center().y - text_galley.size().y * 0.5,
                            ),
                            text_galley,
                            fg,
                        );
                        if resp
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.stream_menu.active_tab = tab;
                        }
                    }
                });
            });
    }

    fn cc_tab_picture(&mut self, ui: &mut egui::Ui) {
        let managed = self.server_managed_media();
        let p = super::theme::palette(ui.visuals());

        // 1) Remote Displays Card (when multiple screens or workspace display picker)
        let screens = self.visible_remote_screens();
        if !screens.screens.is_empty() {
            Self::cc_card(ui, |ui| {
                Self::cc_section_header(
                    ui,
                    uu_i18n::text("显示器"),
                    Some(&uu_i18n::format!("{} 块", screens.screens.len())),
                );
                if managed {
                    ui.label(
                        RichText::new(uu_i18n::text("显示器由被控端服务面板控制"))
                            .size(11.5)
                            .color(p.muted),
                    );
                } else {
                    let mut chosen = None;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                        for screen in &screens.screens {
                            let selected = self.displays.selected == Some(screen.id);
                            let mut label = self.screen_label(screen);
                            if screen.primary {
                                label.push_str(" ★");
                            }
                            if Self::cc_chip(ui, &label, selected, true)
                                .on_hover_text(format!(
                                    "{} · {} × {} · {} Hz",
                                    screen.display_name,
                                    screen.width,
                                    screen.height,
                                    screen.refresh_hz
                                ))
                                .clicked()
                            {
                                chosen = Some(screen.id);
                            }
                        }
                    });
                    if let Some(id) = chosen {
                        self.select_remote_screen(id);
                    }
                }
            });
            ui.add_space(7.0);
        }

        // 2) Resolution & Frame Rate Card
        Self::cc_card(ui, |ui| {
            let res_label = self
                .preferences
                .resolved_bounds(self.local_display())
                .map(|[w, h]| format!("{w}×{h}"))
                .unwrap_or_else(|| uu_i18n::text("跟随远端").to_owned());
            Self::cc_section_header(ui, uu_i18n::text("分辨率与帧率"), Some(&res_label));
            if managed {
                ui.label(
                    RichText::new(uu_i18n::text("画质由被控端服务面板控制"))
                        .size(11.5)
                        .color(p.muted),
                );
            } else {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                    for (index, label) in [
                        (0, uu_i18n::text("远端")),
                        (
                            uu_core::client_settings::LOCAL_RESOLUTION,
                            uu_i18n::text("本地"),
                        ),
                        (1, "1080p"),
                        (2, "1440p"),
                        (3, "4K"),
                    ] {
                        if Self::cc_chip(ui, label, self.resolution_idx == index, true).clicked() {
                            self.resolution_idx = index;
                            self.stream_menu.custom_resolution_draft = None;
                            self.confirm_quality(ui);
                        }
                    }
                    let custom_idx = uu_core::client_settings::CUSTOM_RESOLUTION;
                    if Self::cc_chip(
                        ui,
                        uu_i18n::text("更多…"),
                        self.resolution_idx == custom_idx || self.stream_menu.more_res_open,
                        true,
                    )
                    .clicked()
                    {
                        self.stream_menu.more_res_open = !self.stream_menu.more_res_open;
                    }
                });
                if self.stream_menu.more_res_open {
                    ui.add_space(6.0);
                    let custom_idx = uu_core::client_settings::CUSTOM_RESOLUTION;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                        for &(size, label) in uu_core::client_settings::RESOLUTION_PRESETS {
                            if Self::cc_chip(
                                ui,
                                label,
                                self.resolution_idx == custom_idx
                                    && self.preferences.custom_resolution == size,
                                true,
                            )
                            .clicked()
                            {
                                self.preferences.custom_resolution = size;
                                self.resolution_idx = custom_idx;
                                self.stream_menu.custom_resolution_draft = None;
                                self.confirm_quality(ui);
                            }
                        }
                    });
                    ui.add_space(4.0);
                    let draft = self
                        .stream_menu
                        .custom_resolution_draft
                        .get_or_insert(self.preferences.custom_resolution);
                    let mut apply_custom = false;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(uu_i18n::text("自定义")).size(11.5).color(p.muted));
                        crate::theme::number_input(
                            ui,
                            egui::DragValue::new(&mut draft[0])
                                .range(2..=8192)
                                .speed(2.0)
                                .max_decimals(0),
                        );
                        ui.label("×");
                        crate::theme::number_input(
                            ui,
                            egui::DragValue::new(&mut draft[1])
                                .range(2..=8192)
                                .speed(2.0)
                                .max_decimals(0),
                        );
                        let valid = draft.iter().all(|n| (2..=8192).contains(n) && n % 2 == 0);
                        if Self::cc_chip(ui, uu_i18n::text("应用"), false, valid).clicked() {
                            apply_custom = true;
                        }
                    });
                    if apply_custom {
                        self.preferences.custom_resolution =
                            *self.stream_menu.custom_resolution_draft.as_ref().unwrap();
                        self.resolution_idx = custom_idx;
                        self.confirm_quality(ui);
                    }
                }

                ui.add_space(7.0);
                let max_fps = self.client_support.max_fps;
                let manual =
                    !self.preferences.follow_remote_fps && !self.preferences.follow_local_fps;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                    if Self::cc_chip(
                        ui,
                        uu_i18n::text("远端帧率"),
                        self.preferences.follow_remote_fps && !self.preferences.follow_local_fps,
                        true,
                    )
                    .clicked()
                    {
                        self.preferences.follow_remote_fps = true;
                        self.preferences.follow_local_fps = false;
                        self.confirm_quality(ui);
                    }
                    if Self::cc_chip(
                        ui,
                        uu_i18n::text("本地帧率"),
                        self.preferences.follow_local_fps,
                        true,
                    )
                    .clicked()
                    {
                        self.preferences.follow_remote_fps = false;
                        self.preferences.follow_local_fps = true;
                        self.confirm_quality(ui);
                    }
                    for fps in uu_core::client_settings::COMMON_FRAME_RATES
                        .into_iter()
                        .filter(|fps| *fps <= max_fps)
                    {
                        if Self::cc_chip(
                            ui,
                            &format!("{fps}"),
                            manual && self.preferences.fps == fps,
                            true,
                        )
                        .clicked()
                        {
                            self.select_frame_rate(fps);
                            self.confirm_quality(ui);
                        }
                    }
                    let other_active = manual
                        && !uu_core::client_settings::COMMON_FRAME_RATES
                            .contains(&self.preferences.fps);
                    if Self::cc_chip(
                        ui,
                        uu_i18n::text("更多…"),
                        other_active || self.stream_menu.more_fps_open,
                        true,
                    )
                    .clicked()
                    {
                        if !self.stream_menu.more_fps_open {
                            self.fps_draft = self.preferences.fps;
                        }
                        self.stream_menu.more_fps_open = !self.stream_menu.more_fps_open;
                    }
                });
                if self.stream_menu.more_fps_open {
                    ui.add_space(5.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                        for fps in uu_core::client_settings::OTHER_FRAME_RATES
                            .into_iter()
                            .filter(|fps| *fps <= max_fps)
                        {
                            if Self::cc_chip(
                                ui,
                                &format!("{fps} FPS"),
                                manual && self.preferences.fps == fps,
                                true,
                            )
                            .clicked()
                            {
                                self.select_frame_rate(fps);
                                self.confirm_quality(ui);
                            }
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(uu_i18n::text("自定义")).size(11.5).color(p.muted));
                        crate::theme::number_input(
                            ui,
                            egui::DragValue::new(&mut self.fps_draft)
                                .range(5..=max_fps.clamp(5, 240))
                                .suffix(" FPS"),
                        );
                        if Self::cc_chip(ui, uu_i18n::text("应用"), false, true).clicked() {
                            self.select_frame_rate(self.fps_draft);
                            self.confirm_quality(ui);
                        }
                    });
                }
            }
        });

        // 3) Codec & Bitrate Card
        if !managed {
            ui.add_space(7.0);
            Self::cc_card(ui, |ui| {
                let actual_codec = self
                    .controller
                    .as_ref()
                    .map(|h| {
                        h.stats
                            .codec
                            .lock()
                            .unwrap()
                            .trim_start_matches("video/")
                            .to_ascii_uppercase()
                    })
                    .filter(|s| !s.is_empty());
                Self::cc_section_header(ui, uu_i18n::text("编码与码率"), actual_codec.as_deref());
                let options: &[(super::settings::CodecPreference, &str)] =
                    if self.uses_engine_controls() {
                        &[
                            (super::settings::CodecPreference::Auto, uu_i18n::text("自动")),
                            (super::settings::CodecPreference::H264, "H.264"),
                            (super::settings::CodecPreference::Hevc, "HEVC"),
                            (super::settings::CodecPreference::Av1, "AV1"),
                            (super::settings::CodecPreference::Pyrowave, "PyroWave"),
                        ]
                    } else {
                        &[
                            (super::settings::CodecPreference::H264, "H.264"),
                            (super::settings::CodecPreference::Hevc, "HEVC"),
                        ]
                    };
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                    for &(codec, label) in options {
                        use uu_core::native::VideoCodec as V;
                        let wire = match codec {
                            super::settings::CodecPreference::Auto => None,
                            super::settings::CodecPreference::H264 => Some(V::H264),
                            super::settings::CodecPreference::Hevc => Some(V::Hevc),
                            super::settings::CodecPreference::Av1 => Some(V::Av1),
                            super::settings::CodecPreference::Pyrowave => Some(V::Pyrowave),
                        };
                        if wire.is_some_and(|v| !self.client_support.codecs.contains(&v)) {
                            continue;
                        }
                        let selected = self.preferences.codec == codec
                            || (!self.uses_engine_controls()
                                && codec == super::settings::CodecPreference::Hevc
                                && self.preferences.codec == super::settings::CodecPreference::Auto
                                && self.preferences.hevc_preferred());
                        if Self::cc_chip(ui, label, selected, true).clicked() {
                            self.preferences.codec = codec;
                            self.preferences.prefer_hevc =
                                codec == super::settings::CodecPreference::Hevc;
                            if codec == super::settings::CodecPreference::Pyrowave {
                                self.preferences.rate_control =
                                    Some(uu_core::native_quality::RateMode::Cbr);
                            }
                            self.confirm_quality(ui);
                        }
                    }
                });

                if self
                    .controller
                    .as_ref()
                    .is_some_and(|h| h.stats.native_rate_response.lock().unwrap().is_some())
                {
                    ui.add_space(6.0);
                    use uu_core::native_quality::RateMode;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(uu_i18n::text("模式")).size(11.5).color(p.muted));
                        for (mode, label) in [
                            (None, uu_i18n::text("跟随主机")),
                            (Some(RateMode::Cbr), "CBR"),
                            (Some(RateMode::Vbr), "VBR"),
                        ] {
                            let ok = self.preferences.codec
                                != super::settings::CodecPreference::Pyrowave
                                || mode == Some(RateMode::Cbr);
                            if Self::cc_chip(ui, label, self.preferences.rate_control == mode, ok)
                                .clicked()
                            {
                                self.preferences.rate_control = mode;
                                self.confirm_quality(ui);
                            }
                        }
                    });
                }

                ui.add_space(6.0);
                let native = !self.client_support.host_managed_bitrate;
                let order: &[usize] = if native {
                    &[6, 5, 1, 2, 3, 4]
                } else {
                    &[0, 1, 2, 3, 4]
                };
                let selected_idx = super::settings::displayed_bitrate_preset(self.bitrate_idx, native);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                    for &index in order {
                        let label = match index {
                            6 => uu_i18n::text("预算自动"),
                            5 => uu_i18n::text("推荐"),
                            0 => uu_i18n::text("服务端"),
                            4 => uu_i18n::text("自定义"),
                            _ => uu_i18n::text(super::BITRATE_PRESETS[index]),
                        };
                        if Self::cc_chip(ui, label, selected_idx == index, true).clicked() {
                            self.bitrate_idx = index;
                            if index != 4 {
                                self.confirm_quality(ui);
                            }
                        }
                    }
                });
                if selected_idx == 4 {
                    ui.add_space(5.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(uu_i18n::text("目标")).size(11.5).color(p.muted));
                        crate::theme::number_input(
                            ui,
                            egui::DragValue::new(&mut self.custom_mbps)
                                .range(1..=1000)
                                .suffix(" Mbps"),
                        );
                        if Self::cc_chip(ui, uu_i18n::text("应用"), false, true).clicked() {
                            self.bitrate_idx = 4;
                            self.confirm_quality(ui);
                        }
                    });
                }
            });
        }

        // 4) AI Enhancement, HDR & VSync Card
        ui.add_space(7.0);
        Self::cc_card(ui, |ui| {
            let ai_on = self.preferences.video_enhance.any_enabled();
            let ai_badge = if ai_on {
                self.textures
                    .get(&self.selected_track)
                    .and_then(|t| t.enhance_status().sr_label().or_else(|| t.enhance_status().fg_label()))
                    .unwrap_or(uu_i18n::text("已开启"))
            } else {
                uu_i18n::text("未开启")
            };
            Self::cc_section_header(ui, uu_i18n::text("画质增强与同步"), Some(ai_badge));

            if self.uses_engine_controls() {
                if menu_row(
                    ui,
                    uu_i18n::text("AI 画面增强（超分 / HDR / 补帧）"),
                    None,
                    ai_on,
                    true,
                    if self.stream_menu.enhance_open {
                        uu_i18n::text("收起")
                    } else {
                        uu_i18n::text("展开")
                    },
                    self.stream_menu.enhance_open,
                )
                .clicked()
                {
                    self.stream_menu.enhance_open = !self.stream_menu.enhance_open;
                }
                if self.stream_menu.enhance_open {
                    ui.add_space(4.0);
                    self.enhance_menu(ui);
                    separator(ui);
                }

                let color = self.stream_color(ui.ctx());
                ui.add_enabled_ui(super::native_ui::HAS_HDR_OUTPUT && !managed, |ui| {
                    if menu_toggle(ui, uu_i18n::text("优先 HDR"), self.preferences.hdr, color.label())
                        .clicked()
                    {
                        self.preferences.hdr = !self.preferences.hdr;
                        self.persist_preferences();
                        self.send_capture_settings();
                    }
                });
                self.remote_hdr_menu(ui);
            }
            if menu_toggle(
                ui,
                uu_i18n::text("垂直同步 (VSync)"),
                self.preferences.vsync,
                &self.preferences.hotkeys.label(super::shortcuts::Action::Vsync),
            )
            .clicked()
            {
                self.set_presentation_vsync(ui.ctx(), !self.preferences.vsync);
                self.persist_preferences();
            }
        });
    }

    fn cc_tab_input(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = super::theme::palette(ui.visuals());

        // 1) Mouse Mode & Cursor Display
        Self::cc_card(ui, |ui| {
            Self::cc_section_header(ui, uu_i18n::text("指针与光标"), None);
            if self.collaboration != super::Collaboration::Off {
                ui.label(
                    RichText::new(uu_i18n::text("同屏协作期间使用双光标和桌面绝对定位"))
                        .size(12.0)
                        .color(p.muted),
                );
            } else {
                let old = (self.preferences.relative_mouse, self.preferences.cursor_mode);
                ui.columns(2, |cols| {
                    for (idx, (relative, title, sub)) in [
                        (
                            false,
                            uu_i18n::text("桌面模式"),
                            uu_i18n::text("绝对定位 · 办公推荐"),
                        ),
                        (
                            true,
                            uu_i18n::text("游戏模式"),
                            uu_i18n::text("相对移动 · 3D视角"),
                        ),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let selected = self.preferences.relative_mouse == relative;
                        let col = &mut cols[idx];
                        let w = col.available_width().max(80.0);
                        let (rect, resp) =
                            col.allocate_exact_size(egui::vec2(w, 46.0), egui::Sense::click());
                        let fill = if selected {
                            p.primary.linear_multiply(0.15)
                        } else if resp.hovered() {
                            p.hover
                        } else {
                            p.base
                        };
                        col.painter().rect(
                            rect,
                            8.0,
                            fill,
                            Stroke::new(1.0, if selected { p.accent } else { p.border }),
                        );
                        col.painter().text(
                            egui::pos2(rect.left() + 10.0, rect.top() + 14.0),
                            egui::Align2::LEFT_CENTER,
                            title,
                            super::theme::bold_font(col, 12.5),
                            if selected { p.accent } else { p.text },
                        );
                        col.painter().text(
                            egui::pos2(rect.left() + 10.0, rect.bottom() - 13.0),
                            egui::Align2::LEFT_CENTER,
                            sub,
                            egui::FontId::proportional(10.5),
                            p.muted,
                        );
                        if resp
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.preferences.relative_mouse = relative;
                        }
                    }
                });

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(uu_i18n::text("光标")).size(11.5).color(p.muted));
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                    for mode in super::settings::CursorMode::ALL {
                        if Self::cc_chip(ui, mode.label(), self.preferences.cursor_mode == mode, true)
                            .clicked()
                        {
                            self.preferences.cursor_mode = mode;
                        }
                    }
                });

                if old != (self.preferences.relative_mouse, self.preferences.cursor_mode) {
                    self.release_pointer_capture(ctx);
                    self.persist_preferences();
                }
            }
        });

        ui.add_space(7.0);

        // 2) Clipboard, Gamepad & Shortcuts Card
        Self::cc_card(ui, |ui| {
            Self::cc_section_header(ui, uu_i18n::text("剪贴板与外设"), None);
            if self.uses_engine_controls() {
                if menu_toggle(
                    ui,
                    uu_i18n::text("同步文本和图片剪贴板"),
                    self.preferences.native_clipboard,
                    "",
                )
                .clicked()
                {
                    self.preferences.native_clipboard = !self.preferences.native_clipboard;
                    self.persist_preferences();
                }
            } else if menu_toggle(
                ui,
                uu_i18n::text("同步文本剪贴板"),
                self.preferences.clipboard,
                "",
            )
            .clicked()
            {
                self.preferences.clipboard = !self.preferences.clipboard;
                self.persist_preferences();
            }
            if let Some(h) = self.controller.as_ref() {
                let notice = h.stats.clipboard.status.lock().unwrap().clone();
                if !notice.is_empty() {
                    ui.add(egui::Label::new(RichText::new(notice).size(11.0).color(p.muted)).wrap());
                }
            }
            if self.uses_engine_controls() {
                if menu_toggle(
                    ui,
                    uu_i18n::text("转发手柄与陀螺仪"),
                    self.preferences.gamepad,
                    "",
                )
                .clicked()
                {
                    self.preferences.gamepad = !self.preferences.gamepad;
                    self.persist_preferences();
                }
            }
            let nested_hint = self
                .preferences
                .hotkeys
                .label(uu_core::hotkeys::Action::ToggleNested);
            if menu_toggle(
                ui,
                uu_core::hotkeys::Action::ToggleNested.label(),
                self.nested_passthrough,
                &nested_hint,
            )
            .clicked()
            {
                self.local_shortcut(uu_core::hotkeys::Action::ToggleNested, ctx);
            }
        });
    }

    fn cc_tab_security(&mut self, ui: &mut egui::Ui) {
        Self::cc_card(ui, |ui| {
            Self::cc_section_header(ui, uu_i18n::text("访问与隐私保护"), None);
            if menu_toggle(
                ui,
                uu_i18n::text("仅观看，禁止远程输入"),
                self.view_only,
                "",
            )
            .clicked()
            {
                self.set_stream_view_only(!self.view_only);
            }
            self.remote_privacy_menu(ui);
        });
        ui.add_space(7.0);
        Self::cc_card(ui, |ui| {
            Self::cc_section_header(ui, uu_i18n::text("锁屏、密码与系统电源"), None);
            self.remote_lock_menu(ui);
        });
    }

    fn cc_tab_tools(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        use uu_core::hotkeys::Action;
        if self.uses_engine_controls() {
            Self::cc_card(ui, |ui| {
                Self::cc_section_header(ui, uu_i18n::text("实用工具"), None);
                self.tools_menu(ui);
            });
            ui.add_space(7.0);
        }
        Self::cc_card(ui, |ui| {
            Self::cc_section_header(ui, uu_i18n::text("窗口与导航"), None);
            let bindings = self.preferences.hotkeys.clone();
            let mut requested = None;
            if let Some(tabs) = &self.workspace_tabs {
                for action in [Action::NextDisplay, Action::NextComputer] {
                    if tabs.navigation_target(action).is_some()
                        && menu_row(ui, action.label(), None, false, false, &bindings.label(action), false)
                            .clicked()
                    {
                        requested = Some(action);
                    }
                }
            }
            if menu_toggle(
                ui,
                uu_i18n::text("隐藏全屏悬浮入口"),
                !self.stream_menu.visible,
                &bindings.label(Action::Menu),
            )
            .clicked()
            {
                requested = Some(Action::Menu);
            }
            if let Some(action) = requested {
                self.local_shortcut(action, ctx);
                if matches!(action, Action::NextDisplay | Action::NextComputer) {
                    self.stream_menu.open = false;
                    ctx.memory_mut(|m| m.close_popup());
                }
            }
        });
    }

    /// Draw first so the stream can exclude every control rectangle from input.
    pub(super) fn stream_controls(&mut self, ctx: &egui::Context) -> Vec<Rect> {
        let mut blocked = Vec::new();
        if self.mouse_captured || self.local_dialog_open() {return blocked;}
        if !self.fullscreen {
            if let Some(rect) = self.stream_menu.trigger_rect {
                blocked.push(rect);
            }
        }
        let unread_chat = self
            .controller
            .as_ref()
            .map(|h| h.stats.chat.unread())
            .unwrap_or(0);
        if self.fullscreen && self.stream_menu.visible {
            let was_open = self.stream_menu.open;
            let (rect,dragging) = self.stream_menu.floating.show_with_badge(ctx, &mut self.stream_menu.open, unread_chat);
            // Own the whole pointer gesture even if it leaves the old hit area.
            if dragging {blocked.push(ctx.screen_rect());}
            if was_open && !self.stream_menu.open { ctx.memory_mut(|m| m.close_popup()); }
            self.stream_menu.anchor = rect.left_bottom();
            blocked.push(rect);
        }
        if !self.stream_menu.open {
            self.stream_menu.quality_detail = None;
            // Settings own their ComboBox popup while their window is open.
            // Otherwise clear old stream children so no invisible popup traps input.
            if !self.local_dialog_open() && ctx.input(|i|i.focused) {ctx.memory_mut(|m| m.close_popup());}
            self.display_picker(ctx,&mut blocked);
            return blocked;
        }
        let screen = ctx.screen_rect();
        let opacity = self.preferences.floating_menu_appearance.opacity.clamp(0.35, 1.0);
        ctx.data_mut(|d| {
            d.insert_temp(egui::Id::new("stream-menu-opacity"), opacity)
        });
        let panel_w = CONTROL_CENTER_WIDTH.min((screen.width() - 20.0).max(280.0));
        let anchor = self.stream_menu.anchor;
        let menu_id=egui::Id::new("stream-control-menu");
        let mut pivot=egui::Align2::LEFT_TOP;
        let mut available_height=(screen.bottom()-anchor.y-12.0).max(160.0);
        let mut y=anchor.y.min(screen.bottom()-420.0).max(screen.top()+6.0);
        if self.fullscreen {
            let below=(screen.bottom()-anchor.y-12.0).max(0.0);
            let above=(anchor.y-HANDLE_SIZE-screen.top()-12.0).max(0.0);
            let previous_height=ctx.memory(|memory|memory.area_rect(menu_id))
                .map(|rect|rect.height()).unwrap_or(520.0);
            if below>=previous_height || below>=above {
                y=anchor.y+6.0;
                available_height=below;
            } else {
                pivot=egui::Align2::LEFT_BOTTOM;
                y=anchor.y-HANDLE_SIZE-6.0;
                available_height=above;
            }
        }
        let position = egui::pos2(
            anchor.x.min(screen.right() - panel_w - 16.0).max(screen.left() + 8.0),
            y,
        );
        let menu = egui::Area::new(menu_id)
            .order(egui::Order::Foreground)
            .pivot(pivot)
            .fixed_pos(position)
            .constrain_to(screen.shrink(6.0))
            .show(ctx, |ui| {
                let p = super::theme::palette(ui.visuals());
                let fill = Color32::from_rgba_unmultiplied(
                    p.overlay.r(),
                    p.overlay.g(),
                    p.overlay.b(),
                    (opacity * 255.0).round() as u8,
                );
                egui::Frame::none()
                    .fill(fill)
                    .rounding(14.0)
                    .stroke(Stroke::new(1.0, p.border))
                    .shadow(egui::epaint::Shadow {
                        offset: egui::vec2(0.0, 10.0),
                        blur: 24.0,
                        spread: 0.0,
                        color: Color32::from_black_alpha(95),
                    })
                    .inner_margin(egui::Margin::symmetric(12.0, 10.0))
                    .show(ui, |ui| {
                        ui.set_width(panel_w - 24.0);
                        ui.set_max_height((available_height - 16.0).max(160.0));
                        super::theme::compact_menu_style(ui);

                        // Fixed top header + quick actions + volume + 4-tab bar
                        self.cc_header_and_quick_actions(ui, ctx);
                        ui.add_space(8.0);

                        // Scrollable active tab body
                        let body_max_h = (available_height - 295.0).clamp(110.0, 440.0);
                        egui::ScrollArea::vertical()
                            .id_salt(("stream-cc-body", self.stream_menu.active_tab))
                            .max_height(body_max_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                match self.stream_menu.active_tab {
                                    MenuTab::Picture => self.cc_tab_picture(ui),
                                    MenuTab::Input => self.cc_tab_input(ui, ctx),
                                    MenuTab::Security => self.cc_tab_security(ui),
                                    MenuTab::Tools => self.cc_tab_tools(ui, ctx),
                                }
                            });

                        // Pinned Footer Bar
                        ui.add_space(8.0);
                        separator(ui);
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(uu_i18n::text("连接详情"))
                                            .size(11.5)
                                            .color(p.muted),
                                    )
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::new(1.0, p.border))
                                    .rounding(7.0)
                                    .min_size(egui::vec2(0.0, 28.0)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.open_connection_details();
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(uu_i18n::text("完整设置"))
                                            .size(11.5)
                                            .color(p.muted),
                                    )
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::new(1.0, p.border))
                                    .rounding(7.0)
                                    .min_size(egui::vec2(0.0, 28.0)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.open_stream_settings();
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new(uu_i18n::text("退出串流"))
                                                .font(super::theme::bold_font(ui, 12.0))
                                                .color(p.danger),
                                        )
                                        .fill(p.danger.linear_multiply(0.12))
                                        .stroke(Stroke::new(1.0, p.danger.linear_multiply(0.45)))
                                        .rounding(7.0)
                                        .min_size(egui::vec2(0.0, 28.0)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    self.current_stream_exit();
                                }
                            });
                        });
                    });
            });
        if self.fullscreen {
            if let Some(handle)=blocked.first().copied() {
                if let Some(bridge)=hover_bridge(handle,menu.response.rect) {blocked.push(bridge);}
            }
        }
        blocked.push(menu.response.rect);
        let outside_click = ctx.input(|i| {
            i.pointer.any_pressed()
                && i.pointer
                    .interact_pos()
                    .is_some_and(|p| !blocked.iter().any(|r| r.contains(p)))
        });
        if self.fullscreen {
            self.stream_menu.floating.finish_frame(ctx,&mut self.stream_menu.open,&blocked);
        } else if outside_click || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.stream_menu.open = false;
        }
        if !self.stream_menu.open {
            ctx.memory_mut(|m| m.close_popup());
        }
        blocked
    }
}

#[cfg(all(test,target_os="linux"))]
#[path="../../../tools/native/owned_display.rs"]
mod owned_display;
#[cfg(all(test, target_os = "linux"))]
mod preview;
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os="linux")]
    #[test]
    #[ignore="explicit screenshot on a launcher-owned Xvfb with generated controller state"]
    fn isolated_menu_preview() {
        super::preview::run();
    }
    #[test]
    fn more_has_direct_hud_toggle_and_uses_the_effective_binding() {
        for custom in [false,true] {
            let ctx=egui::Context::default();let mut enabled=false;let mut bindings=uu_core::hotkeys::Bindings::default();
            if custom {bindings.set(uu_core::hotkeys::Action::Stats,vec![uu_core::hotkeys::Chord{key:0x78,modifiers:Default::default()}]);}
            let hint=bindings.label(uu_core::hotkeys::Action::Stats);let mut time=0.;
            let mut frame=|events:Vec<egui::Event>| {
                time+=0.05;let mut blocked=Vec::new();let mut open=false;
                let output=ctx.run(egui::RawInput{time:Some(time),screen_rect:Some(Rect::from_min_size(Pos2::ZERO,egui::vec2(1280.,720.))),events,focused:true,..Default::default()},|ctx| {
                    egui::CentralPanel::default().show(ctx,|ui| {
                        open=side_submenu(ui,&mut blocked,Icon::Grid,"更多",|ui|hud_toggle(ui,&mut enabled,&bindings)).inner.is_some();
                    });
                });
                let text:std::collections::HashMap<_,_>=output.shapes.iter().filter_map(|s|if let egui::Shape::Text(t)=&s.shape {Some((t.galley.text().to_owned(),Rect::from_min_size(t.pos,t.galley.size())))}else{None}).collect();
                (open,blocked,text,enabled)
            };
            frame(vec![]);let (_,_,text,_)=frame(vec![]);let more=text["更多"].center();
            frame(vec![egui::Event::PointerMoved(more)]);let mut last=frame(vec![]);for _ in 0..3{last=frame(vec![]);}
            let (open,blocked,text,_)=last;assert!(open);assert!(text.contains_key(&hint),"effective hint must be visible: {hint} {text:?}");
            assert!(!text.contains_key("统计信息"));assert!(!text.contains_key("详细"));
            let toggle=text["启用 HUD"].center();assert!(blocked.iter().any(|r|r.contains(toggle)));
            frame(vec![egui::Event::PointerMoved(toggle)]);for _ in 0..3{frame(vec![]);}
            frame(vec![button(toggle,true)]);let (open,_,_,enabled)=frame(vec![button(toggle,false)]);assert!(open&&enabled);
        }
    }
    struct HandleUi {
        context: egui::Context,
        handle: FloatingHandle,
        open: bool,
        screen: Rect,
        focused: bool,
    }
    impl HandleUi {
        fn new() -> Self {
            let mut ui=Self {context:Default::default(),handle:Default::default(),open:false,
                screen:Rect::from_min_size(Pos2::ZERO,egui::vec2(1280.0,720.0)),focused:true};
            ui.frame(0.0,vec![]); // Complete egui Area's first sizing pass before input.
            ui
        }
        fn frame(&mut self,time:f64,events:Vec<egui::Event>)->(Rect,bool) {
            let mut output=(Rect::NOTHING,false);
            let input=egui::RawInput{time:Some(time),screen_rect:Some(self.screen),events,focused:self.focused,..Default::default()};
            let _=self.context.run(input,|ctx|{
                output=self.handle.show(ctx,&mut self.open);
                let menu=Rect::from_min_max(egui::pos2(1030.0,142.0),egui::pos2(1272.0,500.0));
                let mut regions=vec![output.0,menu];
                if let Some(bridge)=hover_bridge(output.0,menu) {regions.push(bridge);}
                self.handle.finish_frame(ctx,&mut self.open,&regions);
            });
            output
        }
        fn click(&mut self,time:f64,point:Pos2) {
            self.frame(time,vec![egui::Event::PointerMoved(point),button(point,true)]);
            self.frame(time+0.01,vec![button(point,false)]);
        }
    }
    fn button(pos:Pos2,pressed:bool)->egui::Event {
        egui::Event::PointerButton{pos,button:egui::PointerButton::Primary,pressed,modifiers:Default::default()}
    }
    fn quality_app(ctx:&egui::Context)->crate::App {
        use raw_window_handle::{DisplayHandle,HandleError,HasDisplayHandle,HasWindowHandle,WindowHandle};
        struct NoWindow;
        impl HasWindowHandle for NoWindow {fn window_handle(&self)->Result<WindowHandle<'_>,HandleError>{Err(HandleError::Unavailable)}}
        impl HasDisplayHandle for NoWindow {fn display_handle(&self)->Result<DisplayHandle<'_>,HandleError>{Err(HandleError::Unavailable)}}
        let platform=std::rc::Rc::new(crate::platform::Platform::for_window(&NoWindow,ctx,None,false));
        let target=crate::sessions::StreamTarget{connection:crate::sessions::ConnectionTarget::NativeDevice("generated-quality-menu".into()),alias:"Generated".into(),view_only:true};
        let mut app=crate::App::new_session(ctx,None,platform,Some(target),false,None,true);
        app.preferences.client=Default::default();app.target_fps=60;app.resolution_idx=0;
        ctx.data_mut(|data|data.insert_temp(egui::Id::new(("test-local-display",app.context.viewport())),uu_core::client_settings::LocalDisplay{size:Some([2560,1440]),refresh_millihz:Some(60_000)}));
        app
    }
    #[test]
    fn opening_a_profile_applies_its_security_and_window_defaults_without_saving_session_overrides() {
        use uu_core::{client_settings::ClientSettings, device_book::{Destination, Profile, Store}};
        let root = std::env::temp_dir().join(format!("eclipse-stream-preferences-{}", uuid::Uuid::new_v4()));
        let store = Store::open(&root).unwrap();
        let profile = Profile::new("Generated", Destination::Ip { address: "192.0.2.20:47998".into(), legacy_device: None });
        let id = profile.id.clone();
        store.save_device(profile).unwrap();
        let mut settings = ClientSettings { view_only: true, floating_menu: false, start_fullscreen: true, ..Default::default() };
        settings.remote_privacy.blank_screen = true;
        settings.remote_privacy.mute_speakers = false;
        let snapshot = store.publish_launch_with_defaults(&id, &settings).unwrap();
        let target = crate::sessions::StreamTarget {
            connection: crate::sessions::ConnectionTarget::NativeProfile { id, snapshot }, alias: "Generated".into(), view_only: false,
        };
        let ctx = egui::Context::default();
        let platform = quality_app(&ctx).platform.clone();
        let open = || crate::App::new_session(&ctx, None, platform.clone(), Some(target.clone()), false, None, true);
        let original = std::fs::read(root.join("connections.yaml")).unwrap();
        let mut app = open();
        assert!(app.view_only && !app.stream_menu.visible && app.preferences.start_fullscreen);
        assert!(app.preferences.remote_privacy.blank_screen && !app.preferences.remote_privacy.mute_speakers);
        app.set_stream_view_only(false);
        app.local_shortcut(crate::shortcuts::Action::Menu, &ctx);
        app.preferences.remote_privacy.mute_speakers = true;
        app.persist_preferences();
        assert!(!app.view_only && app.stream_menu.visible);
        assert_eq!(std::fs::read(root.join("connections.yaml")).unwrap(), original);
        let reopened = open();
        assert!(reopened.view_only && !reopened.stream_menu.visible && !reopened.preferences.remote_privacy.mute_speakers);
        std::fs::remove_dir_all(root).unwrap();
    }
    fn quality_frame(app:&mut crate::App,ctx:&egui::Context,kind:Option<QualityDetail>,events:Vec<egui::Event>)->std::collections::HashMap<String,Rect> {
        if let Some(kind)=kind {app.stream_menu.quality_detail=Some((kind,Rect::from_min_size(egui::pos2(20.,20.),egui::vec2(100.,30.))));}
        let output=ctx.run(egui::RawInput{screen_rect:Some(Rect::from_min_size(Pos2::ZERO,egui::vec2(1280.,900.))),events,focused:true,..Default::default()},|ctx| {
            if kind.is_some(){app.quality_detail(ctx,&mut vec![]);}else{
                egui::CentralPanel::default().show(ctx,|ui| {ui.set_width(MENU_WIDTH);app.picture_menu(ui);});
            }
        });
        fn collect(shape:&egui::Shape,values:&mut std::collections::HashMap<String,Rect>) {
            match shape {
                egui::Shape::Text(text)=>{values.insert(text.galley.job.text.clone(),Rect::from_min_size(text.pos,text.galley.size()));},
                egui::Shape::Vec(shapes)=>for shape in shapes {collect(shape,values)},_=>{},
            }
        }
        let mut values=Default::default();for shape in output.shapes {collect(&shape.shape,&mut values);}values
    }
    fn quality_click(app:&mut crate::App,ctx:&egui::Context,kind:Option<QualityDetail>,label:&str) {
        quality_frame(app,ctx,kind,vec![]);
        let values=quality_frame(app,ctx,kind,vec![]);let point=values[label].center();
        quality_frame(app,ctx,kind,vec![egui::Event::PointerMoved(point),button(point,true)]);
        quality_frame(app,ctx,kind,vec![egui::Event::PointerMoved(point),button(point,false)]);
    }
    #[test]
    fn picture_menu_keeps_common_rates_compact_and_local_mode_preserves_manual_capped_selection() {
        let ctx=egui::Context::default();let mut app=quality_app(&ctx);
        let labels=quality_frame(&mut app,&ctx,None,vec![]);
        for fps in [30,60,120] {assert!(labels.contains_key(&uu_i18n::format!("{fps} 帧")));}
        for fps in [24,90,144,165] {assert!(!labels.contains_key(&uu_i18n::format!("{fps} 帧")));}
        quality_click(&mut app,&ctx,None,uu_i18n::text("保持本地帧率"));
        assert!(app.preferences.follow_local_fps&&!app.preferences.follow_remote_fps);assert_eq!(app.native_quality_request().fps,60);
        app.preferences.limit_fps_to_local=true;
        let fps=120;quality_click(&mut app,&ctx,None,&uu_i18n::format!("{fps} 帧"));
        assert!(!app.preferences.follow_local_fps&&!app.preferences.follow_remote_fps);
        assert_eq!(app.preferences.fps,120);assert_eq!(app.target_fps,60);
        quality_frame(&mut app,&ctx,Some(QualityDetail::FrameRate),vec![]);
        let mut labels=quality_frame(&mut app,&ctx,Some(QualityDetail::FrameRate),vec![]);
        for fps in [24,90] {assert!(labels.contains_key(&uu_i18n::format!("{fps} 帧")));}
        let area=ctx.memory(|m|m.area_rect(egui::Id::new(("quality-detail",QualityDetail::FrameRate)))).unwrap();
        quality_frame(&mut app,&ctx,Some(QualityDetail::FrameRate),vec![
            egui::Event::PointerMoved(area.center()),
            egui::Event::MouseWheel {unit:egui::MouseWheelUnit::Point,delta:egui::vec2(0.,-400.),modifiers:Default::default()},
        ]);
        // Egui smooth scrolling advances over several frames. Observe the
        // lower choices through the real wheel path instead of bypassing it.
        for _ in 0..12 {labels.extend(quality_frame(&mut app,&ctx,Some(QualityDetail::FrameRate),vec![]));}
        for fps in [144,165,240] {assert!(labels.contains_key(&uu_i18n::format!("{fps} 帧")));}
        let fps=120;assert!(!labels.contains_key(&uu_i18n::format!("{fps} 帧")));
        assert!(!labels.contains_key(uu_i18n::text("自定义帧数")));
        assert!(!labels.contains_key(uu_i18n::text("确认")));
        let fps=165;quality_click(&mut app,&ctx,Some(QualityDetail::FrameRate),&uu_i18n::format!("{fps} 帧"));
        assert_eq!(app.preferences.fps,165);
        assert_eq!(app.target_fps,60);
    }
    #[test]
    fn custom_frame_rate_has_its_own_panel_and_only_confirmation_applies_the_draft() {
        let ctx=egui::Context::default();let mut app=quality_app(&ctx);
        let before=app.preferences.client.clone();
        quality_click(&mut app,&ctx,None,uu_i18n::text("自定义帧数"));
        assert_eq!(app.preferences.client,before,"opening a custom editor must not change active quality");
        app.fps_draft=177;
        // A newly created Area first performs an invisible sizing pass.
        quality_frame(&mut app,&ctx,Some(QualityDetail::CustomFrameRate),vec![]);
        let labels=quality_frame(&mut app,&ctx,Some(QualityDetail::CustomFrameRate),vec![]);
        let fps=24;assert!(!labels.contains_key(&uu_i18n::format!("{fps} 帧")));
        assert!(labels.contains_key(uu_i18n::text("确认")));
        quality_click(&mut app,&ctx,Some(QualityDetail::CustomFrameRate),uu_i18n::text("确认"));
        assert_eq!(app.preferences.fps,177);
        assert!(!app.preferences.follow_local_fps&&!app.preferences.follow_remote_fps);
        assert_eq!(app.target_fps,60,"the selected rate remains intact when the local monitor caps output");
    }
    #[test]
    fn detail_lists_do_not_inherit_the_short_custom_editors_height() {
        let ctx=egui::Context::default();let mut app=quality_app(&ctx);
        for _ in 0..2 {quality_frame(&mut app,&ctx,Some(QualityDetail::CustomFrameRate),vec![]);}
        let custom=ctx.memory(|m|m.area_rect(egui::Id::new(("quality-detail",QualityDetail::CustomFrameRate)))).unwrap();
        for _ in 0..2 {quality_frame(&mut app,&ctx,Some(QualityDetail::FrameRate),vec![]);}
        let list=ctx.memory(|m|m.area_rect(egui::Id::new(("quality-detail",QualityDetail::FrameRate)))).unwrap();
        assert!(list.height()>custom.height()*2.,"the list must keep its own usable scrolling viewport");
        assert!(list.height()<=900.,"the long list remains constrained to the screen");
    }
    #[test]
    fn other_resolution_choices_use_custom_storage_without_opening_the_custom_editor() {
        let ctx=egui::Context::default();let mut app=quality_app(&ctx);
        let before=app.preferences.client.clone();
        quality_click(&mut app,&ctx,Some(QualityDetail::Resolution),uu_i18n::text("其它分辨率"));
        assert_eq!(app.preferences.client,before);
        let labels=quality_frame(&mut app,&ctx,Some(QualityDetail::Resolution),vec![]);
        assert!(!labels.contains_key(uu_i18n::text("确认")));
        let (size,label)=uu_core::client_settings::RESOLUTION_PRESETS[0];
        quality_click(&mut app,&ctx,Some(QualityDetail::Resolution),label);
        assert_eq!(app.preferences.resolution,uu_core::client_settings::CUSTOM_RESOLUTION);
        assert_eq!(app.preferences.custom_resolution,size);
        assert_eq!(app.native_quality_request().bounds,Some(size));
        let labels=quality_frame(&mut app,&ctx,Some(QualityDetail::Resolution),vec![]);
        assert!(!labels.contains_key(uu_i18n::text("确认")),"a preset stored as index 5 must remain a preset in the menu");
    }
    #[test]
    fn resolution_menu_applies_local_size_and_waits_for_valid_custom_confirmation() {
        let ctx=egui::Context::default();let mut app=quality_app(&ctx);
        quality_click(&mut app,&ctx,Some(QualityDetail::Resolution),uu_i18n::text("保持本地分辨率"));
        assert_eq!(app.native_quality_request().bounds,Some([2560,1440]));
        quality_click(&mut app,&ctx,Some(QualityDetail::Resolution),uu_i18n::text("自定义分辨率"));
        app.stream_menu.custom_resolution_draft=Some([3441,1440]);
        quality_click(&mut app,&ctx,Some(QualityDetail::Resolution),uu_i18n::text("确认"));
        assert_eq!(app.native_quality_request().bounds,Some([2560,1440]));
        app.stream_menu.custom_resolution_draft=Some([3440,1440]);
        quality_click(&mut app,&ctx,Some(QualityDetail::Resolution),uu_i18n::text("确认"));
        assert_eq!(app.preferences.resolution,uu_core::client_settings::CUSTOM_RESOLUTION);
        assert_eq!(app.native_quality_request().bounds,Some([3440,1440]));
    }
    #[test]
    fn floating_handle_starts_right_at_fifteen_percent_and_hover_opens_without_click() {
        let mut ui=HandleUi::new();
        let initial=ui.frame(0.0,vec![]).0;
        assert_eq!(initial.right(),1280.0);
        assert_eq!(initial.top(),108.0);
        assert!(initial.area()<=36.0*36.0*0.70);
        ui.screen=Rect::from_min_size(Pos2::ZERO,egui::vec2(1600.0,1000.0));
        let resized=ui.frame(0.1,vec![]).0;
        assert_eq!(resized.top(),150.0,"default anchor follows the final fullscreen viewport");
        assert_eq!(resized.right(),1600.0);
        ui.screen=Rect::from_min_size(Pos2::ZERO,egui::vec2(1280.0,720.0));
        ui.frame(0.2,vec![]);
        assert!(!ui.open);
        assert_eq!(initial.width(),HANDLE_SIZE/3.0,"the very first frame is already docked");
        assert_eq!(ui.frame(1.9,vec![]).0.width(),HANDLE_SIZE/3.0);
        let folded=ui.frame(2.1,vec![]).0;
        assert_eq!(folded.width(),HANDLE_SIZE/3.0);
        ui.frame(2.2,vec![egui::Event::PointerMoved(folded.center())]);
        assert!(ui.open);
        assert!(ui.handle.docked.is_none());
        ui.frame(2.3,vec![egui::Event::PointerMoved(egui::pos2(1260.0,140.0))]);
        assert!(ui.open,"moving across the handle/menu gap must retain ownership");
        ui.frame(2.4,vec![egui::Event::PointerMoved(egui::pos2(1100.0,250.0))]);
        assert!(ui.open);
        ui.frame(2.5,vec![egui::Event::PointerMoved(egui::pos2(500.0,500.0))]);
        assert!(!ui.open,"hover-only menus close on the first frame outside");
        assert_eq!(ui.handle.docked,Some(Edge::Right));
    }
    #[test]
    fn clicking_keeps_menu_until_two_seconds_after_leaving_or_losing_focus() {
        for window_blur in [false,true] {
            let mut ui=HandleUi::new();
            let handle=ui.frame(0.0,vec![]).0;
            ui.click(0.1,handle.center());
            assert!(ui.open && ui.handle.pinned);
            assert!(ui.handle.owns_input(ui.open));
            if window_blur {ui.focused=false;}
            let events=if window_blur {vec![]}else{vec![egui::Event::PointerMoved(egui::pos2(500.0,500.0))]};
            ui.frame(1.0,events);
            assert!(ui.handle.blur_since.is_some(),"focus leaves before the visual dismissal timer");
            assert!(!ui.handle.owns_input(ui.open),"visual dismissal delay must not hold remote input");
            ui.frame(2.99,vec![]);
            assert!(ui.open);
            ui.frame(3.01,vec![]);
            assert!(!ui.open);
            assert_eq!(ui.handle.docked,Some(Edge::Right));
        }
    }
    #[test]
    fn dragging_handle_does_not_activate_menu_and_redocks_on_every_edge() {
        for (edge,position) in [(Edge::Left,egui::pos2(4.0,300.0)),
            (Edge::Right,egui::pos2(1246.0,300.0)),(Edge::Top,egui::pos2(500.0,4.0)),
            (Edge::Bottom,egui::pos2(500.0,686.0))] {
            let mut ui=HandleUi::new();
            let initial=ui.frame(0.0,vec![]).0.center();
            ui.frame(0.1,vec![egui::Event::PointerMoved(initial)]);
            ui.frame(0.2,vec![egui::Event::PointerMoved(initial),button(initial,true)]);
            let center=position+egui::Vec2::splat(HANDLE_SIZE/2.0);
            assert!(ui.frame(0.3,vec![egui::Event::PointerMoved(center)]).1);
            ui.frame(0.4,vec![button(center,false)]);
            assert!(!ui.open);
            ui.frame(0.5,vec![egui::Event::PointerMoved(egui::pos2(800.0,500.0))]);
            ui.frame(2.3,vec![]);
            assert!(ui.handle.docked.is_none());
            let folded=ui.frame(2.6,vec![]).0;
            assert_eq!(ui.handle.docked,Some(edge));
            assert!((folded.area()-HANDLE_SIZE*HANDLE_SIZE/3.0).abs()<1.0);
            ui.screen=Rect::from_min_size(Pos2::ZERO,egui::vec2(800.0,500.0));
            let resized=ui.frame(3.7,vec![]).0;
            assert!(ui.screen.contains_rect(resized));
        }
    }
    #[test]
    fn reentering_menu_resets_click_timeout_and_escape_does_not_immediately_reopen() {
        let mut ui=HandleUi::new();
        let handle=ui.frame(0.0,vec![]).0;
        ui.click(0.1,handle.right_center()-egui::vec2(2.0,0.0));
        ui.frame(1.0,vec![egui::Event::PointerMoved(egui::pos2(500.0,500.0))]);
        ui.frame(2.8,vec![egui::Event::PointerMoved(handle.right_center()-egui::vec2(2.0,0.0))]);
        ui.frame(4.0,vec![]);
        assert!(ui.open);
        ui.frame(4.1,vec![egui::Event::Key{key:egui::Key::Escape,physical_key:None,pressed:true,repeat:false,modifiers:Default::default()}]);
        assert!(!ui.open);
        ui.frame(4.2,vec![]);
        assert!(!ui.open,"Escape must suppress hover until the pointer leaves");
        ui.frame(4.3,vec![egui::Event::PointerMoved(egui::pos2(500.0,500.0))]);
        ui.frame(4.4,vec![egui::Event::PointerMoved(handle.right_center()-egui::vec2(2.0,0.0))]);
        assert!(ui.open);
    }
    #[test]
    fn outside_press_dismisses_clicked_menu_without_waiting_for_timeout() {
        let mut ui=HandleUi::new();
        let handle=ui.frame(0.0,vec![]).0;
        ui.click(0.1,handle.center());
        let outside=egui::pos2(500.0,500.0);
        ui.frame(0.3,vec![egui::Event::PointerMoved(outside),button(outside,true)]);
        assert!(!ui.open);
        assert!(!ui.handle.owns_input(ui.open));
        assert_eq!(ui.handle.docked,Some(Edge::Right));
    }
    #[test]
    fn entering_fullscreen_under_pointer_stays_folded_until_pointer_reenters() {
        let mut ui=HandleUi {context:Default::default(),handle:Default::default(),open:false,
            screen:Rect::from_min_size(Pos2::ZERO,egui::vec2(1280.0,720.0)),focused:true};
        let point=egui::pos2(1275.0,120.0);
        ui.frame(0.0,vec![egui::Event::PointerMoved(point)]);
        ui.frame(0.1,vec![]);
        assert!(!ui.open);
        ui.frame(0.2,vec![egui::Event::PointerMoved(egui::pos2(500.0,500.0))]);
        ui.frame(0.3,vec![egui::Event::PointerMoved(point)]);
        assert!(ui.open);
    }
    #[test]
    fn child_menu_retains_hover_path_but_closes_on_sibling_and_outside() {
        let ctx=egui::Context::default();
        let row=Rect::from_min_max(egui::pos2(700.0,100.0),egui::pos2(920.0,128.0));
        let panel=Rect::from_min_max(egui::pos2(450.0,96.0),egui::pos2(690.0,400.0));
        let regions=[row,panel,hover_bridge(row,panel).unwrap()];
        for (point,retained) in [(row.center(),true),(panel.center(),true),
            (egui::pos2(695.0,115.0),true),(egui::pos2(800.0,150.0),false),
            (egui::pos2(300.0,500.0),false)] {
            let _=ctx.run(egui::RawInput {events:vec![egui::Event::PointerMoved(point)],..Default::default()},|ctx|{
                assert_eq!(retain_children(ctx,&regions),retained);
            });
        }
    }
    #[test]
    fn submenu_bridge_covers_only_the_connecting_gap() {
        let row=Rect::from_min_max(egui::pos2(700.0,100.0),egui::pos2(920.0,128.0));
        let child=Rect::from_min_max(egui::pos2(450.0,96.0),egui::pos2(690.0,400.0));
        let gap=hover_bridge(row,child).unwrap();
        assert!(gap.contains(egui::pos2(695.0,115.0)));
        assert!(gap.contains(egui::pos2(695.0,200.0)),"diagonal movement into a child remains inside the narrow gap");
        assert!(!gap.contains(egui::pos2(650.0,200.0)));
        assert!(!gap.contains(egui::pos2(695.0,450.0)));
    }
    #[test]
    fn redesigned_control_center_renders_all_tabs_and_chat_tile() {
        fn collect_texts(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::Shape::Vec(v) => {
                    for s in v {
                        collect_texts(s, out);
                    }
                }
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        let mut app = quality_app(&ctx);
        app.stream_menu.open = true;
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 800.0));
        for tab in MenuTab::ALL {
            app.stream_menu.active_tab = tab;
            app.stream_menu.anchor = egui::pos2(1200.0, 44.0);
            let mut regions = Vec::new();
            // First frame completes egui::Area sizing pass; second frame renders visible shapes.
            let mut output = Default::default();
            for _ in 0..2 {
                output = ctx.run(
                    egui::RawInput { screen_rect: Some(screen), ..Default::default() },
                    |ctx| {
                        regions = app.stream_controls(ctx);
                    },
                );
            }
            assert!(!regions.is_empty(), "control center panel must register its region for tab {tab:?}");
            let mut texts = Vec::new();
            for cs in &output.shapes {
                collect_texts(&cs.shape, &mut texts);
            }
            assert!(texts.iter().any(|s| s == "消息"), "quick tile 消息 missing on {tab:?}, got: {texts:?}");
            assert!(texts.iter().any(|s| s == "画面"), "tab 画面 missing on {tab:?}");
            assert!(texts.iter().any(|s| s == "输入"), "tab 输入 missing on {tab:?}");
            assert!(texts.iter().any(|s| s == "安全"), "tab 安全 missing on {tab:?}");
            assert!(texts.iter().any(|s| s == "工具"), "tab 工具 missing on {tab:?}");
        }
    }
}
