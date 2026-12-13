//! Named creation specifications belong to application preferences. Selecting a
//! preset creates a new display; editing presets never mutates a live display.
use eframe::egui;
use serde::{Deserialize, Serialize};
use uu_core::virtual_display::Spec;
use uuid::Uuid;

const MAX_PRESETS: usize = 32;
const NAME_LIMIT: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preset {
    pub id: Uuid,
    pub name: String,
    pub spec: Spec,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Presets {
    pub items: Vec<Preset>,
    pub default: Uuid,
}
impl Default for Presets {
    fn default() -> Self {
        Self {
            items: [
                (1, "1080p 60 Hz", 1920, 1080),
                (2, "1440p 60 Hz", 2560, 1440),
                (3, "4K 60 Hz", 3840, 2160),
            ]
            .into_iter()
            .map(|(id, name, width, height)| Preset {
                id: Uuid::from_u128(id),
                name: name.into(),
                spec: Spec {
                    width,
                    height,
                    refresh_millihz: 60_000,
                    hdr: false,
                },
            })
            .collect(),
            default: Uuid::from_u128(1),
        }
    }
}
fn valid_spec(spec: Spec) -> bool {
    // Keep the UI and the host's actual virtual-display contract in agreement.
    // The driver still makes the final mode-support decision.
    spec.validate().is_ok()
}

/// Match the physical monitor of the initiating client viewport, not its
/// logical window dimensions or the negotiated video resolution/frame rate.
/// Preserve the target's other display attributes and never invent a mode
/// when the platform has not supplied both measurements.
pub(super) fn matching_local_spec(
    local: uu_core::client_settings::LocalDisplay,
    base: Spec,
) -> Option<Spec> {
    let [width, height] = local.size?;
    let refresh_millihz = local.refresh_millihz?;
    let spec = Spec {
        width,
        height,
        refresh_millihz,
        ..base
    };
    valid_spec(spec).then_some(spec)
}
impl Presets {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.items.is_empty() && self.items.len() <= MAX_PRESETS,
            "{}",
            uu_i18n::text("虚拟显示器规格需要保留 1–32 项")
        );
        let mut ids = std::collections::HashSet::new();
        let mut names = std::collections::HashSet::new();
        for preset in &self.items {
            anyhow::ensure!(
                !preset.id.is_nil() && ids.insert(preset.id),
                "{}",
                uu_i18n::text("虚拟显示器规格标识无效或重复")
            );
            anyhow::ensure!(
                !preset.name.trim().is_empty()
                    && preset.name.chars().count() <= NAME_LIMIT
                    && !preset.name.chars().any(char::is_control),
                "{}",
                uu_i18n::text("虚拟显示器规格名称须为 1–64 个可见字符")
            );
            anyhow::ensure!(
                names.insert(preset.name.trim().to_lowercase()),
                "{}",
                uu_i18n::text("虚拟显示器规格名称不能重复")
            );
            anyhow::ensure!(
                valid_spec(preset.spec),
                "{}",
                uu_i18n::text("虚拟显示器规格的分辨率或刷新率超出支持范围")
            );
        }
        anyhow::ensure!(
            ids.contains(&self.default),
            "{}",
            uu_i18n::text("请选择一个有效的默认虚拟显示器规格")
        );
        Ok(())
    }
    pub fn default_spec(&self) -> Spec {
        self.items
            .iter()
            .find(|p| p.id == self.default && valid_spec(p.spec))
            .or_else(|| self.items.iter().find(|p| valid_spec(p.spec)))
            .map(|p| p.spec)
            .unwrap_or_default()
    }
    fn remove(&mut self, id: Uuid) {
        if self.items.len() <= 1 {
            return;
        }
        self.items.retain(|p| p.id != id);
        if self.default == id {
            self.default = self.items[0].id;
        }
    }
    fn add(&mut self) {
        if self.items.len() >= MAX_PRESETS {
            return;
        }
        let spec = self.default_spec();
        let base = uu_i18n::text("自定义规格");
        let name = (1..)
            .map(|number| format!("{base} {number}"))
            .find(|name| {
                !self
                    .items
                    .iter()
                    .any(|p| p.name.trim().eq_ignore_ascii_case(name))
            })
            .unwrap();
        self.items.push(Preset {
            id: Uuid::new_v4(),
            name,
            spec,
        });
    }
}
pub(super) fn specification(spec: Spec) -> String {
    let hz = if spec.refresh_millihz % 1000 == 0 {
        (spec.refresh_millihz / 1000).to_string()
    } else {
        format!("{:.3}", spec.refresh_millihz as f64 / 1000.)
            .trim_end_matches('0')
            .to_owned()
    };
    format!(
        "{} × {} · {hz} Hz{}",
        spec.width,
        spec.height,
        if spec.hdr { " · HDR" } else { "" }
    )
}
/// Entries for the existing '+' context menu. The caller owns dispatching the
/// selected specification through the same connection-creation action.
pub fn create_menu(ui: &mut egui::Ui, presets: &Presets) -> Option<Spec> {
    ui.weak(uu_i18n::text("按规格新建虚拟显示器"));
    let mut selected = None;
    for preset in &presets.items {
        let label = format!(
            "{}{}\n{}",
            preset.name,
            if preset.id == presets.default {
                format!(" · {}", uu_i18n::text("默认"))
            } else {
                String::new()
            },
            specification(preset.spec)
        );
        if ui
            .add_enabled(valid_spec(preset.spec), crate::theme::secondary_button(label))
            .clicked()
        {
            selected = Some(preset.spec);
            ui.close_menu();
        }
    }
    selected
}

