//! rpi native cdylib plugin: Live Compact × Penro Loop.
//!
//! Port of the pi-live-compact v0.3.3 extension (MIT; Penro portions
//! Apache-2.0 by Xiangjin Xie) onto the rpi plugin ABI.
//!
//! Host-capability mapping:
//! - L1 ingress archiving → `tool_result` transform.
//! - L2 cuts / L3 folds → persisted plugin state + request patches through the
//!   `transform_context` execution hook (`toolText`/`userText` edits). The host
//!   does not expose assistant text as editable, so folds replace the first
//!   editable target in the plan and collapse the rest; assistant history is
//!   treated as folded in the plugin's logical projection.
//! - Fold notices → `context_source` system-prompt contribution built from the
//!   live projection (base request + completed turn tail + latest user).
//! - Native compaction → threshold-compaction deferral in `before_compact`,
//!   bookkeeping only on successful `SessionCompact`.
//! - Usage/model → `GetCapabilities`/`GetSettings` + `transform_context` fields.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rpi_plugin_sdk::{
    callbacks::free_string as plugin_free_string, events::EventView, export_plugin, FreeStringFn,
    RuntimeActionFn, RuntimeActionId, StbString, StbStringRef, StepHandle, StepResult,
};
use serde_json::{json, Value};

use lc_engine::compaction::{defer_stale_threshold, has_room, phantom_length_threshold};
use lc_engine::controller::{CommitCtx, LogSink, PenroController};
use lc_engine::fold::{groups_of, GroupKind};
use lc_engine::ingress::{self, IngressEvent};
use lc_engine::plan::{
    apply_shadow_gate, rerender_cut, resolve_guard_user_spans, resolve_require_backup,
    resolve_start_tokens, safe_slice_start, select_cuts, text_of, utf16_len, utf16_slice,
    BackupStatusKind, Cut, SelectOptions,
};
use lc_engine::presets::Preset;
use lc_engine::rates::HostCost;
use lc_engine::recall::{recall_shadow, RecallArgs};
use lc_engine::route::{append_only_reason, session_paused, EnvSettings};
use lc_engine::shadow::{pin_shadow_session, vault_directory, PinGuard, RememberCut, ShadowStore};
use lc_engine::{Item, PAUSED};

const STATE_CUSTOM_TYPE: &str = "live-compact-state";
const FOLD_PLACEHOLDER: &str = "[folded — use live_compact_context to read the archive]";
const FOLD_EXTRA_BLOCK: &str = "[folded]";
const CUT_EXTRA_BLOCK: &str = "[live compact cut]";
const PANEL_ID: &str = "live-compact-panel";
const MAX_CACHE_ENTRIES: usize = 512;
const MAX_RESTORED_CUTS: usize = 256;
const MAX_RESTORED_FOLDS: usize = 128;

// ---------------------------------------------------------------------------
// Plugin state
// ---------------------------------------------------------------------------

struct ApiHooks {
    runtime_action: Option<RuntimeActionFn>,
    free_string: Option<FreeStringFn>,
    user_data: *mut c_void,
}

unsafe impl Send for ApiHooks {}
unsafe impl Sync for ApiHooks {}

#[derive(Clone, Debug)]
struct CutPatch {
    tool_call_id: String,
    card: String,
}

#[derive(Clone, Debug)]
struct FoldPatch {
    target: String,
    ids: Vec<String>,
    summary: Option<String>,
}

struct PluginState {
    env: EnvSettings,
    store: ShadowStore,
    controller: PenroController,
    session_id: String,
    cuts: Vec<CutPatch>,
    folds: Vec<FoldPatch>,
    /// Messages of the most recent request; indices match `transform_context` sources.
    last_sources: Vec<Value>,
    /// Assistant messages emitted since the last request snapshot.
    turn_assistants: Vec<Value>,
    /// Tool results emitted since the last request snapshot.
    turn_tool_results: Vec<Value>,
    assistant_cache: HashMap<i64, Value>,
    assistant_order: VecDeque<i64>,
    tool_cache: HashMap<String, Value>,
    tool_order: VecDeque<String>,
    model_id: String,
    provider: String,
    api: String,
    model_window: Option<f64>,
    cost: Option<HostCost>,
    compaction_settings: Value,
    host_loaded: bool,
    cwd: String,
    last_usage: Option<(f64, f64)>,
    guard_reason: Option<&'static str>,
    last_user_source_id: Option<String>,
    fold_call_id: Option<String>,
    excluded: HashSet<String>,
    pin_guard: Option<PinGuard>,
    frozen: bool,
    enabled: bool,
    statusbar: Option<bool>,
    panel: Option<bool>,
    panel_registered: bool,
    hooks: ApiHooks,
    log_root: PathBuf,
}

static STATE: Mutex<Option<PluginState>> = Mutex::new(None);

fn with_state<R>(f: impl FnOnce(&mut PluginState) -> R) -> Option<R> {
    let mut guard = STATE.lock().ok()?;
    let state = guard.as_mut()?;
    Some(f(state))
}

fn agent_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("RPI_CODING_AGENT_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".rpi")
        .join("agent")
}

fn default_shadow_root() -> PathBuf {
    agent_dir().join("live-compact").join("shadow")
}

fn telemetry_root() -> PathBuf {
    agent_dir().join("live-compact")
}

fn make_controller(env: &EnvSettings, log_root: &Path) -> PenroController {
    let root = log_root.to_path_buf();
    PenroController::new(
        env,
        LogSink(std::sync::Arc::new(move |event| {
            lc_engine::telemetry::log_event(&root, lc_engine::telemetry::VERSION, event);
        })),
    )
}

// ---------------------------------------------------------------------------
// Host runtime actions (always reclaim host-owned outputs)
// ---------------------------------------------------------------------------

// Runtime action ids added after the published SDK snapshot; the host still
// accepts raw numeric ids and rejects unknown ones as a normal protocol error.
const ACTION_GET_SETTINGS: u32 = 40;
const ACTION_GET_CAPABILITIES: u32 = 41;

fn call_action(hooks: &ApiHooks, action: RuntimeActionId, args: &Value) -> Option<Value> {
    call_action_raw(hooks, action.into(), args)
}

fn call_action_raw(hooks: &ApiHooks, action_id: u32, args: &Value) -> Option<Value> {
    let runtime_action = hooks.runtime_action?;
    let arg_text = args.to_string();
    let mut out = StbString::empty();
    let rc = runtime_action(
        action_id,
        StbStringRef::from_str(&arg_text),
        &mut out,
        hooks.user_data,
    );
    // SAFETY: runtime_action produces a live host-owned StbString (also on
    // error); copy before reclaiming it through the host's free_string.
    let output = unsafe { out.to_string_lossy() };
    if let Some(free) = hooks.free_string {
        unsafe { free(out) };
    }
    if rc != 0 {
        return None;
    }
    serde_json::from_str(&output).ok()
}

fn context_usage(hooks: &ApiHooks) -> Option<(f64, f64)> {
    let value = call_action(hooks, RuntimeActionId::GetContextUsage, &json!({}))?;
    let tokens = value.get("tokens").and_then(|v| v.as_f64())?;
    let window = value
        .get("window")
        .or_else(|| value.get("contextWindow"))
        .and_then(|v| v.as_f64())?;
    if tokens.is_finite() && tokens >= 0.0 && window.is_finite() && window > 0.0 {
        Some((tokens, window))
    } else {
        None
    }
}

fn load_host_context(state: &mut PluginState) {
    if state.host_loaded {
        return;
    }
    state.host_loaded = true;
    if let Some(caps) = call_action_raw(&state.hooks, ACTION_GET_CAPABILITIES, &json!({})) {
        if let Some(provider) = caps.get("provider") {
            if let Some(id) = provider.get("model").and_then(Value::as_str) {
                state.model_id = id.to_string();
            }
            if let Some(provider_id) = provider.get("id").and_then(Value::as_str) {
                state.provider = provider_id.to_string();
            }
            if let Some(api) = provider.get("api").and_then(Value::as_str) {
                state.api = api.to_string();
            }
            if let Some(window) = provider.get("contextWindow").and_then(Value::as_f64) {
                if window > 0.0 {
                    state.model_window = Some(window);
                }
            }
        }
    }
    let mut compaction_settings = json!({});
    if let Some(settings) = call_action_raw(&state.hooks, ACTION_GET_SETTINGS, &json!({})) {
        if let Some(compaction) = settings.get("compaction") {
            compaction_settings = json!({ "compaction": compaction });
        }
    }
    state.compaction_settings = compaction_settings;
    if let Some(context) = call_action(
        &state.hooks,
        RuntimeActionId::GetExecutionContext,
        &json!({}),
    ) {
        if let Some(cwd) = context.get("cwd").and_then(Value::as_str) {
            state.cwd = cwd.to_string();
        }
    }
}

fn apply_model_event_fields(state: &mut PluginState, data: &Value) {
    if let Some(provider) = data.get("provider").and_then(Value::as_str) {
        if !provider.is_empty() {
            state.provider = provider.to_string();
        }
    }
    if let Some(model) = data.get("model").and_then(Value::as_str) {
        if !model.is_empty() {
            state.model_id = model.to_string();
        }
    }
    if let Some(window) = data.get("window").and_then(Value::as_f64) {
        if window > 0.0 {
            state.model_window = Some(window);
        }
    }
}

fn apply_model_object(state: &mut PluginState, model: &Value) {
    if let Some(id) = model.get("id").and_then(Value::as_str) {
        if !id.is_empty() {
            state.model_id = id.to_string();
        }
    }
    if let Some(provider) = model.get("provider").and_then(Value::as_str) {
        if !provider.is_empty() {
            state.provider = provider.to_string();
        }
    }
    if let Some(api) = model.get("api").and_then(Value::as_str) {
        if !api.is_empty() {
            state.api = api.to_string();
        }
    }
    if let Some(window) = model
        .get("contextWindow")
        .or_else(|| model.get("context_window"))
        .and_then(Value::as_f64)
    {
        if window > 0.0 {
            state.model_window = Some(window);
        }
    }
    if let Some(cost) = model.get("cost") {
        let input = cost.get("input").and_then(Value::as_f64);
        let output = cost.get("output").and_then(Value::as_f64);
        let cache_read = cost
            .get("cacheRead")
            .or_else(|| cost.get("cache_read"))
            .and_then(Value::as_f64);
        let cache_write = cost
            .get("cacheWrite")
            .or_else(|| cost.get("cache_write"))
            .and_then(Value::as_f64);
        if let (Some(input), Some(output), Some(cache_read), Some(cache_write)) =
            (input, output, cache_read, cache_write)
        {
            state.cost = Some(HostCost {
                input,
                cache_read,
                output,
                cache_write,
            });
        }
    }
}

fn configure_controller(
    state: &mut PluginState,
    usage_tokens: Option<f64>,
    usage_window: Option<f64>,
) {
    let window = usage_window
        .filter(|w| *w > 0.0)
        .or(state.model_window)
        .or_else(|| state.last_usage.map(|(_, w)| w));
    let tokens = usage_tokens.or_else(|| state.last_usage.map(|(t, _)| t));
    if let (Some(t), Some(w)) = (tokens, window) {
        state.last_usage = Some((t, w));
    }
    let settings = if state.compaction_settings.is_object() {
        state.compaction_settings.clone()
    } else {
        json!({})
    };
    state.controller.configure(
        &state.model_id,
        &state.provider,
        &state.api,
        state.cost,
        window,
        tokens,
        window,
        &settings,
    );
}

// ---------------------------------------------------------------------------
// Message normalization / projection reconstruction
// ---------------------------------------------------------------------------

fn message_role(message: &Value) -> &str {
    let role = message.get("role").and_then(Value::as_str).unwrap_or("");
    if !role.is_empty() {
        return role;
    }
    match message.get("kind").and_then(Value::as_str).unwrap_or("") {
        "assistant" => "assistant",
        "tool_result" | "toolResult" => "toolResult",
        "user" => "user",
        other => other,
    }
}

fn msg_timestamp(message: &Value) -> Option<i64> {
    message.get("timestamp").and_then(|v| v.as_i64())
}

fn normalize_event_message(raw: &Value) -> Option<Value> {
    let role = match message_role(raw) {
        "assistant" => "assistant",
        "toolResult" => "toolResult",
        "user" => "user",
        "" => return None,
        other => {
            return Some({
                let mut msg = raw.clone();
                msg["role"] = json!(other);
                msg
            })
        }
    };
    let mut msg = raw.clone();
    msg["role"] = json!(role);
    if !msg.get("content").map(|c| c.is_array()).unwrap_or(false) {
        let text = text_of(msg.get("content").unwrap_or(&Value::Null));
        msg["content"] = json!([{"type": "text", "text": text}]);
    }
    if let Some(obj) = msg.as_object_mut() {
        obj.remove("kind");
    }
    Some(msg)
}

