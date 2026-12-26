# lc-engine 模块契约（Rust 移植，对照 repo/src/*.js| mjs v0.3.1）

> **实现更新说明（2026-12-26 修复轮）**：以下代码中的真实类型/签名为准，本文档早先的草稿签名存在漂移。
> 主要差异：
> - token 数值在引擎内统一为 `f64`（`estimate_tokens -> f64`、`CutSettings`/`Decision`/策略计费均为 `f64`）；`Item.index` 保留但仅作定位辅助。
> - `Cut` 额外携带 `call_arguments: Option<Value>` 与 `pointer: bool`，用于备份后 `plan::rerender_cut` 重渲染带召回提示的卡片。
> - `ShadowStore::remember_original(&self, _cut: &Cut, remember: &RememberCut, session_id, turn_index, defer_prune)`；
>   `recall_shadow(args, session_id, store: &ShadowStore, on_read)`。
> - `fold::solo_call(groups, call_id, completed)`、`make_grant(groups, decision, tier, preset, prior)`、`Grant` 额外有 `prefix_key`。
> - `controller::ingress_ctx(cwd, shadow_path, session_id, guarded) -> IngressCtx`；`penro.paused` 只暂停 fold，不再进入 `IngressCtx.paused`。
> - `controller` 额外提供 `receipts()`、`proposed_plans()`、`mark_find_retry()`、`on_controls_changed()`、`reconcile()`（按逻辑投影校验）。
> - `PenroController::configure` 返回 `()`；显式数值 `PI_LIVE_COMPACT_FOLD_CONSERVATISM` 直接映射 tier lambda，不再递归。
> - `recall` 的 UTF-8 切片全部按 UTF-16 code unit 处理；`cut:` 查找只接受无 `archiveKind` 且 id 匹配的 cut 记录。
> - `telemetry::log_event(root, version, event)` 在未设置 `PI_LIVE_COMPACT_LOG` 时写入 `root/events.jsonl`。
> - 测试规模：lc-engine 93 + rpi-live-compact 10（假宿主钩子链路）；零编译警告。
> - 发布整理：插件 crate 由 `lc-plugin` 更名为 `rpi-live-compact`，动态库名为 `rpi_live_compact`；
>   SDK 改为 crates.io `rpi-plugin-sdk = "=1.5.0"`，不再 vendor 本地 SDK；删除本机 `.cargo/config.toml`。

所有模块在 `crates/lc-engine/src/` 下，`lib.rs` 已声明（勿改 lib.rs / Cargo.toml）。
每个 .rs 文件底部带 `#[cfg(test)] mod tests`，从 `repo/test/*.test.mjs` 对应用例移植为 Rust 断言。

## 通用约定

- 消息一律 `serde_json::Value`，Pi 形状：
  `{"role":"user"|"assistant"|"toolResult","content":string|[{"type":"text","text":...}|{"type":"image",...}|{"type":"thinking",...}|{"type":"toolCall","id","name","arguments"}], "toolCallId"?, "toolName"?, "isError"?, "stopReason"?, "usage"?, "api"?}`
- `lc_engine::Item { index, source_id, message }` 见 lib.rs。
- **UTF-16 语义**：JS 字符串按 UTF-16 code unit 计数。`estimate_tokens`、`safe_slice_start/end`、
  卡片截断、`text.length` 全部按 UTF-16 code unit（`s.encode_utf16().count()` / 按 code unit 切片）。
  提供 `pub fn utf16_len(s:&str)->usize`、`pub fn utf16_slice(s:&str,start:end)` 放 plan.rs 供全 crate 复用。
- 环境变量统一走 `route::EnvSettings`（见下），模块函数尽量收 `&EnvSettings` 或显式参数，别各自读 `std::env`（ingress/plan 的默认参数除外：提供 `from_env()` 便捷构造）。
- 数字：JS `Number` → Rust `f64`（经济计算）或 `i64/u64`（token 计数）。`Number.isFinite` 检查保留。
- 错误：纯逻辑校验错误返回 `Result<_, String>`（String 即上游 throw 的消息文本，逐字保留，因为 fold 校验消息会被回给模型）。
- 哈希：sha2 → `sha2::Sha256`，hex 小写。UUID：`uuid::Uuid::new_v4()`。

## presets.rs ← penro-presets.js

