# 版本记录与发布

正式安装包统一在 [GitHub Releases](https://github.com/TheRainstorm/eclipse/releases) 发布，客户端内置支持自动回退国内镜像与本地离线包一键更新。

- **当前最新稳定版**：[Eclipse v0.25.13](v0.25.13.md)
- **历史预发布记录**：[Eclipse v0.25.13-rc1](v0.25.13-rc1.md) · [Eclipse v0.25.12](v0.25.12.md)
- **完整历史变更**：见仓库根目录 [CHANGELOG.md](../../CHANGELOG.md) 与 [GitHub Releases](https://github.com/TheRainstorm/eclipse/releases)。

## 发布流程摘要

- 标签格式为 `v主版本.次版本.修订号`（可选预发布后缀），必须与根目录 `Cargo.toml` 的 `workspace.package.version` 一致。
- 推送 `v*` 标签会自动触发 [Build and release](../../.github/workflows/build-release.yml) 工作流：完成 Linux / Windows 双平台构建、端到端测试、逐文件 SHA-256 核验并发布 Release 与 `SHA256SUMS`。
- 完整 CI 与验证细节见 [构建、验证与发布](../development/ci.md)。
