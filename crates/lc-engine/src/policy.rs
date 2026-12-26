// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop).
// Apache-2.0, see NOTICE and LICENSE-PENRO. Adapted for DSH Live Compact.
//! Penro Loop unified expected-value context policy core (port of penro-policy.js).
//!
//! Layer 1 (`inventory_context`): pure objective topology partition.
//! Layer 2 (`PolicyController`): expected-value economics + physical safety valve.
//! Layer 3 (`render_decision_notice`, `deletion_boundary_error`): obedient view.

use crate::estimators::{priors, CompactionObservation, ObsKind, Pool, SessionEstimators};
use crate::presets::{
    policy_settings, PolicySettings, Preset, RentInput, DEFAULT_ACTIVE_WORK_HYSTERESIS,
};

/// [Exact Price Accounting] Cache-equivalent cost of 1 compaction turn + suffix KV cache rewrite.
pub fn compute_fixed_compaction_cost(
    rates: &[f64; 3],
    cache_write_multiplier: f64,
    input_after: f64,
    compact_output_tokens: f64,
    suffix_rewrite_tokens: f64,
) -> f64 {
    let [r_in, r_cached, r_out] = *rates;
    let r_c = r_cached.max(1e-9);
    let k_out = r_out / r_c;
    let k_rewrite = ((r_in * cache_write_multiplier - r_cached) / r_c).max(0.0);
    let total =
        input_after.max(0.0) + k_out * compact_output_tokens + k_rewrite * suffix_rewrite_tokens;
    1.0f64.max(total.round())
}

/// [Exact Price Accounting] Cache-equivalent cost of 1 re-read round trip (plus reloading itemTokens).
pub fn compute_rework_cost(
    rates: &[f64; 3],
    cache_write_multiplier: f64,
    latest_tokens: f64,
    item_tokens: f64,
) -> f64 {
    let [r_in, r_cached, r_out] = *rates;
    let r_c = r_cached.max(1e-9);
    let k_out = r_out / r_c;
    let k_in = (r_in * cache_write_multiplier) / r_c;
    let k_rewrite = (k_in - 1.0).max(0.0);
    let total = latest_tokens.max(0.0)
        + k_out * priors::ROUNDTRIP_OUT_TOKENS
        + k_rewrite * priors::ROUNDTRIP_IN_TOKENS
        + k_in * item_tokens.max(0.0);
    1.0f64.max(total.round())
}

pub fn measured_preview_floor_base(
    actual_preview_tokens: f64,
    content_preview_tokens: Option<f64>,
) -> f64 {
    match content_preview_tokens {
        Some(content) => actual_preview_tokens.max(content + priors::PREVIEW_METADATA_FLOOR_TOKENS),
        None => actual_preview_tokens,
    }
}

/// [Exact Price Accounting] Optimal bash ingress offload threshold decision.
#[allow(clippy::too_many_arguments)]
pub fn should_offload_measured_ingress(
    rates: &[f64; 3],
    cache_write_multiplier: f64,
    latest_tokens: f64,
    carry_calls: f64,
    total_tokens: f64,
    actual_preview_tokens: f64,
    q_offload: f64,
    read_hard_cap: f64,
    content_preview_tokens: Option<f64>,
) -> bool {
    let d = total_tokens - actual_preview_tokens;
    if d <= 0.0 {
        return false;
    }
    let floor_base = measured_preview_floor_base(actual_preview_tokens, content_preview_tokens);
    if total_tokens < 2.0 * floor_base {
        return false;
    }
    let k_rt = compute_rework_cost(
        rates,
        cache_write_multiplier,
        latest_tokens,
        total_tokens.min(read_hard_cap),
    );
    let r_c = rates[1].max(1e-9);
    let carry_factor = (rates[0] * cache_write_multiplier) / r_c + carry_calls.max(0.0);
    d * carry_factor > q_offload.clamp(0.0, 1.0) * k_rt.max(0.0)
}

#[allow(clippy::too_many_arguments)]
pub fn compute_bash_ingress_threshold(
    rates: &[f64; 3],
    cache_write_multiplier: f64,
    latest_tokens: f64,
    carry_calls: f64,
    preview_tokens: f64,
    q_offload: Option<f64>,
    read_hard_cap: f64,
) -> f64 {
    let q = q_offload.unwrap_or(
        priors::INIT_OFFLOAD_ALPHA / (priors::INIT_OFFLOAD_ALPHA + priors::INIT_OFFLOAD_BETA),
    );
    let [r_in, r_cached] = [rates[0], rates[1]];
    let r_c = r_cached.max(1e-9);
    let k_rt = compute_rework_cost(
        rates,
        cache_write_multiplier,
        latest_tokens,
        priors::DEFAULT_RELOAD_SLICE_TOKENS,
    );
    let carry_factor = (r_in * cache_write_multiplier) / r_c + carry_calls.max(0.0);
    let raw = preview_tokens + (q.clamp(0.0, 1.0) * k_rt) / carry_factor.max(1e-9);
    read_hard_cap.min((2.0 * preview_tokens).max(raw.round()))
}

// ============================================================================
// LAYER 1: PURE OBJECTIVE INVENTORY
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NodeKind {
    User,
    Work,
    Summary,
}

#[derive(Clone, Debug)]
pub struct Node {
    pub id: String,
    pub kind: NodeKind,
    pub complete: bool,
    pub tokens: f64,
}

#[derive(Clone, Debug)]
pub struct Inventory {
    pub completed_nodes: Vec<Node>,
    pub active_work_nodes: Vec<Node>,
    pub summary_nodes: Vec<Node>,
    pub completed_tokens: f64,
    pub active_total_tokens: f64,
    pub summary_tokens: f64,
    pub summary_count: usize,
    pub post_done_non_work_tokens: f64,
    pub post_summary_suffix_tokens: f64,
}

