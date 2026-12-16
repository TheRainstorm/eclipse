//! A draft never reuses an account credential at a different endpoint.
use super::{public_server_address, AliasDraft, Server, ServerAction, Servers};
use crate::theme;
use eframe::egui;
use uu_core::{internet::account_client, Config};
use uu_i18n::text;

pub(super) struct Editor {
    pub(super) server: Server,
    pub(super) alias: AliasDraft,
    origin: String,
    account: String,
    skip: bool,
    deleting: bool,
    error: String,
}

enum Decision {
    Cancel,
    Save,
    Login { origin: String, email: String },
    Remove,
}

impl Editor {
    pub(super) fn new(server: &Server, alias: &str) -> Self {
        Self {
            server: server.clone(),
            alias: AliasDraft {
                value: alias.into(),
                baseline: alias.into(),
                saving: None,
            },
            origin: public_server_address(&server.address).unwrap_or_default(),
            account: server.name.clone(),
            skip: server.insecure_skip_verify,
            deleting: false,
            error: String::new(),
        }
    }

    fn login_changed(&self) -> bool {
        self.account.trim() != self.server.name
            || public_server_address(&self.server.address).as_deref() != Some(self.origin.trim())
    }

    fn next(&self, servers: &[Server]) -> anyhow::Result<Decision> {
        if !self.login_changed() {
            return Ok(Decision::Save);
        }
        let (origin, email) =
            account_client::login_identity(self.origin.trim(), self.account.trim())?;
        anyhow::ensure!(
            !servers.iter().any(|s| s.id != self.server.id
                && public_server_address(&s.address).as_deref() == Some(origin.as_str())),
            "{}",
            text("该服务器已在列表中，请直接编辑对应的服务器")
        );
        Ok(Decision::Login { origin, email })
    }

    fn draw(
        &mut self,
        ctx: &egui::Context,
        servers: &[Server],
        saved: &str,
        enabled: bool,
    ) -> Option<Decision> {
        let mut open = true;
        let mut decision = None;
        let title = if self.deleting {
            text("删除服务器")
        } else {
            text("编辑服务器")
        };
        theme::dialog(
            ctx,
            "turn-server-editor",
            &mut open,
            title,
            egui::vec2(480., 396.),
        )
        .default_height(0.)
        .show(ctx, |ui| {
            theme::dialog_body(ui, |ui| {
                if self.deleting {
                    ui.strong(super::super::display_name(
                        &Default::default(),
                        &self.server.address,
                    ));
                    ui.weak(&self.server.name);
                    ui.add_space(8.);
                    ui.label(text(
                        "删除服务器及其关联地址；没有其他地址的设备也会从列表移除。",
                    ));
                    ui.weak(text("此操作只移除本机配置，不会注销账号。"));
                    ui.add_space(12.);
                    theme::dialog_actions(ui, |ui| {
                        if ui
                            .add_enabled(enabled, theme::danger_button(text("确认删除")))
                            .clicked()
                        {
                            decision = Some(Decision::Remove);
                        }
                        if ui.add(theme::secondary_button(text("取消"))).clicked() {
                            self.deleting = false;
                        }
                    });
                    return;
                }
                ui.label(text("别名"));
                ui.add(
                    theme::Input::new(&mut self.alias.value)
                        .char_limit(64)
                        .hint_text(super::super::display_name(
                            &Default::default(),
                            &self.server.address,
                        ))
                        .desired_width(f32::INFINITY),
                );
                ui.label(text("WSS 地址"));
                if theme::field_with_action(
                    ui,
                    text("复制"),
                    !self.origin.is_empty(),
                    |ui, width| {
                        if ui
                            .add(
                                theme::Input::new(&mut self.origin)
                                    .hint_text("wss://")
                                    .char_limit(2048)
                                    .desired_width(width),
                            )
                            .changed()
                        {
                            self.skip = false;
                            self.error.clear();
                        }
                    },
                )
                .clicked()
                {
                    ui.ctx().copy_text(self.origin.clone());
                }
                ui.label(text("账号邮箱"));
                if ui
                    .add(theme::Input::new(&mut self.account).desired_width(f32::INFINITY))
                    .changed()
                {
                    self.error.clear();
                }
                super::super::runtime_certificate_choice(ui, &mut self.skip, enabled);
                let login = self.login_changed();
                if login {
                    ui.weak(text("更改服务器或账号需重新登录，成功后才会替换原入口。"));
                }
                if !self.error.is_empty() {
                    ui.colored_label(theme::palette(ui.visuals()).danger, &self.error);
                }
                ui.add_space(8.);
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(enabled, theme::danger_button(text("删除服务器")))
                        .clicked()
                    {
                        self.deleting = true;
                    }
                    let changed = self.alias.dirty(saved)
                        || login
                        || self.skip != self.server.insecure_skip_verify;
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = text(if login {
                            "下一步，登录"
                        } else {
                            "保存"
                        });
                        if ui
                            .add_enabled(enabled && changed, theme::primary_button(label))
                            .clicked()
                        {
                            match self.next(servers) {
                                Ok(value) => decision = Some(value),
                                Err(error) => self.error = error.to_string(),
                            }
                        }
                        if ui.add(theme::secondary_button(text("取消"))).clicked() {
                            decision = Some(Decision::Cancel);
                        }
                    });
                });
            })
        });
        if !open {
            if self.deleting {
                self.deleting = false;
            } else {
                return Some(Decision::Cancel);
            }
        }
        decision
    }
}

