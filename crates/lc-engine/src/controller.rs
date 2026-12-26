// Adapted from the Penro Loop integration in DSH Live Compact.
// Apache-2.0 portions by Xiangjin Xie. See NOTICE and LICENSE-PENRO.
//! Session-scoped controller wiring policy, grants and fold lifecycle
//! (port of penro-session.js).

use std::collections::HashSet;

use crate::compaction::{compaction_room, reserve_tokens};
use crate::fold::{
    active_user, archive_plans, fold_drafts, groups_of, make_grant, plan_fold, prefix_key,
    solo_call, Group, Plan,
};
use crate::ingress::IngressCtx;
use crate::plan::{estimate_tokens, text_of, Cut};
use crate::policy::{inventory_context, resolve_model_conservatism, PolicyConfig, Tier};
use crate::presets::Preset;
use crate::rates::{resolve_price_rates, resolve_pricing_cliff, HostCost};
use crate::route::EnvSettings;
use crate::shadow::ShadowStore;
use crate::targets::{failed_calls, read_targets};
use crate::Item;

pub const PAUSED: &str = "Stage fold paused after repeated rejections; do not retry fold—continue the task normally (automatic compaction remains active)";

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub peak: f64,
    pub saved: f64,
    pub input: f64,
    pub cached: f64,
    pub cuts: f64,
    pub folds: f64,
    pub native: f64,
    pub offloads: f64,
    pub miss: f64,
    pub reread: f64,
}

#[derive(Clone, Debug)]
pub struct PendingOffload {
    pub step: f64,
    pub file: Option<String>,
    pub registered_at: Option<f64>,
}

pub struct LogSink(pub std::sync::Arc<dyn Fn(serde_json::Value) + Send + Sync>);

impl LogSink {
    pub fn emit(&self, value: serde_json::Value) {
        (self.0)(value);
    }
}

pub struct PenroController {
    pub settings: EnvSettings,
    pub preset: Preset,
    pub stats: Stats,
    pub steps: f64,
    pending: Vec<(String, PendingOffload)>,
    resolved: Vec<(String, PendingOffload)>,
    recalled_this_turn: HashSet<String>,
    receipts: HashSet<String>,
    last_read: Vec<(String, f64)>,
    pub latest: f64,
    window: f64,
    pub room: f64,
    rates: [f64; 3],
    tier: Tier,
    cache_write_multiplier: f64,
    policy: Option<crate::policy::PolicyController>,
    route: Option<String>,
    pub grant: Option<crate::fold::Grant>,
    pub intent: Option<Intent>,
    pub proposed: Option<Proposed>,
    pub prepared: Option<serde_json::Value>,
    strikes: f64,
    consecutive: f64,
    cooldown: f64,
    paused: bool,
    review_summary: bool,
    last_request: Option<String>,
    log: LogSink,
}

impl PenroController {
    pub fn new(env: &EnvSettings, log: LogSink) -> Self {
        let mut controller = Self {
            settings: env.clone(),
            preset: env.preset,
            stats: Stats::default(),
            steps: 0.0,
            pending: Vec::new(),
            resolved: Vec::new(),
            recalled_this_turn: HashSet::new(),
            receipts: HashSet::new(),
            last_read: Vec::new(),
            latest: 0.0,
            window: 0.0,
            room: 0.0,
            rates: [10.0, 1.0, 50.0],
            tier: Tier {
                lambda: 1.0,
                active_work_hysteresis: 2.0,
                fidelity_contract: false,
            },
            cache_write_multiplier: 1.0,
            policy: None,
            route: None,
            grant: None,
            intent: None,
            proposed: None,
            prepared: None,
            strikes: 0.0,
            consecutive: 0.0,
            cooldown: 0.0,
            paused: false,
            review_summary: true,
            last_request: None,
            log,
        };
        controller.reset_rejections();
        controller
    }