/// Compact live-display row. Existing uncommon modes remain visible, while
/// the common choices stay one click away without manual number entry.
pub(super) fn display_spec_row(ui:&mut egui::Ui,spec:&mut Spec)->bool {
    let before=*spec;
    spec_controls(ui,spec,true);
    *spec!=before
}

/// One editor for creation presets and existing host-owned displays. Common
/// modes are conveniences; arbitrary valid modes and fractional Hz survive.
pub(super) fn spec_editor(ui:&mut egui::Ui,spec:&mut Spec) {
    spec_controls(ui,spec,false);
}
fn spec_controls(ui:&mut egui::Ui,spec:&mut Spec,inline:bool) {
    let sizes=[[1280,720],[1920,1080],[1920,1200],[2560,1440],[2560,1600],[3440,1440],[3840,2160],[1080,1920],[1440,2560]];
    let rates=[30_000,50_000,59_940,60_000,75_000,90_000,100_000,119_880,120_000,144_000,165_000,180_000,240_000,360_000,480_000];
    let size_id=ui.make_persistent_id("virtual-size-custom");
    let rate_id=ui.make_persistent_id("virtual-rate-custom");
    let mut size_custom=ui.ctx().data(|d|d.get_temp::<bool>(size_id)).unwrap_or(false)||!sizes.contains(&[spec.width,spec.height]);
    let mut rate_custom=ui.ctx().data(|d|d.get_temp::<bool>(rate_id)).unwrap_or(false)||!rates.contains(&spec.refresh_millihz);
    let mut resolution=|ui:&mut egui::Ui| {
        ui.label(uu_i18n::text("分辨率"));
        crate::theme::Select::from_id_salt("virtual-size").width(134.).selected_text(format!("{} × {}",spec.width,spec.height)).show_ui(ui,|ui| {
            for [width,height] in sizes {
                if crate::theme::selectable_tab(ui,!size_custom&&spec.width==width&&spec.height==height,format!("{width} × {height}")).clicked(){spec.width=width;spec.height=height;size_custom=false;}
            }
            if crate::theme::selectable_tab(ui,size_custom,uu_i18n::text("自定义")).clicked(){size_custom=true;}
        });
        if size_custom {
            crate::theme::number_input(ui,egui::DragValue::new(&mut spec.width).range(320..=16_384));ui.label("×");
            crate::theme::number_input(ui,egui::DragValue::new(&mut spec.height).range(200..=16_384));
        }
    };
    let mut refresh=|ui:&mut egui::Ui| {
        ui.label(uu_i18n::text("刷新率"));
        crate::theme::Select::from_id_salt("virtual-rate").width(88.).selected_text(format!("{} Hz",spec.refresh_millihz as f64/1000.)).show_ui(ui,|ui| {
            for rate in rates {
                if crate::theme::selectable_tab(ui,!rate_custom&&spec.refresh_millihz==rate,format!("{} Hz",rate as f64/1000.)).clicked(){spec.refresh_millihz=rate;rate_custom=false;}
            }
            if crate::theme::selectable_tab(ui,rate_custom,uu_i18n::text("自定义")).clicked(){rate_custom=true;}
        });
        if rate_custom {
            let mut hz=spec.refresh_millihz as f64/1000.;
            if crate::theme::number_input(ui,egui::DragValue::new(&mut hz).range(1.0..=1000.0).speed(0.1).max_decimals(3).suffix(" Hz")).changed(){spec.refresh_millihz=(hz*1000.).round() as u32;}
        }
        crate::theme::compact_switch(ui,&mut spec.hdr,"HDR");
    };
    if inline {
        resolution(ui);
        refresh(ui);
    } else if ui.available_width() < 450. {
        ui.horizontal_wrapped(resolution);
        ui.horizontal_wrapped(refresh);
    } else {
        ui.horizontal_wrapped(|ui| {
            resolution(ui);
            refresh(ui);
        });
    }
    ui.ctx().data_mut(|d|{d.insert_temp(size_id,size_custom);d.insert_temp(rate_id,rate_custom);});
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matching_physical_display_keeps_exact_refresh_and_existing_hdr() {
        use uu_core::client_settings::LocalDisplay;
        let base = Spec { hdr: true, ..Spec::default() };
        for (size, refresh_millihz) in [
            ([3840, 2160], 165_000),
            ([2560, 1440], 59_940),
            ([1440, 2560], 119_880),
        ] {
            let actual = matching_local_spec(
                LocalDisplay { size: Some(size), refresh_millihz: Some(refresh_millihz) },
                base,
            ).unwrap();
            assert_eq!(actual, Spec {
                width: size[0],
                height: size[1],
                refresh_millihz,
                hdr: true,
            });
        }
        assert_eq!(base, Spec { hdr: true, ..Spec::default() });
    }

    #[test]
    fn matching_requires_complete_valid_monitor_mode() {
        use uu_core::client_settings::LocalDisplay;
        let base = Spec::default();
        for local in [
            LocalDisplay::default(),
            LocalDisplay { size: Some([2560, 1440]), refresh_millihz: None },
            LocalDisplay { size: None, refresh_millihz: Some(144_000) },
            LocalDisplay { size: Some([0, 1440]), refresh_millihz: Some(144_000) },
            LocalDisplay { size: Some([16_385, 1440]), refresh_millihz: Some(144_000) },
            LocalDisplay { size: Some([2560, 1440]), refresh_millihz: Some(0) },
            LocalDisplay { size: Some([2560, 1440]), refresh_millihz: Some(1_000_001) },
        ] {
            assert!(matching_local_spec(local, base).is_none());
        }
    }

    #[test]
    fn default_selection_names_and_fractional_refresh_round_trip() {
        let mut presets = Presets::default();
        presets.default = presets.items[1].id;
        presets.items[1].spec = Spec {
            width: 3440,
            height: 1440,
            refresh_millihz: 59_940,
            hdr: true,
        };
        presets.validate().unwrap();
        assert_eq!(
            specification(presets.default_spec()),
            "3440 × 1440 · 59.94 Hz · HDR"
        );
        let value: Presets =
            serde_json::from_slice(&serde_json::to_vec(&presets).unwrap()).unwrap();
        assert_eq!(value, presets);
    }
    #[test]
    fn deleting_default_selects_a_remaining_spec_and_never_removes_the_last_one() {
        let mut presets = Presets::default();
        presets.remove(presets.default);
        presets.validate().unwrap();
        assert_eq!(presets.default, presets.items[0].id);
        presets.remove(presets.default);
        presets.remove(presets.default);
        assert_eq!(presets.items.len(), 1);
        presets.validate().unwrap();
        presets.add();
        presets.add();
        presets.validate().unwrap();
        assert_ne!(presets.items[1].id, presets.items[2].id);
        assert_ne!(presets.items[1].name, presets.items[2].name);
    }
    #[test]
    fn invalid_persistent_presets_are_rejected_instead_of_silently_repaired() {
        for mutate in [
            |p: &mut Presets| p.default = Uuid::nil(),
            |p: &mut Presets| p.items[0].spec.width = 0,
            |p: &mut Presets| p.items[0].spec.refresh_millihz = 999,
            |p: &mut Presets| p.items[0].name = "\n".into(),
            |p: &mut Presets| p.items[0].name = p.items[1].name.clone(),
            |p: &mut Presets| p.items[0].id = p.items[1].id,
        ] {
            let mut presets = Presets::default();
            mutate(&mut presets);
            assert!(presets.validate().is_err());
        }
    }
}
