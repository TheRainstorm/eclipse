use eframe::egui;
use uu_core::internet::community::{Node, MAX_NODES};

pub(crate) fn edit(ui: &mut egui::Ui, nodes: &mut Vec<Node>, enabled: bool) {
    let id = ui.id().with("community-node-code");
    let mut input = ui
        .data(|data| data.get_temp::<String>(id))
        .unwrap_or_default();
    let mut error = ui
        .data(|data| data.get_temp::<String>(id.with("error")))
        .unwrap_or_default();
    let mut remove = None;
    for (index, node) in nodes.iter().enumerate() {
        ui.horizontal_wrapped(|ui| {
            ui.label(&node.url);
            ui.weak(format!("UDP {}", node.udp_port));
            if ui
                .add_enabled(
                    enabled,
                    crate::theme::secondary_button(uu_i18n::text("移除")),
                )
                .clicked()
            {
                remove = Some(index);
            }
        });
    }
    if let Some(index) = remove {
        nodes.remove(index);
    }
    ui.add_enabled_ui(enabled && nodes.len() < MAX_NODES, |ui| {
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 120.).max(120.);
            if ui
                .add_sized(
                    [width, 28.],
                    egui::TextEdit::singleline(&mut input)
                        .char_limit(16 * 1024)
                        .hint_text(uu_i18n::text("粘贴社区节点码或 WSS 地址")),
                )
                .changed()
            {
                error.clear();
            }
            if ui
                .add_enabled(
                    !input.trim().is_empty(),
                    crate::theme::secondary_button(uu_i18n::text("添加节点")),
                )
                .clicked()
            {
                match Node::parse(&input) {
                    Ok(node)
                        if nodes
                            .iter()
                            .any(|old| old.url == node.url && old.udp_port == node.udp_port) =>
                    {
                        error = uu_i18n::text("社区节点重复").into();
                    }
                    Ok(node) => {
                        nodes.push(node);
                        input.clear();
                        error.clear();
                    }
                    Err(problem) => error = problem.to_string(),
                }
            }
        });
    });
    if !error.is_empty() {
        ui.colored_label(crate::theme::palette(ui.visuals()).danger, &error);
    }
    ui.data_mut(|data| {
        data.insert_temp(id, input);
        data.insert_temp(id.with("error"), error);
    });
}