fn assistant_api(items: &[Item]) -> String {
    items
        .iter()
        .rev()
        .find(|item| message_role(&item.message) == "assistant")
        .and_then(|item| item.message.get("api").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

fn compute_guard(state: &PluginState, items: &[Item]) -> Option<&'static str> {
    let messages: Vec<Value> = items.iter().map(|item| item.message.clone()).collect();
    let api = if state.api.is_empty() {
        assistant_api(items)
    } else {
        state.api.clone()
    };
    append_only_reason(
        state.env.append_only_guard,
        &state.model_id,
        &api,
        &messages,
    )
}

fn editable_from_source(source: &Value) -> Vec<Value> {
    source
        .get("editable")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .map(|b| {
                    json!({
                        "type": "text",
                        "text": b.get("text").and_then(Value::as_str).unwrap_or(""),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn editable_block_indices(source: &Value) -> Vec<u64> {
    source
        .get("editable")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .map(|b| b.get("block").and_then(Value::as_u64).unwrap_or(0))
                .collect()
        })
        .unwrap_or_default()
}

fn source_id_for_source(source: &Value, index: usize) -> String {
    match source.get("role").and_then(Value::as_str).unwrap_or("") {
        "toolResult" => source
            .get("toolCallId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("t{index}")),
        "assistant" => format!(
            "a{}",
            source
                .get("timestamp")
                .and_then(Value::as_i64)
                .unwrap_or(index as i64)
        ),
        "user" => format!(
            "u{}",
            source
                .get("timestamp")
                .and_then(Value::as_i64)
                .unwrap_or(index as i64)
        ),
        _ => format!("e{index}"),
    }
}

fn item_from_source(
    source: &Value,
    index: usize,
    assistant_cache: &HashMap<i64, Value>,
    tool_cache: &HashMap<String, Value>,
) -> Item {
    let role = source
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let source_id = source_id_for_source(source, index);
    let mut message = match role.as_str() {
        "assistant" => {
            let cached = source
                .get("timestamp")
                .and_then(Value::as_i64)
                .and_then(|ts| assistant_cache.get(&ts))
                .cloned();
            match cached {
                Some(mut msg) => {
                    msg["role"] = json!("assistant");
                    msg
                }
                None => json!({"role": "assistant", "content": editable_from_source(source)}),
            }
        }
        "toolResult" => {
            let id = source
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cached = (!id.is_empty())
                .then(|| tool_cache.get(id))
                .flatten()
                .cloned();
            let editable = editable_from_source(source);
            if !editable.is_empty() {
                // Host sources reflect the current request projection, including
                // cards/fold summaries applied by earlier transform patches.
                let tool_name = source
                    .get("toolName")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        cached
                            .as_ref()
                            .and_then(|m| m.get("toolName"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                let mut msg = json!({
                    "role": "toolResult",
                    "toolCallId": id,
                    "toolName": tool_name,
                    "content": editable,
                });
                if let Some(cached) = &cached {
                    for key in ["isError", "details", "usage", "timestamp"] {
                        if let Some(value) = cached.get(key) {
                            msg[key] = value.clone();
                        }
                    }
                }
                msg
            } else {
                match cached {
                    Some(mut msg) => {
                        msg["role"] = json!("toolResult");
                        msg
                    }
                    None => json!({
                        "role": "toolResult",
                        "toolCallId": id,
                        "toolName": source.get("toolName").and_then(Value::as_str).unwrap_or(""),
                        "content": editable,
                    }),
                }
            }
        }
        "user" => json!({"role": "user", "content": editable_from_source(source)}),
        _ => {
            let mut msg = source.clone();
            msg["role"] = json!(role);
            msg
        }
    };
    if role == "user" && source.get("editable").and_then(Value::as_array).is_none() {
        if let Some(content) = source.get("content") {
            message["content"] = content.clone();
        }
    }
    Item {
        index,
        source_id,
        message,
    }
}

fn renumber(mut items: Vec<Item>) -> Vec<Item> {
    for (index, item) in items.iter_mut().enumerate() {
        item.index = index;
    }
    items
}

fn items_from_sources(sources: &[Value], state: &PluginState) -> Vec<Item> {
    sources
        .iter()
        .enumerate()
        .map(|(index, source)| {
            item_from_source(source, index, &state.assistant_cache, &state.tool_cache)
        })
        .collect()
}

fn tail_source_id(message: &Value) -> String {
    let role = message_role(message);
    match role {
        "toolResult" => message
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        "assistant" => format!("a{}", msg_timestamp(message).unwrap_or(0)),
        "user" => format!("u{}", msg_timestamp(message).unwrap_or(0)),
        _ => String::new(),
    }
}

fn current_items(state: &PluginState) -> Vec<Item> {
    let mut items = items_from_sources(&state.last_sources, state);
    let mut seen: HashSet<String> = items.iter().map(|item| item.source_id.clone()).collect();
    for message in state
        .turn_assistants
        .iter()
        .chain(state.turn_tool_results.iter())
    {
        let source_id = tail_source_id(message);
        if source_id.is_empty() || !seen.insert(source_id.clone()) {
            continue;
        }
        let mut msg = message.clone();
        msg["role"] = json!(message_role(message));
        items.push(Item {
            index: items.len(),
            source_id,
            message: msg,
        });
    }
    renumber(items)
}

fn append_latest_user(
    mut items: Vec<Item>,
    latest: Option<&Value>,
    state: &PluginState,
) -> Vec<Item> {
    let Some(source) = latest else { return items };
    if source.get("role").and_then(Value::as_str) != Some("user") {
        return items;
    }
    let id = source_id_for_source(source, items.len());
    let already = items
        .iter()
        .rev()
        .find(|item| message_role(&item.message) == "user")
        .map(|item| item.source_id == id)
        .unwrap_or(false);
    if !already {
        items.push(item_from_source(
            source,
            items.len(),
            &state.assistant_cache,
            &state.tool_cache,
        ));
    }
    renumber(items)
}

fn remember_assistant(state: &mut PluginState, message: Value) {
    let ts = msg_timestamp(&message);
    if let Some(ts) = ts {
        if !state.assistant_cache.contains_key(&ts) {
            state.assistant_order.push_back(ts);
            while state.assistant_order.len() > MAX_CACHE_ENTRIES {
                if let Some(old) = state.assistant_order.pop_front() {
                    state.assistant_cache.remove(&old);
                }
            }
        }
        state.assistant_cache.insert(ts, message.clone());
    }
    let duplicate = state
        .turn_assistants
        .last()
        .map(|last| msg_timestamp(last) == ts && ts.is_some())
        .unwrap_or(false);
    if duplicate {
        if let Some(last) = state.turn_assistants.last_mut() {
            *last = message;
        }
    } else {
        state.turn_assistants.push(message);
    }
}

fn remember_tool_result(state: &mut PluginState, message: Value, in_turn: bool) {
    let id = message
        .get("toolCallId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if id.is_empty() {
        return;
    }
    if !state.tool_cache.contains_key(&id) {
        state.tool_order.push_back(id.clone());
        while state.tool_order.len() > MAX_CACHE_ENTRIES {
            if let Some(old) = state.tool_order.pop_front() {
                state.tool_cache.remove(&old);
            }
        }
    }
    state.tool_cache.insert(id.clone(), message.clone());
    if in_turn {
        if let Some(pos) = state
            .turn_tool_results
            .iter()
            .position(|m| m.get("toolCallId").and_then(Value::as_str) == Some(id.as_str()))
        {
            state.turn_tool_results[pos] = message;
        } else {
            state.turn_tool_results.push(message);
        }
    }
}

/// Logical projection after applied folds (Pi's context_edit semantics: the
/// first target carries the summary or disappears on delete; later targets
/// are removed).
fn apply_fold_view(items: &[Item], folds: &[FoldPatch]) -> Vec<Item> {
    let mut out: Vec<Item> = items.to_vec();
    for fold in folds {
        if fold.ids.is_empty() {
            continue;
        }
        let first_id = &fold.ids[0];
        let Some(first_pos) = out.iter().position(|item| &item.source_id == first_id) else {
            continue;
        };
        match &fold.summary {
            Some(summary) => {
                let rest: HashSet<&str> = fold.ids.iter().skip(1).map(String::as_str).collect();
                out[first_pos].message["content"] = json!([{"type": "text", "text": summary}]);
                out.retain(|item| {
                    item.source_id == *first_id || !rest.contains(item.source_id.as_str())
                });
            }
            None => {
                let all: HashSet<&str> = fold.ids.iter().map(String::as_str).collect();
                out.retain(|item| !all.contains(item.source_id.as_str()));
            }
        }
    }
    renumber(out)
}

fn apply_cut_view(items: &[Item], cuts: &[CutPatch]) -> Vec<Item> {
    let mut out: Vec<Item> = items.to_vec();
    for cut in cuts {
        if cut.tool_call_id.is_empty() || cut.card.is_empty() {
            continue;
        }
        for item in out.iter_mut() {
            if item.source_id == cut.tool_call_id && message_role(&item.message) == "toolResult" {
                item.message["content"] = json!([{"type": "text", "text": cut.card}]);
            }
        }
    }
    out
}

/// Logical projection after applied L2 cards and L3 folds (Pi's persisted
/// context_edit projection). Host request sources only reflect patches from
/// earlier requests, so the adapter applies the same view eagerly.
fn logical_view(items: &[Item], folds: &[FoldPatch], cuts: &[CutPatch]) -> Vec<Item> {
    apply_fold_view(&apply_cut_view(items, cuts), folds)
}

fn current_logical_items(state: &PluginState) -> Vec<Item> {
    logical_view(&current_items(state), &state.folds, &state.cuts)
}

/// Reject fold ranges that the rpi host adapter cannot materialize: a range
/// whose entries are all assistant messages (e.g. summary-only folds) has no
/// editable target through `transform_context`.
fn fold_changes_materializable(
    state: &PluginState,
    items: &[Item],
    changes: &[Value],
) -> Result<(), String> {
    let mut editable_ids: HashSet<String> = HashSet::new();
    for (index, source) in state.last_sources.iter().enumerate() {
        let role = source.get("role").and_then(Value::as_str).unwrap_or("");
        if (role == "user" || role == "toolResult") && !editable_block_indices(source).is_empty() {
            editable_ids.insert(source_id_for_source(source, index));
        }
    }
    let groups = groups_of(items);
    for change in changes {
        let Some(start_raw) = change.get("start_id").and_then(Value::as_str) else {
            continue;
        };
        let end_raw = change.get("end_id").and_then(Value::as_str);
        let (start_id, end_id) = match start_raw.split_once("..") {
            Some((start, end)) if end_raw.is_none() => (start, end),
            _ => (start_raw, end_raw.unwrap_or(start_raw)),
        };
        let Some(start) = groups.iter().position(|group| group.id == start_id) else {
            continue;
        };
        let Some(end) = groups.iter().position(|group| group.id == end_id) else {
            continue;
        };
        if end < start {
            continue;
        }
        for group in &groups[start..=end] {
            if !group.ids.iter().any(|id| editable_ids.contains(id)) {
                return Err("Summary/assistant-only fold ranges are not supported by the rpi adapter; fold completed work groups instead.".into());
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Request patch construction
// ---------------------------------------------------------------------------

fn build_request_patch(sources: &[Value], folds: &[FoldPatch], cuts: &[CutPatch]) -> Value {
    let mut id_to_index: HashMap<String, usize> = HashMap::new();
    for (index, source) in sources.iter().enumerate() {
        id_to_index.insert(source_id_for_source(source, index), index);
    }
    let mut tool_edits: HashMap<(usize, u64), String> = HashMap::new();
    let mut user_edits: HashMap<(usize, u64), String> = HashMap::new();

    for fold in folds {
        let summary = fold.summary.as_ref();
        let mut targets: Vec<(usize, &str)> = Vec::new();
        for id in &fold.ids {
            let Some(&index) = id_to_index.get(id) else {
                continue;
            };
            let role = sources[index]
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("");
            if role != "user" && role != "toolResult" {
                continue;
            }
            if editable_block_indices(&sources[index]).is_empty() {
                continue;
            }
            if !targets.iter().any(|(existing, _)| *existing == index) {
                targets.push((index, role));
            }
        }
        if targets.is_empty() {
            // Assistant-only entries are not editable through transform_context.
            continue;
        }
        let primary = if summary.is_some() {
            Some(targets[0].0)
        } else {
            None
        };
        for (index, role) in targets {
            for (block_pos, block_index) in editable_block_indices(&sources[index])
                .into_iter()
                .enumerate()
            {
                let text = if Some(index) == primary && block_pos == 0 {
                    summary
                        .cloned()
                        .unwrap_or_else(|| FOLD_PLACEHOLDER.to_string())
                } else if Some(index) == primary {
                    FOLD_EXTRA_BLOCK.to_string()
                } else {
                    FOLD_PLACEHOLDER.to_string()
                };
                let edits = if role == "user" {
                    &mut user_edits
                } else {
                    &mut tool_edits
                };
                edits.insert((index, block_index), text);
            }
        }
    }

    for cut in cuts {
        let Some(&index) = id_to_index.get(&cut.tool_call_id) else {
            continue;
        };
        if sources[index].get("role").and_then(Value::as_str) != Some("toolResult") {
            continue;
        }
        for (block_pos, block_index) in editable_block_indices(&sources[index])
            .into_iter()
            .enumerate()
        {
            let key = (index, block_index);
            if tool_edits.contains_key(&key) {
                continue;
            }
            let text = if block_pos == 0 {
                cut.card.clone()
            } else {
                CUT_EXTRA_BLOCK.to_string()
            };
            tool_edits.insert(key, text);
        }
    }

    let mut patch = serde_json::Map::new();
    if !user_edits.is_empty() {
        let mut pairs: Vec<((usize, u64), String)> = user_edits.into_iter().collect();
        pairs.sort_by_key(|(key, _)| *key);
        patch.insert(
            "userText".into(),
            Value::Array(
                pairs
                    .into_iter()
                    .map(|((index, block), text)| json!({"index": index, "block": block, "text": text}))
                    .collect(),
            ),
        );
    }
    if !tool_edits.is_empty() {
        let mut pairs: Vec<((usize, u64), String)> = tool_edits.into_iter().collect();
        pairs.sort_by_key(|(key, _)| *key);
        patch.insert(
            "toolText".into(),
            Value::Array(
                pairs
                    .into_iter()
                    .map(|((index, block), text)| json!({"index": index, "block": block, "text": text}))
                    .collect(),
            ),
        );
    }
    Value::Object(patch)
}

// ---------------------------------------------------------------------------
// Persistence (session custom entries) & preferences
// ---------------------------------------------------------------------------

fn parse_persisted_state(state: &mut PluginState, data: &Value) {
    let mut cuts = Vec::new();
    if let Some(entries) = data.get("cuts").and_then(Value::as_array) {
        for entry in entries.iter().take(MAX_RESTORED_CUTS) {
            let id = entry.get("toolCallId").and_then(Value::as_str);
            let card = entry.get("card").and_then(Value::as_str);
            if let (Some(id), Some(card)) = (id, card) {
                if !id.is_empty() && !card.is_empty() {
                    cuts.push(CutPatch {
                        tool_call_id: id.to_string(),
                        card: card.to_string(),
                    });
                }
            }
        }
    }
    let mut folds = Vec::new();
    if let Some(entries) = data.get("folds").and_then(Value::as_array) {
        for entry in entries.iter().take(MAX_RESTORED_FOLDS) {
            let target = entry
                .get("target")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let ids: Vec<String> = entry
                .get("ids")
                .and_then(Value::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(|id| id.as_str().filter(|s| !s.is_empty()).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if ids.is_empty() {
                continue;
            }
            let summary = entry
                .get("summary")
                .and_then(Value::as_str)
                .map(str::to_string);
            folds.push(FoldPatch {
                target,
                ids,
                summary,
            });
        }
    }
    state.cuts = cuts;
    state.folds = folds;
}

fn load_persisted_state(state: &mut PluginState) {
    let payload = call_action(
        &state.hooks,
        RuntimeActionId::GetSessionBranch,
        &json!({"customTypes": [STATE_CUSTOM_TYPE], "order": "newestFirst", "limit": 1}),
    );
    let Some(payload) = payload else { return };
    if payload.get("filtered").and_then(Value::as_bool) != Some(true) {
        return;
    }
    let Some(data) = payload
        .get("entries")
        .and_then(Value::as_array)
        .and_then(|entries| entries.first())
        .and_then(|entry| entry.get("data"))
    else {
        return;
    };
    parse_persisted_state(state, data);
}

fn save_persisted_state(state: &PluginState) {
    if state.session_id.is_empty() {
        return;
    }
    let data = json!({
        "version": 1,
        "cuts": state.cuts.iter().map(|cut| json!({"toolCallId": cut.tool_call_id, "card": cut.card})).collect::<Vec<_>>(),
        "folds": state.folds.iter().map(|fold| json!({"target": fold.target, "ids": fold.ids, "summary": fold.summary})).collect::<Vec<_>>(),
    });
    let _ = call_action(
        &state.hooks,
        RuntimeActionId::AppendEntry,
        &json!({"customType": STATE_CUSTOM_TYPE, "data": data}),
    );
}

fn reset_session_state(state: &mut PluginState, session_id: &str) {
    state.session_id = session_id.to_string();
    state.cuts.clear();
    state.folds.clear();
    state.last_sources.clear();
    state.turn_assistants.clear();
    state.turn_tool_results.clear();
    state.assistant_cache.clear();
    state.assistant_order.clear();
    state.tool_cache.clear();
    state.tool_order.clear();
    state.last_user_source_id = None;
    state.fold_call_id = None;
    state.excluded.clear();
    state.guard_reason = None;
    state.last_usage = None;
    state.host_loaded = false;
    state.compaction_settings = json!({});
    state.controller = make_controller(&state.env, &state.log_root);
    state.pin_guard = pin_shadow_session(&state.store.root, session_id);
    load_host_context(state);
    if let Some(prefs) = state.store.load_preferences(session_id) {
        let _ = state.controller.set_preset(&prefs.preset);
        state.frozen = prefs.frozen;
        state.enabled = prefs.enabled.unwrap_or(true);
        state.statusbar = prefs.statusbar;
        state.panel = prefs.panel;
    }
    load_persisted_state(state);
    refresh_status(state);
}

// ---------------------------------------------------------------------------
// Status bar / panel
// ---------------------------------------------------------------------------

fn live_badge(state: &PluginState) -> (String, String, String, String) {
    let c = &state.controller;
    let mode = if !state.env.ingress_offload && !state.env.stage_fold {
        "classic"
    } else if state.env.local_cut {
        "hybrid"
    } else {
        "penro"
    };
    let badge = if !state.enabled {
        "disabled"
    } else if state.frozen {
        "frozen"
    } else if state.guard_reason.is_some() {
        "append-only"
    } else if c.grant.is_some() {
        "notice"
    } else {
        mode
    };
    let cache = if c.stats.input > 0.0 {
        format!(
            "{}%",
            (100.0 * c.stats.cached / c.stats.input).round() as i64
        )
    } else {
        "—".to_string()
    };
    (
        mode.to_string(),
        badge.to_string(),
        cache,
        c.preset_name().to_string(),
    )
}

fn tokens_short(n: f64) -> String {
    if n.abs() < 1000.0 {
        format!("{n:.0}")
    } else {
        format!("{:.1}K", n / 1000.0)
    }
}

fn status_line(state: &PluginState) -> String {
    let c = &state.controller;
    let (mode, badge, cache, preset) = live_badge(state);
    let title = format!(
        "Live Compact [{mode}/{preset}]{}",
        if badge == mode {
            String::new()
        } else {
            format!(" {badge}")
        }
    );
    let tau = c.policy_tau().unwrap_or(10.0);
    let q = c.policy_offload_prior().unwrap_or(0.1);
    format!(
        "{} · active {}/{} (peak {}) · saved {} · cache {} · L2 {} · L3 {} · native {} · offload {} · τ={:.1} · offload_q={:.4} · miss={} · reread={}",
        title.replace("Live Compact ", "LC"),
        tokens_short(c.latest),
        tokens_short(c.window_tokens()),
        tokens_short(c.stats.peak),
        tokens_short(c.stats.saved),
        cache,
        c.stats.cuts as i64,
        c.stats.folds as i64,
        c.stats.native as i64,
        c.stats.offloads as i64,
        tau,
        q,
        c.stats.miss as i64,
        c.stats.reread as i64,
    )
}

fn panel_lines(state: &PluginState) -> String {
    let c = &state.controller;
    let (mode, badge, cache, preset) = live_badge(state);
    let title = format!(
        "Live Compact [{mode}/{preset}]{}",
        if badge == mode {
            String::new()
        } else {
            format!(" {badge}")
        }
    );
    let tau = c.policy_tau().unwrap_or(10.0);
    let q = c.policy_offload_prior().unwrap_or(0.1);
    format!(
        "{title} · active {}/{} (peak {}) · saved {} · cache {cache}\nL2 cuts {} · L3 folds {} · native {} · L1 offload {}\nτ={tau:.1} · offload_q={q:.4} · miss={} · reread={}",
        tokens_short(c.latest),
        tokens_short(c.window_tokens()),
        tokens_short(c.stats.peak),
        tokens_short(c.stats.saved),
        c.stats.cuts as i64,
        c.stats.folds as i64,
        c.stats.native as i64,
        c.stats.offloads as i64,
        c.stats.miss as i64,
        c.stats.reread as i64,
    )
}

fn clear_ui(state: &mut PluginState) {
    let args = json!({"key": "live-compact", "value": ""});
    let _ = call_action(&state.hooks, RuntimeActionId::SetStatus, &args);
    if state.panel_registered {
        let _ = call_action(
            &state.hooks,
            RuntimeActionId::UiComponent,
            &json!({"op": "remove", "id": PANEL_ID}),
        );
        state.panel_registered = false;
    }
}

fn refresh_status(state: &mut PluginState) {
    let show_status = state.statusbar.unwrap_or(state.env.statusbar);
    let status_value = if show_status {
        status_line(state)
    } else {
        String::new()
    };
    let _ = call_action(
        &state.hooks,
        RuntimeActionId::SetStatus,
        &json!({"key": "live-compact", "value": status_value}),
    );
    let show_panel = state.panel.unwrap_or(false);
    if show_panel {
        if !state.panel_registered {
            let registered = call_action(
                &state.hooks,
                RuntimeActionId::UiComponent,
                &json!({
                    "op": "register",
                    "id": PANEL_ID,
                    "type": "text",
                    "slot": "editor.above",
                    "order": 60,
                    "visible": true
                }),
            );
            state.panel_registered = registered.is_some();
        }
        if state.panel_registered {
            let text = panel_lines(state);
            let _ = call_action(
                &state.hooks,
                RuntimeActionId::UiComponent,
                &json!({"op": "update", "id": PANEL_ID, "text": text}),
            );
        }
    } else if state.panel_registered {
        let _ = call_action(
            &state.hooks,
            RuntimeActionId::UiComponent,
            &json!({"op": "remove", "id": PANEL_ID}),
        );
        state.panel_registered = false;
    }
}

// ---------------------------------------------------------------------------
// L2 evaluation
// ---------------------------------------------------------------------------

fn evaluate_local_cuts(state: &mut PluginState, full_items: &[Item]) {
    if session_paused(Some(state.enabled), state.frozen) || !state.env.local_cut {
        return;
    }
    if state.guard_reason.is_some() {
        return;
    }
    let Some((tokens, window)) = context_usage(&state.hooks) else {
        return;
    };
    configure_controller(state, Some(tokens), Some(window));
    let items = logical_view(full_items, &state.folds, &state.cuts);
    if items.is_empty() {
        return;
    }
    let start = resolve_start_tokens(window, &state.env);
    if tokens < start {
        return;
    }
    let guard_spans = resolve_guard_user_spans(&state.env, tokens, window, start);
    let compacted = items.iter().any(|item| {
        matches!(
            message_role(&item.message),
            "compactionSummary" | "branchSummary"
        )
    });
    let cuts = select_cuts(
        &items,
        &SelectOptions {
            total_tokens: tokens,
            big_gate: f64::INFINITY,
            drain: false,
            start_tokens: start,
            compacted,
            settings: None,
            guard_user_spans: Some(guard_spans),
            context_window: window,
            excluded: state.excluded.clone(),
            env: &state.env,
        },
    );
    if cuts.is_empty() {
        return;
    }
    let session_id = state.session_id.clone();
    let require_backup = resolve_require_backup(!session_id.is_empty(), &state.env);
    let mut mismatched: Vec<String> = Vec::new();
    let accepted = {
        let store = &state.store;
        apply_shadow_gate(
            cuts,
            &mut |cut: &Cut| {
                let target = if cut.target_id.is_empty() {
                    cut.tool_call_id.clone()
                } else {
                    cut.target_id.clone()
                };
                let info = store.remember_original(
                    cut,
                    &RememberCut {
                        target_id: target.clone(),
                        tool_call_id: cut.tool_call_id.clone(),
                        tool_name: cut.tool_name.clone(),
                        text: cut.text.clone(),
                        archive_kind: None,
                        full_output_path: cut.full_output_path.clone(),
                    },
                    &session_id,
                    None,
                    true,
                );
                if info.status == BackupStatusKind::Mismatch {
                    mismatched.push(target);
                }
                info
            },
            require_backup,
        )
    };
    for target in mismatched {
        state.excluded.insert(target);
    }
    if accepted.is_empty() {
        return;
    }
    let mut wrote_backup = false;
    let mut final_cuts: Vec<Cut> = Vec::new();
    for (cut, backup) in accepted {
        if backup.status == BackupStatusKind::Stored {
            wrote_backup = true;
        }
        let rendered = match &backup.path {
            Some(path) => rerender_cut(&cut, path, state.env.recall),
            None => Some(cut.clone()),
        };
        let Some(final_cut) = rendered else { continue };
        lc_engine::telemetry::log_event(
            &telemetry_root(),
            lc_engine::telemetry::VERSION,
            json!({
                "event": "cut", "result": "proposed", "boundary": "turn",
                "targetId": final_cut.target_id, "toolName": final_cut.tool_name,
                "backup": backup.status.as_str(), "originalTokens": final_cut.tokens,
                "cardTokens": final_cut.card_tokens,
            }),
        );
        if let Some(existing) = state
            .cuts
            .iter_mut()
            .find(|existing| existing.tool_call_id == final_cut.tool_call_id)
        {
            existing.card = final_cut.card_text.clone();
        } else {
            state.cuts.push(CutPatch {
                tool_call_id: final_cut.tool_call_id.clone(),
                card: final_cut.card_text.clone(),
            });
        }
        final_cuts.push(final_cut);
    }
    if wrote_backup && !session_id.is_empty() {
        state.store.prune(&session_id, None);
    }
    if final_cuts.is_empty() {
        return;
    }
    state.controller.propose_cuts(final_cuts);
    save_persisted_state(state);
}

// ---------------------------------------------------------------------------
// tool_result transform → L1 ingress + projection capture
// ---------------------------------------------------------------------------

extern "C" fn on_tool_result(
    event_json: StbStringRef,
    out: *mut StbString,
    _user_data: *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        let envelope: Value = match serde_json::from_str(unsafe { event_json.as_str() }) {
            Ok(value) => value,
            Err(_) => return 0,
        };
        let patch = with_state(|state| {
            let tool_name = envelope
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let tool_call_id = envelope
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let content = envelope
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let details = envelope
                .get("details")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let is_error = envelope
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut final_content = content.clone();
            let mut patch: Option<Value> = None;

            let paused = session_paused(Some(state.enabled), state.frozen);
            if !paused && state.env.ingress_offload {
                let ev = IngressEvent {
                    tool_name: tool_name.clone(),
                    tool_call_id: tool_call_id.clone(),
                    input: envelope.get("input").cloned().unwrap_or_else(|| json!({})),
                    content: content.clone(),
                    details: details.clone(),
                    is_error,
                    parent_tool_call_id: None,
                    structured_content: envelope.get("structuredContent").cloned(),
                };
                let ctx = state.controller.ingress_ctx(
                    &state.cwd,
                    Some(state.store.root.as_path()),
                    if state.session_id.is_empty() {
                        None
                    } else {
                        Some(state.session_id.as_str())
                    },
                    state.guard_reason.is_none(),
                );
                if let Some((result, saved, path)) = ingress::offload(&ev, &ctx, &state.store) {
                    final_content = result.content.clone();
                    let mut tool_patch = json!({"content": result.content});
                    if let Some(structured) = &result.structured_content {
                        tool_patch["structuredContent"] = structured.clone();
                    }
                    patch = Some(tool_patch);
                    state.controller.record_offload(
                        &format!("ingress:{tool_call_id}"),
                        saved,
                        Some(&path),
                    );
                    lc_engine::telemetry::log_event(
                        &telemetry_root(),
                        lc_engine::telemetry::VERSION,
                        json!({
                            "event": "ingress",
                            "target": format!("ingress:{tool_call_id}"),
                            "savedTokens": saved,
                        }),
                    );
                }
            }
            // Capture the post-transform result so fold completion and local
            // cut rounding see what the model actually receives.
            let message = json!({
                "role": "toolResult",
                "toolCallId": tool_call_id,
                "toolName": tool_name,
                "content": final_content,
                "details": details,
                "isError": is_error,
            });
            remember_tool_result(state, message, true);
            if patch.is_some() {
                refresh_status(state);
            }
            patch
        });
        let text = match patch.flatten() {
            Some(patch) => patch.to_string(),
            None => "{}".to_string(),
        };
        unsafe { *out = StbString::from_string(text) };
        0
    })
}

// ---------------------------------------------------------------------------
// transform_context → replay L2 cuts and L3 folds as request patches
// ---------------------------------------------------------------------------

extern "C" fn on_transform_context(
    event_json: StbStringRef,
    out: *mut StbString,
    _user_data: *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        let envelope: Value = match serde_json::from_str(unsafe { event_json.as_str() }) {
            Ok(value) => value,
            Err(_) => return 0,
        };
        let sources = envelope
            .get("sources")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let session_id = envelope
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let patch = with_state(|state| {
            if !session_id.is_empty() && session_id != state.session_id {
                reset_session_state(state, &session_id);
            }
            apply_model_event_fields(state, &envelope);
            state.last_sources = sources.clone();
            // The new request snapshot supersedes the completed-turn tail.
            state.turn_assistants.clear();
            state.turn_tool_results.clear();

            let estimated = envelope.get("estimatedTokens").and_then(Value::as_f64);
            let window = envelope.get("window").and_then(Value::as_f64);
            configure_controller(state, estimated, window);

            let base_items = items_from_sources(&sources, state);
            let previous_guard = state.guard_reason;
            state.guard_reason = compute_guard(state, &base_items);
            if state.guard_reason != previous_guard {
                refresh_status(state);
            }

            if let Some(last_user) = base_items
                .iter()
                .rev()
                .find(|item| message_role(&item.message) == "user")
            {
                let uid = last_user.source_id.clone();
                if state.last_user_source_id.as_deref() != Some(uid.as_str()) {
                    state.last_user_source_id = Some(uid);
                    state.controller.on_user_turn();
                }
            }

            // Reconcile against the logical projection (Pi context_edit view).
            let logical = logical_view(&base_items, &state.folds, &state.cuts);
            state.controller.reconcile(&logical);

            // Existing cuts/folds are always replayed so frozen/disabled
            // sessions keep their projected cards, matching Pi's persisted
            // context_edit entries.
            build_request_patch(&sources, &state.folds, &state.cuts)
        });
        let has_edits = patch
            .as_ref()
            .and_then(Value::as_object)
            .map(|object| !object.is_empty())
            .unwrap_or(false);
        let response = match patch {
            Some(value) if has_edits => json!({"action": "replace", "value": value}),
            _ => json!({"action": "continue"}),
        };
        unsafe { *out = StbString::from_string(response.to_string()) };
        0
    })
}

// ---------------------------------------------------------------------------
// context_source → L3 fold notice in the system prompt
// ---------------------------------------------------------------------------

extern "C" fn on_context_source(
    event_json: StbStringRef,
    out: *mut StbString,
    _user_data: *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        let data: Value =
            serde_json::from_str(unsafe { event_json.as_str() }).unwrap_or_else(|_| json!({}));
        let notice = with_state(|state| {
            let session_id = data
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !session_id.is_empty() && session_id != state.session_id {
                reset_session_state(state, &session_id);
            }
            apply_model_event_fields(state, &data);
            let estimated = data.get("estimatedTokens").and_then(Value::as_f64);
            let window = data.get("window").and_then(Value::as_f64);
            configure_controller(state, estimated, window);

            if session_paused(Some(state.enabled), state.frozen) || !state.env.stage_fold {
                return None;
            }
            let items = append_latest_user(current_items(state), data.get("latestUser"), state);
            if let Some(last_user) = items
                .iter()
                .rev()
                .find(|item| message_role(&item.message) == "user")
            {
                let uid = last_user.source_id.clone();
                if state.last_user_source_id.as_deref() != Some(uid.as_str()) {
                    state.last_user_source_id = Some(uid);
                    state.controller.on_user_turn();
                }
            }
            let logical = logical_view(&items, &state.folds, &state.cuts);
            if logical.is_empty() {
                return None;
            }
            let guard = compute_guard(state, &logical);
            let previous_guard = state.guard_reason;
            state.guard_reason = guard;
            if guard.is_some() {
                state.controller.invalidate();
                if state.guard_reason != previous_guard {
                    refresh_status(state);
                }
                return None;
            }
            let notice = state.controller.notice(&logical);
            if state.guard_reason != previous_guard || notice.is_some() {
                refresh_status(state);
            }
            notice
        });
        let response = match notice {
            Some(Some(text)) if !text.trim().is_empty() => {
                json!({"action": "handled", "value": text})
            }
            _ => json!({"action": "continue"}),
        };
        unsafe { *out = StbString::from_string(response.to_string()) };
        0
    })
}

// ---------------------------------------------------------------------------
// before_compact → defer stale/phantom threshold compaction (no bookkeeping)
// ---------------------------------------------------------------------------

extern "C" fn on_before_compact(
    event_json: StbStringRef,
    out: *mut StbString,
    _user_data: *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        let event: Value =
            serde_json::from_str(unsafe { event_json.as_str() }).unwrap_or_else(|_| json!({}));
        let mut block_reason: Option<String> = None;
        with_state(|state| {
            if !state.env.stage_fold
                || session_paused(Some(state.enabled), state.frozen)
                || event.get("reason").and_then(Value::as_str) != Some("threshold")
            {
                return;
            }
            let items = current_logical_items(state);
            if items.is_empty() {
                return;
            }
            if compute_guard(state, &items).is_some() {
                return;
            }
            let window = state
                .model_window
                .or_else(|| state.last_usage.map(|(_, w)| w))
                .unwrap_or(0.0);
            if window <= 0.0 {
                return;
            }
            let messages: Vec<Value> = items.iter().map(|item| item.message.clone()).collect();
            let entries: Vec<Value> = items
                .iter()
                .map(|item| json!({"type": "message", "message": item.message}))
                .collect();
            let defer = defer_stale_threshold("threshold", &entries, state.controller.receipts());
            let phantom = phantom_length_threshold(&messages, window);
            if (defer && has_room(&messages, window)) || phantom {
                lc_engine::telemetry::log_event(
                    &telemetry_root(),
                    lc_engine::telemetry::VERSION,
                    json!({"event": "defer_threshold"}),
                );
                block_reason = Some("live-compact: defer stale threshold compaction".to_string());
            }
        });
        let response = match block_reason {
            Some(reason) => json!({"action": "block", "reason": reason}),
            None => json!({"action": "continue"}),
        };
        unsafe { *out = StbString::from_string(response.to_string()) };
        0
    })
}

// ---------------------------------------------------------------------------
// Event handlers
// ---------------------------------------------------------------------------

extern "C" fn on_message_end(
    event: rpi_plugin_sdk::StablePluginEvent,
    _user_data: *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        let view = unsafe { EventView::from_raw(&event) };
        let Some(text) = view.message_text() else {
            return 0;
        };
        let Ok(raw) = serde_json::from_str::<Value>(&text) else {
            return 0;
        };
        let Some(message) = normalize_event_message(&raw) else {
            return 0;
        };
        with_state(|state| match message_role(&message) {
            "assistant" => {
                if let Some(api) = message.get("api").and_then(Value::as_str) {
                    if !api.is_empty() {
                        state.api = api.to_string();
                    }
                }
                remember_assistant(state, message);
            }
            "toolResult" => remember_tool_result(state, message, true),
            _ => {}
        });
        0
    })
}

extern "C" fn on_turn_end(
    event: rpi_plugin_sdk::StablePluginEvent,
    _user_data: *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        let view = unsafe { EventView::from_raw(&event) };
        let data: Option<Value> = view
            .data_text()
            .and_then(|text| serde_json::from_str(&text).ok());
        let outcome = data
            .as_ref()
            .and_then(|d| d.get("outcome"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let stop_reason = data
            .as_ref()
            .and_then(|d| d.get("stopReason"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        with_state(|state| {
            let full_items = current_items(state);
            let assistant = state.turn_assistants.last().cloned();
            if let Some(message) = &assistant {
                state.controller.record_usage(message);
            }
            if outcome != "stop" || stop_reason == "length" {
                state.controller.invalidate();
                let reason = if outcome != "stop" {
                    format!("outcome_{outcome}")
                } else {
                    "stop_length".to_string()
                };
                lc_engine::telemetry::log_event(
                    &telemetry_root(),
                    lc_engine::telemetry::VERSION,
                    json!({"event": "turn", "result": "skip", "reason": reason}),
                );
                refresh_status(state);
                return;
            }

            let hybrid = state.env.ingress_offload || state.env.stage_fold;
            if hybrid {
                if let Some(message) = &assistant {
                    let results: Vec<Value> = state
                        .turn_tool_results
                        .iter()
                        .filter(|result| message_role(result) == "toolResult")
                        .cloned()
                        .collect();
                    let vault = vault_directory(&state.store.root, &state.session_id)
                        .to_string_lossy()
                        .into_owned();
                    state.controller.observe(message, &results, Some(&vault));
                }
            }

            let guard = compute_guard(state, &full_items);
            state.guard_reason = guard;
            if let Some(reason) = guard {
                state.controller.invalidate();
                lc_engine::telemetry::log_event(
                    &telemetry_root(),
                    lc_engine::telemetry::VERSION,
                    json!({"event": "append_only", "reason": reason}),
                );
                refresh_status(state);
                return;
            }
            if session_paused(Some(state.enabled), state.frozen) {
                refresh_status(state);
                return;
            }

            if let Some(call_id) = state.fold_call_id.take() {
                let logical = logical_view(&full_items, &state.folds, &state.cuts);
                let groups = groups_of(&logical);
                let ctx = CommitCtx {
                    call_id: call_id.clone(),
                    active_message_entry_id: groups.last().map(|group| group.id.clone()),
                    tool_result_entry_ids: vec![call_id.clone()],
                    outcome: "completed".to_string(),
                    message: assistant.clone().unwrap_or_else(|| json!({})),
                    entries: vec![],
                };
                match state
                    .controller
                    .commit(&ctx, &logical, &state.store, &state.session_id)
                {
                    Ok(drafts) if !drafts.is_empty() => {
                        let plans = state.controller.proposed_plans();
                        for plan in plans {
                            if state.folds.iter().any(|fold| fold.target == plan.target) {
                                continue;
                            }
                            state.folds.push(FoldPatch {
                                target: plan.target,
                                ids: plan.ids,
                                summary: plan.summary,
                            });
                        }
                        lc_engine::telemetry::log_event(
                            &telemetry_root(),
                            lc_engine::telemetry::VERSION,
                            json!({
                                "event": "stage_fold",
                                "result": "committed",
                                "targets": state.folds.len(),
                            }),
                        );
                        save_persisted_state(state);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        state.controller.reject(&error);
                        lc_engine::telemetry::log_event(
                            &telemetry_root(),
                            lc_engine::telemetry::VERSION,
                            json!({"event": "fold_rejected", "reason": error}),
                        );
                    }
                }
                // Upstream returns the commit drafts at this boundary and does
                // not also evaluate local cuts on the fold turn.
                refresh_status(state);
                return;
            }

            evaluate_local_cuts(state, &full_items);
            refresh_status(state);
        });
        0
    })
}

extern "C" fn on_session_compact(
    _event: rpi_plugin_sdk::StablePluginEvent,
    _user_data: *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        with_state(|state| {
            state.controller.on_native_compacted();
            state.cuts.clear();
            state.folds.clear();
            state.fold_call_id = None;
            state.last_sources.clear();
            state.turn_assistants.clear();
            state.turn_tool_results.clear();
            state.assistant_cache.clear();
            state.assistant_order.clear();
            state.tool_cache.clear();
            state.tool_order.clear();
            state.last_user_source_id = None;
            state.excluded.clear();
            state.guard_reason = None;
            state.last_usage = None;
            save_persisted_state(state);
            refresh_status(state);
        });
        0
    })
}

extern "C" fn on_model_select(
    event: rpi_plugin_sdk::StablePluginEvent,
    _user_data: *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        let view = unsafe { EventView::from_raw(&event) };
        let data: Option<Value> = view
            .data_text()
            .and_then(|text| serde_json::from_str(&text).ok());
        with_state(|state| {
            if let Some(data) = &data {
                if let Some(model) = data.get("model") {
                    if model.is_object() {
                        apply_model_object(state, model);
                    } else if let Some(id) = model.as_str() {
                        state.model_id = id.to_string();
                    }
                }
            }
            state.guard_reason = None;
            let usage = state.last_usage;
            configure_controller(
                state,
                usage.map(|(tokens, _)| tokens),
                usage.map(|(_, window)| window),
            );
            refresh_status(state);
        });
        0
    })
}

extern "C" fn on_session_shutdown(
    _event: rpi_plugin_sdk::StablePluginEvent,
    _user_data: *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        with_state(|state| {
            state.pin_guard = None;
            state.controller.invalidate();
            clear_ui(state);
        });
        0
    })
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

