use eframe::egui;
use uu_core::internet::community::{mesh, Node, MAX_NODES};

pub(crate) fn edit_legacy(ui: &mut egui::Ui, nodes: &mut Vec<Node>, enabled: bool) {
    edit(
        ui,
        nodes,
        enabled,
        "v1",
        "粘贴社区节点码或 WSS 地址",
        |node| format!("{} · UDP {}", node.url, node.udp_port),
        |input, nodes| {
            let node = Node::parse(input)?;
            anyhow::ensure!(
                !nodes
                    .iter()
                    .any(|old| old.url == node.url && old.udp_port == node.udp_port),
                "{}",
                uu_i18n::text("社区节点重复")
            );
            Ok(node)
        },
    );
}

pub(crate) fn edit_mesh(ui: &mut egui::Ui, nodes: &mut Vec<mesh::Point>, enabled: bool) {
    edit(
        ui,
        nodes,
        enabled,
        "v2",
        "粘贴社区网络节点码",
        |node| format!("UDP · {}", node.address),
        |input, nodes| {
            let point = mesh::Point::parse(input)?;
            let mut next = nodes.to_vec();
            next.push(point.clone());
            mesh::validate_points(&next)?;
            Ok(point)
        },
    );
}

fn edit<T>(
    ui: &mut egui::Ui,
    nodes: &mut Vec<T>,
    enabled: bool,
    version: &str,
    hint: &'static str,
    label: impl Fn(&T) -> String,
    parse: impl Fn(&str, &[T]) -> anyhow::Result<T>,
) {
    let id = ui.id().with(("community-node-code", version));
    let mut input = ui
        .data(|data| data.get_temp::<String>(id))
        .unwrap_or_default();
    let mut error = ui
        .data(|data| data.get_temp::<String>(id.with("error")))
        .unwrap_or_default();
    let mut remove = None;
    for (index, node) in nodes.iter().enumerate() {
        ui.horizontal_wrapped(|ui| {
            ui.label(label(node));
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
                        .hint_text(uu_i18n::text(hint)),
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
                match parse(&input, nodes) {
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
