//! Compact connection chrome. Source pills select displays; closing ends only
//! the owning connection. All operations are queued for the workspace owner.
use crate::stream_workspace::{Action, Drag, DragScreen, Group, Tabs};
use eframe::egui::{self, Color32, Rect, Response, Sense, Stroke};

const HEIGHT: f32 = crate::theme::TOOLBAR_HEIGHT + 4.;

/// Hit regions belong to the frame in which they were painted. Native-window
/// tests use the same controls as people, including the actual popup buttons.
#[derive(Clone)]
pub(super) struct StripRects {
    #[cfg(test)]
    pub bounds: Rect,
    #[cfg(test)]
    pub devices: Vec<(u64, Rect)>,
    #[cfg(test)]
    pub groups: Vec<(u64, Rect)>,
    #[cfg(test)]
    pub screens: Vec<(u64, i32, Rect)>,
    #[cfg(test)]
    pub view_screens:Vec<(u64,Rect)>,
    #[cfg(test)]
    pub close: Vec<(u64, Rect)>,
    #[cfg(test)]
    pub create: Vec<(u64, Rect)>,
    #[cfg(test)]
    pub blank: Option<Rect>,
    #[cfg(test)]
    pub detach: Vec<(u64, Rect)>,
    #[cfg(test)]
    pub merge: Vec<(u64, Rect)>,
    #[cfg(test)]
    pub disconnect: Vec<(u64, Rect)>,
    #[cfg(test)]
    pub open_display: Vec<(u64, i32, Rect)>,
}
impl Default for StripRects {
    fn default() -> Self {
        Self {
            #[cfg(test)] bounds: Rect::NOTHING,
            #[cfg(test)] devices: vec![],
            #[cfg(test)] groups: vec![],
            #[cfg(test)] screens: vec![],
            #[cfg(test)] view_screens:vec![],
            #[cfg(test)] close: vec![],
            #[cfg(test)] create: vec![],
            #[cfg(test)] blank: None,
            #[cfg(test)] detach: vec![],
            #[cfg(test)] merge: vec![],
            #[cfg(test)] disconnect: vec![],
            #[cfg(test)] open_display: vec![],
        }
    }
}
macro_rules! record {
    ($rects:ident.$field:ident, $value:expr) => {
        #[cfg(test)] { $rects.$field.push($value); }
    };
}

fn label(ui: &mut egui::Ui, text: &str, selected: bool, device: bool, width_limit: f32) -> Response {
    let color = crate::theme::tab_text_color(ui.visuals(),selected);
    let mut font=if device {crate::theme::device_title_font(ui)}else{egui::TextStyle::Button.resolve(ui.style())};
    if !device {font.size=12.;}
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font.clone(), color);
    let leading = if device { 22. } else { 0. };
    // Give each title its measured width. The scroll viewport, rather than a
    // short fixed cap, limits how much of one long label can be shown at once.
    let width=if device {(galley.size().x+leading+16.).max(70.)}
        else {(galley.size().x+20.).clamp(110.,300.)}.min(width_limit);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, crate::theme::TOOLBAR_HEIGHT), Sense::click_and_drag());
    let face=crate::theme::paint_tab(ui,&response,selected,"");
    // Drag/hit ownership remains the stable slot; glyphs follow its painted face.
    if device {
        uu_plugin_sdk::ui::icon(ui.painter(), Rect::from_center_size(egui::pos2(face.left()+12.,face.center().y), egui::vec2(18.,18.)), uu_plugin_sdk::ui::Icon::Desktop, color);
    }
    let text_rect = Rect::from_min_max(egui::pos2(face.left()+8.+leading,face.top()),egui::pos2(face.right()-6.,face.bottom()));
    let galley = if galley.size().x>text_rect.width() {
        let mut job=egui::text::LayoutJob::simple_singleline(text.to_owned(),font,color);
        job.wrap.max_width=text_rect.width();
        job.wrap.max_rows=1;
        ui.painter().layout_job(job)
    } else { galley };
    let position = egui::pos2(text_rect.left(), face.center().y - galley.size().y/2.);
    ui.painter().with_clip_rect(text_rect.intersect(ui.clip_rect())).galley(position, galley, color);
    response.on_hover_text(text)
}