    pub fn ingress_ctx<'a>(
        &'a self,
        cwd: &'a str,
        shadow_path: Option<&'a std::path::Path>,
        session_id: Option<&'a str>,
        guarded: bool,
    ) -> IngressCtx<'a> {
        IngressCtx {
            cwd,
            shadow_path,
            session_id,
            // Session pause (enabled/frozen) is owned by the plugin layer;
            // controller.paused only pauses stage folds and must not disable L1.
            paused: false,
            settings: &self.settings,
            cache_write_multiplier: self.cache_write_multiplier,
            latest_tokens: self.latest,
            carry_steps: self
                .policy
                .as_ref()
                .map(|p| p.get_carry_steps())
                .unwrap_or(10.0),
            rates: self.rates,
            offload_prior: self
                .policy
                .as_ref()
                .map(|p| p.get_offload_prior())
                .unwrap_or(0.1),
            room: self.room,
            preset: self.preset,
            guarded,
        }
    }

    pub fn set_preset(&mut self, value: &str) -> Result<(), String> {
        let preset = Preset::resolve(value)?;
        if preset == self.preset {
            return Ok(());
        }
        self.preset = preset;
        self.invalidate();
        self.policy = None;
        self.proposed = None;
        self.steps = 0.0;
        self.reset_rejections();
        self.pending.clear();
        self.resolved.clear();
        self.receipts.clear();
        self.last_read.clear();
        self.recalled_this_turn.clear();
        Ok(())
    }

    /// Port of configure(): route the model/window/reserve into the policy.
    #[allow(clippy::too_many_arguments)]
    pub fn configure(
        &mut self,
        model_id: &str,
        provider: &str,
        api: &str,
        cost: Option<HostCost>,
        context_window: Option<f64>,
        usage_tokens: Option<f64>,
        usage_window: Option<f64>,
        compaction_settings: &serde_json::Value,
    ) {
        let window = usage_window
            .filter(|w| *w > 0.0)
            .or(context_window)
            .unwrap_or(200000.0);
        self.window = window;
        self.room = compaction_room(
            provider,
            Some(model_id),
            compaction_settings,
            usage_tokens,
            usage_window,
            context_window,
        );
        let reserve = reserve_tokens(provider, model_id, compaction_settings);
        let route = serde_json::to_string(&serde_json::json!([
            provider, api, model_id, window, reserve
        ]))
        .unwrap_or_default();
        if self.route.as_deref() != Some(route.as_str()) {
            self.invalidate();
        }
        self.route = Some(route);
        if let Some(tokens) = usage_tokens {
            if tokens >= 0.0 && tokens.is_finite() {
                self.latest = tokens;
            }
        }
        self.stats.peak = self.stats.peak.max(self.latest);
        self.rates = resolve_price_rates(
            model_id,
            None,
            cost.map(|c| HostCost {
                input: c.input,
                cache_read: c.cache_read,
                output: c.output,
                cache_write: c.cache_write,
            }),
        )
        .unwrap_or([10.0, 1.0, 50.0]);
        let _ = api;
        self.tier = resolve_model_conservatism(
            model_id,
            &self.settings.fold_conservatism,
            self.preset,
            self.settings.active_work_hysteresis,
        );
        let ratio = cost
            .map(|c| c.cache_write / c.input)
            .filter(|r| r.is_finite() && *r > 0.0)
            .unwrap_or(1.0);
        self.cache_write_multiplier = ratio;
        let cfg = PolicyConfig {
            preset: self.preset,
            lambda: self.tier.lambda,
            active_work_hysteresis: self.tier.active_work_hysteresis,
            rent_cost: None,
            usable_window: 1.0f64.max(window - reserve),
            rates: self.rates,
            cliff: resolve_pricing_cliff(model_id).map(|v| v as f64),
            cache_write_multiplier: self.cache_write_multiplier,
            read_hard_cap_tokens: None,
            cliff_multiplier: None,
        };
        match &mut self.policy {
            Some(policy) => {
                let _ = policy.update_config(cfg);
            }
            None => self.policy = Some(crate::policy::PolicyController::new(cfg)),
        }
    }

    pub fn invalidate(&mut self) {
        self.grant = None;
        self.intent = None;
        // last_request is tracked by the caller through notice().
    }

    /// Clear transient session controls when the user freezes/disables or
    /// otherwise resets compaction without discarding already-applied patches.
    pub fn on_controls_changed(&mut self) {
        self.invalidate();
        self.prepared = None;
        self.proposed = None;
        self.last_read.clear();
    }

    fn reset_rejections(&mut self) {
        self.strikes = 0.0;
        self.consecutive = 0.0;
        self.cooldown = 0.0;
        self.paused = false;
    }

    pub fn fold_paused(&self) -> bool {
        self.paused || self.steps < self.cooldown
    }

    pub fn reject(&mut self, reason: &str) {
        self.strikes += 1.0;
        self.consecutive += 1.0;
        if regex::Regex::new(r"(?i)shadow backup is full|unavailable session archive")
            .unwrap()
            .is_match(reason)
        {
            self.paused = true;
            self.cooldown = self.steps + 12.0;
        } else if self.strikes >= 2.0 || self.consecutive >= 3.0 {
            self.paused = true;
            if self.consecutive >= 3.0 {
                self.cooldown = self.steps + 32.0f64.min(8.0 * (self.consecutive - 1.0));
            }
        }
        if self.paused {
            self.invalidate();
        }
        self.log.emit(serde_json::json!({
            "event": "fold_rejected", "strikes": self.strikes, "paused": self.paused, "cooldown": self.cooldown,
        }));
    }

    pub fn on_user_turn(&mut self) {
        self.prepared = None;
        self.invalidate();
        self.strikes = 0.0;
        self.paused = false;
        self.last_read.clear();
        self.recalled_this_turn.clear();
        self.review_summary = true;
        self.expire_offloads(true);
        if let Some(policy) = &mut self.policy {
            policy.on_user_turn();
        }
    }

    pub fn on_native_compacted(&mut self) {
        self.prepared = None;
        self.stats.native += 1.0;
        self.receipts.clear();
        self.invalidate();
        self.proposed = None;
        self.latest = 0.0;
        self.reset_rejections();
        if let Some(policy) = &mut self.policy {
            policy.reset_step_baseline();
            policy.on_compacted(&crate::estimators::CompactionObservation {
                kind: crate::estimators::ObsKind::Native,
                pool: None,
                removed_tokens: 0.0,
                summary_tokens: 0.0,
                removed_summary_tokens: None,
                removed_summary_count: 0.0,
                compaction_output_tokens: None,
            });
        }
    }

    pub fn record_offload(&mut self, target: &str, saved: f64, path: Option<&str>) {
        if self.pending.iter().any(|(k, _)| k == target)
            || self.resolved.iter().any(|(k, _)| k == target)
        {
            return;
        }
        self.stats.offloads += 1.0;
        self.stats.saved += saved;
        let registered_at = self.policy.as_mut().and_then(|p| p.register_offload());
        let file = path.map(|p| {
            std::path::Path::new(p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.to_string())
        });
        self.pending.push((
            target.to_string(),
            PendingOffload {
                step: self.steps,
                file,
                registered_at,
            },
        ));
        if self.pending.len() > 256 {
            self.pending.remove(0);
        }
    }

    fn resolve_offload(&mut self, target: &str) {
        if let Some(index) = self.pending.iter().position(|(k, _)| k == target) {
            let entry = self.pending.remove(index);
            self.resolved.push(entry);
            if self.resolved.len() > 256 {
                self.resolved.remove(0);
            }
        }
    }

    pub fn expire_offloads(&mut self, force: bool) {
        if self.preset == Preset::Experimental {
            return;
        }
        let tau = self
            .policy
            .as_ref()
            .map(|p| p.get_reuse_tau())
            .unwrap_or(10.0)
            .round();
        let expired: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, info)| force || self.steps - info.step >= tau)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            self.resolve_offload(&key);
            if let Some(policy) = &mut self.policy {
                policy.on_offload_outcome(false);
            }
        }
    }

    pub fn record_recall(&mut self, target: &str, source: Option<&str>) {
        // The research presets retain their original per-read / per-turn semantics.
        let key = if self.preset == Preset::Latest {
            source.unwrap_or(target)
        } else {
            target
        };
        self.reread(key);
    }

    fn reread(&mut self, target: &str) {
        let Some(policy) = self.policy.as_mut() else {
            return;
        };
        if target.is_empty()
            || target == "fold:index"
            || self.resolved.iter().any(|(k, _)| k == target)
        {
            return;
        }
        if let Some(index) = self.pending.iter().position(|(k, _)| k == target) {
            let (_, info) = self.pending.remove(index);
            let registered_at = info.registered_at;
            self.resolved.push((target.to_string(), info));
            self.stats.reread += 1.0;
            if self.preset == Preset::Experimental {
                if let Some(policy) = &mut self.policy {
                    policy.register_reread(registered_at);
                }
            } else if let Some(policy) = &mut self.policy {
                policy.on_offload_outcome(true);
            }
            return;
        }
        if target.starts_with("ingress:") {
            return;
        }
        if self.preset == Preset::Latest {
            if target == "catalog" || target.starts_with("catalog/") {
                return;
            }
            // Saturate instead of evicting a source that a later page could count again.
            if self.recalled_this_turn.contains(target) || self.recalled_this_turn.len() >= 256 {
                return;
            }
            self.recalled_this_turn.insert(target.to_string());
        }
        let tau = policy.get_reuse_tau();
        if policy.on_reuse_observed(tau, true) {
            self.stats.miss += 1.0;
        }
    }

    pub fn record_usage(&mut self, message: &serde_json::Value) {
        let Some(usage) = message.get("usage") else {
            return;
        };
        if matches!(
            message.get("stopReason").and_then(|v| v.as_str()),
            Some("aborted") | Some("error")
        ) {
            return;
        }
        let cached = usage
            .get("cacheRead")
            .or_else(|| {
                usage
                    .get("input_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
            })
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let input = if let Some(direct) = usage.get("input_tokens").and_then(|v| v.as_f64()) {
            direct
        } else {
            let base = usage.get("input").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let cache_write = usage
                .get("cacheWrite")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            base + cached + cache_write
        };
        if !input.is_finite() || input < cached {
            return;
        }
        self.stats.input += input;
        self.stats.cached += cached;
        self.stats.peak = self.stats.peak.max(input);
    }

    /// Port of observe(): track read targets and reuse distances per assistant turn.
    pub fn observe(
        &mut self,
        message: &serde_json::Value,
        results: &[serde_json::Value],
        root: Option<&str>,
    ) {
        self.steps += 1.0;
        self.expire_offloads(false);
        let Some(content) = message.get("content").and_then(|v| v.as_array()) else {
            return;
        };
        let failed = failed_calls(results);
        let mut files: HashSet<String> = HashSet::new();
        let mut targets: HashSet<String> = HashSet::new();
        for call in content {
            if call.get("type").and_then(|v| v.as_str()) != Some("toolCall") {
                continue;
            }
            let id = call.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if failed.contains(id) {
                continue;
            }
            let name = call.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let raw = match call.get("arguments") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(other) => serde_json::to_string(other).unwrap_or_default(),
                None => "{}".into(),
            };
            for target in read_targets(name, &raw, root, &mut files) {
                targets.insert(target);
            }
        }
        for target in &targets {
            // A filesystem read and the recall tool may refer to the same trial.
            let trial = self
                .pending
                .iter()
                .chain(self.resolved.iter())
                .find(|(_, info)| info.file.as_deref() == Some(target.as_str()))
                .map(|(k, _)| k.clone());
            self.reread(trial.as_deref().unwrap_or(target));
        }
        for path in &files {
            if path.len() > 4096 {
                continue;
            }
            if let Some((_, previous)) = self.last_read.iter().find(|(p, _)| p == path) {
                if (*previous as i64) != self.steps as i64 {
                    if let Some(policy) = &mut self.policy {
                        policy.on_reuse_observed(self.steps - previous, false);
                    }
                }
            }
            if self.last_read.len() >= 1024 {
                self.last_read.remove(0);
            }
            self.last_read.push((path.clone(), self.steps));
        }
    }

    /// A later extension can replace our drafts. Charge only edits the host
    /// actually projected.
    pub fn reconcile(&mut self, items: &[Item]) {
        let Some(proposed) = self.proposed.take() else {
            return;
        };
        if let Some(cuts) = proposed.cuts {
            // One source can project multiple messages. A trailing note must not hide a committed card.
            let expected: Vec<(String, String)> = cuts
                .iter()
                .map(|c| (c.target_id.clone(), c.card_text.clone()))
                .collect();
            let mut confirmed = HashSet::new();
            for item in items {
                if item.message.get("role").and_then(|v| v.as_str()) == Some("toolResult") {
                    if let Some((_, card)) = expected.iter().find(|(id, _)| *id == item.source_id) {
                        if text_of(
                            item.message
                                .get("content")
                                .unwrap_or(&serde_json::Value::Null),
                        ) == *card
                        {
                            confirmed.insert(item.source_id.clone());
                        }
                    }
                }
            }
            let applied: Vec<(Cut, crate::plan::BackupInfo)> = cuts
                .into_iter()
                .filter(|c| confirmed.contains(&c.target_id))
                .map(|c| {
                    (
                        c,
                        crate::plan::BackupInfo {
                            status: crate::plan::BackupStatusKind::Stored,
                            path: None,
                            reason: None,
                        },
                    )
                })
                .collect();
            if !applied.is_empty() {
                self.on_local_prune(&applied, items);
            }
            return;
        }
        let plans = proposed.plans;
        let call_id = proposed.call_id;
        let visible: Vec<(String, String)> = items
            .iter()
            .map(|item| {
                (
                    item.source_id.clone(),
                    text_of(
                        item.message
                            .get("content")
                            .unwrap_or(&serde_json::Value::Null),
                    ),
                )
            })
            .collect();
        let mut applied_count = 0.0;
        let mut saved = 0.0;
        for plan in &plans {
            let (first, rest) = match plan.ids.split_first() {
                Some((first, rest)) => (first, rest),
                None => (&String::new(), &plan.ids[..0]),
            };
            let first_text = visible
                .iter()
                .find(|(id, _)| id == first)
                .map(|(_, t)| t.clone());
            let matches = if plan.summary.is_none() {
                first_text.is_some()
            } else {
                first_text.as_deref() == plan.summary.as_deref()
            };
            if !matches {
                continue;
            }
            if rest
                .iter()
                .any(|id| visible.iter().any(|(vid, _)| vid == id))
            {
                continue;
            }
            let observation = &plan.observation;
            if let Some(policy) = &mut self.policy {
                policy.on_surface_delta(observation.summary_tokens - observation.removed_tokens);
            }
            self.reset_rejections();
            if plan.correction {
                self.log
                    .emit(serde_json::json!({"event": "correction", "target": plan.target}));
                continue;
            }
            applied_count += 1.0;
            self.stats.folds += 1.0;
            saved += observation.removed_tokens - observation.summary_tokens;
            if let Some(policy) = &mut self.policy {
                policy.on_compacted(observation);
            }
            self.log
                .emit(serde_json::json!({"event": "stage_fold", "target": plan.target}));
        }
        self.stats.saved += saved.max(0.0);
        if saved > 0.0 && applied_count == plans.len() as f64 {
            self.receipts.clear();
            self.receipts.insert(call_id);
        }
    }

    pub fn on_local_prune(&mut self, cuts: &[(Cut, crate::plan::BackupInfo)], items: &[Item]) {
        self.invalidate();
        let nodes: Vec<crate::policy::Node> = items
            .iter()
            .map(|item| {
                let role = item
                    .message
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let kind = if role == "user" {
                    crate::policy::NodeKind::User
                } else {
                    crate::policy::NodeKind::Work
                };
                crate::policy::Node {
                    id: item.source_id.clone(),
                    kind,
                    complete: true,
                    tokens: estimate_tokens(&text_of(
                        item.message
                            .get("content")
                            .unwrap_or(&serde_json::Value::Null),
                    )),
                }
            })
            .collect();
        let inv = inventory_context(&nodes);
        let latest_user = items
            .iter()
            .rposition(|item| item.message.get("role").and_then(|v| v.as_str()) == Some("user"));
        let mut savings_done = 0.0;
        let mut savings_active = 0.0;
        for (cut, _backup) in cuts {
            let index = items
                .iter()
                .position(|item| item.source_id == cut.target_id);
            let saving = cut.tokens - cut.card_tokens;
            match index {
                Some(i) if latest_user.map(|lu| i < lu).unwrap_or(false) => savings_done += saving,
                _ => savings_active += saving,
            }
        }
        let delta = -savings_done - savings_active;
        self.stats.cuts += cuts.len() as f64;
        self.stats.saved -= delta;
        if let Some(policy) = &mut self.policy {
            policy.on_surface_delta(delta);
            if savings_done > 0.0 {
                policy.on_local_work_pruned(
                    crate::estimators::Pool::Done,
                    inv.completed_tokens,
                    savings_done,
                );
            }
            if savings_active > 0.0 {
                policy.on_local_work_pruned(
                    crate::estimators::Pool::Active,
                    inv.active_total_tokens,
                    savings_active,
                );
            }
        }
        self.log
            .emit(serde_json::json!({"event": "local_prune", "delta": delta}));
    }

    /// Port of notice(): decide whether to invite a fold this request.
    pub fn notice(&mut self, items: &[Item]) -> Option<String> {
        if !self.settings.stage_fold || self.fold_paused() {
            return None;
        }
        let groups = groups_of(items);
        let prior = self.grant.clone();
        let last_group_id = groups.last().map(|g| g.id.clone()).unwrap_or_default();
        let request = format!(
            "{}:{}:{}:{}:{}",
            self.steps,
            self.latest,
            groups.len(),
            last_group_id,
            active_user(&groups).unwrap_or_default()
        );
        if self.last_request.as_deref() == Some(request.as_str()) {
            {
                let p = &prior?;
                if p.prefix_key == prefix_key(&groups) {
                    return Some(p.notice.clone());
                }
                self.invalidate();
                return None;
            }
        }
        self.invalidate();
        self.last_request = Some(request);
        let measured: f64 = groups.iter().map(|g| g.tokens).sum();
        let nodes: Vec<crate::policy::Node> = groups
            .iter()
            .map(|g| crate::policy::Node {
                id: g.id.clone(),
                kind: match g.kind {
                    crate::fold::GroupKind::User => crate::policy::NodeKind::User,
                    crate::fold::GroupKind::Summary => crate::policy::NodeKind::Summary,
                    crate::fold::GroupKind::Work => crate::policy::NodeKind::Work,
                },
                complete: g.complete,
                tokens: g.tokens,
            })
            .collect();
        let policy = self.policy.as_mut()?;
        let mut decision = policy.decide(&nodes, measured.max(self.latest));
        // Revision-only offers never authorize the deletion of checkpoints
        // that have not met the economic fold trigger.
        if self.preset == Preset::Experimental && (decision.should_notify || self.review_summary) {
            let summaries: Vec<&Group> = groups
                .iter()
                .filter(|g| g.kind == crate::fold::GroupKind::Summary && g.complete)
                .collect();
            if !summaries.is_empty()
                && decision.authorized_summary_ids.is_empty()
                && !decision.urgent
            {
                let ids: Vec<String> = summaries
                    .iter()
                    .rev()
                    .take(8)
                    .rev()
                    .map(|g| g.id.clone())
                    .collect();
                decision.revision_only = true;
                decision.authorized_summary_ids = ids.clone();
                decision.authorized_ids = if decision.should_notify {
                    let mut v = ids.clone();
                    v.extend(decision.authorized_ids.iter().cloned());
                    v
                } else {
                    ids
                };
                decision.should_notify = true;
            }
        }
        self.review_summary = false;
        let retry = prior
            .as_ref()
            .map(|p| p.retry_step.as_deref() == Some(last_group_id.as_str()))
            .unwrap_or(false);
        let keep = if retry {
            prior.as_ref().map(|p| p.retry).unwrap_or(false)
        } else {
            decision.should_notify
        };
        if !keep {
            return None;
        }
        let tier = self.tier;
        let grant = make_grant(&groups, &decision, &tier, self.preset, prior.as_ref());
        let mut grant = grant?;
        grant.prefix_key = prefix_key(&groups);
        self.grant = Some(grant.clone());
        Some(grant.notice)
    }

    pub fn queue(
        &mut self,
        call_id: &str,
        changes: &[serde_json::Value],
        items: &[Item],
        store: &ShadowStore,
        session_id: &str,
    ) -> Result<serde_json::Value, String> {
        if self.fold_paused() {
            return Err(PAUSED.to_string());
        }
        let groups = groups_of(items);
        let result = (|| -> Result<serde_json::Value, String> {
            let active = solo_call(&groups, call_id, false)?;
            if self.intent.is_some() || self.grant.is_none() {
                return Err("No current fold notice".into());
            }
            let prior_groups = &groups[..groups.len() - 1];
            if self.grant.as_ref().map(|g| g.prefix_key.clone()) != Some(prefix_key(prior_groups)) {
                return Err("No current fold notice".into());
            }
            let mut plans = plan_fold(&groups, self.grant.as_ref().unwrap(), changes)?;
            archive_plans(&mut plans, store, session_id)?;
            self.intent = Some(Intent {
                call_id: call_id.to_string(),
                active: active.id.clone(),
                plans: plans.clone(),
                key: prefix_key(prior_groups),
            });
            self.grant = None;
            Ok(serde_json::json!({
                "queued": plans.iter().map(|p| p.target.clone()).collect::<Vec<_>>(),
                "boundary": "turn_end",
            }))
        })();
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                if error == "Fold must be called alone" {
                    self.invalidate();
                } else if self.grant.is_some() {
                    if let Some(grant) = &mut self.grant {
                        grant.retry_step = groups.last().map(|g| g.id.clone());
                    }
                }
                self.reject(&error);
                Err(error)
            }
        }
    }

    /// Port of commit(): validate the solitary boundary and produce fold drafts.
    pub fn commit(
        &mut self,
        ctx: &CommitCtx,
        items: &[Item],
        store: &ShadowStore,
        session_id: &str,
    ) -> Result<Vec<serde_json::Value>, String> {
        let Some(mut intent) = self.intent.take() else {
            return Err("Stale stage boundary".into());
        };
        self.invalidate();
        let groups = groups_of(items);
        let active = solo_call(&groups, &intent.call_id, true)?;
        let entry_ok = ctx.active_message_entry_id.as_deref() == Some(intent.active.as_str())
            && ctx.tool_result_entry_ids.len() == 1
            && ctx.tool_result_entry_ids[0] == active.ids.get(1).cloned().unwrap_or_default();
        let outcome_ok = ctx.outcome == "completed";
        let prior_groups = &groups[..groups.len() - 1];
        let key_ok = intent.key == prefix_key(prior_groups);
        let entries_clean = !ctx.entries.iter().any(|e| {
            e.get("type").and_then(|v| v.as_str()) == Some("compaction")
                || intent.plans.iter().any(|p| {
                    p.ids
                        .iter()
                        .any(|id| e.get("targetId").and_then(|v| v.as_str()) == Some(id))
                })
        });
        if !(entry_ok && outcome_ok && key_ok && entries_clean) {
            return Err("Stale stage boundary".into());
        }
        let archived = intent
            .plans
            .iter()
            .all(|p| store.verify_fold(&p.target, p.checksum.as_deref().unwrap_or(""), session_id));
        if !archived {
            self.reject("Unavailable session archive");
            return Ok(Vec::new());
        }
        // The completed, solitary tool exchange anchors the correction at the tail.
        if intent.plans.first().map(|p| p.correction).unwrap_or(false) {
            if ctx.entries.iter().any(|e| {
                active
                    .ids
                    .iter()
                    .any(|id| e.get("targetId").and_then(|v| v.as_str()) == Some(id))
            }) {
                return Err("Stale correction anchor".into());
            }
            if let Some(first) = intent.plans.first_mut() {
                first.ids = active.ids.clone();
                first.observation.kind = crate::estimators::ObsKind::Append;
                first.observation.pool = Some(crate::estimators::Pool::Active);
                first.observation.removed_tokens = active.tokens;
                first.observation.removed_summary_tokens = Some(0.0);
                first.observation.removed_summary_count = 0.0;
            }
        }
        let output = ctx
            .message
            .get("usage")
            .and_then(|u| u.get("output"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        if output > 0.0 {
            let total: f64 = intent
                .plans
                .iter()
                .map(|p| p.observation.summary_tokens)
                .sum();
            if total > 0.0 {
                for plan in &mut intent.plans {
                    if plan.observation.summary_tokens <= 0.0 {
                        continue;
                    }
                    plan.observation.compaction_output_tokens = Some(
                        (output * plan.observation.summary_tokens / total)
                            .round()
                            .max(1.0),
                    );
                }
            }
        }
        let drafts = fold_drafts(&intent.plans);
        self.proposed = Some(Proposed {
            plans: intent.plans.clone(),
            cuts: None,
            call_id: intent.call_id.clone(),
        });
        Ok(drafts)
    }

    /// Propose L2 local cuts for the plugin layer to apply as request patches.
    pub fn propose_cuts(&mut self, cuts: Vec<Cut>) {
        self.proposed = Some(Proposed {
            plans: Vec::new(),
            cuts: Some(cuts),
            call_id: String::new(),
        });
    }
}

#[derive(Clone, Debug)]
pub struct CommitCtx {
    pub call_id: String,
    pub active_message_entry_id: Option<String>,
    pub tool_result_entry_ids: Vec<String>,
    pub outcome: String,
    pub message: serde_json::Value,
    pub entries: Vec<serde_json::Value>,
}

impl PenroController {
    // Helper kept near the controller for the plugin layer.
    pub fn groups_snapshot(&self, items: &[Item]) -> Vec<Group> {
        groups_of(items)
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }
    pub fn dbg_rates(&self) -> [f64; 3] {
        self.rates
    }
    pub fn dbg_cw(&self) -> f64 {
        self.cache_write_multiplier
    }
    pub fn dbg_room(&self) -> f64 {
        self.room
    }

    pub fn carry_dbg(&self) -> f64 {
        self.policy
            .as_ref()
            .map(|p| p.get_carry_steps())
            .unwrap_or(10.0)
    }

    pub fn policy_tau(&self) -> Option<f64> {
        self.policy.as_ref().map(|p| p.get_reuse_tau())
    }

    pub fn policy_offload_prior(&self) -> Option<f64> {
        self.policy.as_ref().map(|p| p.get_offload_prior())
    }

    pub fn window_tokens(&self) -> f64 {
        self.window
    }

    pub fn preset_name(&self) -> &'static str {
        self.preset.as_str()
    }

    pub fn preset(&self) -> Preset {
        self.preset
    }

    /// The grant's authorized group ids, for find-group visibility.
    pub fn grant_spans(&self) -> Option<std::collections::HashSet<String>> {
        self.grant
            .as_ref()
            .map(|g| g.spans.keys().cloned().collect())
    }

    /// Receipts from applied fold calls, used by threshold-compaction deferral.
    pub fn receipts(&self) -> &HashSet<String> {
        &self.receipts
    }

    /// Plans proposed by the most recent fold commit (for the host adapter to
    /// materialize into request patches).
    pub fn proposed_plans(&self) -> Vec<Plan> {
        self.proposed
            .as_ref()
            .map(|p| p.plans.clone())
            .unwrap_or_default()
    }

    /// Upstream context-tool marks the current last group as the retry step
    /// when a grouped find runs during a live grant.
    pub fn mark_find_retry(&mut self, items: &[Item]) {
        if self.grant.is_some() {
            let last = groups_of(items).last().map(|g| g.id.clone());
            if let Some(grant) = &mut self.grant {
                grant.retry_step = last;
            }
        }
    }

    /// ModelSelect hook: re-derive the conservatism tier for a new model.
    pub fn set_preset_name(&mut self, _model: &str) {
        // The plugin layer calls configure() with fresh model data on the next
        // request; nothing to do here beyond acknowledging the switch.
    }
}

