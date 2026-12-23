//! Product identity and the local About window.
use eframe::egui;

pub const NAME: &str = "Eclipse";
pub const TAGLINE: &str = "远端，如在眼前";
pub const REPOSITORY: &str = "https://github.com/TheRainstorm/eclipse";
const ICON_PNG: &[u8] = include_bytes!("../../../assets/branding/eclipse-256.png");

pub fn window_icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(ICON_PNG).expect("embedded Eclipse icon must be a valid PNG")
}

pub fn paint_logo(painter: &egui::Painter, rect: egui::Rect) {
    let texture = logo_texture(painter.ctx());
    let square = egui::Rect::from_center_size(
        rect.center(),
        egui::Vec2::splat(rect.width().min(rect.height())),
    );
    let mut mark = egui::epaint::RectShape::filled(square, square.width() * 0.24, egui::Color32::WHITE);
    mark.fill_texture_id = texture.id();
    mark.uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
    painter.add(mark);
}

pub fn logo_texture(ctx: &egui::Context) -> egui::TextureHandle {
    let id = egui::Id::new("eclipse-brand-texture");
    ctx
        .data_mut(|data| data.get_temp::<egui::TextureHandle>(id))
        .unwrap_or_else(|| {
            let image = window_icon();
            let texture = ctx.load_texture(
                "eclipse-brand",
                egui::ColorImage::from_rgba_unmultiplied(
                    [image.width as usize, image.height as usize],
                    &image.rgba,
                ),
                egui::TextureOptions::LINEAR,
            );
            ctx.data_mut(|data| data.insert_temp(id, texture.clone()));
            texture
        })
}

impl super::App {
    pub(super) fn local_dialog_open(&self) -> bool {
        self.stream_settings_open || self.about_open || self.onboarding_open || self.native_ui.open || self.native_host.open || self.lan.host.open || self.connection_details_open || self.workspace.pairing_visible || self.virtual_display.open || self.port_forward_open || self.pending_power_confirm.is_some() || self.stream_center.expanded()
    }

    pub(super) fn open_about(&mut self) {
        self.about_open = true;
        self.stream_menu.open = false;
        self.displays.menu_open = false;
        self.context.memory_mut(|memory| memory.close_popup());
        self.release_all_keys();
        self.release_pointer_capture(&self.context.clone());
    }

    pub(super) fn about_content(&mut self, ui: &mut egui::Ui) {
        ui.add_space(12.0);
        ui.vertical_centered(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(64.0), egui::Sense::hover());
            super::ui::logo(ui.painter(), rect);
            ui.heading(NAME);
            ui.label(TAGLINE);
            ui.add_space(8.0);
            ui.label(uu_i18n::text("开源的 Windows / Linux 远程串流客户端"));
        });
        ui.add_space(12.0);
        ui.separator();
        egui::Grid::new("about-details").spacing([24.0, 10.0])
            .max_col_width((ui.available_width() - 100.0).max(140.0)).show(ui, |ui| {
            ui.label(uu_i18n::text("版本"));
            ui.label(env!("CARGO_PKG_VERSION"));
            ui.end_row();
            ui.label(uu_i18n::text("构建"));
            ui.add(egui::Label::new(&self.build_label).wrap());
            ui.end_row();
            ui.label(uu_i18n::text("构建时间"));
            ui.label(super::build_info::built_at());
            ui.end_row();
            ui.label(uu_i18n::text("平台"));
            ui.label(format!("{} / {}", std::env::consts::OS, std::env::consts::ARCH));
            ui.end_row();
            ui.label(uu_i18n::text("维护者"));
            ui.label("TheRainstorm");
            ui.end_row();
            ui.label(uu_i18n::text("开源许可"));
            ui.label(env!("CARGO_PKG_LICENSE"));
            ui.end_row();
        });
        ui.add_space(12.0);
        ui.hyperlink_to("GitHub · Eclipse", REPOSITORY);
        ui.add_space(8.0);
        if ui.add(crate::theme::secondary_button(uu_i18n::text("复制版本信息"))).clicked() {
            ui.ctx().copy_text(format!("{}\n{} / {}\n{REPOSITORY}",
                super::build_info::version_tooltip(&self.build_label),std::env::consts::OS,std::env::consts::ARCH));
        }
        if self.stream_target.is_none() && self.workspace_tabs.is_none() {
            ui.add_space(12.0);
            if self.software_updates.show(ui, &mut self.preferences.update) {
                self.settings_draft.update = self.preferences.update.clone();
                if self.preferences.update.validate().is_ok() {
                    self.persist_preferences();
                }
            }
        }
    }

    pub(super) fn about_ui(&mut self, ctx: &egui::Context) {
        if !self.about_open {
            return;
        }
        let mut open = true;
        crate::ui::back::window(ctx, "about-client", uu_i18n::format!("关于 {NAME}"), &mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(400.0_f32.min((ctx.screen_rect().width() - 48.0).max(260.0)))
            .max_width((ctx.screen_rect().width() - 40.0).max(260.0))
            .default_height((ctx.screen_rect().height() - 100.0).clamp(180.0, 600.0))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height((ctx.screen_rect().height() - 100.0).max(120.0))
                    .show(ui, |ui| self.about_content(ui));
            });
        self.about_open = open;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn embedded_icon_decodes_and_survives_repeated_context_frames() {
        let icon = super::window_icon();
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        let ctx = eframe::egui::Context::default();
        for _ in 0..2 {
            let output = ctx.run(Default::default(), |ctx| {
                super::paint_logo(
                    &ctx.debug_painter(),
                    eframe::egui::Rect::from_min_size(
                        eframe::egui::Pos2::ZERO,
                        eframe::egui::Vec2::splat(32.0),
                    ),
                );
            });
            assert!(!output.shapes.is_empty());
        }
    }
}