#[derive(Clone, Copy)]
enum Control { Add }
fn control(ui: &mut egui::Ui, kind: Control, enabled: bool) -> Response {
    let enabled=enabled&&ui.is_enabled();
    let response=ui.add_enabled(enabled,crate::theme::toolbar_button("",crate::theme::ButtonKind::Ghost).min_size(egui::vec2(crate::theme::TOOLBAR_FACE,crate::theme::TOOLBAR_FACE)));
    let rect=crate::theme::toolbar_face_rect(ui,&response);
    let hovered = enabled && (response.hovered() || response.is_pointer_button_down_on());
    let color = if !enabled { crate::theme::palette(ui.visuals()).muted }
        else if hovered { match kind { Control::Add => crate::theme::palette(ui.visuals()).accent } }
        else { crate::theme::palette(ui.visuals()).muted };
    let fill = if enabled&&response.is_pointer_button_down_on(){crate::theme::palette(ui.visuals()).pressed}else if hovered { match kind {
        Control::Add => crate::theme::palette(ui.visuals()).tint,
    }} else { Color32::TRANSPARENT };
    if hovered {ui.painter().rect_filled(rect,12.,fill);}
    let center=rect.center();
    let stroke=Stroke::new(1.5,color);
    match kind {
        Control::Add => {
            ui.painter().line_segment([center-egui::vec2(4.5,0.),center+egui::vec2(4.5,0.)],stroke);
            ui.painter().line_segment([center-egui::vec2(0.,4.5),center+egui::vec2(0.,4.5)],stroke);
        },

    }
    response
}

fn connection_menu(ui: &mut egui::Ui, group: &Group, screen:bool, actions: &mut Vec<Action>, _rects: &mut StripRects) {
    crate::theme::compact_menu_style(ui);
    ui.set_min_width(180.);
    if screen {
        let detach=crate::theme::menu_action(ui,group.can_detach,uu_i18n::text("移到独立窗口"));
        record!(_rects.detach,(group.command_session(),detach.rect));
        if detach.clicked() {actions.push(Action::Detach(group.command_session()));ui.close_menu();}
        let merge=crate::theme::menu_action(ui,group.can_merge,uu_i18n::text("合并到原本窗口"));
        record!(_rects.merge,(group.command_session(),merge.rect));
        if merge.clicked() {actions.push(Action::Merge(group.command_session()));ui.close_menu();}
    } else {
        let merge=crate::theme::menu_action(ui,group.can_merge,uu_i18n::text("合并所有显示器到原窗口"));
        record!(_rects.merge,(group.command_session(),merge.rect));
        if merge.clicked() {actions.push(Action::MergeGroup(group.command_session()));ui.close_menu();}
    }
    ui.separator();
    let disconnect=crate::theme::menu_action(ui,true,uu_i18n::text("断开此会话"));
    record!(_rects.disconnect,(group.command_session(),disconnect.rect));
    if disconnect.clicked() { actions.push(if screen{Action::Close(group.command_session())}else{Action::CloseGroup(group.command_session())}); ui.close_menu(); }
}

pub(super) fn local_mode_unavailable() -> &'static str {
    uu_i18n::text("无法读取当前屏幕的分辨率和刷新率，请选择已保存的规格。")
}

pub(super) fn source_menu(tabs:&Tabs,group:&Group,ui:&mut egui::Ui,actions:&mut Vec<Action>) {
    display_sources(tabs,group,ui,actions,true);
}
pub(super) fn clone_displays_hint() -> &'static str {
    uu_i18n::text("每块本地屏幕打开一路全屏串流。优先匹配分辨率和刷新率，缺少匹配时创建临时屏。")
}

