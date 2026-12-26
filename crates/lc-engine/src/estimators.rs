// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop).
// Apache-2.0, see NOTICE and LICENSE-PENRO. Adapted for DSH Live Compact.
//! Bounded Cold-Start & Online-Adaptive Estimators (port of penro-estimators.js).

use crate::presets::Preset;

/// Centralized Prior & Constant Registry (zero inline magic numbers outside
/// this table). Cold-start priors are measured from real conversation and
/// coding logs and adapted online.
pub mod priors {
    use crate::presets::DEFAULT_ACTIVE_WORK_HYSTERESIS;

    // --- [Empirical Cold-Start Prior & Anti-Oscillation Bounds] ---
    pub const INIT_REUSE_TAU: f64 = 10.0; // cold-start reuse horizon in steps (p50=6-7 => exp(-7/10)=0.5)
    pub const TAU_MIN: f64 = 4.0; // lower bound on reuse horizon (prevents collapsing on tiny bursts)
    pub const TAU_MAX: f64 = 40.0; // upper bound on reuse horizon (prevents outlier lockup)
    pub const TAU_MAX_STEP_DELTA: f64 = 8.0; // max single-update step change in tau (anti-oscillation damping)
    pub const EWMA_TAU_ALPHA: f64 = 0.25; // smooth online adaptation rate for tau
    pub const ARCHIVE_FEEDBACK_DECAY: f64 = 0.9;
    pub const ARCHIVE_MISS_BOOST: f64 = 1.35; // upward tau nudge when model reads back a compressed archive entry

    pub const INIT_STEP_DELTAS: [f64; 4] = [480.0, 915.0, 1584.0, 2024.0]; // measured p50/p75/p90/p95 step sizes
    pub const DELTA_WINDOW_LEN: usize = 20; // sliding window size for online step-size quantiles

    pub const INIT_OFFLOAD_ALPHA: f64 = 1.0; // Beta-Binomial cold-start alpha (q0 = 1/(1+9) = 0.10)
    pub const INIT_OFFLOAD_BETA: f64 = 9.0; // Beta-Binomial cold-start beta
    pub const OFFLOAD_MAX_EFFECTIVE_N: f64 = 20.0; // sliding effective sample cap (prevents late-session freeze)
    pub const DEFAULT_PREVIEW_TOKENS: f64 = 650.0;
    pub const PREVIEW_METADATA_FLOOR_TOKENS: f64 = 90.0;
    pub const DEFAULT_RELOAD_SLICE_TOKENS: f64 = 1000.0;
    pub const MIN_PAYBACK_CALLS: f64 = 20.0;
    pub const PAYBACK_TAU_MULT: f64 = 3.0;
    pub const ERROR_INGRESS_FLOOR_TOKENS: f64 = 8000.0;
    pub const OFFLOAD_Q_MAX: f64 = 0.85; // upper bound on offload re-read probability

    pub const INIT_COMPACT_OUT: f64 = 1000.0; // cold-start compaction output tokens
    pub const COMPACT_OUT_MIN: f64 = 300.0; // lower bound on expected compaction output
    pub const COMPACT_OUT_MAX: f64 = 4500.0; // upper bound on expected compaction output
    pub const INIT_SUMMARY_RATIO: f64 = 0.08; // cold-start summary compression ratio
    pub const SUMMARY_RATIO_MIN: f64 = 0.03; // lower bound (pure-delete never pulls ratio to 0)
    pub const SUMMARY_RATIO_MAX: f64 = 0.35; // upper bound on summary retention ratio
    pub const INIT_FOLD_RATIO: f64 = 0.4; // cold-start summary fold retention ratio
    pub const FOLD_RATIO_MIN: f64 = 0.15; // lower bound on fold retention ratio
    pub const FOLD_RATIO_MAX: f64 = 0.7; // upper bound on fold retention ratio
    pub const EWMA_RATIO_ALPHA: f64 = 0.3; // online adaptation rate for compaction output/ratios

    // --- [Exact Price Accounting] ---
    pub const ACTIVE_SKI_RENTAL_MULT: f64 = DEFAULT_ACTIVE_WORK_HYSTERESIS; // mid-stage cost multiplier
    pub const DEFAULT_CLIFF_MULT: f64 = 2.0; // default pricing-cliff multiplier (2x above cliff)
    pub const ROUNDTRIP_IN_TOKENS: f64 = 400.0; // tool-call input overhead for one re-read round trip
    pub const ROUNDTRIP_OUT_TOKENS: f64 = 350.0; // tool-call output+reasoning overhead
    pub const SUFFIX_TEXT_TOKENS: f64 = 600.0; // post-compaction assistant text rewrite overhead
    pub const USER_TURN_PADDING: f64 = 400.0; // user-turn token arrival padding for physical braking