struct ToolPayload {
    body: String,
    error: Option<String>,
}

struct ToolOutcome {
    body: String,
    error: Option<String>,
}

static TOOL_RESULTS: rpi_plugin_sdk::handles::ToolHandles<ToolPayload> =
    rpi_plugin_sdk::handles::ToolHandles::new();

fn tool_body(details: Value, text: Option<&str>) -> String {
    let mut content = vec![json!({"type": "text", "text": details.to_string()})];
    if let Some(text) = text {
        content.push(json!({"type": "text", "text": text}));
    }
    json!({"content": content, "details": details}).to_string()
}

fn tool_ok(details: Value, text: Option<&str>) -> ToolOutcome {
    ToolOutcome {
        body: tool_body(details, text),
        error: None,
    }
}

fn tool_err(message: impl Into<String>) -> ToolOutcome {
    ToolOutcome {
        body: String::new(),
        error: Some(message.into()),
    }
}

fn with_hint(result: Value, preset: Preset, explicit_limit: bool) -> Value {
    let matches = result
        .get("matches")
        .or_else(|| result.get("hits"))
        .and_then(Value::as_array);
    let at_cap = matches.map(|m| m.len() == 20).unwrap_or(false);
    if !explicit_limit && preset != Preset::PaperV1 && at_cap {
        let mut out = result;
        out["truncated"] = json!(true);
        out["hint"] =
            json!("20 matches reached. Narrow the query or specify a target and line range.");
        return out;
    }
    result
}