impl Servers {
    pub(super) fn edit_dialog(
        &mut self,
        ctx: &egui::Context,
        config: Option<&Config>,
        servers: &[Server],
        enabled: bool,
    ) -> Option<ServerAction> {
        if self.join.is_open() {
            return None;
        }
        let mut editor = self.editor.take()?;
        if !servers.iter().any(|s| s == &editor.server) {
            self.editor_error = text("服务器配置已被其他窗口修改，请刷新后重试").into();
            return None;
        }
        let address = editor.server.address.clone();
        let saved = self.labels.alias(&address).to_owned();
        let generation = self.labels.saved_generation();
        let finishing = editor
            .alias
            .saving
            .as_ref()
            .is_some_and(|(start, _)| generation > *start);
        editor.alias.sync(&saved, generation, self.labels.ready());
        let ready =
            enabled && config.is_some() && self.labels.ready() && editor.alias.saving.is_none();
        let decision = if finishing && !editor.alias.dirty(&saved) && ready {
            Some(Decision::Save)
        } else {
            editor.draw(ctx, servers, &saved, ready)
        };
        let id = editor.server.id.clone();
        match decision {
            Some(Decision::Cancel) => return None,
            Some(Decision::Remove) => return Some(ServerAction::Remove { id }),
            Some(Decision::Save) if editor.alias.dirty(&saved) => {
                self.labels.clear_error();
                editor.alias.saving = Some((generation, editor.alias.value.clone()));
                self.labels
                    .save(ctx, config?, address, editor.alias.value.clone());
            }
            Some(Decision::Save) => {
                return (editor.skip != editor.server.insecure_skip_verify).then_some(
                    ServerAction::SetVerification {
                        id,
                        insecure_skip_verify: editor.skip,
                    },
                );
            }
            Some(Decision::Login { origin, email }) => {
                // Opening an account window must not silently inherit the
                // previous endpoint's temporary exception.
                let new_origin =
                    public_server_address(&editor.server.address).as_ref() != Some(&origin);
                let skip = editor.skip && (new_origin || !editor.server.insecure_skip_verify);
                self.join
                    .open_login(editor.server.existing(), origin, email, skip);
            }
            None => {}
        }
        self.editor = Some(editor);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, address: &str) -> Server {
        Server {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_owned(),
            address: format!("wss://{address}/v1/signal?account={}", "a".repeat(64)),
            host_enabled: false,
            insecure_skip_verify: false,
        }
    }

    #[test]
    fn turn_editor_authenticates_changed_destinations_and_preserves_simple_edits() {
        let servers = [
            row("one@example.test", "signal.example.test:9443"),
            row("two@example.test", "other.example.test"),
        ];
        let mut editor = Editor::new(&servers[0], "Home");
        assert_eq!(editor.origin, "wss://signal.example.test:9443");
        editor.alias.value.clear();
        editor.skip = true;
        assert!(matches!(editor.next(&servers).unwrap(), Decision::Save));
        editor.account = "new@example.test".into();
        assert!(
            matches!(editor.next(&servers).unwrap(), Decision::Login { email, .. } if email == editor.account)
        );
        editor.origin = "other.example.test".into();
        assert!(editor.next(&servers).is_err());
        editor.origin = "http://invalid.example.test".into();
        assert!(editor.next(&servers).is_err());
        editor.origin = "new.example.test:9443".into();
        assert!(
            matches!(editor.next(&servers).unwrap(), Decision::Login { origin, .. } if origin == "wss://new.example.test:9443")
        );
    }
}