```rust
pub const DEFAULT_ACTIVE_WORK_HYSTERESIS: f64 = 2.0;
pub const FIDELITY_CONTRACT: &str = "..."; // 逐字照搬 join("\n") 结果
#[derive(Clone, Copy, PartialEq, Eq, Debug)] pub enum Preset { Latest, PaperV1, Experimental }
impl Preset {
    pub fn resolve(value: &str) -> Result<Preset, String>; // "vnext"→Latest；未知报错文本照搬
    pub fn as_str(&self) -> &'static str;
}
pub fn resolve_default_lambda(model: &str) -> u32; // deepseek+flash → 2 else 1
pub struct PolicySettings { pub preset: Preset, pub lambda: f64, pub active_work_hysteresis: f64, pub rent_cost: Option<RentCostFn> }
pub type RentCostFn = ...; // Box<dyn Fn(&RentInput)->f64>；rpi 侧不用可先 Option<()>，保留字段
pub struct RentInput<'a> { pub pool: &'a str, pub input_tokens: i64, pub saved_tokens: i64, pub usable_window: i64 }
pub fn policy_settings(preset: Preset, lambda: Option<f64>, conservatism: Option<f64>, rent_cost: Option<RentCostFn>, hysteresis: f64, default_lambda: u32) -> Result<PolicySettings, String>;
// 校验/报错文本与 JS policySettings 逐字一致（正数、冲突检查）。
```

## estimators.rs ← penro-estimators.js

`POLICY_PRIORS` 全部常量做成 `pub mod priors { pub const ... }`，数值逐一照搬（含注释）。

```rust
pub struct SessionEstimators { /* 字段与 JS 类一一对应 */ }
impl SessionEstimators {
    pub fn new(preset: Preset) -> Self;
    pub fn get_carry_steps(&self) -> i64;
    pub fn register_offload(&mut self) -> Option<f64>; // experimental 才作用，返回 offload_discounts
    pub fn register_reread(&mut self, registered_at: Option<f64>);
    pub fn get_tau(&self) -> f64; pub fn get_done_payback_tau(&self) -> f64;
    pub fn get_compact_out(&self) -> f64; pub fn get_summary_ratio(&self) -> f64; pub fn get_fold_ratio(&self) -> f64;
    pub fn get_done_miss_rate(&self) -> f64; pub fn get_offload_prior(&self) -> f64;
    pub fn on_user_turn(&mut self);
    pub fn observe_step(&mut self, latest_tokens: i64, read_hard_cap: i64);
    pub fn observe_reuse(&mut self, distance_steps: i64, is_archive_miss: bool) -> bool; // JS 返回 undefined/false 语义：false=本回合已 miss 去重
    pub fn observe_offload(&mut self, reread: bool);
    pub fn observe_compaction(&mut self, obs: &CompactionObservation);
    pub fn get_step_stats(&self) -> StepStats; // {g_mean,g_p90,g_max} f64
    pub fn get_braking_margin(&self, usable_window: i64, read_hard_cap: i64) -> i64;
    pub fn expected_summary_out(&self, removed_tokens: i64) -> i64;
    pub fn expected_fold_out(&self, summary_tokens: i64, mixed: bool) -> i64;
    pub fn on_surface_delta(&mut self, delta_tokens: i64);
    pub fn reset_step_baseline(&mut self);
}
pub struct CompactionObservation {
    pub kind: ObsKind, // Delete | Append | Fold | Native
    pub pool: Option<Pool>, // Done | Active | Fold
    pub removed_tokens: i64, pub summary_tokens: i64,
    pub removed_summary_tokens: Option<i64>, pub removed_summary_count: i64,
    pub compaction_output_tokens: Option<i64>,
}
```
数学细节（Winsorize、clamp、`**` 幂、`0.7/0.3` 混合、decay 浮点累乘）逐行对照 JS。`deltas` 是有序滑动窗口（push+shift，len 20）。

## rates.rs ← penro-rates.js

模型目录表逐行照搬（含注释与 URL）。`SNAPSHOT_SUFFIX` 正则照搬（Rust regex 语法微调）。

```rust
pub struct PriceCard { pub rates: [f64; 3], pub pricing_cliff_tokens: Option<u64> }
pub fn normalize_model_id(model: &str) -> String;
pub fn resolve_pricing_cliff(model: &str) -> Option<u64>;
pub fn resolve_price_rates(model: &str, explicit: Option<[f64;3]>, host_cost: Option<HostCost>) -> Result<[f64;3], String>;
pub struct HostCost { pub input: f64, pub cache_read: f64, pub output: f64, pub cache_write: f64 }
```

