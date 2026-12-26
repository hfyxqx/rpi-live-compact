# rpi-live-compact

Live Compact × Penro Loop，移植自 MerkyorLynn 的 [pi-live-compact](https://github.com/MerkyorLynn/pi-live-compact) v0.3.3（MIT），
同步至上游 v0.3.3（含 v0.3.2 openai-completions 明文推理字段守卫修复与 v0.3.3 内置工具 structuredContent 归档修复），
作为 rpi (pi-rust) 原生 `cdylib` 扩展运行；本仓库为非官方 Rust/rpi 移植。

## 安装

发布预编译 Release 后：

```bash
rpi install rpi-live-compact --github hfyxqx/rpi-live-compact
```

本地开发构建：

```bash
cd rpi-live-compact
cargo build --release
rpi install --path crates/rpi-live-compact --force
# 或者边改边调：
rpi dev --no-watch -P rpi-live-compact
```

要求宿主 rpi 支持插件 ABI 4（当前构建使用 crates.io `rpi-plugin-sdk = "=1.5.0"`）。
支持的预编译目标（见 `crates/rpi-live-compact/Cargo.toml` 的 `[package.metadata.rpi.prebuilt]`）：

- `x86_64-pc-windows-msvc`
- `x86_64-unknown-linux-gnu`、`aarch64-unknown-linux-gnu`
- `x86_64-apple-darwin`、`aarch64-apple-darwin`

## 提供的能力

- L1 入口归档：`tool_result` 变换将大工具结果归档到 shadow vault（`ingress:<toolCallId>`），
  返回预览/备份提示；append-only 守卫下仍允许 priced/read 归档，压力回退被禁用。
- L2 本地剪裁：`transform_context` 执行钩子按请求回放剪裁卡片（`toolText`/`userText` 补丁），
  支持多可编辑块、补丁去重、备份路径回填卡片。
- L3 阶段折叠：`MessageEnd` 事件缓存 assistant/toolResult 完整内容补齐宿主 sources 缺失的
  assistant content；`context_source` 生成折叠告示；折叠提交后用摘要/占位符回放。
- 持久化与恢复：通过 `AppendEntry` / `GetSessionBranch` 在会话 custom 条目
  `live-compact-state` 保存 L2/L3 投影；会话偏好按真实 sessionId 重启加载。
- 原生压缩协同：`before_compact` 只负责 defer/phantom 判定并阻止不符合条件的压缩；
  `SessionCompact` 成功后才计数并清理状态。
- 工具：`live_compact_context`、`live_compact_recall`。
- 命令：`/live-compact`（`status`、`preset latest|paper-v1|experimental`、`freeze`/`unfreeze`、
  `disable`/`enable`、`statusbar`、`panel/widget on|off` 等）。
- UI：状态栏（`SetStatus`）与三行面板（`UiComponent`，`editor.above`）。

## 结构

- `crates/lc-engine` — 纯逻辑引擎（无宿主依赖）：L1 入口归档、L2 本地剪裁、L3 阶段折叠、
  penro-policy、shadow v3 存储、recall、compaction 记账。96 个单元/回归测试。
- `crates/rpi-live-compact` — rpi ABI 胶水层（cdylib，库名 `rpi_live_compact`，13 个测试，
  含假宿主驱动的完整钩子链路）。
- `scripts/release_assets.py` — 生成平台扁平归档、校验哈希并合并 `rpi-extension.json` 发布清单。
- `.github/workflows/ci.yml` — Linux/macOS/Windows 的 fmt、clippy、test、release build。
- `.github/workflows/release.yml` — 推送 `rpi-live-compact-v<version>` tag 后构建五平台产物并发布 Release。

## 宿主适配限制（rpi 插件 ABI 4）

- 宿主 `transform_context` 的 `sources` 不暴露 assistant 可编辑文本（仅 user/toolResult 有无签名文本块）。
  因此 L3 折叠在 rpi 上的落点是：折叠组内第一个可编辑 user/toolResult 承载摘要，其余可编辑项写占位符；
  assistant 原文仍保留在请求中，插件用“逻辑投影”把该组视为已折叠（用于统计、告示与后续校验）。
- 纯 assistant/摘要组没有可编辑目标，`live_compact_context fold` 会明确拒绝并提示改折有工具结果的 work 组。
- 历史会话在插件加载前已有的 assistant 消息没有 `MessageEnd` 缓存；完整回放旧会话的 toolCall 分组
  依赖宿主后续提供完整 message 查询能力或启动迁移。

## 数据路径、权限与卸载

默认数据目录为 `~/.rpi/agent/live-compact/`，遵循以下环境变量：

- `RPI_CODING_AGENT_DIR`：覆盖 rpi agent 根目录（默认 `~/.rpi/agent`）。
- `PI_LIVE_COMPACT_SHADOW`：覆盖 shadow vault 目录。
- `PI_LIVE_COMPACT_LOG`：覆盖 telemetry 日志路径（默认 `<agent>/live-compact/events.jsonl`）。

Shadow 目录在 Unix 上使用私有权限创建；若目标路径已存在但不是目录，插件返回
`unsafe_shadow_directory` 而不是复用。会话状态保存在会话 custom entry 中，不是全局数据库。
插件不访问网络。卸载：

```bash
rpi uninstall rpi-live-compact
# 如需同时清理本地数据，手动删除 ~/.rpi/agent/live-compact/ 与对应 shadow 目录
```

## 构建与测试

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --release --locked
```

Windows 本机若 Git 的 `link.exe` 劫持 MSVC 链接器，请在自己的环境变量或工具链中指定
`CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER`，不要把机器绝对路径提交进仓库。
仓库不包含 `.cargo/config.toml`。

## 发布流程

1. 更新 `crates/rpi-live-compact/Cargo.toml`、`rpi-extension.json` 与 README 中的版本号（当前 `0.1.1`）。
2. 提交并打 tag：`rpi-live-compact-v<version>`。
3. 推送 tag 触发 `.github/workflows/release.yml`：构建五平台动态库，生成扁平归档和
   `rpi-extension.json` 发布清单，先上传归档再上传清单，最后公开 Release。
4. 在干净环境验证：`rpi install rpi-live-compact --github hfyxqx/rpi-live-compact --version <version>`。
5. 按 rpi 目录提交指南使用目录 MCP 预检并提交审核。

本地验证清单生成脚本：

```bash
python scripts/release_assets.py package --library <path-to-dll> \
  --target x86_64-pc-windows-msvc --name rpi-live-compact --version 0.1.1 --outdir dist
python scripts/release_assets.py manifest --dist dist --name rpi-live-compact \
  --version 0.1.1 --repository https://github.com/hfyxqx/rpi-live-compact \
  --tag rpi-live-compact-v0.1.1 --commit <40-hex-sha> \
  --sdk-version 1.5.0 --plugin-abi 4
```

## 许可与署名

- **原项目**：[pi-live-compact](https://github.com/MerkyorLynn/pi-live-compact) v0.3.3，作者
  **MerkyorLynn**，MIT License；本仓库的 Rust/rpi 移植修改同样以 MIT 发布，并保留原作者版权声明。
- **本移植**：`rpi-live-compact`，由 **hfyxqx** 维护的非官方移植
  （https://github.com/hfyxqx/rpi-live-compact），与原作者无隶属关系。
- **Penro Loop 部分**：源自 Xiangjin Xie（向近，muzhi-xie）的
  [Penro Loop v1.2.0](https://github.com/muzhi-xie/penro-loop)（[arXiv:2612.27532](https://arxiv.org/abs/2612.27532)），
  按 Apache License 2.0 分发；相关源文件顶部带有 Apache-2.0 标注。
- 完整条款与署名见 [`LICENSE`](LICENSE)、[`LICENSE-PENRO`](LICENSE-PENRO) 与 [`NOTICE`](NOTICE)；
  `NOTICE` 保留了上游对 Penro Loop 与 DSH Live Compact 的原始归属声明。