fn find_groups(
    items: &[Item],
    grant_spans: Option<&HashSet<String>>,
    args: &Value,
    paper: bool,
) -> Result<Value, String> {
    let queries: Vec<String> = match args.get("queries") {
        Some(Value::Array(values)) => {
            let mut out = Vec::new();
            for value in values {
                let Some(query) = value.as_str() else {
                    return Err("Expected 1–8 literal queries".into());
                };
                out.push(query.to_string());
            }
            out
        }
        Some(_) => return Err("Expected 1–8 literal queries".into()),
        None => vec![args
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()],
    };
    if queries.is_empty()
        || queries.len() > 8
        || queries
            .iter()
            .any(|query| query.trim().is_empty() || utf16_len(query) > 512)
    {
        return Err("Expected 1–8 literal queries".into());
    }
    let groups = groups_of(items);
    let latest = groups
        .iter()
        .rposition(|group| group.kind == GroupKind::User)
        .map(|index| index as i64)
        .unwrap_or(-1);
    let mut matches = Vec::new();
    for (index, group) in groups.iter().enumerate() {
        if !group.complete
            || ((index as i64) >= latest
                && !grant_spans
                    .map(|spans| spans.contains(&group.id))
                    .unwrap_or(false))
        {
            continue;
        }
        let joined = group
            .messages
            .iter()
            .map(|message| text_of(message.get("content").unwrap_or(&Value::Null)))
            .collect::<Vec<_>>()
            .join("\n");
        let found = queries
            .iter()
            .find_map(|query| joined.find(query.as_str()).map(|at| (query, at)));
        if let Some((_, byte_at)) = found {
            if matches.len() >= 20 {
                if paper {
                    return Err("More than 20 matches; narrow queries.".into());
                }
                let mut out = json!({"matches": matches});
                out["truncated"] = json!(true);
                out["hint"] = json!(
                    "20 matches reached. Narrow the query or specify a target and line range."
                );
                return Ok(out);
            }
            let at_units = joined[..byte_at].encode_utf16().count();
            let tail = utf16_slice(&joined, at_units.saturating_sub(35), utf16_len(&joined));
            let cue = safe_slice_start(&tail, 160);
            matches.push(json!({"id": group.id, "tokens": group.tokens, "cue": cue}));
        }
    }
    Ok(json!({"matches": matches}))
}