pub(super) fn display_sources(tabs:&Tabs,group:&Group,ui:&mut egui::Ui,actions:&mut Vec<Action>,open_modes:bool) {
    use crate::stream_workspace::SourceKind;
    crate::theme::compact_menu_style(ui);
    if open_modes {ui.set_min_width((ui.ctx().screen_rect().width()-32.).clamp(220.,440.));}
    if group.can_clone_displays {
        if crate::theme::menu_action(ui, true, uu_i18n::text("克隆远端多屏幕"))
            .on_hover_text(clone_displays_hint()).clicked() {
            actions.push(Action::CloneLocalDisplays(group.command_session()));
            ui.close_menu();
        }
        ui.separator();
    }
    let sources=tabs.sources.iter().find(|(id,_)|*id==group.id).map(|(_,s)|s.as_slice()).unwrap_or_default();
    for (managed,label) in [(false,"已有显示器"),(true,"Eclipse 显示器")] {
        let rows:Vec<_>=sources.iter().filter(|s|s.active&&(s.kind!=SourceKind::Existing)==managed).collect();
        if rows.is_empty(){continue;}
        ui.label(egui::RichText::new(uu_i18n::text(label)).small().weak());
        for source in rows {
            ui.horizontal_wrapped(|ui| {
                let enabled=source.active&&(!source.owned||(!open_modes&&source.current_view.is_some()));
                ui.add_enabled_ui(enabled,|ui| {
                    let width=if open_modes{180.}else{(ui.available_width()-if source.managed.is_some(){52.}else{0.}).max(90.)};
                    let title=ui.add_sized([width,24.],egui::Button::new(&source.label).frame(false)
                        .selected(!open_modes&&source.current_view==Some(tabs.active)));
                    if title.clicked() {
                        actions.push(if !open_modes&&source.current_view.is_some(){Action::Select(source.current_view.unwrap(),None)}
                            else{Action::OpenSource{session:group.command_session(),source:source.id,new_window:false}});
                        ui.close_menu();
                    }
                    if open_modes {for (label,new_window) in [("当前窗口",false),("独立窗口",true)] {
                        if ui.add(crate::theme::secondary_button(uu_i18n::text(label)).small()).clicked() {
                            actions.push(Action::OpenSource{session:group.command_session(),source:source.id,new_window});ui.close_menu();
                        }
                    }}
                }).response.on_hover_text(if source.owned {uu_i18n::text("已由串流窗口拥有此显示器")}else if !source.active {uu_i18n::text("显示器当前未激活")}else{&source.label});
                if let Some(display)=source.managed {
                    if ui.add_enabled(source.removable&&!source.owned&&group.can_create_display,
                        crate::theme::secondary_button(uu_i18n::text("删除")).small())
                        .on_disabled_hover_text(uu_i18n::text("先关闭拥有此屏幕的串流；其他连接的临时屏由其所有者回收"))
                        .clicked() {
                        actions.push(Action::RemoveDisplay{session:group.creation_session(),display});ui.close_menu();
                    }
                }
            });
        }
    }

    ui.separator();
    let local_spec = if group.can_create_display {
        let hint = crate::window::virtual_display_local_mode_hint(ui.ctx(), ui.ctx().viewport_id());
        crate::virtual_display_presets::matching_local_spec(hint, tabs.presets.default_spec())
    } else { None };
    if group.can_create_display {
        if let Some(spec) = local_spec {
            ui.weak(uu_i18n::format!("按当前屏幕创建：{}", crate::virtual_display_presets::specification(spec)));
        } else {
            ui.weak(local_mode_unavailable());
        }
    }
    for (label, persistent) in [("新建临时虚拟显示器", false), ("新建持久虚拟显示器", true)] {
        let selected = crate::theme::menu_action(ui, local_spec.is_some(), uu_i18n::text(label)).clicked();
        if selected {
            let Some(spec) = tabs.local_creation_spec(ui.ctx()) else {
                ui.weak(local_mode_unavailable());
                continue;
            };
            let session = group.creation_session();
            actions.push(if persistent { Action::CreatePersistentDisplayWithSpec { session, spec } }
                else { Action::CreateDisplayWithSpec { session, spec } });
            ui.close_menu();
        }
    }
    if group.can_create_display {
        ui.menu_button(uu_i18n::text("按规格新建临时显示器"),|ui| {
            if let Some(spec)=crate::virtual_display_presets::create_menu(ui,&tabs.presets) {actions.push(Action::CreateDisplayWithSpec{session:group.creation_session(),spec});}
        });
        if crate::theme::menu_action(ui,true,uu_i18n::text("管理虚拟显示器")).clicked() {actions.push(Action::ManageDisplays(group.creation_session()));ui.close_menu();}
    }
}