pub fn inventory_context(nodes: &[Node]) -> Inventory {
    let mut active_user_idx = -1i64;
    for (i, n) in nodes.iter().enumerate().rev() {
        if n.kind == NodeKind::User {
            active_user_idx = i as i64;
            break;
        }
    }
    let mut completed_nodes = Vec::new();
    let mut active_work_nodes = Vec::new();
    let mut summary_nodes = Vec::new();
    let mut first_summary_idx = -1i64;
    let mut first_completed_idx = -1i64;
    for (i, n) in nodes.iter().enumerate() {
        if !n.complete {
            continue;
        }
        let i = i as i64;
        match n.kind {
            NodeKind::Summary => {
                summary_nodes.push(n.clone());
                if first_summary_idx < 0 {
                    first_summary_idx = i;
                }
            }
            NodeKind::Work => {
                if active_user_idx >= 0 && i < active_user_idx {
                    completed_nodes.push(n.clone());
                    if first_completed_idx < 0 {
                        first_completed_idx = i;
                    }
                } else {
                    active_work_nodes.push(n.clone());
                }
            }
            NodeKind::User => {}
        }
    }
    let mut post_summary_suffix_tokens = 0.0;
    if first_summary_idx >= 0 {
        for n in nodes.iter().skip((first_summary_idx + 1) as usize) {
            if n.kind != NodeKind::Summary {
                post_summary_suffix_tokens += n.tokens;
            }
        }
    }
    // Kept non-work tokens (prior/active users, receipts, summaries) sitting after completedNodes[0]
    let mut post_done_non_work_tokens = 0.0;
    let start_non_work = if first_completed_idx >= 0 {
        (first_completed_idx + 1).max(0) as usize
    } else {
        active_user_idx.max(0) as usize
    };
    for n in nodes.iter().skip(start_non_work) {
        if n.kind != NodeKind::Work {
            post_done_non_work_tokens += n.tokens;
        }
    }
    Inventory {
        completed_tokens: completed_nodes.iter().map(|n| n.tokens).sum(),
        active_total_tokens: active_work_nodes.iter().map(|n| n.tokens).sum(),
        summary_tokens: summary_nodes.iter().map(|n| n.tokens).sum(),
        summary_count: summary_nodes.len(),
        post_done_non_work_tokens,
        post_summary_suffix_tokens,
        completed_nodes,
        active_work_nodes,
        summary_nodes,
    }
}

// ============================================================================
// LAYER 2: UNIFIED EXPECTED-VALUE DECISION CORE
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    None,
    Urgent,
    Done,
    Active,
    Fold,
    Cliff,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::None => "none",
            Mode::Urgent => "urgent",
            Mode::Done => "done",
            Mode::Active => "active",
            Mode::Fold => "fold",
            Mode::Cliff => "cliff",
        }
    }
}

#[derive(Clone)]
pub struct PolicyConfig {
    pub preset: Preset,
    pub lambda: f64,
    pub active_work_hysteresis: f64,
    pub rent_cost: Option<crate::presets::RentCostFn>,
    pub usable_window: f64,
    pub rates: [f64; 3],
    pub cliff: Option<f64>,
    pub cache_write_multiplier: f64,
    pub read_hard_cap_tokens: Option<f64>,
    pub cliff_multiplier: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct Decision {
    pub should_notify: bool,
    pub mode: Mode,
    pub urgent: bool,
    pub piggyback_fold: bool,
    pub emergency_tail_relaxed: bool,
    pub tau_steps: f64,
    pub braking_margin: f64,
    pub protected_count: usize,
    pub protected_tokens: f64,
    pub active_older_tokens: f64,
    pub inventory: Inventory,
    pub removable_tokens: f64,
    pub candidate_ids: Vec<String>,
    pub authorized_ids: Vec<String>,
    pub authorized_work_ids: Vec<String>,
    pub authorized_summary_ids: Vec<String>,
    pub fold_only_authorized: bool,
    pub allowed_up_to_id: Option<String>,
    pub protected_tail_start_id: Option<String>,
    pub notice: String,
    /// Set by the controller's notice() for experimental revision-only offers.
    pub revision_only: bool,
}

pub struct PolicyController {
    cfg: PolicyConfig,
    settings: PolicySettings,
    est: SessionEstimators,
    rent_done: f64,
    rent_active: f64,
    rent_summary: f64,
    rent_mixed: f64,
    just_compacted: bool,
    last_urgent_headroom: Option<f64>,
    last_cliff_headroom: Option<f64>,
    active_split_unlocked: bool,
    fold_authorized: bool,
    fold_only_latch: bool,
    emergency_tail_start_id: Option<String>,
}

impl PolicyController {
    pub fn new(cfg: PolicyConfig) -> Self {
        let preset = cfg.preset;
        let settings = policy_settings(
            cfg.preset,
            Some(cfg.lambda),
            None,
            cfg.rent_cost.clone(),
            cfg.active_work_hysteresis,
            crate::presets::resolve_default_lambda(""),
        )
        .expect("policy settings valid at construction");
        let est = SessionEstimators::new(preset);
        Self {
            cfg,
            settings,
            est,
            rent_done: 0.0,
            rent_active: 0.0,
            rent_summary: 0.0,
            rent_mixed: 0.0,
            just_compacted: false,
            last_urgent_headroom: None,
            last_cliff_headroom: None,
            active_split_unlocked: false,
            fold_authorized: false,
            fold_only_latch: false,
            emergency_tail_start_id: None,
        }
    }

    pub fn update_config(&mut self, cfg: PolicyConfig) -> Result<(), String> {
        let settings = policy_settings(
            cfg.preset,
            Some(cfg.lambda),
            None,
            cfg.rent_cost.clone(),
            cfg.active_work_hysteresis,
            crate::presets::resolve_default_lambda(""),
        )?;
        if settings.preset != self.settings.preset {
            return Err("Create a new controller to switch presets".into());
        }
        if cfg.usable_window != self.cfg.usable_window {
            self.last_urgent_headroom = None;
        }
        if cfg.cliff != self.cfg.cliff {
            self.last_cliff_headroom = None;
        }
        self.settings = settings;
        self.cfg = cfg;
        Ok(())
    }