rpi_plugin_sdk::execute_handler! {
    fn context_execute(tool_call_id, params) {
        let args: Value = serde_json::from_str(&params.to_string_lossy()).unwrap_or_else(|_| json!({}));
        let action = args.get("action").and_then(Value::as_str).unwrap_or("").to_string();
        let mut pending_recalls: Vec<(String, Option<String>)> = Vec::new();
        let outcome = with_state(|state| -> ToolOutcome {
            let paused = session_paused(Some(state.enabled), state.frozen);
            let session_id = if state.session_id.is_empty() { None } else { Some(state.session_id.clone()) };
            match action.as_str() {
                "read" | "find" => {
                    let target = args.get("target").and_then(Value::as_str);
                    let query = args.get("query").and_then(Value::as_str);
                    if action == "find" && target.is_none() {
                        if args.get("queries").is_some() {
                            let logical = current_logical_items(state);
                            state.controller.mark_find_retry(&logical);
                            let spans = state.controller.grant_spans();
                            let result = match find_groups(
                                &logical,
                                spans.as_ref(),
                                &args,
                                state.controller.preset() == Preset::PaperV1,
                            ) {
                                Ok(value) => value,
                                Err(error) => return tool_err(error),
                            };
                            return tool_ok(
                                with_hint(
                                    result,
                                    state.controller.preset(),
                                    args.get("limit").is_some(),
                                ),
                                None,
                            );
                        }
                        let recall_args = RecallArgs {
                            pattern: query.map(str::to_string),
                            limit: args.get("limit").and_then(Value::as_f64),
                            ..Default::default()
                        };
                        let out = recall_shadow(&recall_args, session_id.as_deref(), &state.store, None);
                        let details = with_hint(
                            out.details,
                            state.controller.preset(),
                            args.get("limit").is_some(),
                        );
                        return tool_ok(details, out.text.as_deref());
                    }
                    let Some(target) = target else {
                        return tool_err("Missing target or query");
                    };
                    if action == "find" && query.is_none() {
                        return tool_err("Missing target or query");
                    }
                    let logical = current_logical_items(state);
                    let guard = compute_guard(state, &logical);
                    let blocked = paused || guard.is_some();
                    let recall_args = RecallArgs {
                        tool_call_id: Some(target.to_string()),
                        query: query.map(str::to_string),
                        offset: args.get("offset").and_then(Value::as_f64),
                        limit: args.get("limit").and_then(Value::as_f64),
                        char_offset: args.get("charOffset").and_then(Value::as_f64),
                        ..Default::default()
                    };
                    let recalls: RefCell<Vec<(String, Option<String>)>> = RefCell::new(Vec::new());
                    let out = {
                        let callback = |tool_call: &str, source: Option<&str>| {
                            if !blocked {
                                recalls.borrow_mut().push((tool_call.to_string(), source.map(str::to_string)));
                            }
                        };
                        recall_shadow(
                            &recall_args,
                            session_id.as_deref(),
                            &state.store,
                            if blocked { None } else { Some(&callback) },
                        )
                    };
                    pending_recalls = recalls.into_inner();
                    let mut details = out.details;
                    if action == "find" && args.get("limit").is_none() {
                        details = with_hint(details, state.controller.preset(), false);
                    }
                    tool_ok(details, out.text.as_deref())
                }
                "fold" | "replace" => {
                    if !state.env.stage_fold {
                        return tool_err("Stage fold disabled");
                    }
                    if paused {
                        return tool_err(PAUSED);
                    }
                    let logical = current_logical_items(state);
                    if compute_guard(state, &logical).is_some() {
                        return tool_err("Append-only reasoning guard");
                    }
                    let Some(changes) = args.get("changes").and_then(Value::as_array) else {
                        return tool_err("Expected 1–8 changes");
                    };
                    if let Err(error) = fold_changes_materializable(state, &logical, changes) {
                        return tool_err(error);
                    }
                    match state.controller.queue(
                        tool_call_id,
                        changes,
                        &logical,
                        &state.store,
                        &state.session_id,
                    ) {
                        Ok(result) => {
                            state.fold_call_id = Some(tool_call_id.to_string());
                            tool_ok(result, None)
                        }
                        Err(error) => tool_err(error),
                    }
                }
                other => tool_err(format!("Unknown action {other}")),
            }
        })
        .unwrap_or_else(|| tool_err("live compact unavailable"));
        if !pending_recalls.is_empty() {
            with_state(|state| {
                for (target, source) in &pending_recalls {
                    state.controller.record_recall(target, source.as_deref());
                }
            });
        }
        TOOL_RESULTS.insert(ToolPayload { body: outcome.body, error: outcome.error })
    }
}

extern "C" fn context_poll(
    handle: StepHandle,
    _partial_cb: Option<rpi_plugin_sdk::ToolPartialCb>,
    _user_data: *mut c_void,
) -> StepResult {
    rpi_plugin_sdk::guard(|| {
        let Some(entry) = TOOL_RESULTS.get(handle) else {
            return StepResult::err(StbString::from_string("invalid tool handle".to_string()));
        };
        let payload = entry.lock();
        let body = payload.body.clone();
        let error = payload.error.clone();
        drop(payload);
        match error {
            Some(error) => StepResult::err(StbString::from_string(error)),
            None => StepResult::done(StbString::from_string(body)),
        }
    })
    .unwrap_or_else(|_| StepResult::err(StbString::from_string("tool poll panicked".to_string())))
}

extern "C" fn context_cancel(handle: StepHandle) {
    TOOL_RESULTS.cancel(handle);
}

extern "C" fn context_destroy(handle: StepHandle) {
    drop(TOOL_RESULTS.remove(handle));
}

rpi_plugin_sdk::execute_handler! {
    fn recall_execute(_tool_call_id, params) {
        let args: Value = serde_json::from_str(&params.to_string_lossy()).unwrap_or_else(|_| json!({}));
        let outcome = with_state(|state| -> ToolOutcome {
            let paused = session_paused(Some(state.enabled), state.frozen);
            let session_id = if state.session_id.is_empty() { None } else { Some(state.session_id.clone()) };
            let recall_args = RecallArgs {
                tool_call_id: args.get("toolCallId").and_then(Value::as_str).map(str::to_string),
                pattern: args.get("pattern").and_then(Value::as_str).map(str::to_string),
                offset: args.get("offset").and_then(Value::as_f64),
                limit: args.get("limit").and_then(Value::as_f64),
                char_offset: args.get("charOffset").and_then(Value::as_f64),
                ..Default::default()
            };
            let recalls: RefCell<Vec<(String, Option<String>)>> = RefCell::new(Vec::new());
            let out = {
                let callback = |tool_call: &str, source: Option<&str>| {
                    if !paused {
                        recalls.borrow_mut().push((tool_call.to_string(), source.map(str::to_string)));
                    }
                };
                recall_shadow(
                    &recall_args,
                    session_id.as_deref(),
                    &state.store,
                    if paused { None } else { Some(&callback) },
                )
            };
            for (target, source) in recalls.into_inner() {
                state.controller.record_recall(&target, source.as_deref());
            }
            tool_ok(out.details, out.text.as_deref())
        })
        .unwrap_or_else(|| tool_err("live compact unavailable"));
        TOOL_RESULTS.insert(ToolPayload { body: outcome.body, error: outcome.error })
    }
}

// ---------------------------------------------------------------------------
// /live-compact command
// ---------------------------------------------------------------------------

fn usage_line() -> &'static str {
    "/live-compact status | help | statusbar on|off | status-bar on|off | panel on|off | widget on|off | preset latest|paper-v1|experimental|vnext | freeze | unfreeze | disable | enable"
}

rpi_plugin_sdk::string_handler! {
    fn command_handler(args_json, out, _user_data) {
        let envelope: Value = serde_json::from_str(args_json).unwrap_or_else(|_| json!({}));
        let raw = envelope.get("args").and_then(Value::as_str).unwrap_or("").trim().to_string();
        let message = with_state(|state| {
            let cmd = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            let value = cmd.split_whitespace().nth(1).unwrap_or("");
            let visible = state.statusbar.unwrap_or(state.env.statusbar);
            let visibility = format!("statusbar {}", if visible { "on" } else { "off" });
            let controls = format!(
                "session {} · freeze {}",
                if state.enabled { "enabled" } else { "disabled" },
                if state.frozen { "on" } else { "off" }
            );
            let usage = usage_line();
            let mut message: String;
            let mut save = false;
            if cmd.is_empty() || cmd == "status" {
                message = format!("{}\n{}\n{}", panel_lines(state), controls, visibility);
            } else if cmd == "help" {
                message = format!("{usage}\n{controls}\n{visibility}");
            } else if cmd == "statusbar on" || cmd == "statusbar off" || cmd == "status-bar on" || cmd == "status-bar off" {
                state.statusbar = Some(cmd.ends_with(" on"));
                message = format!("Live Compact statusbar {value}");
                save = true;
            } else if cmd == "panel on" || cmd == "panel off" || cmd == "widget on" || cmd == "widget off" {
                state.panel = Some(cmd.ends_with(" on"));
                message = format!("Live Compact panel {value}");
                save = true;
            } else if let Some(preset_value) = cmd.strip_prefix("preset ") {
                if matches!(preset_value, "latest" | "paper-v1" | "experimental" | "vnext") {
                    match state.controller.set_preset(preset_value) {
                        Ok(()) => {
                            message = format!("Live Compact preset {}", state.controller.preset_name());
                            save = true;
                        }
                        Err(error) => message = error,
                    }
                } else {
                    message = format!("{usage}\n{controls}\n{visibility}");
                }
            } else if matches!(cmd.as_str(), "freeze" | "unfreeze" | "disable" | "enable") {
                match cmd.as_str() {
                    "freeze" => {
                        state.frozen = true;
                        message = format!("Live Compact frozen{}", if state.enabled { "" } else { " (disabled)" });
                    }
                    "unfreeze" => {
                        state.frozen = false;
                        message = "Live Compact unfrozen".into();
                    }
                    "disable" => {
                        state.enabled = false;
                        message = format!("Live Compact disabled{}", if state.frozen { " (frozen)" } else { "" });
                    }
                    _ => {
                        state.enabled = true;
                        message = format!("Live Compact enabled{}", if state.frozen { " (frozen)" } else { "" });
                    }
                }
                state.controller.on_controls_changed();
                state.fold_call_id = None;
                save = true;
            } else {
                message = format!("{usage}\n{controls}\n{visibility}");
            }
            if save {
                let prefs = lc_engine::shadow::Preferences {
                    preset: state.controller.preset_name().to_string(),
                    frozen: state.frozen,
                    enabled: Some(state.enabled),
                    panel: state.panel,
                    statusbar: state.statusbar,
                };
                if state.session_id.is_empty() || !state.store.save_preferences(&state.session_id, &prefs) {
                    message.push_str(" (memory only)");
                }
            }
            refresh_status(state);
            message
        });
        let message = message.unwrap_or_else(|| "Live Compact unavailable".to_string());
        i32::from(!out.write(json!({"text": message}).to_string()))
    }
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

fn tool_schema(
    name: &str,
    description: &str,
    parameters: Value,
) -> Box<rpi_plugin_sdk::StableToolSchema> {
    Box::new(rpi_plugin_sdk::StableToolSchema {
        name: StbString::from_string(name.to_string()),
        description: StbString::from_string(description.to_string()),
        parameters: StbString::from_string(parameters.to_string()),
    })
}

const CONTEXT_SCHEMA: &str = r#"{
  "type": "object",
  "additionalProperties": false,
  "properties": {
    "action": {"type": "string", "minLength": 1, "maxLength": 7, "enum": ["read", "find", "fold", "replace"]},
    "target": {"type": "string", "minLength": 1, "maxLength": 300},
    "query": {"type": "string", "minLength": 1, "maxLength": 512},
    "queries": {"type": "array", "items": {"type": "string", "minLength": 1, "maxLength": 512}, "minItems": 1, "maxItems": 8},
    "offset": {"type": "integer", "minimum": 1},
    "limit": {"type": "integer", "minimum": 1},
    "charOffset": {"type": "integer", "minimum": 1},
    "changes": {"type": "array", "minItems": 1, "maxItems": 8, "items": {"type": "object", "additionalProperties": false, "required": ["start_id", "text"], "properties": {
      "start_id": {"type": "string", "minLength": 1, "maxLength": 256, "description": "First group ID from the current notice. For A..B use {start_id: \"A\", end_id: \"B\"}. For one group use its ID and omit end_id."},
      "end_id": {"type": "string", "minLength": 1, "maxLength": 256, "description": "Last group ID, inclusive (\"B\" in A..B). Omit for a single group. All groups must be adjacent, listed and of one type within one user turn."},
      "text": {"type": ["string", "null"], "maxLength": 32000},
      "correction": {"type": "boolean", "description": "Experimental only. Append a factual correction for one summary at the tail."},
      "override": {"type": "boolean", "description": "Experimental only. Permit a non-shrinking rewrite of one summary in place."}
    }}}
  },
  "required": ["action"]
}"#;