## route.rs ← penro-route.js

```rust
pub struct EnvSettings { // settings() 的全部字段
    pub preset: Preset, pub statusbar: bool, pub active_work_hysteresis: f64,
    pub local_cut: bool, pub ingress_offload: bool, pub ingress_min_tokens: u64,
    pub stage_fold: bool, pub fold_conservatism: FoldConservatism, // Light|Standard|Auto|Explicit(f64)
    pub append_only_guard: GuardMode, // On|Off|Auto
    // plan/ingress 还要的这些环境变量也一并收进来：
    pub start: Option<String>, pub pressure: Option<String>,
    pub guard_user_spans: Option<String>, pub keep_rounds: Option<String>, pub keep_tokens: Option<i64>,
    pub chunk_min: Option<i64>, pub cut_failed: bool, pub failed_min: Option<i64>,
    pub require_backup: Option<bool>, pub shadow: Option<String>, pub shadow_max_mb: Option<f64>,
    pub log: Option<String>, pub log_max_kb: Option<f64>, pub recall: bool, pub settle_sweep: bool,
}
impl EnvSettings { pub fn from_env() -> Self; } // 语义与 route.settings()+plan.cutSettings() 完全一致（"0/false/off" 关等）
pub fn session_paused(enabled: bool, frozen: bool) -> bool;
pub fn append_only_reason(mode: GuardMode, model_id: &str, api: &str, messages: &[serde_json::Value]) -> Option<&'static str>;
// "forced"/"protected-replay"/"responses"。signedBlock/protectedDetails/protectedReplay 逻辑逐行移植；
// google textSignature、pi-ai v2 replay 元数据判定全保留。
```

## ids.rs ← penro-ids.js

```rust
pub fn valid_id(id: &str) -> bool; // ^[A-Za-z0-9_@.-]{1,240}$ 且不含 ".."
pub fn valid_archive_id(kind: &str, id: &str) -> bool;
pub struct ArchiveTarget { pub key: String, pub result_seq: Option<u64>, pub first: Option<String>, pub last: Option<String> }
pub fn archive_target(target: &str) -> Option<ArchiveTarget>;
```

## plan.rs ← plan.mjs

常量：`CHUNK_MIN=1000, POINTER_TOKENS=32000, URGENT_TOKENS=48000, KEEP_ROUNDS=3, PRESSURE_RATIO=0.85, PRESSURE_HEADROOM=24576, BIG_GATE=650000, CARD_MARK="spine-checkpoint", CARD_HEADER`（照搬中文行）、`FAILED_MIN=4000, FAILED_CARD_MAX=6000, MIN_SAVED_TOKENS=200`。