// Re-export for the plugin layer's convenience.
pub fn item_text(item: &Item) -> String {
    text_of(
        item.message
            .get("content")
            .unwrap_or(&serde_json::Value::Null),
    )
}

#[derive(Clone, Debug)]
pub struct Intent {
    pub call_id: String,
    pub active: String,
    pub plans: Vec<Plan>,
    pub key: String,
}

#[derive(Clone, Debug)]
pub struct Proposed {
    pub plans: Vec<Plan>,
    pub cuts: Option<Vec<Cut>>,
    pub call_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::Preset;
    use crate::route::{FoldConservatism, GuardMode};

    fn env() -> EnvSettings {
        EnvSettings {
            preset: Preset::Latest,
            statusbar: true,
            active_work_hysteresis: 2.0,
            local_cut: true,
            ingress_offload: true,
            ingress_min_tokens: 0,
            stage_fold: true,
            fold_conservatism: FoldConservatism::Explicit(1.5),
            append_only_guard: GuardMode::Auto,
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
            recall: false,
            settle_sweep: false,
        }
    }

    #[test]
    fn explicit_conservatism_configures_without_recursion() {
        let mut controller = PenroController::new(&env(), LogSink(std::sync::Arc::new(|_| {})));
        controller.configure(
            "glm-5.3",
            "openai",
            "openai-completions",
            None,
            Some(200000.0),
            Some(1000.0),
            Some(200000.0),
            &serde_json::json!({}),
        );
        assert_eq!(controller.tier.lambda, 1.5);
        assert_eq!(controller.window, 200000.0);
        assert!(controller.rates[0] > 0.0);
    }