    // --- [Physical Engineering Cap] ---
    pub const DEFAULT_READ_HARD_CAP: f64 = 12000.0; // single max tool-read physical cap
    pub const MAX_BRAKING_READS: f64 = 2.0; // braking margin ceiling = 2 * readHardCap (24K)
    pub const MAX_BRAKING_FRACTION: f64 = 0.35; // physical cap so braking margin never exceeds 35% of tiny windows
    pub const BRAKING_P90_MULT: f64 = 2.0; // 2x high-quantile burst step for physical braking
    pub const FOLD_OUTPUT_CAP: f64 = 4500.0; // max single merged summary output tokens
}

fn clamp(v: f64, lo: f64, hi: f64) -> f64 {
    v.max(lo).min(hi)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ObsKind {
    Delete,
    Append,
    Fold,
    Native,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pool {
    Done,
    Active,
    Fold,
}

#[derive(Clone, Copy, Debug)]
pub struct CompactionObservation {
    pub kind: ObsKind,
    pub pool: Option<Pool>,
    pub removed_tokens: f64,
    pub summary_tokens: f64,
    pub removed_summary_tokens: Option<f64>,
    pub removed_summary_count: f64,
    pub compaction_output_tokens: Option<f64>,
}

#[derive(Clone, Copy, Debug)]
pub struct StepStats {
    pub g_mean: f64,
    pub g_p90: f64,
    pub g_max: f64,
}

/// Self-contained online estimator bank with strict [min, max] bounds and
/// Winsorization. Zero knowledge of policy rules or deletion guards.
pub struct SessionEstimators {
    tau: f64,
    base_tau: f64,
    deltas: Vec<f64>,
    offload_alpha: f64,
    offload_beta: f64,
    ewma_compact_out: f64,
    ewma_summary_ratio: f64,
    ewma_fold_ratio: f64,
    prev_latest: Option<f64>,
    stage_calls: f64,
    done_compactions: f64,
    archive_misses: f64,
    paper: bool,
    experimental: bool,
    missed_this_turn: bool,
    mixed_ratio: f64,
    carry_steps: f64,
    interval_steps: f64,
    offload_discounts: f64,
}

impl SessionEstimators {
    pub fn new(preset: Preset) -> Self {
        Self {
            tau: priors::INIT_REUSE_TAU,
            base_tau: priors::INIT_REUSE_TAU,
            deltas: priors::INIT_STEP_DELTAS.to_vec(),
            offload_alpha: priors::INIT_OFFLOAD_ALPHA,
            offload_beta: priors::INIT_OFFLOAD_BETA,
            ewma_compact_out: priors::INIT_COMPACT_OUT,
            ewma_summary_ratio: priors::INIT_SUMMARY_RATIO,
            ewma_fold_ratio: priors::INIT_FOLD_RATIO,
            prev_latest: None,
            stage_calls: 0.0,
            done_compactions: 0.0,
            archive_misses: 0.0,
            paper: preset == Preset::PaperV1,
            experimental: preset == Preset::Experimental,
            missed_this_turn: false,
            mixed_ratio: priors::INIT_FOLD_RATIO,
            carry_steps: 10.0,
            interval_steps: 0.0,
            offload_discounts: 0.0,
        }
    }

    pub fn get_carry_steps(&self) -> f64 {
        let value = if self.experimental {
            self.carry_steps
        } else {
            self.tau
        };
        value.round()
    }

    // Each offload contributes one trial. A late success changes its outcome in place.
    pub fn register_offload(&mut self) -> Option<f64> {
        if !self.experimental {
            return None;
        }
        self.observe_offload(false);
        Some(self.offload_discounts)
    }

    pub fn register_reread(&mut self, registered_at: Option<f64>) {
        if !self.experimental {
            return;
        }
        // Transfer only the original trial's remaining weight after intervening discounts.
        let cap = priors::OFFLOAD_MAX_EFFECTIVE_N;
        let Some(registered_at) = registered_at else {
            return;
        };
        if !registered_at.is_finite() || registered_at > self.offload_discounts {
            return;
        }
        let weight = self
            .offload_beta
            .min(((cap - 1.0) / cap).powf(self.offload_discounts - registered_at));
        self.offload_beta -= weight;
        self.offload_alpha += weight;
    }

    pub fn get_tau(&self) -> f64 {
        self.tau
    }
    pub fn get_done_payback_tau(&self) -> f64 {
        self.base_tau
    }
    pub fn get_compact_out(&self) -> f64 {
        self.ewma_compact_out
    }
    pub fn get_summary_ratio(&self) -> f64 {
        self.ewma_summary_ratio
    }
    pub fn get_fold_ratio(&self) -> f64 {
        self.ewma_fold_ratio
    }
    pub fn get_done_miss_rate(&self) -> f64 {
        if self.experimental {
            (self.archive_misses / self.done_compactions.max(1.0)).min(3.0)
        } else if self.archive_misses == 0.0 {
            0.0
        } else {
            (self.archive_misses / self.done_compactions.clamp(1.0, 4.0)).min(3.0)
        }
    }

    pub fn get_offload_prior(&self) -> f64 {
        let total = self.offload_alpha + self.offload_beta;
        let raw = self.offload_alpha / total;
        let uncertainty_floor = 1.0 / (total.min(priors::OFFLOAD_MAX_EFFECTIVE_N) + 2.0);
        clamp(
            raw.max(uncertainty_floor),
            uncertainty_floor,
            priors::OFFLOAD_Q_MAX,
        )
    }

    pub fn on_user_turn(&mut self) {
        // Age latest feedback once per evaluated user turn, never per tool step or idle turn.
        let quiet_work = !self.paper
            && !self.experimental
            && self.stage_calls > 0.0
            && !self.missed_this_turn
            && self.archive_misses > 0.0;
        if quiet_work || (self.experimental && !self.missed_this_turn) {
            self.tau = self.base_tau + (self.tau - self.base_tau) * priors::ARCHIVE_FEEDBACK_DECAY;
        }
        if quiet_work {
            self.archive_misses *= priors::ARCHIVE_FEEDBACK_DECAY;
        }
        if self.experimental {
            self.decay_feedback();
        }
        self.stage_calls = 0.0;
        self.missed_this_turn = false;
    }

    // Half-life of about seven turns or completed-work compactions.
    fn decay_feedback(&mut self) {
        self.archive_misses *= priors::ARCHIVE_FEEDBACK_DECAY;
        self.done_compactions *= priors::ARCHIVE_FEEDBACK_DECAY;
    }

    pub fn reset_step_baseline(&mut self) {
        self.prev_latest = None;
    }

    pub fn on_surface_delta(&mut self, delta_tokens: f64) {
        if let Some(prev) = &mut self.prev_latest {
            *prev = (*prev + delta_tokens).max(0.0);
        }
    }

    pub fn observe_step(&mut self, latest_tokens: f64, read_hard_cap: f64) {
        self.interval_steps += 1.0;
        self.stage_calls += 1.0;
        if let Some(prev) = self.prev_latest {
            let delta = latest_tokens - prev;
            if delta > 0.0 {
                // Winsorize single-step outlier at readHardCap
                self.deltas.push(delta.min(read_hard_cap));
                if self.deltas.len() > priors::DELTA_WINDOW_LEN {
                    self.deltas.remove(0);
                }
            }
        }
        self.prev_latest = Some(latest_tokens);
    }

    /// Online adaptation of reuse horizon tau with Winsorization, rate
    /// damping, and [TAU_MIN, TAU_MAX] clamp. Returns false when this turn's
    /// miss was already counted (experimental dedupe).
    pub fn observe_reuse(&mut self, distance_steps: f64, is_archive_miss: bool) -> bool {
        if is_archive_miss {
            if self.experimental && self.missed_this_turn {
                return false;
            }
            self.missed_this_turn = true;
            self.archive_misses += 1.0;
        }
        if distance_steps <= 0.0 {
            return true;
        }
        let stage_bounded = if !is_archive_miss && self.stage_calls > 0.0 {
            distance_steps.min(self.stage_calls)
        } else {
            distance_steps
        };
        // Winsorize single-sample outlier before mapping to tau
        let winsorized = stage_bounded.min(priors::TAU_MAX);
        let mapped = winsorized / std::f64::consts::LN_2;
        let target = if is_archive_miss {
            self.tau * priors::ARCHIVE_MISS_BOOST
        } else {
            mapped
        };
        let raw_next = priors::EWMA_TAU_ALPHA * target + (1.0 - priors::EWMA_TAU_ALPHA) * self.tau;
        let damped_delta = clamp(
            raw_next - self.tau,
            -priors::TAU_MAX_STEP_DELTA,
            priors::TAU_MAX_STEP_DELTA,
        );
        self.tau = clamp(self.tau + damped_delta, priors::TAU_MIN, priors::TAU_MAX);
        if !is_archive_miss {
            let raw_base =
                priors::EWMA_TAU_ALPHA * mapped + (1.0 - priors::EWMA_TAU_ALPHA) * self.base_tau;
            let base_delta = clamp(
                raw_base - self.base_tau,
                -priors::TAU_MAX_STEP_DELTA,
                priors::TAU_MAX_STEP_DELTA,
            );
            self.base_tau = clamp(self.base_tau + base_delta, priors::TAU_MIN, priors::TAU_MAX);
        }
        true
    }

    /// Beta-Binomial update with strict effective sample cap <= 20.
    pub fn observe_offload(&mut self, reread: bool) {
        let total = self.offload_alpha + self.offload_beta;
        if total + 1.0 > priors::OFFLOAD_MAX_EFFECTIVE_N {
            let scale = (priors::OFFLOAD_MAX_EFFECTIVE_N - 1.0) / total;
            if self.experimental {
                self.offload_discounts += 1.0;
            }
            self.offload_alpha *= scale;
            self.offload_beta *= scale;
        }
        if reread {
            self.offload_alpha += 1.0;
        } else {
            self.offload_beta += 1.0;
        }
    }

    /// Updates compaction output & ratios; ignores pure-delete (summaryTokens=0)
    /// so ratios never collapse to 0.
    pub fn observe_compaction(&mut self, obs: &CompactionObservation) {
        if self.experimental && self.interval_steps > 0.0 {
            self.carry_steps = 0.7 * self.carry_steps + 0.3 * self.interval_steps.min(128.0);
            self.interval_steps = 0.0;
        }
        let pool_done = matches!(obs.pool, Some(Pool::Done));
        let append_no_pool = obs.kind == ObsKind::Append && obs.pool.is_none();
        if (obs.removed_tokens != 0.0 || obs.summary_tokens != 0.0) && (pool_done || append_no_pool)
        {
            if self.experimental {
                self.decay_feedback();
            }
            self.done_compactions += 1.0;
        }
        let out_tok = obs.compaction_output_tokens.unwrap_or(obs.summary_tokens);
        if obs.kind != ObsKind::Delete
            && out_tok > 0.0
            && !(obs.kind == ObsKind::Fold && !self.paper)
        {
            let clamped_out = clamp(out_tok, priors::COMPACT_OUT_MIN, priors::COMPACT_OUT_MAX);
            self.ewma_compact_out = clamp(
                priors::EWMA_RATIO_ALPHA * clamped_out
                    + (1.0 - priors::EWMA_RATIO_ALPHA) * self.ewma_compact_out,
                priors::COMPACT_OUT_MIN,
                priors::COMPACT_OUT_MAX,
            );
        }
        if obs.kind != ObsKind::Delete && obs.removed_tokens > 0.0 && obs.summary_tokens > 0.0 {
            let ratio = obs.summary_tokens / obs.removed_tokens;
            if obs.kind == ObsKind::Fold {
                // Attribute only output beyond the raw-work prediction to a piggyback fold.
                let mixed = matches!(obs.pool, Some(Pool::Active) | Some(Pool::Done));
                let summaries = obs.removed_summary_tokens.unwrap_or(if mixed {
                    obs.removed_tokens / 2.0
                } else {
                    obs.removed_tokens
                });
                if !self.paper && summaries > 0.0 && summaries < obs.removed_tokens {
                    let incremental = obs.summary_tokens
                        - self.expected_summary_out(obs.removed_tokens - summaries);
                    let alpha = priors::EWMA_RATIO_ALPHA;
                    self.mixed_ratio +=
                        alpha * (clamp(incremental / summaries, 0.0, 2.0) - self.mixed_ratio);
                    return;
                }
                let upper = if !self.paper {
                    2.0
                } else {
                    priors::FOLD_RATIO_MAX
                };
                let clamped = clamp(ratio, priors::FOLD_RATIO_MIN, upper);
                self.ewma_fold_ratio = clamp(
                    priors::EWMA_RATIO_ALPHA * clamped
                        + (1.0 - priors::EWMA_RATIO_ALPHA) * self.ewma_fold_ratio,
                    priors::FOLD_RATIO_MIN,
                    upper,
                );
            } else {
                let clamped = clamp(ratio, priors::SUMMARY_RATIO_MIN, priors::SUMMARY_RATIO_MAX);
                self.ewma_summary_ratio = clamp(
                    priors::EWMA_RATIO_ALPHA * clamped
                        + (1.0 - priors::EWMA_RATIO_ALPHA) * self.ewma_summary_ratio,
                    priors::SUMMARY_RATIO_MIN,
                    priors::SUMMARY_RATIO_MAX,
                );
            }
        }
    }

    pub fn get_step_stats(&self) -> StepStats {
        let mut sorted = self.deltas.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let n = sorted.len();
        StepStats {
            g_mean: sorted.iter().sum::<f64>() / n as f64,
            g_p90: sorted[((0.9 * n as f64).floor() as usize).min(n - 1)],
            g_max: sorted[n - 1],
        }
    }

    /// Strictly bounded braking margin: [min(readHardCap, 0.35*W), min(2*readHardCap, 0.35*W)].
    pub fn get_braking_margin(&self, usable_window: f64, read_hard_cap: f64) -> f64 {
        let stats = self.get_step_stats();
        let win_cap = (priors::MAX_BRAKING_FRACTION * usable_window).round();
        let upper_cap = win_cap.min(priors::MAX_BRAKING_READS * read_hard_cap);
        let lower_floor = upper_cap.min(read_hard_cap);
        let raw = stats
            .g_max
            .max((priors::BRAKING_P90_MULT * stats.g_p90).round())
            + priors::USER_TURN_PADDING;
        clamp(raw, lower_floor, upper_cap)
    }

    pub fn expected_summary_out(&self, removed_tokens: f64) -> f64 {
        priors::COMPACT_OUT_MAX.min((removed_tokens * self.ewma_summary_ratio).round())
    }

    pub fn expected_fold_out(&self, summary_tokens: f64, mixed: bool) -> f64 {
        let ratio = if mixed && !self.paper {
            self.mixed_ratio
        } else {
            self.ewma_fold_ratio
        };
        priors::FOLD_OUTPUT_CAP.min((summary_tokens * ratio).round())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_start_priors() {
        let est = SessionEstimators::new(Preset::Latest);
        assert_eq!(est.get_tau(), 10.0);
        assert_eq!(est.get_offload_prior(), 0.1); // 1/(1+9), floor 1/12 < 0.1
        assert_eq!(est.get_compact_out(), 1000.0);
        assert_eq!(est.get_summary_ratio(), 0.08);
    }

    #[test]
    fn reuse_observation_damps_and_clamps() {
        let mut est = SessionEstimators::new(Preset::Latest);
        // A huge reuse distance maps to tau via ln2 but the step delta clamps at 8.
        assert!(est.observe_reuse(1000.0, false));
        assert!(est.get_tau() <= 18.0 && est.get_tau() > 10.0);
        // Archive miss boosts tau.
        let before = est.get_tau();
        assert!(est.observe_reuse(0.0, true));
        assert!(est.get_tau() >= before);
    }

    #[test]
    fn experimental_miss_dedupes_per_turn() {
        let mut est = SessionEstimators::new(Preset::Experimental);
        assert!(est.observe_reuse(5.0, true));
        assert!(!est.observe_reuse(5.0, true));
        est.on_user_turn();
        assert!(est.observe_reuse(5.0, true));
    }

    #[test]
    fn offload_beta_binomial_capped() {
        let mut est = SessionEstimators::new(Preset::Latest);
        for _ in 0..50 {
            est.observe_offload(false);
        }
        let prior = est.get_offload_prior();
        assert!(prior <= priors::OFFLOAD_Q_MAX);
        assert!(prior >= 0.0);
    }

    #[test]
    fn step_stats_winsorize() {
        let mut est = SessionEstimators::new(Preset::Latest);
        est.observe_step(0.0, 12000.0);
        est.observe_step(50000.0, 12000.0); // delta winsorized to 12000
        let stats = est.get_step_stats();
        assert_eq!(
            stats.g_mean,
            (480.0 + 915.0 + 1584.0 + 2024.0 + 12000.0) / 5.0
        );
        assert_eq!(stats.g_max, 12000.0);
        assert!(stats.g_p90 <= stats.g_max && stats.g_p90 >= 2024.0);
    }

    #[test]
    fn carry_steps_round_like_js() {
        let mut est = SessionEstimators::new(Preset::Latest);
        est.tau = 10.75;
        assert_eq!(est.get_carry_steps(), 11.0);
    }

    #[test]
    fn summary_ratio_ignores_pure_delete() {
        let mut est = SessionEstimators::new(Preset::Latest);
        est.observe_compaction(&CompactionObservation {
            kind: ObsKind::Delete,
            pool: Some(Pool::Done),
            removed_tokens: 10000.0,
            summary_tokens: 0.0,
            removed_summary_tokens: None,
            removed_summary_count: 0.0,
            compaction_output_tokens: None,
        });
        assert_eq!(est.get_summary_ratio(), 0.08);
    }
}
