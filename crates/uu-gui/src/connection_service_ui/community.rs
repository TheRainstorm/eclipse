use eframe::egui;
use uu_core::internet::community::{bootstrap, mesh, Node, MAX_NODES};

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

/// Both the viewer and the foreground host use this profile file. Windows
/// transfers its validated contents to the service instead of passing a path.
pub(crate) fn bootstrap_location(ui: &mut egui::Ui, config: Option<&uu_core::Config>) {
    let Some(config) = config else {
        return;
    };
    let path = config.at(bootstrap::FILE);
    let key = ui.id().with(("community-bootstrap-location", &path));
    egui::CollapsingHeader::new(uu_i18n::text("DHT 引导配置")).show(ui, |ui| {
        let mut layout = egui::text::LayoutJob::simple_singleline(
            path.display().to_string(),
            egui::TextStyle::Monospace.resolve(ui.style()),
            ui.visuals().text_color(),
        );
        layout.wrap.break_anywhere = true;
        ui.add(egui::Label::new(layout).wrap().selectable(true));
        if ui.button(uu_i18n::text("打开配置目录")).clicked() {
            let result = (|| -> anyhow::Result<()> {
                if !path.try_exists()? {
                    bootstrap::load(config)?;
                }
                crate::storage_ui::open_directory(&config.data_dir)?;
                Ok(())
            })();
            ui.data_mut(|d| {
                d.remove::<String>(key);
                if let Err(error) = result {
                    d.insert_temp(key, format!("{error:#}"));
                }
            });
        }
    });
    if let Some(error) = ui.data(|d| d.get_temp::<String>(key)) {
        ui.colored_label(crate::theme::palette(ui.visuals()).danger, error);
    }
}
pub(crate) fn mesh_settings(
    ui: &mut egui::Ui,
    config: Option<&uu_core::Config>,
    nodes: &mut Vec<mesh::Point>,
    enabled: &mut Option<bool>,
    editable: bool,
) {
    let mut sharing = enabled.unwrap_or(!nodes.is_empty());
    if ui
        .add_enabled_ui(editable, |ui| {
            crate::theme::switch(ui, &mut sharing, uu_i18n::text("启用社区 DHT 共享"))
        })
        .inner
        .changed()
    {
        *enabled = Some(sharing);
    }
    bootstrap_location(ui, config);
    ui.weak(uu_i18n::text("编辑 community.yaml 中的 bootstrap 列表后，保存并重启服务以更新本机共享。控制端在新连接时读取配置。"));
    egui::CollapsingHeader::new(uu_i18n::text("备用节点码"))
        .default_open(!nodes.is_empty())
        .show(ui, |ui| {
            let previous = nodes.is_empty();
            edit_mesh(ui, nodes, editable);
            if previous != nodes.is_empty() && enabled.is_none() {
                *enabled = Some(sharing);
            }
        });
}

/// The local desktop owns the editable source. The protected host accepts
/// only typed, validated public bootstrap pins, then applies the sharing save.
#[cfg(any(windows, test))]
pub(crate) async fn save_with_bootstrap<F, Fut>(
    config: &uu_core::Config,
    save: uu_core::host_admin::Request,
    send: F,
) -> anyhow::Result<uu_core::service_admin::Response>
where
    F: Fn(uu_core::service_admin::Request) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<uu_core::service_admin::Response>>,
{
    use uu_core::service_admin::{Request, Response};
    let points = bootstrap::load(config)?;
    match send(Request::CommunityBootstrap { points }).await? {
        Response::Applied => send(Request::Admin { request: save }).await.map_err(|e| {
            anyhow::anyhow!(
                "{} {e:#}",
                uu_i18n::text("引导配置已同步，请刷新确认共享设置。")
            )
        }),
        Response::Error { message } => anyhow::bail!("{message}"),
        _ => anyhow::bail!(
            "{}",
            uu_i18n::text("后台未确认 DHT 引导配置，请更新后台后重试。")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uu_core::service_admin::{Request, Response};
    #[tokio::test]
    async fn owner_save_requires_valid_local_yaml_and_acknowledgement_before_restart() {
        let root = std::env::temp_dir().join(format!("dht-save-{}", uuid::Uuid::new_v4()));
        let config = uu_core::Config {
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            signaling_host: String::new(),
        };
        let code = mesh::code(
            &root.join("fixture-node"),
            "127.0.0.1:3480".parse().unwrap(),
        )
        .unwrap();
        let expected = mesh::Point::parse(&code).unwrap();
        std::fs::create_dir_all(&config.data_dir).unwrap();
        std::fs::write(
            config.at(bootstrap::FILE),
            format!("bootstrap:\n  - '{code}'\n"),
        )
        .unwrap();
        for allow in [false, true] {
            let calls = std::cell::RefCell::new(Vec::new());
            let save = uu_core::host_admin::Request::Save {
                revision: "a".repeat(64),
                settings: Default::default(),
                restart: true,
            };
            let result = save_with_bootstrap(&config, save, |request| {
                let response = match request {
                    Request::CommunityBootstrap { points } => {
                        assert_eq!(points, std::slice::from_ref(&expected));
                        calls.borrow_mut().push("bootstrap");
                        if allow {
                            Response::Applied
                        } else {
                            Response::Error {
                                message: "fixture declined".into(),
                            }
                        }
                    }
                    Request::Admin {
                        request: uu_core::host_admin::Request::Save { restart: true, .. },
                    } => {
                        calls.borrow_mut().push("restart");
                        Response::Applied
                    }
                    _ => panic!("unexpected request"),
                };
                std::future::ready(Ok(response))
            })
            .await;
            assert_eq!(result.is_ok(), allow);
            assert_eq!(
                *calls.borrow(),
                if allow {
                    vec!["bootstrap", "restart"]
                } else {
                    vec!["bootstrap"]
                }
            );
        }
        std::fs::write(config.at(bootstrap::FILE), "bootstrap: [").unwrap();
        let called = std::cell::Cell::new(false);
        let result = save_with_bootstrap(&config, uu_core::host_admin::Request::Inspect, |_| {
            called.set(true);
            std::future::ready(Ok(Response::Applied))
        })
        .await;
        assert!(result.is_err() && !called.get());
        std::fs::remove_dir_all(root).unwrap();
    }
}

fn edit_mesh(ui: &mut egui::Ui, nodes: &mut Vec<mesh::Point>, enabled: bool) {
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