```rust
pub fn utf16_len(s: &str) -> usize;
pub fn utf16_slice(s: &str, start: usize, end: usize) -> String; // 越界钳制，代理对完整
pub fn estimate_tokens(text: &str) -> u64; // 与 JS 逐分支一致：纯 Latin1 → ceil(len/4)；CJK 每字 +5 quarters（BMP 区间表）、
                                          // 非 BMP CJK/扩展 +4；CJK_SINGLE 正则用 regex crate unicode script：\p{Han}|\p{Hangul}|\p{Hiragana}|\p{Katakana}
pub fn safe_slice_start(text: &str, max_chars: usize) -> String; // UTF-16 计数 + 代理对回退
pub fn safe_slice_end(text: &str, max_chars: usize) -> String;
pub fn text_of(content: &serde_json::Value) -> String; // content 为 string 或 block 数组，text 块 join("\n")
pub fn is_card(content: &serde_json::Value) -> bool;
pub fn is_tool_failure(text: &str, is_error: bool) -> bool; // 三个 exit-code 正则 + [stderr] 前缀 + JSON exitCode
pub fn temporary_output_path(path: &str, tmpdir: &str) -> Option<String>;
pub fn resolve_start_tokens(window: i64, env: &EnvSettings) -> i64;
pub fn resolve_pressure_tokens(window: i64, start_tokens: i64, env: &EnvSettings) -> i64; // Infinity → i64::MAX 语义
pub fn resolve_guard_user_spans(env: &EnvSettings, total: i64, window: i64, start: i64) -> i64;
pub struct CutSettings { pub keep_rounds: i64, pub keep_tokens: i64, pub chunk_min: i64, pub cut_failed: bool, pub failed_min: i64 }
impl CutSettings { pub fn from_env(env: &EnvSettings) -> Self; pub fn explicit(env: &EnvSettings) -> bool; } // explicit = 上游 Boolean(options.settings||env…) 语义
pub struct Round { pub start: usize, pub end: usize, pub results: Vec<Item>, pub calls: Vec<serde_json::Value> }
pub fn rounds_from_projection(entries: &[Item]) -> Vec<Round>;
pub fn last_user_index(entries: &[Item]) -> i64;
pub fn should_drain(total: i64, drain: bool, start: i64) -> bool;
pub struct CutInput<'a> { pub tool_name: &'a str, pub tool_call_id: &'a str, pub text: &'a str, pub pointer: bool,
    pub call_arguments: Option<&'a serde_json::Value>, pub full_output_path: Option<&'a str>, pub is_error: bool,
    pub backup_path: Option<&'a str>, pub recall_enabled: bool, pub tokens: i64, pub images: Vec<serde_json::Value> }
pub fn card_text(input: &CutInput) -> Option<String>; // null 语义→None（isError 标记行>40）。模板逐字照搬（中文）。
pub struct Cut { pub target_id: String, pub tool_call_id: String, pub tool_name: String, pub tokens: i64,
    pub card_text: String, pub card_tokens: i64, pub replacement_content: Vec<serde_json::Value>, /* + backup 状态由 apply_shadow_gate 填 */ }
pub fn render_cut(input: &CutInput) -> Option<Cut>;
pub struct SelectOptions<'a> { pub total_tokens: i64, pub big_gate: i64, pub drain: bool, pub start_tokens: i64,
    pub compacted: bool, pub settings: Option<CutSettings>, pub guard_user_spans: Option<i64>,
    pub context_window: i64, pub excluded: std::collections::HashSet<String>, pub env: &'a EnvSettings }
pub fn select_cuts(entries: &[Item], opts: &SelectOptions) -> Vec<Cut>;
pub fn resolve_require_backup(persisted: bool, env: &EnvSettings) -> bool;
pub enum BackupStatusKind { Stored, Exists, Mismatch, Unavailable, Full }
pub struct BackupInfo { pub status: BackupStatusKind, pub path: Option<String>, pub reason: Option<String> }
pub fn apply_shadow_gate(cuts: Vec<Cut>, remember: &mut dyn FnMut(&Cut) -> BackupInfo, require_backup: bool) -> Vec<(Cut, BackupInfo)>;
```

## shadow.rs ← shadow.mjs

根目录默认 `PI_LIVE_COMPACT_SHADOW` 或 `~/.pi/agent/live-compact/shadow`（rpi 侧由 plugin 传 `~/.rpi/agent/live-compact/shadow` 或等价，engine 只收 `root: &Path` 参数，不读 home）。