fn insertion(ui: &egui::Ui, rect: Rect, after: bool) {
    let x=if after {rect.right()+1.} else {rect.left()-1.};
    ui.painter().line_segment([egui::pos2(x,rect.top()+3.),egui::pos2(x,rect.bottom()-3.)],Stroke::new(2.,crate::theme::palette(ui.visuals()).accent));
}

pub(super) fn show(tabs: &Tabs, ui: &mut egui::Ui, controls_width: f32) -> StripRects {
    tabs.local_ui.set(false);
    let width=(ui.available_width()-controls_width-ui.spacing().item_spacing.x).max(0.);
    // Keep the device name and its close control visible together.
    if width<124. {return StripRects::default();}
    let active_id=ui.make_persistent_id(("workspace-visible-device",ui.ctx().viewport_id()));
    let reveal_active=tabs.groups.iter().any(|group|group.contains(tabs.active)) && ui.ctx().data_mut(|data| {
        if data.get_temp::<u64>(active_id)==Some(tabs.active) {false}
        else {data.insert_temp(active_id,tabs.active);true}
    });
    let mut rects=StripRects::default();
    let mut actions=vec![];
    let _area=egui::ScrollArea::horizontal().id_salt("workspace-device-groups")
        .max_width(width).max_height(HEIGHT)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .auto_shrink([true,true]).show(ui,|ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing=egui::vec2(6.,0.);
                for group in &tabs.groups {
                    ui.push_id(group.id,|ui| {
                        let active=group.contains(tabs.active);
                        let frame=egui::Frame::none().fill(if active {crate::theme::palette(ui.visuals()).card} else {crate::theme::palette(ui.visuals()).card.gamma_multiply(0.55)})
                            .rounding(8.).stroke(Stroke::new(0.75,crate::theme::palette(ui.visuals()).border))
                            .inner_margin(egui::Margin::symmetric(4.,2.));
                        let response=frame.show(ui,|ui| {
                            ui.horizontal_centered(|ui| {
                                ui.spacing_mut().item_spacing=egui::vec2(2.,0.);
                                let name=label(ui,&group.name,active,true,(width-crate::theme::TOOLBAR_HEIGHT-14.).max(70.));
                                record!(rects.devices,(group.id,name.rect));
                                name.dnd_set_drag_payload(Drag(group.command_session()));
                                if name.clicked() { actions.push(group.activate()); }
                                if name.dragged() { ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing); }
                                name.context_menu(|ui|connection_menu(ui,group,false,&mut actions,&mut rects));
                                if name.context_menu_opened() { tabs.local_ui.set(true); }
                                // Reveal the connection header once per activation. Its
                                // sources can be wider than the viewport; preserve
                                // manual scrolling after revealing the name once.
                                if active && reveal_active {name.scroll_to_me(None);}
                                if !group.screens.is_empty() {
                                    let (divider,_)=ui.allocate_exact_size(egui::vec2(7.,22.),Sense::hover());
                                    ui.painter().line_segment([divider.center()-egui::vec2(0.,6.),divider.center()+egui::vec2(0.,6.)],Stroke::new(1.,crate::theme::palette(ui.visuals()).border));
                                }
                                for (screen,text) in &group.screens {
                                    let response=label(ui,text,active && group.selected==Some(*screen),false,(width-12.).max(72.));
                                    record!(rects.screens,(group.id,*screen,response.rect));
                                    if response.clicked() { actions.push(group.screen_action(*screen)); }
                                    if let Some(view)=group.view_group(*screen).or_else(||group.fixed_view.then(||group.clone())) {
                                        response.context_menu(|ui|connection_menu(ui,&view,true,&mut actions,&mut rects));
                                    } else if group.can_open_displays {
                                        response.context_menu(|ui| {
                                            let open=ui.add_enabled(group.can_open_display(*screen),crate::theme::ghost_button(uu_i18n::text("在独立窗口中打开")))
                                                .on_disabled_hover_text(uu_i18n::text("已在独立窗口中"));
                                            record!(rects.open_display,(group.id,*screen,open.rect));
                                            if open.clicked() { actions.push(Action::OpenDisplay{session:group.id,screen:*screen}); ui.close_menu(); }
                                        });
                                    }
                                    if response.context_menu_opened() { tabs.local_ui.set(true); }
                                    let view_id=group.view_session(*screen).unwrap_or(group.id);
                                    record!(rects.view_screens,(view_id,response.rect));
                                    response.dnd_set_drag_payload(DragScreen{session:view_id,screen:*screen});
                                    if let Some(drag)=response.dnd_hover_payload::<DragScreen>().filter(|d|d.session!=view_id) {
                                        let after=ui.input(|i|i.pointer.hover_pos().is_some_and(|p|p.x>response.rect.center().x));
                                        insertion(ui,response.rect,after);
                                        if response.dnd_release_payload::<DragScreen>().is_some() {actions.push(Action::MoveView{source:drag.session,target:view_id,after});}
                                    }

                                }
                                if group.can_open_displays || group.can_create_display {
                                    let add=control(ui,Control::Add,group.can_open_displays||group.can_create_display)
                                        .on_hover_text(uu_i18n::text("打开空闲显示器；右键选择显示器或新建虚拟显示器"));
                                    record!(rects.create,(group.id,add.rect));
                                    if add.clicked() {
                                        actions.push(Action::AddDisplay {
                                            session: group.command_session(),
                                            creation_spec: tabs.local_creation_spec(ui.ctx()),
                                        });
                                    }
                                    add.context_menu(|ui|source_menu(tabs,group,ui,&mut actions));
                                    if add.context_menu_opened() {tabs.local_ui.set(true);}
                                }
                            });
                        }).response;
                        record!(rects.groups,(group.id,response.rect));
                        if let Some(drag)=response.dnd_hover_payload::<Drag>().filter(|drag|drag.0!=group.id) {
                            let after=ui.input(|i|i.pointer.hover_pos().is_some_and(|p|p.x>response.rect.center().x));
                            insertion(ui,response.rect,after);
                            if response.dnd_release_payload::<Drag>().is_some() {actions.push(Action::Reorder{source:drag.0,target:group.id,after});}
                        }
                        if let Some(drag)=response.dnd_hover_payload::<DragScreen>() {
                            if response.dnd_release_payload::<DragScreen>().is_some() {actions.push(Action::MoveView{source:drag.session,target:group.command_session(),after:true});}
                        }
                    });
                }
            });
        });
    #[cfg(test)] {rects.bounds=_area.inner_rect;}
    tabs.actions.borrow_mut().extend(actions);
    let outside=ui.input(|i|i.pointer.any_released()&&i.pointer.hover_pos().is_none_or(|p|!i.screen_rect().contains(p)));
    if outside {
        let payload=egui::DragAndDrop::payload::<Drag>(ui.ctx()).map(|d|(d.0,true))
            .or_else(||egui::DragAndDrop::payload::<DragScreen>(ui.ctx()).map(|d|(d.session,false)));
        if let Some((source,group))=payload {
            tabs.actions.borrow_mut().push(Action::Drop{source,group,point:crate::platform::Platform::pointer_screen_position()});
            egui::DragAndDrop::clear_payload(ui.ctx());
        }
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn display_menu_uses_current_device_views_and_queues_manual_display_removal() {
        use crate::stream_workspace::{SourceChoice,SourceKind};
        let ctx=egui::Context::default();crate::setup_style(&ctx);
        let lease=uu_core::virtual_display::LeaseId(uuid::Uuid::new_v4());
        let group=Group{last_session:1,members:vec![1],views:vec![],id:1,name:"Current device".into(),screens:vec![],selected:None,
            can_open_displays:true,can_clone_displays:false,can_create_display:true,can_detach:false,fixed_view:true,can_merge:false};
        let tabs=Tabs{audio_groups:Default::default(),sources:vec![(1,vec![
            SourceChoice{id:10,label:"Current owned display".into(),kind:SourceKind::Existing,active:true,owned:true,current_view:Some(1),managed:None,removable:false},
            SourceChoice{id:11,label:"Unused manual display".into(),kind:SourceKind::Persistent,active:true,owned:false,current_view:None,managed:Some(lease),removable:true},
            SourceChoice{id:12,label:"Retired pool target".into(),kind:SourceKind::Existing,active:false,owned:false,current_view:None,managed:None,removable:false},
        ]),(2,vec![SourceChoice{id:20,label:"Another device display".into(),kind:SourceKind::Existing,active:true,owned:false,current_view:None,managed:None,removable:false}])],
            modal:Default::default(),presets:Default::default(),groups:vec![group.clone()],active:1,actions:Default::default(),local_ui:Default::default()};
        let actions=std::cell::RefCell::new(Vec::new());
        let render=|events|ctx.run(egui::RawInput{events,screen_rect:Some(Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(560.,700.))),..Default::default()},|ctx| {
            egui::CentralPanel::default().show(ctx,|ui|display_sources(&tabs,&group,ui,&mut actions.borrow_mut(),false));
        });
        fn position(shape:&egui::Shape,label:&str)->Option<egui::Pos2>{match shape {
            egui::Shape::Text(t) if t.galley.text()==label=>Some(t.pos+t.galley.rect.center().to_vec2()),
            egui::Shape::Vec(shapes)=>shapes.iter().find_map(|s|position(s,label)),_=>None,
        }}
        let locate=|label|render(vec![]).shapes.iter().find_map(|s|position(&s.shape,label));
        assert!(locate(uu_i18n::text("已有显示器")).is_some());
        assert!(locate(uu_i18n::text("物理显示器")).is_none());
        assert!(locate("Another device display").is_none());
        assert!(locate("Retired pool target").is_none(),"inactive setup outputs are not menu choices");
        let click=|pos| {
            let event=|pressed|egui::Event::PointerButton{pos,button:egui::PointerButton::Primary,pressed,modifiers:Default::default()};
            render(vec![egui::Event::PointerMoved(pos),event(true)]);render(vec![event(false)]);
        };
        assert!(locate(local_mode_unavailable()).is_some());
        click(locate(uu_i18n::text("新建临时虚拟显示器")).unwrap());
        click(locate(uu_i18n::text("新建持久虚拟显示器")).unwrap());
        assert!(actions.borrow().is_empty(), "no default mode can be requested without a local monitor mode");
        assert!(locate(uu_i18n::text("按规格新建临时显示器")).is_some());
        click(locate("Current owned display").unwrap());assert_eq!(&*actions.borrow(),&[Action::Select(1,None)]);
        actions.borrow_mut().clear();click(locate(uu_i18n::text("删除")).unwrap());
        assert_eq!(&*actions.borrow(),&[Action::RemoveDisplay{session:1,display:lease}]);
    }
    fn frame(ctx:&egui::Context,tabs:&Tabs,time:f64,width:f32,controls:f32,events:Vec<egui::Event>)->StripRects {
        let mut rects=StripRects::default();
        let _=ctx.run(egui::RawInput {
            screen_rect:Some(Rect::from_min_size(egui::Pos2::ZERO,egui::vec2(width,80.))),
            time:Some(time),events,..Default::default()
        },|ctx| {
            egui::CentralPanel::default().show(ctx,|ui| {
                ui.horizontal_centered(|ui| {rects=show(tabs,ui,controls);});
            });
        });
        rects
    }
    fn header(rects:&StripRects,id:u64)->Rect {
        rects.devices.iter().find(|item|item.0==id).unwrap().1
    }
    #[test]
    fn active_connection_reveals_its_header_once_and_preserves_manual_scroll() {
        let ctx=egui::Context::default();
        ctx.style_mut(|style|style.scroll_animation=egui::style::ScrollAnimation::none());
        let mut tabs=Tabs {audio_groups:Default::default(),sources:vec![],modal:Default::default(),presets:Default::default(),
            groups:(1..=4).map(|id|Group {last_session:id,members:vec![],views:vec![],
                id,name:format!("Generated computer {id} with a long title"),
                screens:vec![(1,"Main display".into()),(2,"Temporary virtual display".into())],
                selected:Some(1),can_open_displays:true,can_clone_displays:false,can_create_display:true,can_detach:true,fixed_view:false,can_merge:false,
            }).collect(),
            active:1,actions:Default::default(),local_ui:Default::default(),
        };
        frame(&ctx,&tabs,0.,440.,140.,vec![]);
        let before=frame(&ctx,&tabs,0.2,440.,140.,vec![]);
        assert!(header(&before,4).left()>before.bounds.right());
        tabs.active=4;
        frame(&ctx,&tabs,0.4,440.,140.,vec![]);
        frame(&ctx,&tabs,0.6,440.,140.,vec![]);
        let revealed=frame(&ctx,&tabs,0.8,440.,140.,vec![]);
        assert!(revealed.bounds.contains_rect(header(&revealed,4)),"active name and close must both be visible: {:?}",header(&revealed,4));
        let events=vec![egui::Event::PointerMoved(revealed.bounds.center()),egui::Event::MouseWheel {
            unit:egui::MouseWheelUnit::Point,delta:egui::vec2(10000.,0.),modifiers:Default::default(),
        }];
        frame(&ctx,&tabs,1.,440.,140.,events);
        let mut manual=frame(&ctx,&tabs,1.2,440.,140.,vec![]);
        for index in 0..8 {manual=frame(&ctx,&tabs,1.4+index as f64*0.2,440.,140.,vec![]);}
        assert!(header(&manual,4).left()>manual.bounds.right(),"the active tab must not pull manual scrolling back");
        tabs.groups[3].selected=Some(2);
        let source_changed=frame(&ctx,&tabs,3.,440.,140.,vec![]);
        assert_eq!(header(&source_changed,4),header(&manual,4));
        // Even a viewport just above the strip threshold keeps name + close
        // together; the title is elided before the close control is clipped.
        tabs.active=3;
        // Forty-point close controls raise the minimum header width.
        // Keep this case just above that threshold, not below the strip guard.
        frame(&ctx,&tabs,3.2,320.,170.,vec![]);
        frame(&ctx,&tabs,3.4,320.,170.,vec![]);
        let narrow=frame(&ctx,&tabs,3.6,320.,170.,vec![]);
        assert!(narrow.bounds.contains_rect(header(&narrow,3)));
        assert!(tabs.actions.borrow().is_empty());
    }
    #[test]
    fn readable_fixed_source_activates_its_connection_and_routes_the_real_window_menu() {
        let ctx=egui::Context::default();
        let name="Generated workstation with a descriptive name";
        let source="Display 12 (VDD by MTT DISPLAY16)";
        let mut tabs=Tabs {audio_groups:Default::default(),sources:vec![],modal:Default::default(),presets:Default::default(),
            groups:vec![Group{last_session:1,members:vec![],views:vec![],id:1,name:name.into(),screens:vec![(12,source.into())],selected:Some(12),
                can_open_displays:false,can_clone_displays:false,can_create_display:true,can_detach:false,fixed_view:true,can_merge:true}],
            active:1,actions:Default::default(),local_ui:Default::default(),
        };
        let rects=frame(&ctx,&tabs,0.,1100.,180.,vec![]);
        let text_width=|text:&str,size:f32|ctx.fonts(|fonts|fonts.layout_no_wrap(text.into(),egui::FontId::proportional(size),Color32::WHITE).size().x);
        assert!(rects.devices[0].1.width()+0.1>=text_width(name,12.5)+38.);
        assert!(rects.screens[0].2.width()>=text_width(source,12.)+16. && rects.screens[0].2.width()<=300.1,"source captions get their measured width up to a readable cap");
        assert!(rects.close.is_empty(),"the hostname has no inline disconnect action");
        assert_eq!(rects.create.len(),1,"a fixed view retains its independent virtual-display creation entry");
        let point=rects.screens[0].2.center();
        let button=|point,button,pressed|vec![egui::Event::PointerMoved(point),egui::Event::PointerButton{pos:point,button,pressed,modifiers:Default::default()}];
        frame(&ctx,&tabs,0.2,1100.,180.,button(point,egui::PointerButton::Primary,true));
        frame(&ctx,&tabs,0.4,1100.,180.,button(point,egui::PointerButton::Primary,false));
        assert!(matches!(&tabs.actions.borrow()[..],[Action::Select(1,None)]),"fixed source must select the connection without requesting a display switch");
        tabs.actions.borrow_mut().clear();
        frame(&ctx,&tabs,0.6,1100.,180.,button(point,egui::PointerButton::Secondary,true));
        frame(&ctx,&tabs,0.8,1100.,180.,button(point,egui::PointerButton::Secondary,false));
        let popup=frame(&ctx,&tabs,1.,1100.,180.,vec![]);
        assert_eq!(popup.merge.len(),1);assert_eq!(popup.detach.len(),1);
        let disabled=popup.detach[0].1.center();
        frame(&ctx,&tabs,1.05,1100.,180.,button(disabled,egui::PointerButton::Primary,true));
        frame(&ctx,&tabs,1.1,1100.,180.,button(disabled,egui::PointerButton::Primary,false));
        assert!(tabs.actions.borrow().is_empty(),"a lone view cannot detach into an empty replacement window");
        let merge=popup.merge[0].1.center();
        frame(&ctx,&tabs,1.2,1100.,180.,button(merge,egui::PointerButton::Primary,true));
        frame(&ctx,&tabs,1.4,1100.,180.,button(merge,egui::PointerButton::Primary,false));
        assert!(matches!(&tabs.actions.borrow()[..],[Action::Merge(1)]));
        tabs.actions.borrow_mut().clear();
        // Moving into the surviving window changes ownership, not the source.
        tabs.groups[0].can_merge=false;tabs.groups[0].can_detach=true;
        frame(&ctx,&tabs,1.6,1100.,180.,button(point,egui::PointerButton::Secondary,true));
        frame(&ctx,&tabs,1.8,1100.,180.,button(point,egui::PointerButton::Secondary,false));
        let home=frame(&ctx,&tabs,2.,1100.,180.,vec![]);
        assert_eq!(home.merge.len(),1);assert_eq!(home.detach.len(),1);
    }
}