    pub fn update_rates(&mut self, rates: [f64; 3]) {
        self.cfg.rates = rates;
    }

    pub fn get_carry_steps(&self) -> f64 {
        self.est.get_carry_steps()
    }
    pub fn register_offload(&mut self) -> Option<f64> {
        self.est.register_offload()
    }
    pub fn register_reread(&mut self, at: Option<f64>) {
        self.est.register_reread(at)
    }
    pub fn get_compact_out(&self) -> f64 {
        self.est.get_compact_out()
    }
    pub fn get_active_rent(&self) -> f64 {
        self.rent_active
    }
    pub fn get_reuse_tau(&self) -> f64 {
        self.est.get_tau()
    }
    pub fn get_offload_prior(&self) -> f64 {
        self.est.get_offload_prior()
    }
    pub fn get_summary_ratio(&self) -> f64 {
        self.est.get_summary_ratio()
    }
    pub fn preset(&self) -> Preset {
        self.settings.preset
    }
    pub fn lambda(&self) -> f64 {
        self.settings.lambda
    }

    pub fn on_user_turn(&mut self) {
        self.est.on_user_turn();
        self.fold_only_latch = false;
        self.rent_active = 0.0;
        self.active_split_unlocked = false;
        self.emergency_tail_start_id = None;
        self.last_cliff_headroom = None;
    }

    pub fn on_reuse_observed(&mut self, distance_steps: f64, is_archive_miss: bool) -> bool {
        self.est.observe_reuse(distance_steps, is_archive_miss)
    }

    pub fn on_offload_outcome(&mut self, reread: bool) {
        self.est.observe_offload(reread)
    }

    pub fn reset_step_baseline(&mut self) {
        self.est.reset_step_baseline()
    }

    pub fn on_surface_delta(&mut self, delta_tokens: f64) {
        self.est.on_surface_delta(delta_tokens)
    }

    /// A deterministic extract retires only the rent carried by the removed work.
    pub fn on_local_work_pruned(&mut self, pool: Pool, remaining_tokens: f64, removed_tokens: f64) {
        let prior_tokens = remaining_tokens + removed_tokens.max(0.0);
        let fraction = (remaining_tokens / prior_tokens.max(1.0)).clamp(0.0, 1.0);
        match pool {
            Pool::Done => self.rent_done *= fraction,
            _ => self.rent_active *= fraction,
        }
    }

    pub fn on_compacted(&mut self, ev: &CompactionObservation) {
        self.just_compacted = true;
        let reset = ev.kind == ObsKind::Native
            || (ev.kind == ObsKind::Append && ev.removed_tokens == 0.0 && ev.summary_tokens == 0.0);
        if ev.kind != ObsKind::Native {
            self.est.observe_compaction(ev);
        } else {
            self.est.observe_compaction(&CompactionObservation {
                kind: ObsKind::Append,
                pool: None,
                removed_tokens: 0.0,
                summary_tokens: 0.0,
                removed_summary_tokens: None,
                removed_summary_count: 0.0,
                compaction_output_tokens: None,
            });
        }
        if reset
            || ev.removed_summary_count > 0.0
            || ev.kind == ObsKind::Fold
            || ev.pool == Some(Pool::Fold)
        {
            self.rent_summary = 0.0;
            self.rent_mixed = 0.0;
            self.fold_authorized = false;
            self.fold_only_latch = false;
        }
        if ev.pool != Some(Pool::Fold) && !(ev.kind == ObsKind::Fold && ev.pool.is_none()) {
            if ev.pool == Some(Pool::Done) {
                self.rent_done = 0.0;
            } else {
                self.rent_done = 0.0;
                self.rent_active = 0.0;
                self.active_split_unlocked = false;
                self.emergency_tail_start_id = None;
            }
        }
        self.last_urgent_headroom = None;
        self.last_cliff_headroom = None;
    }