```rust
pub const RECALL_MAX_BYTES: u64 = 8*1024*1024;
pub fn sha256_hex(bytes: &[u8]) -> String;
pub fn session_key(session_id: &str) -> String; // sha256 前 32 hex
pub fn target_key(session_id: &str, target_id: &str) -> String; // sha256("{sid}\0{tid}") 前 32 hex
pub struct ShadowStore { pub root: PathBuf }
impl ShadowStore {
    pub fn new(root: impl Into<PathBuf>) -> Self;
    pub fn make_private_dir(p: &Path) -> Result<(), String>; // unix 0700/0600；Windows 跳过 chmod，但保留"目录已存在且非目录"检查
    pub fn pin_session(&self, session_id: &str) -> Option<PinGuard>; // 活动标记 .active/<key>.pin.<pid>.<uuid>；unix 用 kill(pid,0) 清死标记，Windows 视为存活
    pub fn has_session(&self, session_id: &str) -> bool;
    pub fn session_dir(&self, version: &str, key: &str) -> Option<PathBuf>; // v3/v2
    pub fn vault_directory(&self, session_id: &str) -> PathBuf;
    pub fn remember_original(&self, cut: &RememberCut, session_id: &str, turn_index: Option<i64>) -> BackupInfo;
    pub fn read_shadow_record(&self, dir: &Path, key: &str, version: &str, session_id: &str, opts: &ReadOpts) -> Result<Option<Record>, ShadowErr>;
    pub fn records(&self, session_id: &str) -> Vec<RecordRef>; // 排序目录遍历，v3(.meta.json)/v2(.json)
    pub fn verify_fold(&self, target: &str, checksum: &str, session_id: &str) -> bool;
    pub fn prune(&self, session_id: &str, turn_index: Option<i64>); // 配额淘汰 + pin/evict 标记，逐行对照
    pub fn load_preferences(&self, session_id: &str) -> Option<Preferences>;
    pub fn save_preferences(&self, session_id: &str, prefs: &Preferences) -> bool;
}
pub struct RememberCut { pub target_id: String, pub tool_call_id: String, pub tool_name: String,
    pub text: String, pub archive_kind: Option<&'static str>, // "ingress"|"fold"
    pub full_output_path: Option<String> }
pub struct Record { pub target_id: String, pub archive_kind: Option<String>, pub transcript_version: Option<u32>,
    pub tool_call_id: String, pub tool_name: String, pub sha256: String, pub bytes: u64, pub lines: u64,
    pub ts: String, pub full_output_path: Option<String>, pub text: String, pub path: Option<String> }
pub struct ReadOpts { pub max_bytes: u64, pub tool_call_id: Option<String>, pub cut_id: Option<String>, pub metadata_only: bool }
pub enum ShadowErr { InvalidRecord(String), BytesMismatch, Sha256Mismatch, LinesMismatch, ChangedBody, Storage(String) } // Display 消息照搬（"sha256_mismatch" 等 snake_case，recall 会拼进中文报错）
pub struct Preferences { pub preset: String, pub frozen: bool, pub enabled: Option<bool>, pub panel: Option<bool>, pub statusbar: Option<bool> }
```
写入用 create_new(true) 独占 + fsync + rename 发布（无硬链接就直写，对应 writeExclusiveDirect 回退）。容量：`PI_LIVE_COMPACT_SHADOW_MAX_MB` 默认 512MiB，经 EnvSettings 传入或 store 字段。

## telemetry.rs ← telemetry.mjs

```rust
pub fn log_event(root: &Path, version: &str, event: serde_json::Value); // events.jsonl 追加 + 超过 max_kb 轮转为 .1；永不出错（吞错）
```
root 为 `~/.pi/agent/live-compact` 等价目录（plugin 传）。时间戳 RFC3339（用系统时间秒级即可，格式 "YYYY-MM-DDTHH:MM:SS.sssZ" 手工拼）。

## policy.rs ← penro-policy.js