    #[test]
    fn fold_rejection_pause_does_not_pause_l1_ingress() {
        let mut controller = PenroController::new(&env(), LogSink(std::sync::Arc::new(|_| {})));
        controller.reject("No current fold notice");
        controller.reject("No current fold notice");
        assert!(controller.fold_paused());
        let ctx = controller.ingress_ctx("", None, Some("s"), true);
        assert!(!ctx.paused);
    }

    #[test]
    fn record_usage_matches_pi_disjoint_fields() {
        let mut controller = PenroController::new(&env(), LogSink(std::sync::Arc::new(|_| {})));
        controller.record_usage(&serde_json::json!({
            "role": "assistant",
            "stopReason": "stop",
            "usage": {"input": 100, "cacheRead": 40, "cacheWrite": 10, "output": 5}
        }));
        assert_eq!(controller.stats.input, 150.0);
        assert_eq!(controller.stats.cached, 40.0);
    }

    #[test]
    fn repeated_notice_preserves_live_grant() {
        let mut controller = PenroController::new(&env(), LogSink(std::sync::Arc::new(|_| {})));
        controller.configure(
            "glm-5.3",
            "openai",
            "openai-completions",
            None,
            Some(200000.0),
            Some(100000.0),
            Some(200000.0),
            &serde_json::json!({}),
        );
        let items = vec![
            crate::Item {
                index: 0,
                source_id: "u1".into(),
                message: serde_json::json!({"role": "user", "content": "start"}),
            },
            crate::Item {
                index: 1,
                source_id: "a1".into(),
                message: serde_json::json!({
                    "role": "assistant", "stopReason": "toolUse",
                    "content": [{"type": "toolCall", "id": "c1", "name": "bash", "arguments": {}}]
                }),
            },
            crate::Item {
                index: 2,
                source_id: "c1".into(),
                message: serde_json::json!({
                    "role": "toolResult", "toolCallId": "c1", "toolName": "bash",
                    "content": [{"type": "text", "text": "z".repeat(300000)}]
                }),
            },
            crate::Item {
                index: 3,
                source_id: "u2".into(),
                message: serde_json::json!({"role": "user", "content": "next"}),
            },
        ];
        let mut first_notice = None;
        for _ in 0..10 {
            controller.steps += 1.0;
            if let Some(notice) = controller.notice(&items) {
                first_notice = Some(notice);
                break;
            }
        }
        let notice = first_notice.expect("rent accumulation should eventually grant a fold");
        assert!(controller.grant.is_some());
        let repeated = controller
            .notice(&items)
            .expect("same request should repeat notice");
        assert_eq!(repeated, notice);
        assert!(
            controller.grant.is_some(),
            "repeated notice must keep the grant live"
        );
    }
}