const RECALL_SCHEMA: &str = r#"{
  "type": "object",
  "additionalProperties": false,
  "properties": {
    "toolCallId": {"type": "string", "minLength": 1, "description": "Tool call ID, cut:id, ingress:id, fold:index, fold:id or fold:id:catalog. Optional #L1-L20."},
    "pattern": {"type": "string", "minLength": 1, "maxLength": 200, "description": "Case-sensitive text or /regex/flags. Use instead of toolCallId."},
    "charOffset": {"type": "integer", "minimum": 1, "description": "Continuation position in the same line range. Pass nextCharOffset with the same offset and limit."},
    "offset": {"type": "integer", "minimum": 1, "description": "First line to retrieve, starting at 1."},
    "limit": {"type": "integer", "minimum": 1, "description": "Maximum lines for toolCallId, or maximum matches for pattern (default 20)."}
  }
}"#;

export_plugin!(|api| {
    let env = EnvSettings::from_env();
    let shadow_root = env
        .shadow
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(default_shadow_root);
    let mut store = ShadowStore::new(shadow_root.clone());
    if let Some(max_mb) = env.shadow_max_mb {
        store = store.with_max_mb(max_mb);
    }
    let log_root = telemetry_root();
    let controller = make_controller(&env, &log_root);
    let state = PluginState {
        env: env.clone(),
        store,
        controller,
        session_id: String::new(),
        cuts: Vec::new(),
        folds: Vec::new(),
        last_sources: Vec::new(),
        turn_assistants: Vec::new(),
        turn_tool_results: Vec::new(),
        assistant_cache: HashMap::new(),
        assistant_order: VecDeque::new(),
        tool_cache: HashMap::new(),
        tool_order: VecDeque::new(),
        model_id: String::new(),
        provider: String::new(),
        api: String::new(),
        model_window: None,
        cost: None,
        compaction_settings: json!({}),
        host_loaded: false,
        cwd: String::new(),
        last_usage: None,
        guard_reason: None,
        last_user_source_id: None,
        fold_call_id: None,
        excluded: HashSet::new(),
        pin_guard: None,
        frozen: false,
        enabled: true,
        statusbar: None,
        panel: None,
        panel_registered: false,
        hooks: ApiHooks {
            runtime_action: Some(api.runtime_action),
            free_string: Some(api.free_string),
            user_data: api.user_data,
        },
        log_root,
    };
    // Preferences and persisted projection load once the real session id is
    // known (first context_source/transform_context request).
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);

    let register_tool = match api.register_tool {
        Some(f) => f,
        None => return 1,
    };
    let context_schema = tool_schema(
        "live_compact_context",
        "Read archived output by ingress:id, cut:id, toolCallId, fold:index, fold:id:catalog or fold:id#L1-L20. Find literal query in a target or queries in completed groups. Only on a current notice, call fold (alias replace) alone with ordered changes. Use text:null to delete whole groups. For disjoint summary merges, delete earlier summaries and put the merged state on the later span.",
        serde_json::from_str(CONTEXT_SCHEMA).unwrap(),
    );
    let rc = register_tool(
        &*context_schema,
        context_execute,
        context_poll,
        context_cancel,
        context_destroy,
        plugin_free_string,
    );
    drop(context_schema);
    if rc != 0 {
        return rc;
    }
    if env.recall {
        let recall_schema = tool_schema(
            "live_compact_recall",
            "Search backed-up tool output in the current persisted session, or retrieve its original text by exact toolCallId.",
            serde_json::from_str(RECALL_SCHEMA).unwrap(),
        );
        let rc = register_tool(
            &*recall_schema,
            recall_execute,
            context_poll,
            context_cancel,
            context_destroy,
            plugin_free_string,
        );
        drop(recall_schema);
        if rc != 0 {
            return rc;
        }
    }

    // L1 ingress.
    let _ = rpi_plugin_sdk::register_tool_result(api, on_tool_result, std::ptr::null_mut());

    // L2/L3 request patches, notices and compaction policy.
    if rpi_plugin_sdk::register_context_transform(api, on_transform_context, std::ptr::null_mut())
        != 0
    {
        // Older hosts without the slot degrade to L1-only.
    }
    let _ = rpi_plugin_sdk::register_context_source(
        api,
        "live_compact",
        on_context_source,
        std::ptr::null_mut(),
    );
    let _ = rpi_plugin_sdk::register_execution_hook(
        api,
        "before_compact",
        on_before_compact,
        std::ptr::null_mut(),
    );

    // Events.
    let register_event = match api.register_event_handler {
        Some(f) => f,
        None => return 2,
    };
    let handlers: [(
        rpi_plugin_sdk::EventTag,
        extern "C" fn(rpi_plugin_sdk::StablePluginEvent, *mut c_void) -> i32,
    ); 5] = [
        (rpi_plugin_sdk::EventTag::TurnEndPayload, on_turn_end),
        (rpi_plugin_sdk::EventTag::SessionCompact, on_session_compact),
        (rpi_plugin_sdk::EventTag::ModelSelect, on_model_select),
        (rpi_plugin_sdk::EventTag::MessageEnd, on_message_end),
        (
            rpi_plugin_sdk::EventTag::SessionShutdown,
            on_session_shutdown,
        ),
    ];
    for (tag, handler) in handlers {
        let _ = register_event(tag, handler, std::ptr::null_mut());
    }

    // Command.
    if let Some(register_command) = api.register_command {
        let _ = register_command(
            StbStringRef::from_str("live-compact"),
            StbStringRef::from_str("Live Compact × Penro Loop status and controls"),
            command_handler,
        );
    }

    if let Some(declare) = api.declare {
        let _ = declare(StbStringRef::from_str(r#"{"priority":60}"#));
    }
    0
});

#[cfg(test)]
mod tests {
    use super::*;
    use lc_engine::fold::solo_call;
    use lc_engine::plan::{rounds_from_projection, CutSettings};

    fn test_state() -> PluginState {
        let env = EnvSettings::from_env();
        let root = std::env::temp_dir().join(format!(
            "rpi-live-compact-unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let controller = make_controller(&env, &root);
        PluginState {
            env,
            store: ShadowStore::new(root.join("shadow")),
            controller,
            session_id: "test-session".into(),
            cuts: Vec::new(),
            folds: Vec::new(),
            last_sources: Vec::new(),
            turn_assistants: Vec::new(),
            turn_tool_results: Vec::new(),
            assistant_cache: HashMap::new(),
            assistant_order: VecDeque::new(),
            tool_cache: HashMap::new(),
            tool_order: VecDeque::new(),
            model_id: "glm-5.3".into(),
            provider: "openai".into(),
            api: "openai-completions".into(),
            model_window: Some(200000.0),
            cost: None,
            compaction_settings: json!({}),
            host_loaded: true,
            cwd: String::new(),
            last_usage: None,
            guard_reason: None,
            last_user_source_id: None,
            fold_call_id: None,
            excluded: HashSet::new(),
            pin_guard: None,
            frozen: false,
            enabled: true,
            statusbar: None,
            panel: None,
            panel_registered: false,
            hooks: ApiHooks {
                runtime_action: None,
                free_string: None,
                user_data: std::ptr::null_mut(),
            },
            log_root: root,
        }
    }

    #[test]
    fn cached_assistant_restores_tool_call_rounds() {
        let mut state = test_state();
        let raw = json!({
            "kind": "assistant",
            "role": "assistant",
            "content": [{"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "ls"}}],
            "api": "openai-completions",
            "stopReason": "toolUse",
            "timestamp": 100
        });
        let message = normalize_event_message(&raw).unwrap();
        remember_assistant(&mut state, message);
        let result_raw = json!({
            "kind": "tool_result",
            "role": "toolResult",
            "toolCallId": "c1",
            "toolName": "bash",
            "content": [{"type": "text", "text": "x".repeat(60000)}],
            "isError": false,
            "timestamp": 101
        });
        let result = normalize_event_message(&result_raw).unwrap();
        assert_eq!(message_role(&result), "toolResult");
        remember_tool_result(&mut state, result, true);

        let sources = vec![
            json!({"role": "user", "timestamp": 90, "editable": [{"block": 0, "text": "go"}]}),
            json!({"role": "assistant", "timestamp": 100}),
            json!({"role": "toolResult", "timestamp": 101, "toolCallId": "c1", "toolName": "bash", "editable": [{"block": 0, "text": "x".repeat(60000)}]}),
            json!({"role": "user", "timestamp": 200, "editable": [{"block": 0, "text": "next"}]}),
        ];
        let items = items_from_sources(&sources, &state);
        assert_eq!(items[1].message["content"][0]["type"], "toolCall");
        let rounds = rounds_from_projection(&items);
        assert_eq!(rounds.len(), 1);
        let env = state.env.clone();
        let cuts = select_cuts(
            &items,
            &SelectOptions {
                total_tokens: 150000.0,
                big_gate: f64::INFINITY,
                drain: false,
                start_tokens: 1000.0,
                compacted: false,
                settings: Some(CutSettings {
                    keep_rounds: 0.0,
                    keep_tokens: 0.0,
                    chunk_min: 1000.0,
                    cut_failed: false,
                    failed_min: 4000.0,
                }),
                guard_user_spans: Some(0.0),
                context_window: 200000.0,
                excluded: HashSet::new(),
                env: &env,
            },
        );
        assert_eq!(
            cuts.len(),
            1,
            "plugin-shaped projection must produce L2 cuts"
        );
    }

    #[test]
    fn current_items_allow_solo_fold_queue() {
        let mut state = test_state();
        let assistant = normalize_event_message(&json!({
            "kind": "assistant",
            "role": "assistant",
            "content": [{"type": "toolCall", "id": "f1", "name": "live_compact_context", "arguments": {"action": "fold", "changes": []}}],
            "stopReason": "toolUse",
            "timestamp": 300
        }))
        .unwrap();
        remember_assistant(&mut state, assistant);
        let items = current_items(&state);
        let groups = groups_of(&items);
        assert_eq!(solo_call(&groups, "f1", false).unwrap().id, "ra300");
    }

    #[test]
    fn request_patch_emits_fold_and_cut_text_without_duplicates() {
        let sources = vec![
            json!({"role": "user", "timestamp": 1, "editable": [{"block": 0, "text": "old user"}]}),
            json!({"role": "assistant", "timestamp": 2}),
            json!({"role": "toolResult", "timestamp": 3, "toolCallId": "call1", "toolName": "bash", "editable": [{"block": 0, "text": "old result"}]}),
            json!({"role": "assistant", "timestamp": 4}),
            json!({"role": "toolResult", "timestamp": 5, "toolCallId": "call2", "toolName": "bash", "editable": [{"block": 0, "text": "another result"}]}),
            json!({"role": "user", "timestamp": 6, "editable": [{"block": 0, "text": "latest"}]}),
        ];
        let folds = vec![FoldPatch {
            target: "fold:x".into(),
            ids: vec!["a2".into(), "call1".into()],
            summary: Some("SUMMARY".into()),
        }];
        let cuts = vec![CutPatch {
            tool_call_id: "call2".into(),
            card: "CARD".into(),
        }];
        let patch = build_request_patch(&sources, &folds, &cuts);
        let tool_text = patch["toolText"].as_array().unwrap();
        assert_eq!(tool_text.len(), 2);
        assert_eq!(tool_text[0]["index"], 2);
        assert_eq!(tool_text[0]["text"], "SUMMARY");
        assert_eq!(tool_text[1]["index"], 4);
        assert_eq!(tool_text[1]["text"], "CARD");
        assert!(patch.get("userText").is_none());

        let deletion = vec![FoldPatch {
            target: "fold:d".into(),
            ids: vec!["a2".into(), "call1".into()],
            summary: None,
        }];
        let patch = build_request_patch(&sources, &deletion, &[]);
        assert_eq!(patch["toolText"][0]["text"], FOLD_PLACEHOLDER);
    }

    #[test]
    fn fold_logical_view_replaces_first_and_drops_rest() {
        let items = vec![
            Item {
                index: 0,
                source_id: "a2".into(),
                message: json!({"role": "assistant", "content": [{"type": "toolCall", "id": "call1", "name": "bash", "arguments": {}}]}),
            },
            Item {
                index: 1,
                source_id: "call1".into(),
                message: json!({"role": "toolResult", "content": [{"type": "text", "text": "raw"}]}),
            },
            Item {
                index: 2,
                source_id: "u3".into(),
                message: json!({"role": "user", "content": [{"type": "text", "text": "next"}]}),
            },
        ];
        let folds = vec![FoldPatch {
            target: "fold:x".into(),
            ids: vec!["a2".into(), "call1".into()],
            summary: Some("SUMMARY".into()),
        }];
        let view = apply_fold_view(&items, &folds);
        assert_eq!(view.len(), 2);
        assert_eq!(view[0].source_id, "a2");
        assert_eq!(text_of(&view[0].message["content"]), "SUMMARY");
        assert_eq!(view[1].source_id, "u3");
    }

    #[test]
    fn find_groups_handles_cjk_cue_safely() {
        let items = vec![
            Item {
                index: 0,
                source_id: "u1".into(),
                message: json!({"role": "user", "content": [{"type": "text", "text": "old"}]}),
            },
            Item {
                index: 1,
                source_id: "a1".into(),
                message: json!({"role": "assistant", "stopReason": "toolUse", "content": [{"type": "toolCall", "id": "c1", "name": "bash", "arguments": {}}]}),
            },
            Item {
                index: 2,
                source_id: "c1".into(),
                message: json!({"role": "toolResult", "toolCallId": "c1", "toolName": "bash", "content": [{"type": "text", "text": format!("{}目标字{}", "中文".repeat(80), "尾部".repeat(80))}]}),
            },
            Item {
                index: 3,
                source_id: "u2".into(),
                message: json!({"role": "user", "content": [{"type": "text", "text": "new"}]}),
            },
        ];
        let result = find_groups(&items, None, &json!({"queries": ["目标字"]}), false).unwrap();
        let matches = result["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        assert!(matches[0]["cue"].as_str().unwrap().contains("目标字"));
    }

    #[test]
    fn persisted_state_round_trip_parses() {
        let mut state = test_state();
        let data = json!({
            "version": 1,
            "cuts": [{"toolCallId": "call1", "card": "CARD"}],
            "folds": [{"target": "fold:x", "ids": ["a2", "call1"], "summary": "SUMMARY"}]
        });
        parse_persisted_state(&mut state, &data);
        assert_eq!(state.cuts.len(), 1);
        assert_eq!(state.cuts[0].card, "CARD");
        assert_eq!(state.folds.len(), 1);
        assert_eq!(
            state.folds[0].ids,
            vec!["a2".to_string(), "call1".to_string()]
        );
    }

    // ---- Hook-level tests with a fake host runtime ------------------------

    use lc_engine::fold::{prefix_key, Grant};
    use lc_engine::policy::Mode;
    use lc_engine::route::{FoldConservatism, GuardMode};
    use std::convert::TryFrom;

    #[derive(Default)]
    struct FakeHost {
        usage: (f64, f64),
        appended: Vec<Value>,
        branch_entries: Vec<Value>,
    }

    static FAKE_HOST: Mutex<FakeHost> = Mutex::new(FakeHost {
        usage: (0.0, 0.0),
        appended: Vec::new(),
        branch_entries: Vec::new(),
    });
    static HOOK_LOCK: Mutex<()> = Mutex::new(());

    extern "C" fn fake_runtime_action(
        id: u32,
        args: StbStringRef,
        out: *mut StbString,
        _user_data: *mut c_void,
    ) -> i32 {
        let args_val: Value = serde_json::from_str(unsafe { args.as_str() }).unwrap_or(Value::Null);
        let result = match RuntimeActionId::try_from(id).ok() {
            Some(RuntimeActionId::SetStatus) | Some(RuntimeActionId::UiComponent) => {
                json!({"ok": true})
            }
            _ if id == ACTION_GET_CAPABILITIES => json!({
                "provider": {
                    "id": "openai",
                    "model": "glm-5.3",
                    "api": "openai-completions",
                    "contextWindow": 200000
                }
            }),
            _ if id == ACTION_GET_SETTINGS => json!({
                "compaction": {"enabled": true, "reserveTokens": 16384, "keepRecentTokens": 8192}
            }),
            Some(RuntimeActionId::GetExecutionContext) => json!({"cwd": "C:/work"}),
            Some(RuntimeActionId::GetContextUsage) => {
                let host = FAKE_HOST.lock().unwrap();
                json!({"tokens": host.usage.0, "window": host.usage.1})
            }
            Some(RuntimeActionId::AppendEntry) => {
                FAKE_HOST.lock().unwrap().appended.push(args_val);
                json!({"entryId": "fake-entry"})
            }
            Some(RuntimeActionId::GetSessionBranch) => {
                let host = FAKE_HOST.lock().unwrap();
                json!({
                    "entries": host.branch_entries,
                    "filtered": true,
                    "count": host.branch_entries.len()
                })
            }
            _ => json!({}),
        };
        unsafe { *out = StbString::from_string(result.to_string()) };
        0
    }

    fn base_env() -> EnvSettings {
        EnvSettings {
            preset: Preset::Latest,
            statusbar: false,
            active_work_hysteresis: 2.0,
            local_cut: false,
            ingress_offload: false,
            ingress_min_tokens: 0,
            stage_fold: true,
            fold_conservatism: FoldConservatism::Auto,
            append_only_guard: GuardMode::Off,
            start: None,
            pressure: None,
            guard_user_spans: None,
            keep_rounds: None,
            keep_tokens: None,
            chunk_min: None,
            cut_failed: false,
            failed_min: None,
            require_backup: None,
            shadow: None,
            shadow_max_mb: None,
            log: None,
            log_max_kb: None,
            recall: true,
            settle_sweep: false,
        }
    }

    fn unique_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "rpi-live-compact-hook-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn install_state(env: EnvSettings, root: PathBuf) {
        let controller = make_controller(&env, &root);
        let state = PluginState {
            env,
            store: ShadowStore::new(root.join("shadow")),
            controller,
            session_id: String::new(),
            cuts: Vec::new(),
            folds: Vec::new(),
            last_sources: Vec::new(),
            turn_assistants: Vec::new(),
            turn_tool_results: Vec::new(),
            assistant_cache: HashMap::new(),
            assistant_order: VecDeque::new(),
            tool_cache: HashMap::new(),
            tool_order: VecDeque::new(),
            model_id: String::new(),
            provider: String::new(),
            api: String::new(),
            model_window: None,
            cost: None,
            compaction_settings: json!({}),
            host_loaded: false,
            cwd: String::new(),
            last_usage: None,
            guard_reason: None,
            last_user_source_id: None,
            fold_call_id: None,
            excluded: HashSet::new(),
            pin_guard: None,
            frozen: false,
            enabled: true,
            statusbar: None,
            panel: None,
            panel_registered: false,
            hooks: ApiHooks {
                runtime_action: Some(fake_runtime_action),
                free_string: Some(rpi_plugin_sdk::callbacks::free_string),
                user_data: std::ptr::null_mut(),
            },
            log_root: root,
        };
        *STATE.lock().unwrap() = Some(state);
    }

    fn call_transform(input: Value) -> Value {
        let text = input.to_string();
        let mut out = StbString::empty();
        let rc = on_transform_context(
            StbStringRef::from_str(&text),
            &mut out,
            std::ptr::null_mut(),
        );
        assert_eq!(rc, 0);
        let output = unsafe { out.to_string_lossy() };
        unsafe { plugin_free_string(out) };
        serde_json::from_str(&output).unwrap()
    }

    fn call_tool_result(input: Value) -> Value {
        let text = input.to_string();
        let mut out = StbString::empty();
        let rc = on_tool_result(
            StbStringRef::from_str(&text),
            &mut out,
            std::ptr::null_mut(),
        );
        assert_eq!(rc, 0);
        let output = unsafe { out.to_string_lossy() };
        unsafe { plugin_free_string(out) };
        serde_json::from_str(&output).unwrap()
    }

    fn call_message_end(message: Value) {
        let event = rpi_plugin_sdk::StablePluginEvent::message(
            rpi_plugin_sdk::EventTag::MessageEnd,
            StbString::from_string(message.to_string()),
        );
        assert_eq!(on_message_end(event, std::ptr::null_mut()), 0);
    }

    fn call_turn_end(outcome: &str, stop_reason: &str) {
        let payload = json!({
            "outcome": outcome,
            "stopReason": stop_reason,
            "toolResultCount": 1,
            "pendingMessages": 0
        })
        .to_string();
        let event = rpi_plugin_sdk::StablePluginEvent::data(
            rpi_plugin_sdk::EventTag::TurnEndPayload,
            StbString::from_string(payload),
        );
        assert_eq!(on_turn_end(event, std::ptr::null_mut()), 0);
    }

    fn call_context_tool(args: Value, tool_call_id: &str) -> (String, Option<String>) {
        let params = StbString::from_string(args.to_string());
        let handle = context_execute(
            StbStringRef::from_str(tool_call_id),
            params,
            Some(plugin_free_string),
        );
        let step = context_poll(handle, None, std::ptr::null_mut());
        let result = match step.tag {
            rpi_plugin_sdk::StepResultTag::Done => {
                let value = unsafe { step.done_payload().result };
                let text = unsafe { value.to_string_lossy() };
                unsafe { plugin_free_string(value) };
                (text, None)
            }
            rpi_plugin_sdk::StepResultTag::Err => {
                let value = unsafe { step.err_payload().message };
                let text = unsafe { value.to_string_lossy() };
                unsafe { plugin_free_string(value) };
                (String::new(), Some(text))
            }
            _ => (String::new(), Some("pending".into())),
        };
        context_destroy(handle);
        result
    }

    fn source_user(timestamp: i64, text: &str) -> Value {
        json!({"role": "user", "timestamp": timestamp, "editable": [{"block": 0, "text": text}]})
    }

    fn call_context_source(input: Value) -> Value {
        let text = input.to_string();
        let mut out = StbString::empty();
        let rc = on_context_source(
            StbStringRef::from_str(&text),
            &mut out,
            std::ptr::null_mut(),
        );
        assert_eq!(rc, 0);
        let output = unsafe { out.to_string_lossy() };
        unsafe { plugin_free_string(out) };
        serde_json::from_str(&output).unwrap()
    }

    #[test]
    fn l2_hook_flow_cuts_large_result_and_replays_backup_card() {
        let _lock = HOOK_LOCK.lock().unwrap();
        *FAKE_HOST.lock().unwrap() = FakeHost {
            usage: (180000.0, 200000.0),
            appended: Vec::new(),
            branch_entries: Vec::new(),
        };
        let mut env = base_env();
        env.local_cut = true;
        env.stage_fold = false;
        env.keep_rounds = Some("0".into());
        install_state(env, unique_root("l2"));

        let first = call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "glm-5.3",
            "window": 200000, "estimatedTokens": 180000,
            "sources": [source_user(10, "start")]
        }));
        assert_eq!(first["action"], "continue");

        call_message_end(json!({
            "kind": "assistant", "role": "assistant", "api": "openai-completions",
            "content": [{"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "ls"}}],
            "stopReason": "toolUse", "timestamp": 100
        }));
        let big = "x".repeat(60000);
        let patch = call_tool_result(json!({
            "toolCallId": "c1", "toolName": "bash", "input": {"command": "ls"},
            "content": [{"type": "text", "text": big}], "details": {"exitCode": 0}, "isError": false
        }));
        assert_eq!(patch, json!({}));
        call_message_end(json!({
            "kind": "tool_result", "role": "toolResult", "toolCallId": "c1", "toolName": "bash",
            "content": [{"type": "text", "text": big}], "isError": false, "timestamp": 105
        }));
        call_turn_end("stop", "toolUse");

        let (cuts_len, card) = with_state(|state| {
            (
                state.cuts.len(),
                state
                    .cuts
                    .first()
                    .map(|cut| cut.card.clone())
                    .unwrap_or_default(),
            )
        })
        .unwrap();
        assert_eq!(cuts_len, 1, "L2 should propose one cut");
        assert!(card.contains("spine-checkpoint"));
        assert!(card.contains("原文已备份"));
        assert!(card.contains("live_compact_recall"));

        let persisted = FAKE_HOST.lock().unwrap().appended.clone();
        assert!(persisted.iter().any(|entry| {
            entry.get("customType").and_then(Value::as_str) == Some(STATE_CUSTOM_TYPE)
                && entry["data"]["cuts"]
                    .as_array()
                    .map(|c| c.len() == 1)
                    .unwrap_or(false)
        }));

        let replay = call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "glm-5.3",
            "window": 200000, "estimatedTokens": 180000,
            "sources": [
                source_user(10, "start"),
                {"role": "assistant", "timestamp": 100},
                {"role": "toolResult", "timestamp": 105, "toolCallId": "c1", "toolName": "bash", "editable": [{"block": 0, "text": big}]},
                source_user(200, "next")
            ]
        }));
        assert_eq!(replay["action"], "replace");
        let edits = replay["value"]["toolText"].as_array().unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0]["index"], 2);
        assert_eq!(edits[0]["text"], card);

        let confirmed = call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "glm-5.3",
            "window": 200000, "estimatedTokens": 180000,
            "sources": [
                source_user(10, "start"),
                {"role": "assistant", "timestamp": 100},
                {"role": "toolResult", "timestamp": 105, "toolCallId": "c1", "toolName": "bash", "editable": [{"block": 0, "text": card}]},
                source_user(200, "next")
            ]
        }));
        assert_eq!(confirmed["action"], "replace");
        let (stats_cuts, proposed_cleared) = with_state(|state| {
            (
                state.controller.stats.cuts,
                state.controller.proposed.is_none(),
            )
        })
        .unwrap();
        assert_eq!(stats_cuts, 1.0);
        assert!(proposed_cleared);
        *STATE.lock().unwrap() = None;
    }

    #[test]
    fn l3_hook_flow_queues_commits_and_patches_fold_summary() {
        let _lock = HOOK_LOCK.lock().unwrap();
        *FAKE_HOST.lock().unwrap() = FakeHost {
            usage: (180000.0, 200000.0),
            appended: Vec::new(),
            branch_entries: Vec::new(),
        };
        install_state(base_env(), unique_root("l3"));

        let first = call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "glm-5.3",
            "window": 200000, "estimatedTokens": 100,
            "sources": [source_user(10, "start")]
        }));
        assert_eq!(first["action"], "continue");

        call_message_end(json!({
            "kind": "assistant", "role": "assistant", "api": "openai-completions",
            "content": [{"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "ls"}}],
            "stopReason": "toolUse", "timestamp": 100
        }));
        let big = "y".repeat(60000);
        call_message_end(json!({
            "kind": "tool_result", "role": "toolResult", "toolCallId": "c1", "toolName": "bash",
            "content": [{"type": "text", "text": big}], "isError": false, "timestamp": 105
        }));

        let prepared = call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "glm-5.3",
            "window": 200000, "estimatedTokens": 150000,
            "sources": [
                source_user(10, "start"),
                {"role": "assistant", "timestamp": 100},
                {"role": "toolResult", "timestamp": 105, "toolCallId": "c1", "toolName": "bash", "editable": [{"block": 0, "text": big}]},
                source_user(200, "do next task")
            ]
        }));
        assert_eq!(prepared["action"], "continue");

        // Install the grant that a prior context_source notice would have issued.
        with_state(|state| {
            let items = current_logical_items(state);
            let groups = groups_of(&items);
            assert_eq!(groups.len(), 3);
            let work = groups.iter().find(|group| group.id == "ra100").unwrap();
            let fingerprint = lc_engine::fold::group_fingerprint(work);
            let mut spans = HashMap::new();
            spans.insert(work.id.clone(), fingerprint);
            state.controller.grant = Some(Grant {
                user: "ru200".into(),
                spans,
                revision_only: false,
                preset: Preset::Latest,
                notice: String::new(),
                retry: false,
                decision_mode: Mode::Done,
                fold_only_authorized: false,
                authorized_ids: vec!["ra100".into()],
                authorized_work_ids: vec!["ra100".into()],
                authorized_summary_ids: vec![],
                retry_step: None,
                prefix_key: prefix_key(&groups),
            });
        });

        call_message_end(json!({
            "kind": "assistant", "role": "assistant", "api": "openai-completions",
            "content": [{"type": "toolCall", "id": "f1", "name": "live_compact_context",
                         "arguments": {"action": "fold", "changes": [{"start_id": "ra100", "text": "folded work summary"}]}}],
            "stopReason": "toolUse", "timestamp": 300
        }));
        let (done, error) = call_context_tool(
            json!({"action": "fold", "changes": [{"start_id": "ra100", "text": "folded work summary"}]}),
            "f1",
        );
        assert!(error.is_none(), "fold queue failed: {error:?}");
        let queued: Value = serde_json::from_str(&done).unwrap();
        assert_eq!(queued["details"]["boundary"], "turn_end");
        assert!(with_state(|state| state.fold_call_id.as_deref() == Some("f1")).unwrap());

        call_message_end(json!({
            "kind": "tool_result", "role": "toolResult", "toolCallId": "f1", "toolName": "live_compact_context",
            "content": [{"type": "text", "text": "{\"queued\":[\"fold\"],\"boundary\":\"turn_end\"}"}],
            "isError": false, "timestamp": 305
        }));
        call_turn_end("stop", "toolUse");

        let (folds, summary) = with_state(|state| {
            (
                state.folds.len(),
                state
                    .folds
                    .first()
                    .and_then(|fold| fold.summary.clone())
                    .unwrap_or_default(),
            )
        })
        .unwrap();
        assert_eq!(folds, 1, "fold commit should record one applied fold");
        assert!(summary.contains("folded work summary"));
        assert!(summary.contains("[shadow:fold:"));

        let applied = call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "glm-5.3",
            "window": 200000, "estimatedTokens": 100000,
            "sources": [
                source_user(10, "start"),
                {"role": "assistant", "timestamp": 100},
                {"role": "toolResult", "timestamp": 105, "toolCallId": "c1", "toolName": "bash", "editable": [{"block": 0, "text": big}]},
                source_user(200, "do next task"),
                {"role": "assistant", "timestamp": 300},
                {"role": "toolResult", "timestamp": 305, "toolCallId": "f1", "toolName": "live_compact_context", "editable": [{"block": 0, "text": "queued"}]},
                source_user(400, "third task")
            ]
        }));
        assert_eq!(applied["action"], "replace");
        let edits = applied["value"]["toolText"].as_array().unwrap();
        let fold_edit = edits.iter().find(|edit| edit["index"] == 2).unwrap();
        assert_eq!(fold_edit["text"], summary);
        let (stats_folds, receipts) = with_state(|state| {
            (
                state.controller.stats.folds,
                state.controller.receipts().contains("f1"),
            )
        })
        .unwrap();
        assert_eq!(stats_folds, 1.0);
        assert!(receipts);
        let persisted = FAKE_HOST.lock().unwrap().appended.clone();
        assert!(persisted.iter().any(|entry| {
            entry.get("customType").and_then(Value::as_str) == Some(STATE_CUSTOM_TYPE)
                && entry["data"]["folds"]
                    .as_array()
                    .map(|f| f.len() == 1)
                    .unwrap_or(false)
        }));
        *STATE.lock().unwrap() = None;
    }

    #[test]
    fn context_source_notice_grant_survives_transform_context_for_same_user() {
        let _lock = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        *FAKE_HOST.lock().unwrap() = FakeHost {
            usage: (11000.0, 12000.0),
            appended: Vec::new(),
            branch_entries: Vec::new(),
        };
        install_state(base_env(), unique_root("notice-order"));

        let first = call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "glm-5.3",
            "window": 12000, "estimatedTokens": 100,
            "sources": [source_user(10, "start")]
        }));
        assert_eq!(first["action"], "continue");

        call_message_end(json!({
            "kind": "assistant", "role": "assistant", "api": "openai-completions",
            "content": [{"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "ls"}}],
            "stopReason": "toolUse", "timestamp": 100
        }));
        let big = "y".repeat(60000);
        call_message_end(json!({
            "kind": "tool_result", "role": "toolResult", "toolCallId": "c1", "toolName": "bash",
            "content": [{"type": "text", "text": big}], "isError": false, "timestamp": 105
        }));

        let notice = call_context_source(json!({
            "sessionId": "s1", "provider": "openai", "model": "glm-5.3",
            "window": 12000, "estimatedTokens": 11000,
            "latestUser": source_user(200, "do next task")
        }));
        let notice_text = notice["value"]
            .as_str()
            .expect("fold notice should be issued");
        assert_eq!(notice["action"], "handled");
        assert!(notice_text.contains("<live_compact_notice>"));
        assert!(notice_text.contains("ra100"));

        call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "glm-5.3",
            "window": 12000, "estimatedTokens": 11000,
            "sources": [
                source_user(10, "start"),
                {"role": "assistant", "timestamp": 100},
                {"role": "toolResult", "timestamp": 105, "toolCallId": "c1", "toolName": "bash", "editable": [{"block": 0, "text": big}]},
                source_user(200, "do next task")
            ]
        }));

        call_message_end(json!({
            "kind": "assistant", "role": "assistant", "api": "openai-completions",
            "content": [{"type": "toolCall", "id": "f1", "name": "live_compact_context",
                         "arguments": {"action": "fold", "changes": [{"start_id": "ra100", "text": "folded work summary"}]}}],
            "stopReason": "toolUse", "timestamp": 300
        }));
        let (done, error) = call_context_tool(
            json!({"action": "fold", "changes": [{"start_id": "ra100", "text": "folded work summary"}]}),
            "f1",
        );
        assert!(error.is_none(), "fold queue failed: {error:?}");
        let queued: Value = serde_json::from_str(&done).unwrap();
        assert_eq!(queued["details"]["boundary"], "turn_end");
        *STATE.lock().unwrap() = None;
    }

    #[test]
    fn session_reset_restores_preferences_pin_and_persisted_projection() {
        let _lock = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        *FAKE_HOST.lock().unwrap() = FakeHost {
            usage: (0.0, 0.0),
            appended: Vec::new(),
            branch_entries: vec![json!({
                "type": "custom",
                "customType": STATE_CUSTOM_TYPE,
                "data": {
                    "version": 1,
                    "cuts": [{"toolCallId": "c9", "card": "RESTORED-CARD"}],
                    "folds": [{"target": "fold:z", "ids": ["a1", "c1"], "summary": "RESTORED-SUMMARY"}]
                }
            })],
        };
        let env = base_env();
        let root = unique_root("prefs");
        let store = ShadowStore::new(root.join("shadow"));
        assert!(store.save_preferences(
            "s1",
            &lc_engine::shadow::Preferences {
                preset: "experimental".into(),
                frozen: true,
                enabled: Some(false),
                panel: Some(true),
                statusbar: Some(false),
            },
        ));
        install_state(env, root);
        let out = call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "glm-5.3",
            "window": 200000, "estimatedTokens": 10,
            "sources": [source_user(1, "hello")]
        }));
        assert_eq!(out["action"], "continue");
        let snapshot = with_state(|state| {
            (
                state.controller.preset_name().to_string(),
                state.frozen,
                state.enabled,
                state.statusbar,
                state.panel,
                state.cuts.clone(),
                state.folds.clone(),
                state.pin_guard.is_some(),
                state.panel_registered,
            )
        })
        .unwrap();
        assert_eq!(snapshot.0, "experimental");
        assert!(snapshot.1);
        assert!(!snapshot.2);
        assert_eq!(snapshot.3, Some(false));
        assert_eq!(snapshot.4, Some(true));
        assert_eq!(snapshot.5.len(), 1);
        assert_eq!(snapshot.5[0].card, "RESTORED-CARD");
        assert_eq!(snapshot.6.len(), 1);
        assert_eq!(snapshot.6[0].target, "fold:z");
        assert!(snapshot.7, "shadow session must be pinned");
        assert!(
            snapshot.8,
            "panel preference should register the UI component"
        );
        *STATE.lock().unwrap() = None;
    }

    #[test]
    fn builtin_structured_content_offloads_and_patch_preserves_payload() {
        let _lock = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        *FAKE_HOST.lock().unwrap() = FakeHost {
            usage: (75000.0, 200000.0),
            appended: Vec::new(),
            branch_entries: Vec::new(),
        };
        let mut env = base_env();
        env.ingress_offload = true;
        env.stage_fold = false;
        install_state(env, unique_root("structured-content"));
        let first = call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "glm-5.3",
            "window": 200000, "estimatedTokens": 100,
            "sources": [source_user(10, "go")]
        }));
        assert_eq!(first["action"], "continue");
        let big = "A1B2c3".repeat(13654);
        let structured = json!({"output": big, "truncated": false, "exit_code": 0});
        let patched = call_tool_result(json!({
            "toolCallId": "pi111-bash",
            "toolName": "bash",
            "input": {"command": "cat big.txt"},
            "content": [{"type": "text", "text": big}],
            "details": {"exitCode": 0},
            "isError": false,
            "structuredContent": structured
        }));
        assert!(patched["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("[shadow:ingress:pi111-bash]")));
        assert_eq!(patched["structuredContent"], structured);
        let skipped = call_tool_result(json!({
            "toolCallId": "custom-structured",
            "toolName": "custom_mcp",
            "input": {},
            "content": [{"type": "text", "text": big}],
            "details": {},
            "isError": false,
            "structuredContent": {"output": big}
        }));
        assert_eq!(skipped, json!({}));
        *STATE.lock().unwrap() = None;
    }

    #[test]
    fn status_badge_marks_only_guarded_routes_append_only() {
        let _lock = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        *FAKE_HOST.lock().unwrap() = FakeHost {
            usage: (180000.0, 200000.0),
            appended: Vec::new(),
            branch_entries: Vec::new(),
        };
        let mut env = base_env();
        env.stage_fold = false;
        env.append_only_guard = GuardMode::Auto;
        install_state(env, unique_root("append-badge"));
        let first = call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "hy4-flash",
            "window": 200000, "estimatedTokens": 75000,
            "sources": [source_user(10, "start")]
        }));
        assert_eq!(first["action"], "continue");
        call_message_end(json!({
            "kind": "assistant", "role": "assistant", "api": "openai-completions",
            "content": [
                {"type": "thinking", "thinking": "plan", "thinkingSignature": "reasoning_content"},
                {"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"command": "ls"}}
            ],
            "stopReason": "toolUse", "timestamp": 100
        }));
        call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "hy4-flash",
            "window": 200000, "estimatedTokens": 75000,
            "sources": [
                source_user(10, "start"),
                {"role": "assistant", "timestamp": 100},
                {"role": "toolResult", "timestamp": 105, "toolCallId": "c1", "toolName": "bash", "editable": [{"block": 0, "text": "ok"}]}
            ]
        }));
        with_state(|state| {
            assert!(state.guard_reason.is_none());
            assert!(!status_line(state).contains("append-only"));
            assert!(!panel_lines(state).contains("append-only"));
        })
        .unwrap();
        call_message_end(json!({
            "kind": "assistant", "role": "assistant", "api": "anthropic-messages",
            "content": [{"type": "thinking", "thinking": "secret", "thinkingSignature": "anthropic-sig"}],
            "stopReason": "stop", "timestamp": 200
        }));
        call_transform(json!({
            "sessionId": "s1", "provider": "anthropic", "model": "claude-x",
            "window": 200000, "estimatedTokens": 190000,
            "sources": [
                source_user(10, "start"),
                {"role": "assistant", "timestamp": 100},
                {"role": "toolResult", "timestamp": 105, "toolCallId": "c1", "toolName": "bash", "editable": [{"block": 0, "text": "ok"}]},
                source_user(150, "next"),
                {"role": "assistant", "timestamp": 200}
            ]
        }));
        with_state(|state| {
            assert_eq!(state.guard_reason, Some("protected-replay"));
            assert!(status_line(state).contains("append-only"));
            assert!(panel_lines(state).contains("append-only"));
            let (_, badge, _, _) = live_badge(state);
            assert_eq!(badge, "append-only");
        })
        .unwrap();
        let event = rpi_plugin_sdk::StablePluginEvent::data(
            rpi_plugin_sdk::EventTag::ModelSelect,
            StbString::from_string(json!({"model": {"id": "claude-x", "provider": "anthropic", "api": "anthropic-messages"}}).to_string()),
        );
        assert_eq!(on_model_select(event, std::ptr::null_mut()), 0);
        with_state(|state| {
            assert!(state.guard_reason.is_none());
            assert!(!status_line(state).contains("append-only"));
        })
        .unwrap();
        *STATE.lock().unwrap() = None;
    }

    #[test]
    fn append_only_guard_keeps_priced_l1_read_offload() {
        let _lock = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        *FAKE_HOST.lock().unwrap() = FakeHost {
            usage: (180000.0, 200000.0),
            appended: Vec::new(),
            branch_entries: Vec::new(),
        };
        let mut env = base_env();
        env.ingress_offload = true;
        env.stage_fold = false;
        env.local_cut = false;
        env.append_only_guard = GuardMode::On;
        install_state(env, unique_root("guard"));
        let out = call_transform(json!({
            "sessionId": "s1", "provider": "openai", "model": "glm-5.3",
            "window": 200000, "estimatedTokens": 180000,
            "sources": [source_user(1, "read something")]
        }));
        assert_eq!(out["action"], "continue");
        assert_eq!(
            with_state(|state| state.guard_reason).unwrap(),
            Some("forced")
        );
        let big = "q".repeat(60000);
        let patch = call_tool_result(json!({
            "toolCallId": "r1", "toolName": "read", "input": {"path": "notes.txt"},
            "content": [{"type": "text", "text": big}], "details": {}, "isError": false
        }));
        let text = patch["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            text.contains("[shadow:ingress:r1]"),
            "priced L1 must still offload under guard: {patch}"
        );
        *STATE.lock().unwrap() = None;
    }
}