```rust
pub fn compute_fixed_compaction_cost(rates: &[f64;3], cw: f64, input_after: i64, compact_out: i64, suffix_rewrite: i64) -> i64;
pub fn compute_rework_cost(rates: &[f64;3], cw: f64, latest: i64, item_tokens: i64) -> i64;
pub fn measured_preview_floor_base(actual: i64, content: Option<i64>) -> i64;
pub fn should_offload_measured_ingress(rates: &[f64;3], cw: f64, latest: i64, carry_calls: i64, total: i64, actual_preview: i64, q: f64, read_cap: i64, content_preview: Option<i64>) -> bool;
pub fn compute_bash_ingress_threshold(rates: &[f64;3], cw: f64, latest: i64, carry_calls: i64, preview: i64, q: Option<f64>, read_cap: i64) -> i64;
pub struct Node { pub id: String, pub kind: NodeKind, /* User|Work|Summary */ pub complete: bool, pub tokens: i64 }
pub struct Inventory { /* 与 JS 返回对象字段一致 */ }
pub fn inventory_context(nodes: &[Node]) -> Inventory;
pub struct PolicyConfig { pub preset: Preset, pub lambda: f64, pub active_work_hysteresis: f64, pub rent_cost: Option<RentCostFn>,
    pub usable_window: i64, pub rates: [f64;3], pub cliff: Option<u64>, pub cache_write_multiplier: f64,
    pub read_hard_cap_tokens: Option<i64>, pub cliff_multiplier: Option<f64> }
pub struct PolicyController { /* 字段照搬 */ }
impl PolicyController {
    pub fn new(cfg: PolicyConfig) -> Self;
    pub fn update_config(&mut self, cfg: PolicyConfig) -> Result<(), String>;
    pub fn get_carry_steps/get_reuse_tau/get_offload_prior/get_summary_ratio/get_compact_out/get_active_rent(&self) ...;
    pub fn register_offload(&mut self) -> Option<f64>; pub fn register_reread(&mut self, at: Option<f64>);
    pub fn on_user_turn(&mut self); pub fn on_reuse_observed(&mut self, distance: i64, miss: bool) -> bool;
    pub fn on_offload_outcome(&mut self, reread: bool); pub fn reset_step_baseline(&mut self);
    pub fn on_surface_delta(&mut self, d: i64);
    pub fn on_local_work_pruned(&mut self, pool: Pool, remaining: i64, removed: i64);
    pub fn on_compacted(&mut self, ev: &CompactionObservation);
    pub fn decide(&mut self, nodes: &[Node], latest_tokens: i64) -> Decision;
}
pub struct Decision { pub should_notify: bool, pub mode: Mode, /* None|Urgent|Done|Active|Fold|Cliff */
    pub urgent: bool, pub piggyback_fold: bool, pub emergency_tail_relaxed: bool, pub tau_steps: f64,
    pub braking_margin: i64, pub protected_count: usize, pub protected_tokens: i64, pub active_older_tokens: i64,
    pub inventory: Inventory, pub removable_tokens: i64, pub candidate_ids: Vec<String>, pub authorized_ids: Vec<String>,
    pub authorized_work_ids: Vec<String>, pub authorized_summary_ids: Vec<String>, pub fold_only_authorized: bool,
    pub allowed_up_to_id: Option<String>, pub protected_tail_start_id: Option<String>, pub notice: String,
    pub revision_only: bool } // revision_only 由 controller.notice() 里设置，放 Decision 便于移植
pub fn render_decision_notice(d: &Decision) -> String;
pub fn deletion_boundary_error(d: &Decision, requested: &[String]) -> Option<String>;
pub fn validate_deletion_boundary(d: &Decision, requested: &[String]) -> bool;
pub fn resolve_model_conservatism(model: &str, override_: &FoldConservatismLike, preset: Preset, hysteresis: f64) -> Tier; // {lambda, active_work_hysteresis, fidelity_contract}
```
decide() 是 753 行核心，控制流逐分支对照，浮点顺序保持（先加后乘等）。`+tau.toFixed(2)` → 保留 f64 并格式化 2 位。

## directory.rs ← penro-directory.js ＋ structure.rs ← penro-structure-view.js

```rust
pub fn checkpoint_id(message: &serde_json::Value) -> Option<String>; // 抓 \n[shadow:fold:<uuid>]\n<penro_directory>\n
pub struct DirectoryPages { pub transcript: String, pub catalog: String, pub text: String }
pub fn directory(messages: &[serde_json::Value], target: &str, structured: bool) -> DirectoryPages; // 6000 字符/1950 token 分段、2000 token flush、760 token inline 上限全保留
pub fn readable(content: &serde_json::Value) -> Vec<serde_json::Value>; // 对照 penro-structure-view.js 移植
```

## fold.rs ← penro-fold.js

```rust
pub struct Group { pub id: String, pub kind: GroupKind, /* User|Summary|Work */ pub ids: Vec<String>,
    pub messages: Vec<serde_json::Value>, pub complete: bool, pub tokens: i64 }
pub fn groups_of(items: &[Item]) -> Vec<Group>;
pub fn active_user(groups: &[Group]) -> Option<String>;
pub fn solo_call(groups: &[Group], call_id: &str, completed: bool) -> Result<&Group, String>; // "Fold must be called alone"
pub struct Grant { pub user: String, pub spans: Vec<(String, String)>, /* id→fingerprint, 保序 */
    pub revision_only: bool, pub preset: Preset, pub notice: String, pub retry: bool,
    pub decision_mode: Mode, pub fold_only_authorized: bool,
    pub authorized_ids: Vec<String>, pub authorized_work_ids: Vec<String>, pub authorized_summary_ids: Vec<String>,
    pub retry_step: Option<String> }
pub fn make_grant(groups: &[Group], decision: &Decision, tier: &Tier, prior: Option<&Grant>) -> Option<Grant>; // 800 token 上限回退、fingerprint=sha256(json)
pub struct FoldChange { pub start_id: String, pub end_id: Option<String>, pub text: Option<String>,
    pub correction: Option<bool>, pub override: Option<bool> } // serde 反序列化容许未知键报错逻辑见 planFold
pub struct Plan { pub target: String, pub ids: Vec<String>, pub summary: Option<String>, pub correction: bool,
    pub override_: bool, pub observation: CompactionObservation, pub checksum: Option<String> }
pub fn plan_fold(groups: &[Group], grant: &Grant, changes: &[serde_json::Value]) -> Result<Vec<Plan>, String>; // 全部报错文本逐字（会回给模型）
pub fn archive_plans(plans: &mut [Plan], store: &ShadowStore, session_id: &str) -> Result<(), String>; // "Shadow backup is full or unavailable"
pub fn prefix_key(groups: &[Group]) -> String;
pub fn fold_drafts(plans: &[Plan]) -> Vec<serde_json::Value>; // rpi 侧语义改为 context 补丁描述，见下
// fold_drafts 在 rpi：每个 id → {"targetId":id,"summary":Option<text>}；index==0 且 summary 非 null 时带 replacement 文本。保持结构。
```
`randomUUID` → uuid v4。range 端点正则照搬。

