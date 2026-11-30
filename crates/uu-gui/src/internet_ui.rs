//! Reader for immutable legacy connection snapshots and migration.
use std::path::Path;
use uu_core::internet::Settings;

pub(super) fn read_profile(path: &Path) -> anyhow::Result<Settings> {
    uu_core::config_file::read_document(path,64*1024)
        .map_err(|error|anyhow::anyhow!("{}: {error}",uu_i18n::format!("连接配置文件格式错误，原文件已保留")))
}