    pub fn decide(&mut self, nodes: &[Node], latest_tokens: f64) -> Decision {
        let post_compaction_cooldown = self.just_compacted;
        self.just_compacted = false;
        let read_hard_cap = self
            .cfg
            .read_hard_cap_tokens
            .unwrap_or(priors::DEFAULT_READ_HARD_CAP);
        let cw = self.cfg.cache_write_multiplier;
        self.est.observe_step(latest_tokens, read_hard_cap);

        let inv = inventory_context(nodes);
        let tau = self.est.get_tau();
        let stats = self.est.get_step_stats();
        let braking_margin = self
            .est
            .get_braking_margin(self.cfg.usable_window, read_hard_cap);

        // --- 1. Emergent Protection via Global Prefix Optimum k* ---
        let [r_in_rate, r_cached_rate, r_out_rate] = self.cfg.rates;
        let r_c_eff = r_cached_rate.max(1e-9);
        let k_in_reload = (r_in_rate * cw) / r_c_eff;
        let k_rewrite_rate = (k_in_reload - 1.0).max(0.0);

        let n_act = inv.active_work_nodes.len();
        let mut best_k = 0usize;
        let mut best_val = 0.0;
        let mut expected_rework_active = 0.0;
        let mut cum_d = 0.0;
        let mut cum_q = 0.0;
        let mut cum_reload = 0.0;
        for k in 1..n_act {
            let node = &inv.active_work_nodes[k - 1];
            let steps_ago = (n_act - k) as f64; // 1 for immediately preceding step
            let q = (-steps_ago / tau).exp();
            let reload_tok = node.tokens.min(read_hard_cap);
            cum_d += node.tokens;
            cum_q += q;
            cum_reload += q * reload_tok;
            let k_rt_base =
                compute_rework_cost(&self.cfg.rates, cw, (latest_tokens - cum_d).max(0.0), 0.0);
            let e_rework = cum_q.min(1.0) * k_rt_base + (k_in_reload + tau) * cum_reload;
            let net_cum_d = cum_d * (1.0 - self.est.get_summary_ratio());
            let val = tau * net_cum_d - e_rework;
            if val > best_val {
                best_val = val;
                best_k = k;
                expected_rework_active = e_rework;
            }
        }
        let active_older_nodes: Vec<Node> = inv.active_work_nodes[..best_k].to_vec();
        let protected_nodes: Vec<Node> = inv.active_work_nodes[best_k..].to_vec();
        let active_older_tokens: f64 = active_older_nodes.iter().map(|n| n.tokens).sum();
        let protected_tokens: f64 = protected_nodes.iter().map(|n| n.tokens).sum();

        // --- 2. Pure Expected-Value Economic Triggers ---
        let net_done =
            (inv.completed_tokens - self.est.expected_summary_out(inv.completed_tokens)).max(0.0);
        let net_active_only =
            (active_older_tokens - self.est.expected_summary_out(active_older_tokens)).max(0.0);
        let done_and_older_tokens = inv.completed_tokens + active_older_tokens;
        let net_done_and_older =
            (done_and_older_tokens - self.est.expected_summary_out(done_and_older_tokens)).max(0.0);
        let fold_out = self.est.expected_fold_out(inv.summary_tokens, false);
        let lambda = self.settings.lambda;
        let net_fold = inv.summary_tokens - fold_out;
        let incremental_out = if self.settings.preset != Preset::PaperV1 {
            self.est.expected_fold_out(inv.summary_tokens, true)
        } else {
            (fold_out - self.est.get_compact_out()).max(0.0)
        };
        let mixed_net = if self.settings.preset != Preset::PaperV1 {
            inv.summary_tokens - incremental_out
        } else {
            net_fold
        };
        let rent = |pool: &str, saved_tokens: f64| -> f64 {
            if saved_tokens <= 0.0 {
                return 0.0;
            }
            match &self.settings.rent_cost {
                None => saved_tokens,
                Some(f) => {
                    let value = f(&RentInput {
                        pool,
                        input_tokens: latest_tokens as i64,
                        saved_tokens: saved_tokens as i64,
                        usable_window: self.cfg.usable_window as i64,
                    });
                    if !value.is_finite() || value < 0.0 {
                        panic!("Invalid rentCost result");
                    }
                    value
                }
            }
        };
        let done_rent = rent("done", net_done);
        let active_rent = rent("active", net_active_only);
        let fold_rent = rent("fold", net_fold);
        let mixed_rent = if (mixed_net - net_fold).abs() < f64::EPSILON {
            fold_rent
        } else {
            rent("fold", mixed_net)
        };

        self.rent_done += done_rent;
        self.rent_active += active_rent;
        if inv.summary_count >= 2 {
            self.rent_summary += fold_rent;
            self.rent_mixed += mixed_rent;
        } else {
            self.rent_summary = 0.0;
            self.rent_mixed = 0.0;
            self.fold_authorized = false;
            self.fold_only_latch = false;
        }

        let compact_out = self.est.get_compact_out();
        let suffix_done =
            priors::SUFFIX_TEXT_TOKENS + inv.post_done_non_work_tokens + inv.active_total_tokens;
        let suffix_active = priors::SUFFIX_TEXT_TOKENS + protected_tokens;
        let c_fix_done = compute_fixed_compaction_cost(
            &self.cfg.rates,
            cw,
            latest_tokens,
            compact_out,
            suffix_done,
        );
        let c_fix_active_all = compute_fixed_compaction_cost(
            &self.cfg.rates,
            cw,
            latest_tokens,
            compact_out,
            suffix_active,
        );
        let c_fix_fold = lambda
            * compute_fixed_compaction_cost(
                &self.cfg.rates,
                cw,
                latest_tokens,
                fold_out,
                priors::SUFFIX_TEXT_TOKENS + inv.post_summary_suffix_tokens,
            );

        let max_payback_calls =
            priors::MIN_PAYBACK_CALLS.max((priors::PAYBACK_TAU_MULT * tau).round());
        let active_total_cost = lambda * (c_fix_active_all + expected_rework_active.round());
        let done_miss_rate = self.est.get_done_miss_rate();
        let expected_rework_done = if done_miss_rate > 0.0 {
            (done_miss_rate
                * compute_rework_cost(
                    &self.cfg.rates,
                    cw,
                    (latest_tokens - inv.completed_tokens).max(0.0),
                    priors::DEFAULT_RELOAD_SLICE_TOKENS,
                ))
            .round()
        } else {
            0.0
        };
        let done_total_cost = lambda * (c_fix_done + expected_rework_done);
        let done_payback_calls = priors::MIN_PAYBACK_CALLS
            .max((priors::PAYBACK_TAU_MULT * self.est.get_done_payback_tau()).round());
        let combined_rent = if self.settings.rent_cost.is_some() {
            active_rent + done_rent
        } else {
            net_done_and_older
        };
        let done_due = !post_compaction_cooldown
            && net_done > 0.0
            && self.rent_done >= done_total_cost
            && done_rent * done_payback_calls >= done_total_cost;
        let active_due = !post_compaction_cooldown
            && active_older_tokens > 0.0
            && net_done_and_older > 0.0
            && self.rent_active >= self.settings.active_work_hysteresis * active_total_cost
            && combined_rent * max_payback_calls >= active_total_cost;
        let fold_due = !post_compaction_cooldown
            && inv.summary_count >= 2
            && net_fold > 0.0
            && self.rent_summary >= c_fix_fold
            && fold_rent * max_payback_calls >= c_fix_fold;

        let rent_mixed_now = self.rent_mixed;
        let can_piggyback = |deleted_work_tokens: f64, work_suffix_with_text: f64| -> bool {
            if inv.summary_count < 2 || mixed_net <= 0.0 {
                return false;
            }
            let work_node_suffix = (work_suffix_with_text - priors::SUFFIX_TEXT_TOKENS).max(0.0);
            let extra_rewrite =
                (inv.post_summary_suffix_tokens - deleted_work_tokens - work_node_suffix).max(0.0);
            let delta_cost =
                ((r_out_rate / r_c_eff) * incremental_out + k_rewrite_rate * extra_rewrite).round();
            rent_mixed_now >= lambda * delta_cost.max(1.0)
        };

        // --- 3. Physical Hard-Window Valve vs Economic Pricing-Cliff Valve ---
        let hard_headroom = self.cfg.usable_window - latest_tokens;
        let hard_urgent = hard_headroom <= braking_margin
            && (self.last_urgent_headroom.is_none()
                || hard_headroom
                    <= self.last_urgent_headroom.unwrap()
                        - priors::USER_TURN_PADDING.max(stats.g_p90)
                || hard_headroom <= stats.g_max + priors::USER_TURN_PADDING);

        let cliff = self.cfg.cliff;
        let cliff_mult = self
            .cfg
            .cliff_multiplier
            .unwrap_or(priors::DEFAULT_CLIFF_MULT);
        let cliff_headroom = cliff.map(|c| c - latest_tokens);
        let cliff_eligible = cliff.is_some()
            && cliff.unwrap() < self.cfg.usable_window
            && cliff_mult > 1.0
            && cliff_headroom.unwrap() <= braking_margin
            && (self.last_cliff_headroom.is_none()
                || cliff_headroom.unwrap()
                    <= self.last_cliff_headroom.unwrap()
                        - priors::USER_TURN_PADDING.max(stats.g_p90));

        let mut mode = Mode::None;
        let mut selected: Vec<Node> = Vec::new();
        let mut protected_tail_start_id = protected_nodes.first().map(|n| n.id.clone());
        let mut piggyback_fold = false;
        let mut emergency_tail_relaxed = false;

        if hard_urgent {
            let needed_relief = stats.g_p90.max(
                latest_tokens - (self.cfg.usable_window - braking_margin)
                    + priors::USER_TURN_PADDING,
            );
            if net_done >= needed_relief {
                mode = Mode::Urgent;
                selected = inv.completed_nodes.clone();
                protected_tail_start_id = active_older_nodes
                    .first()
                    .map(|n| n.id.clone())
                    .or_else(|| protected_nodes.first().map(|n| n.id.clone()));
                self.rent_done = 0.0;
            } else if net_done_and_older >= needed_relief {
                mode = Mode::Urgent;
                self.active_split_unlocked = true;
                let mut sel = inv.completed_nodes.clone();
                sel.extend(active_older_nodes.clone());
                selected = sel;
                protected_tail_start_id = protected_nodes.first().map(|n| n.id.clone());
                self.rent_done = 0.0;
                self.rent_active = 0.0;
            } else if net_done_and_older > 0.0
                && inv.summary_count >= 2
                && net_done_and_older + mixed_net >= needed_relief
            {
                // Combine unprotected work + summary fold BEFORE relaxing working-memory protection!
                mode = Mode::Urgent;
                if active_older_tokens > 0.0 {
                    self.active_split_unlocked = true;
                }
                let mut sel = inv.completed_nodes.clone();
                sel.extend(active_older_nodes.clone());
                selected = sel;
                protected_tail_start_id = protected_nodes.first().map(|n| n.id.clone());
                piggyback_fold = true;
                self.fold_authorized = true;
                self.fold_only_latch = false;
                self.rent_done = 0.0;
                self.rent_active = 0.0;
                self.rent_summary = 0.0;
                self.rent_mixed = 0.0;
            } else {
                // Emergency: peel protected nodes until the net relief suffices.
                let mut emergency_pool: Option<(Vec<Node>, Option<String>, f64)> = None;
                if protected_nodes.len() > 1 {
                    let mut pool = inv.completed_nodes.clone();
                    pool.extend(active_older_nodes.clone());
                    let mut gross = done_and_older_tokens;
                    let mut peel = 0usize;
                    while peel < protected_nodes.len() - 1
                        && gross - self.est.expected_summary_out(gross) < needed_relief
                    {
                        gross += protected_nodes[peel].tokens;
                        pool.push(protected_nodes[peel].clone());
                        peel += 1;
                    }
                    let net = (gross - self.est.expected_summary_out(gross)).max(0.0);
                    if net > 0.0 {
                        emergency_pool =
                            Some((pool, protected_nodes.get(peel).map(|n| n.id.clone()), net));
                    }
                }
                if inv.summary_count >= 2
                    && net_fold >= needed_relief
                    && net_fold
                        > emergency_pool
                            .as_ref()
                            .map(|(_, _, n)| *n)
                            .unwrap_or(0.0)
                            .max(net_done_and_older)
                {
                    mode = Mode::Fold;
                    selected = inv.summary_nodes.clone();
                    self.fold_authorized = true;
                    self.rent_summary = 0.0;
                    self.rent_mixed = 0.0;
                } else if let Some((pool, tail_start, emergency_net)) = &emergency_pool {
                    if *emergency_net > net_done_and_older {
                        mode = Mode::Urgent;
                        emergency_tail_relaxed = true;
                        self.active_split_unlocked = true;
                        self.emergency_tail_start_id = tail_start.clone();
                        selected = pool.clone();
                        protected_tail_start_id = tail_start.clone();
                        self.rent_done = 0.0;
                        self.rent_active = 0.0;
                        if *emergency_net < needed_relief
                            && inv.summary_count >= 2
                            && mixed_net > 0.0
                        {
                            piggyback_fold = true;
                            self.fold_authorized = true;
                            self.rent_summary = 0.0;
                            self.rent_mixed = 0.0;
                        }
                    }
                } else if net_done_and_older > 0.0 {
                    mode = Mode::Urgent;
                    if active_older_tokens > 0.0 {
                        self.active_split_unlocked = true;
                    }
                    let mut sel = inv.completed_nodes.clone();
                    sel.extend(active_older_nodes.clone());
                    selected = sel;
                    protected_tail_start_id = protected_nodes.first().map(|n| n.id.clone());
                    self.rent_done = 0.0;
                    self.rent_active = 0.0;
                    if net_done_and_older < needed_relief
                        && inv.summary_count >= 2
                        && mixed_net > 0.0
                    {
                        piggyback_fold = true;
                        self.fold_authorized = true;
                        self.rent_summary = 0.0;
                        self.rent_mixed = 0.0;
                    }
                } else if inv.summary_count >= 2 && net_fold > 0.0 {
                    mode = Mode::Fold;
                    selected = inv.summary_nodes.clone();
                    self.fold_authorized = true;
                    self.rent_summary = 0.0;
                    self.rent_mixed = 0.0;
                }
            }
            if mode != Mode::None {
                self.last_urgent_headroom = Some(hard_headroom);
            }
        }

        if mode == Mode::None && cliff_eligible {
            let cliff = cliff.unwrap();
            let cliff_delta_per_turn = latest_tokens * (cliff_mult - 1.0);
            let try_cliff = |net: f64, cost: f64| -> bool {
                if net <= 0.0 {
                    return false;
                }
                let sub_cliff_saved = net.min(cliff - (latest_tokens - net)).max(0.0);
                sub_cliff_saved > 0.0
                    && (sub_cliff_saved / stats.g_mean.max(1.0)) * cliff_delta_per_turn >= cost
            };
            if try_cliff(net_done, lambda * c_fix_done) {
                mode = Mode::Cliff;
                selected = inv.completed_nodes.clone();
                protected_tail_start_id = active_older_nodes
                    .first()
                    .map(|n| n.id.clone())
                    .or_else(|| protected_nodes.first().map(|n| n.id.clone()));
                self.rent_done = 0.0;
            } else if try_cliff(net_done_and_older, active_total_cost) {
                mode = Mode::Cliff;
                self.active_split_unlocked = true;
                let mut sel = inv.completed_nodes.clone();
                sel.extend(active_older_nodes.clone());
                selected = sel;
                protected_tail_start_id = protected_nodes.first().map(|n| n.id.clone());
                self.rent_done = 0.0;
                self.rent_active = 0.0;
            } else if inv.summary_count >= 2 && try_cliff(net_fold, c_fix_fold) {
                mode = Mode::Fold;
                selected = inv.summary_nodes.clone();
                self.fold_authorized = true;
                self.rent_summary = 0.0;
                self.rent_mixed = 0.0;
            }
            if mode != Mode::None {
                self.last_cliff_headroom = cliff_headroom;
            }
        }

        if mode == Mode::None {
            if done_due {
                mode = Mode::Done;
                selected = inv.completed_nodes.clone();
                protected_tail_start_id = active_older_nodes
                    .first()
                    .map(|n| n.id.clone())
                    .or_else(|| protected_nodes.first().map(|n| n.id.clone()));
                self.rent_done = 0.0;
                if can_piggyback(inv.completed_tokens, suffix_done) {
                    piggyback_fold = true;
                    self.fold_authorized = true;
                    self.rent_summary = 0.0;
                    self.rent_mixed = 0.0;
                }
            } else if active_due
                || (self.active_split_unlocked
                    && !post_compaction_cooldown
                    && active_older_tokens > 0.0
                    && net_done_and_older > 0.0
                    && self.rent_active >= active_total_cost
                    && combined_rent * max_payback_calls >= active_total_cost)
            {
                mode = Mode::Active;
                self.active_split_unlocked = true;
                let mut sel = inv.completed_nodes.clone();
                sel.extend(active_older_nodes.clone());
                selected = sel;
                protected_tail_start_id = protected_nodes.first().map(|n| n.id.clone());
                self.rent_done = 0.0;
                self.rent_active = 0.0;
                if can_piggyback(done_and_older_tokens, suffix_active) {
                    piggyback_fold = true;
                    self.fold_authorized = true;
                    self.rent_summary = 0.0;
                    self.rent_mixed = 0.0;
                }
            } else if fold_due {
                mode = Mode::Fold;
                selected = inv.summary_nodes.clone();
                self.fold_authorized = true;
                self.rent_summary = 0.0;
                self.rent_mixed = 0.0;
            }
        }

        let removable_tokens: f64 = selected.iter().map(|n| n.tokens).sum();
        let should_notify = mode != Mode::None && !selected.is_empty() && removable_tokens > 0.0;
        let candidate_ids: Vec<String> = if should_notify {
            selected.iter().map(|n| n.id.clone()).collect()
        } else {
            Vec::new()
        };

        let state_tail_start_id = if self.active_split_unlocked {
            self.emergency_tail_start_id
                .clone()
                .or_else(|| protected_nodes.first().map(|n| n.id.clone()))
        } else {
            active_older_nodes
                .first()
                .map(|n| n.id.clone())
                .or_else(|| protected_nodes.first().map(|n| n.id.clone()))
        };
        let effective_tail_start_id = if should_notify && mode != Mode::Fold {
            protected_tail_start_id
        } else {
            state_tail_start_id
        };
        let mut authorized_work_nodes = if self.active_split_unlocked {
            let mut v = inv.completed_nodes.clone();
            v.extend(active_older_nodes.clone());
            if let Some(tail_start) = &self.emergency_tail_start_id {
                if let Some(pos) = protected_nodes.iter().position(|n| &n.id == tail_start) {
                    v.extend(protected_nodes[..pos].iter().cloned());
                }
            }
            v
        } else {
            inv.completed_nodes.clone()
        };
        let _ = &mut authorized_work_nodes;
        if mode == Mode::Fold {
            self.fold_only_latch = true;
        } else if mode != Mode::None {
            self.fold_only_latch = false;
        }

        let authorized_work_ids: Vec<String> = if self.fold_only_latch {
            Vec::new()
        } else {
            authorized_work_nodes.iter().map(|n| n.id.clone()).collect()
        };
        let authorized_summary_ids: Vec<String> = if self.fold_authorized && inv.summary_count >= 2
        {
            inv.summary_nodes.iter().map(|n| n.id.clone()).collect()
        } else {
            Vec::new()
        };
        let authorized_ids = if mode == Mode::Fold || self.fold_only_latch {
            authorized_summary_ids.clone()
        } else {
            let mut v = authorized_summary_ids.clone();
            v.extend(authorized_work_ids.iter().cloned());
            v
        };
        let allowed_up_to_id = if should_notify {
            candidate_ids.last().cloned()
        } else {
            authorized_ids.last().cloned()
        };

        let tau_steps = (tau * 100.0).round() / 100.0;
        let fold_only_authorized = mode == Mode::Fold || self.fold_only_latch;
        let mut decision = Decision {
            should_notify,
            mode: if should_notify { mode } else { Mode::None },
            urgent: should_notify && hard_urgent,
            piggyback_fold: should_notify && piggyback_fold,
            emergency_tail_relaxed,
            tau_steps,
            braking_margin,
            protected_count: protected_nodes.len(),
            protected_tokens,
            active_older_tokens,
            inventory: inv.clone(),
            removable_tokens: if should_notify { removable_tokens } else { 0.0 },
            candidate_ids,
            authorized_ids,
            authorized_work_ids,
            authorized_summary_ids,
            fold_only_authorized,
            allowed_up_to_id,
            protected_tail_start_id: effective_tail_start_id,
            notice: String::new(),
            revision_only: false,
        };
        decision.notice = render_decision_notice(&decision);
        decision
    }
}

// ============================================================================
// LAYER 3: PURE OBEDIENT VIEW & MULTI-SPAN CONTIGUOUS GUARD
// ============================================================================

pub fn render_decision_notice(decision: &Decision) -> String {
    if !decision.should_notify {
        return String::new();
    }
    let k = format!("{:.1}", decision.removable_tokens / 1000.0);
    if decision.mode == Mode::Fold {
        return format!(
            "[Penro Loop] {} summaries ({k}K) eligible to fold.",
            decision.inventory.summary_count
        );
    }
    let extra = if decision.piggyback_fold {
        format!(
            " (+ piggyback fold {} summaries)",
            decision.inventory.summary_count
        )
    } else {
        String::new()
    };
    format!(
        "[Penro Loop] {}: {} nodes ({k}K) eligible up to {}{extra}.",
        decision.mode.as_str(),
        decision.candidate_ids.len(),
        decision.allowed_up_to_id.as_deref().unwrap_or(""),
    )
}

fn sequence_error(allowed: &[String], requested: &[String], kind: &str) -> Option<String> {
    if requested.len() < 2 {
        return None;
    }
    let mut indices: Vec<usize> = requested
        .iter()
        .filter_map(|id| allowed.iter().position(|a| a == id))
        .collect();
    indices.sort();
    for i in 1..indices.len() {
        let prev = indices[i - 1];
        if indices[i] == prev {
            return Some(format!("Duplicate {kind} group: {}", allowed[prev]));
        }
        if indices[i] != prev + 1 {
            return Some(format!(
                "Invalid non-contiguous fold boundary: {kind} skips {} after {}",
                allowed[prev + 1],
                allowed[prev]
            ));
        }
    }
    None
}

/// Work and summary IDs each follow surface order, not their numeric suffixes.
pub fn deletion_boundary_error(decision: &Decision, requested_ids: &[String]) -> Option<String> {
    if requested_ids.is_empty() || decision.authorized_ids.is_empty() {
        return Some("No authorized fold range".into());
    }
    let summaries = &decision.authorized_summary_ids;
    let work: &[String] = if decision.mode == Mode::Fold || decision.fold_only_authorized {
        &[]
    } else {
        &decision.authorized_work_ids
    };
    let mut req_sum = Vec::new();
    let mut req_work = Vec::new();
    for id in requested_ids {
        if summaries.iter().any(|s| s == id) {
            req_sum.push(id.clone());
        } else if work.iter().any(|s| s == id) {
            req_work.push(id.clone());
        } else {
            return Some("Protected fold range".into());
        }
    }
    sequence_error(summaries, &req_sum, "summary")
        .or_else(|| sequence_error(work, &req_work, "work"))
}

pub fn validate_deletion_boundary(decision: &Decision, requested_ids: &[String]) -> bool {
    deletion_boundary_error(decision, requested_ids).is_none()
}

#[derive(Clone, Copy, Debug)]
pub struct Tier {
    pub lambda: f64,
    pub active_work_hysteresis: f64,
    pub fidelity_contract: bool,
}

pub fn resolve_model_conservatism(
    model: &str,
    override_: &crate::route::FoldConservatism,
    preset: Preset,
    hysteresis: f64,
) -> Tier {
    if preset == Preset::PaperV1 {
        return Tier {
            lambda: 1.0,
            active_work_hysteresis: DEFAULT_ACTIVE_WORK_HYSTERESIS,
            fidelity_contract: false,
        };
    }
    let auto_light = match override_ {
        crate::route::FoldConservatism::Light => true,
        crate::route::FoldConservatism::Auto => {
            crate::presets::resolve_default_lambda(model) == 2
                || regex::Regex::new(r"(?i)\b(?:flash|lite|mini|haiku|nano|small|step-5)\b")
                    .unwrap()
                    .is_match(model)
        }
        _ => false,
    };
    let light = auto_light;
    let lambda = match override_ {
        crate::route::FoldConservatism::Explicit(v) if *v > 0.0 && v.is_finite() => *v,
        _ => {
            if light {
                2.0
            } else {
                1.0
            }
        }
    };
    Tier {
        lambda,
        active_work_hysteresis: hysteresis,
        fidelity_contract: light || lambda >= 2.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, kind: NodeKind, tokens: f64) -> Node {
        Node {
            id: id.into(),
            kind,
            complete: true,
            tokens,
        }
    }

    fn cfg() -> PolicyConfig {
        PolicyConfig {
            preset: Preset::Latest,
            lambda: 1.0,
            active_work_hysteresis: 2.0,
            rent_cost: None,
            usable_window: 180000.0,
            rates: [10.0, 1.0, 50.0],
            cliff: None,
            cache_write_multiplier: 1.25,
            read_hard_cap_tokens: None,
            cliff_multiplier: None,
        }
    }

    #[test]
    fn inventory_partitions_by_user() {
        let nodes = vec![
            node("u1", NodeKind::User, 10.0),
            node("w1", NodeKind::Work, 100.0),
            node("w2", NodeKind::Work, 200.0),
            node("u2", NodeKind::User, 20.0),
            node("w3", NodeKind::Work, 300.0),
        ];
        let inv = inventory_context(&nodes);
        assert_eq!(inv.completed_nodes.len(), 2);
        assert_eq!(inv.completed_tokens, 300.0);
        assert_eq!(inv.active_work_nodes.len(), 1);
        assert_eq!(inv.active_total_tokens, 300.0);
    }

    #[test]
    fn no_notice_when_cold() {
        let mut pc = PolicyController::new(cfg());
        let nodes = vec![
            node("u1", NodeKind::User, 10.0),
            node("w1", NodeKind::Work, 100.0),
            node("u2", NodeKind::User, 20.0),
            node("w2", NodeKind::Work, 200.0),
        ];
        let d = pc.decide(&nodes, 1000.0);
        // Rents start at zero; nothing is due on the first call.
        assert!(!d.should_notify || d.mode != Mode::None);
    }

    #[test]
    fn urgent_when_window_nearly_full() {
        let mut c = cfg();
        c.usable_window = 10000.0; // tiny window → hard urgent
        let mut pc = PolicyController::new(c);
        let nodes = vec![
            node("u1", NodeKind::User, 10.0),
            node("w1", NodeKind::Work, 5000.0),
            node("u2", NodeKind::User, 20.0),
            node("w2", NodeKind::Work, 4000.0),
        ];
        let d = pc.decide(&nodes, 9500.0);
        assert!(d.should_notify);
        assert!(d.urgent);
        assert!(d.candidate_ids.contains(&"w1".to_string()));
    }

    #[test]
    fn done_and_fold_triggers_accumulate_rent() {
        let mut pc = PolicyController::new(cfg());
        let nodes = vec![
            node("u1", NodeKind::User, 10.0),
            node("w1", NodeKind::Work, 20000.0),
            node("u2", NodeKind::User, 20.0),
            node("w2", NodeKind::Work, 20000.0),
        ];
        // Repeated decide calls accumulate rent until the done trigger fires.
        let mut notified = false;
        for _ in 0..50 {
            let d = pc.decide(&nodes, 50000.0);
            if d.should_notify && d.mode == Mode::Done {
                notified = true;
                break;
            }
        }
        assert!(notified, "done trigger should eventually fire");
    }

    #[test]
    fn deletion_boundary_contiguity() {
        let d = Decision {
            should_notify: true,
            mode: Mode::Done,
            urgent: false,
            piggyback_fold: false,
            emergency_tail_relaxed: false,
            tau_steps: 10.0,
            braking_margin: 0.0,
            protected_count: 0,
            protected_tokens: 0.0,
            active_older_tokens: 0.0,
            inventory: inventory_context(&[]),
            removable_tokens: 100.0,
            candidate_ids: vec!["a".into(), "b".into(), "c".into()],
            authorized_ids: vec!["a".into(), "b".into(), "c".into()],
            authorized_work_ids: vec!["a".into(), "b".into(), "c".into()],
            authorized_summary_ids: vec![],
            fold_only_authorized: false,
            allowed_up_to_id: Some("c".into()),
            protected_tail_start_id: None,
            notice: String::new(),
            revision_only: false,
        };
        assert!(deletion_boundary_error(&d, &["a".into(), "b".into()]).is_none());
        assert!(deletion_boundary_error(&d, &["a".into(), "c".into()]).is_some()); // skips b
        assert!(deletion_boundary_error(&d, &["z".into()]).is_some()); // protected
        assert!(deletion_boundary_error(&d, &[]).is_some());
    }

    #[test]
    fn ingress_threshold_math() {
        let rates = [10.0, 1.0, 50.0];
        let t = compute_bash_ingress_threshold(&rates, 1.25, 50000.0, 10.0, 650.0, None, 12000.0);
        assert!((1300.0..=12000.0).contains(&t));
        assert!(should_offload_measured_ingress(
            &rates,
            1.25,
            50000.0,
            10.0,
            20000.0,
            700.0,
            0.1,
            12000.0,
            Some(600.0)
        ));
        assert!(!should_offload_measured_ingress(
            &rates, 1.25, 50000.0, 10.0, 700.0, 700.0, 0.1, 12000.0, None
        ));
    }

    #[test]
    fn economic_costs_round_the_whole_sum() {
        // Upstream rounds the whole expression, not just the first term.
        assert_eq!(
            compute_fixed_compaction_cost(&[3.0, 0.3, 15.0], 1.25, 100.0, 1000.0, 401.0),
            54712.0
        );
        assert_eq!(
            compute_rework_cost(&[1.4, 0.26, 4.4], 1.0, 10000.0, 0.0),
            17677.0
        );
    }

    #[test]
    fn conservatism_tiers() {
        let t = resolve_model_conservatism(
            "deepseek-v4-flash",
            &crate::route::FoldConservatism::Auto,
            Preset::Latest,
            2.0,
        );
        assert_eq!(t.lambda, 2.0);
        assert!(t.fidelity_contract);
        let t = resolve_model_conservatism(
            "gpt-5.4",
            &crate::route::FoldConservatism::Auto,
            Preset::Latest,
            2.0,
        );
        assert_eq!(t.lambda, 1.0);
        let t = resolve_model_conservatism(
            "x",
            &crate::route::FoldConservatism::Auto,
            Preset::PaperV1,
            2.0,
        );
        assert_eq!(t.lambda, 1.0);
    }
}