## targets.rs ← penro-read-targets.js

```rust
pub fn failed_calls(results: &[serde_json::Value]) -> std::collections::HashSet<String>;
pub fn is_direct_read(tool: &str) -> bool;
pub fn read_targets(tool: &str, raw_args: &str, root: Option<&str>, files: &mut std::collections::HashSet<String>) -> Vec<String>;
// shellInputs 的完整分词器（引号/反斜杠/heredoc/重定向/管道/&&/||/Windows 路径保留）逐行移植，含全部注释语义。
// commandArgs/inputs/heredoc 全部照搬。optionValues 表照搬。
```

## ingress.rs ← penro-ingress.js

```rust
pub struct IngressEvent { pub tool_name: String, pub tool_call_id: String, pub input: serde_json::Value,
    pub content: Vec<serde_json::Value>, // [{type:"text",text}]
    pub details: serde_json::Value, pub is_error: bool, pub parent_tool_call_id: Option<String>,
    pub structured_content: Option<serde_json::Value> }
pub struct IngressResult { pub content: Vec<serde_json::Value>, pub details: serde_json::Value }
pub struct IngressCtx<'a> { pub cwd: &'a str, pub shadow_path: Option<&'a Path>, pub session_id: Option<&'a str>,
    pub paused: bool, pub settings: &'a EnvSettings,
    // controller 侧只读快照，避免循环依赖：
    pub cache_write_multiplier: f64, pub latest_tokens: i64, pub carry_steps: i64,
    pub rates: [f64;3], pub offload_prior: f64, pub room: i64, pub preset: Preset,
    pub append_only_pressure_guard: bool }
pub fn offload(ev: &IngressEvent, ctx: &IngressCtx, store: &ShadowStore) -> Option<(IngressResult, i64, String)>;
// 返回 (替换后的 content+details, saved_tokens, backup_path)。excluded/reads/pressureTools 集合、structured()、excerpt()、
// touchesVault() 全部逐行。阈值决策调用 policy.rs 的 compute_bash_ingress_threshold/should_offload_measured_ingress。
// 备份失败(status!=Stored)→None。
```

## controller.rs ← penro-session.js

```rust
pub const PAUSED_MSG: &str = "Stage fold paused after repeated rejections; ..."; // 逐字
pub struct Stats { pub peak: i64, pub saved: i64, pub input: i64, pub cached: i64,
    pub cuts: i64, pub folds: i64, pub native: i64, pub offloads: i64, pub miss: i64, pub reread: i64 }
pub struct PendingOffload { pub step: i64, pub file: Option<String>, pub registered_at: Option<f64> }
pub struct PenroController { /* settings, stats, pending/resolved: IndexMap 语义(保序+256 上限), last_read, latest, window,
    room, rates, tier, cache_write_multiplier, policy: PolicyController, grant, intent: Option<Intent>,
    proposed, prepared, strikes/consecutive/cooldown/paused, review_summary, route: String, log sink */ }
pub struct LogSink(pub std::sync::Arc<dyn Fn(serde_json::Value) + Send + Sync>);
impl PenroController {
    pub fn new(env: &EnvSettings, log: LogSink) -> Self;
    pub fn set_preset(&mut self, v: &str) -> Result<(), String>;
    pub fn configure(&mut self, model_id: &str, provider: &str, api: &str, cost: Option<HostCost>, context_window: Option<i64>, usage_tokens: Option<i64>, usage_window: Option<i64>, compaction_settings: &serde_json::Value) -> &mut Self;
    pub fn invalidate(&mut self); pub fn fold_paused(&self) -> bool;
    pub fn reject(&mut self, reason: &str);
    pub fn on_user_turn(&mut self); pub fn on_native_compacted(&mut self);
    pub fn record_offload(&mut self, target: &str, saved: i64, path: Option<&str>);
    pub fn record_recall(&mut self, target: &str, source: Option<&str>);
    pub fn record_usage(&mut self, message: &serde_json::Value);
    pub fn observe(&mut self, message: &serde_json::Value, results: &[serde_json::Value], root: Option<&str>);
    pub fn reconcile(&mut self, items: &[Item]); // proposed 确认/落账，rpi 语义：plugin 自己应用补丁后回灌 confirmed 列表——保留 JS 全文对照逻辑，sourceId 匹配 cardText
    pub fn on_local_prune(&mut self, cuts: &[(Cut, BackupInfo)], items: &[Item]);
    pub fn notice(&mut self, items: &[Item]) -> Option<String>;
    pub fn queue(&mut self, call_id: &str, changes: &[serde_json::Value], items: &[Item], store: &ShadowStore, session_id: &str) -> Result<serde_json::Value, String>; // {queued:[...], boundary:"turn_end"}
    pub fn commit(&mut self, ctx: &CommitCtx, items: &[Item], store: &ShadowStore, session_id: &str) -> Result<Vec<serde_json::Value>, String>; // rpi 版返回 fold 补丁描述列表
}
pub struct CommitCtx { pub call_id: String, pub active_message_entry_id: Option<String>, pub tool_result_entry_ids: Vec<String>,
    pub outcome: String, pub message: serde_json::Value, pub entries: Vec<serde_json::Value> }
// rpi 宿主 turn_end 无这些字段——plugin 侧自建等价物（见 rpi-live-compact），engine 保持同签名。
```

## compaction.rs ← pi-compaction.js

```rust
pub fn reserve_tokens(provider: &str, model_id: &str, settings: &serde_json::Value) -> i64; // modelOverrides 链 + 16384 默认
pub fn compaction_room(model_id: Option<&str>, settings: &serde_json::Value, usage_tokens: Option<i64>, usage_window: Option<i64>, model_window: Option<i64>) -> i64;
pub fn defer_stale_threshold(reason: &str, branch_entries: &[serde_json::Value], receipts: &std::collections::HashSet<String>) -> bool;
pub fn has_room(messages: &[serde_json::Value], window: i64) -> bool;
pub fn phantom_length_threshold(messages: &[serde_json::Value], window: i64) -> bool;
```

## recall.rs ← recall.mjs

```rust
pub const RECALL_SCAN_MAX_BYTES: u64 = 64*1024*1024;
pub struct RecallArgs { pub tool_call_id: Option<String>, pub pattern: Option<String>, pub query: Option<String>,
    pub offset: Option<i64>, pub limit: Option<i64>, pub char_offset: Option<i64> }
pub struct RecallOut { pub details: serde_json::Value, pub text: Option<String> } // text 与 details 分离，调用方自行 "\n\n" 拼接
pub fn recall_shadow(args: &RecallArgs, session_id: Option<&str>, root: &Path,
    on_read: Option<&dyn Fn(&str, Option<&str>)>) -> RecallOut; // 全部中文报错文本逐字照搬
// matcher：/re/flags → regex crate（i/m/s 标志映射）；250ms 超时语义放弃（Rust 正则无超时），literal 路径原样。
// excerpt/fold_index/renderArchive/withHint（在 context-tool，移到 recall.rs 或 plugin）——withHint 留在 plugin。
```

## 测试要求

每个模块文件内 `#[cfg(test)]`：从 `repo/test/` 对应文件（plan.test.mjs、shadow.test.mjs、recall.test.mjs、penro-policy.test.mjs、penro-v120.test.mjs、penro-fusion.test.mjs、extension.test.mjs、owner.test.mjs）挑与本模块相关的用例移植，至少覆盖：estimate_tokens 的 CJK/代理对、safe_slice 代理对、is_tool_failure 各分支、select_cuts 护栏/保留轮、card_text 模板、shadow 存读/校验失败/淘汰、policy decide 的 urgent/done/fold 路径、plan_fold 校验报错、recall excerpt 分页。数值型断言直接抄 JS 测试期望值。