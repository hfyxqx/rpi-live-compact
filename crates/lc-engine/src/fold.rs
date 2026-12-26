// Derived from Penro Loop by Xiangjin Xie. Apache-2.0, see NOTICE and LICENSE-PENRO.
//! Fold grants and plans (port of penro-fold.js). Pi owns the log; only return
//! native drafts at a completed boundary.

use std::collections::HashMap;

use crate::directory::{checkpoint_id, directory};
use crate::estimators::{CompactionObservation, ObsKind, Pool};
use crate::plan::{estimate_tokens, safe_slice_start, text_of};
use crate::policy::{deletion_boundary_error, Decision, Mode, Tier};
use crate::presets::Preset;
use crate::shadow::{sha256_hex, ShadowStore};
use crate::Item;

fn minimum_saving(tokens: f64) -> f64 {
    256.0f64.max((tokens * 0.01).ceil())
}

fn cue(text: &str) -> String {
    safe_slice_start(
        &text
            .replace(['<', '>'], "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        64,
    )
}

fn canonicalize(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let mut out = serde_json::Map::new();
            for (key, item) in entries {
                out.insert(key.clone(), canonicalize(item));
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonicalize).collect())
        }
        other => other.clone(),
    }
}

pub fn group_fingerprint(group: &Group) -> String {
    sha256_hex(
        serde_json::to_string(&canonicalize(&serde_json::json!([
            group.ids,
            group.messages
        ])))
        .unwrap()
        .as_bytes(),
    )
}

fn calls(message: &serde_json::Value) -> Vec<serde_json::Value> {
    if message.get("role").and_then(|v| v.as_str()) != Some("assistant") {
        return Vec::new();
    }
    let Some(content) = message.get("content").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    content
        .iter()
        .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("toolCall"))
        .cloned()
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GroupKind {
    User,
    Summary,
    Work,
}

impl GroupKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            GroupKind::User => "user",
            GroupKind::Summary => "summary",
            GroupKind::Work => "work",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Group {
    pub id: String,
    pub kind: GroupKind,
    pub ids: Vec<String>,
    pub messages: Vec<serde_json::Value>,
    pub complete: bool,
    pub tokens: f64,
}

pub fn groups_of(items: &[Item]) -> Vec<Group> {
    let mut groups = Vec::new();
    let mut i = 0;
    while i < items.len() {
        let message = &items[i].message;
        let source_id = items[i].source_id.clone();
        let mut ids = vec![source_id.clone()];
        let mut messages = vec![message.clone()];
        let call_list = calls(message);
        let mut pending: HashMap<String, String> = call_list
            .iter()
            .filter_map(|c| {
                c.get("id").and_then(|v| v.as_str()).map(|id| {
                    (
                        id.to_string(),
                        c.get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    )
                })
            })
            .collect();
        let is_assistant = message.get("role").and_then(|v| v.as_str()) == Some("assistant");
        let has_content_array = message.get("content").and_then(|v| v.as_array()).is_some();
        let stop_ok = !matches!(
            message.get("stopReason").and_then(|v| v.as_str()),
            Some("aborted") | Some("error") | Some("length")
        );
        let mut complete =
            is_assistant && has_content_array && pending.len() == call_list.len() && stop_ok;
        if is_assistant {
            while i + 1 < items.len()
                && items[i + 1].message.get("role").and_then(|v| v.as_str()) == Some("toolResult")
            {
                i += 1;
                let result = &items[i].message;
                let tool_call_id = result
                    .get("toolCallId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let tool_name = result
                    .get("toolName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if tool_call_id.is_empty()
                    || pending.get(tool_call_id).map(|s| s.as_str()) != Some(tool_name)
                    || pending.remove(tool_call_id).is_none()
                {
                    complete = false;
                }
                ids.push(items[i].source_id.clone());
                messages.push(result.clone());
            }
        }
        complete &= pending.is_empty()
            && ids.iter().all(|id| !id.is_empty())
            && messages.iter().all(|m| {
                m.get("content")
                    .and_then(|v| v.as_array())
                    .map(|blocks| {
                        !blocks
                            .iter()
                            .any(|b| b.get("type").and_then(|v| v.as_str()) == Some("image"))
                    })
                    .unwrap_or(false)
            });
        let kind = if message.get("role").and_then(|v| v.as_str()) == Some("user") {
            GroupKind::User
        } else if checkpoint_id(message).is_some() {
            GroupKind::Summary
        } else {
            GroupKind::Work
        };
        let tokens: f64 = messages
            .iter()
            .map(|m| {
                let text = match m.get("content") {
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(serde_json::Value::Array(blocks)) => {
                        let parts: Vec<String> = blocks
                            .iter()
                            .map(|b| {
                                if b.get("type").and_then(|v| v.as_str()) == Some("text") {
                                    b.get("text")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string()
                                } else {
                                    b.to_string()
                                }
                            })
                            .collect();
                        parts.join("\n")
                    }
                    _ => String::new(),
                };
                estimate_tokens(&text)
            })
            .sum();
        let id = format!(
            "{}{source_id}",
            if kind == GroupKind::Summary { "x" } else { "r" }
        );
        groups.push(Group {
            id,
            kind,
            ids,
            messages,
            complete,
            tokens,
        });
        i += 1;
    }
    groups
}

pub fn active_user(groups: &[Group]) -> Option<String> {
    groups
        .iter()
        .rev()
        .find(|g| g.kind == GroupKind::User)
        .map(|g| g.id.clone())
}

/// The fold tool call must be the last group, alone in its exchange.
pub fn solo_call<'a>(
    groups: &'a [Group],
    call_id: &str,
    completed: bool,
) -> Result<&'a Group, String> {
    let group = groups.last().ok_or("Fold must be called alone")?;
    let outer = calls(&group.messages[0]);
    let group_len_ok = group.messages.len() == if completed { 2 } else { 1 };
    let sole_ok = outer.len() == 1
        && outer[0].get("id").and_then(|v| v.as_str()) == Some(call_id)
        && outer[0].get("name").and_then(|v| v.as_str()) == Some("live_compact_context");
    let completed_ok = !completed
        || (group.complete
            && group.messages[1].get("isError").and_then(|v| v.as_bool()) != Some(true));
    let earlier_ok = groups[..groups.len() - 1].iter().all(|g| {
        let g_calls = calls(&g.messages[0]);
        !(!g.complete && !g_calls.is_empty() && g.messages.len() <= g_calls.len())
    });
    if !(sole_ok && group_len_ok && completed_ok && earlier_ok) {
        return Err("Fold must be called alone".into());
    }
    Ok(group)
}

#[derive(Clone)]
pub struct Grant {
    pub user: String,
    pub spans: HashMap<String, String>,
    pub revision_only: bool,
    pub preset: Preset,
    pub notice: String,
    pub retry: bool,
    pub decision_mode: Mode,
    pub fold_only_authorized: bool,
    pub authorized_ids: Vec<String>,
    pub authorized_work_ids: Vec<String>,
    pub authorized_summary_ids: Vec<String>,
    pub retry_step: Option<String>,
    /// sha256 of the visible prefix this grant was issued for; the plugin
    /// layer compares it before committing a fold.
    pub prefix_key: String,
}

pub fn make_grant(
    groups: &[Group],
    decision: &Decision,
    tier: &Tier,
    preset: Preset,
    prior: Option<&Grant>,
) -> Option<Grant> {
    let allowed: std::collections::HashSet<&String> = decision.authorized_ids.iter().collect();
    let user = active_user(groups)?;
    // Small adjacent groups may pay for one checkpoint together. Keep every
    // individual ID visible, and do not bridge protected or unlisted entries.
    let mut shown: Vec<&Group> = Vec::new();
    let mut run: Vec<&Group> = Vec::new();
    let mut tokens = 0.0;
    for g in groups {
        if shown.len() == 8 {
            break;
        }
        let stale = prior
            .map(|p| p.spans.get(&g.id) != Some(&group_fingerprint(g)))
            .unwrap_or(false);
        if !g.complete || !allowed.contains(&g.id) || stale {
            run.clear();
            tokens = 0.0;
            continue;
        }
        if !run.is_empty() && g.kind != run[0].kind {
            run.clear();
            tokens = 0.0;
        }
        run.push(g);
        tokens += g.tokens;
        if run.len() + shown.len() > 8 {
            if let Some(first) = run.first() {
                tokens -= first.tokens;
            }
            run.remove(0);
        }
        if g.kind == GroupKind::Summary || tokens >= minimum_saving(tokens) + 90.0 {
            shown.append(&mut run);
            tokens = 0.0;
        }
    }
    let render = |shown: &[&Group]| -> String {
        let fidelity = if tier.fidelity_contract {
            crate::presets::FIDELITY_CONTRACT.to_string()
        } else {
            "Keep constraints, decisions, evidence, failures and next actions.".to_string()
        };
        let mut lines = vec![
            "<live_compact_notice>".to_string(),
            if decision.revision_only && decision.authorized_ids.len() == decision.authorized_summary_ids.len() {
                "Only revise a summary if a factual correction is needed.".to_string()
            } else if decision.urgent {
                "Low headroom. Fold completed work now.".to_string()
            } else {
                "Fold obsolete work if useful. Skip if finishing soon.".to_string()
            },
            "Call live_compact_context alone with action=fold, changes=[{start_id,end_id?,text}].".to_string(),
            "Use listed IDs in order. Each range must be adjacent, of one type and within one user turn.".to_string(),
            "Use text:null to delete. To merge disjoint summaries, delete earlier ones and write merged state on the last.".to_string(),
        ];
        if preset == Preset::Experimental {
            lines.push("For one summary use correction:true to append a fact, or override:true to rewrite without shrinking.".to_string());
        }
        lines.push(fidelity);
        if decision.revision_only {
            lines.push("Listed summaries allow only correction or override.".to_string());
        }
        for g in shown {
            let group_calls = calls(&g.messages[0]);
            let name = group_calls
                .first()
                .and_then(|c| c.get("name").and_then(|v| v.as_str()))
                .unwrap_or("");
            let label = if name.is_empty() {
                cue(&text_of(
                    g.messages[0]
                        .get("content")
                        .unwrap_or(&serde_json::Value::Null),
                ))
            } else {
                cue(name)
            };
            lines.push(format!(
                "{} ({} tokens, {}) {label}",
                g.id,
                g.tokens,
                g.kind.as_str()
            ));
        }
        lines.push("</live_compact_notice>".to_string());
        lines.join("\n")
    };
    while !shown.is_empty() && estimate_tokens(&render(&shown)) > 800.0 {
        shown.pop();
    }
    if shown.is_empty() {
        return None;
    }
    let spans: HashMap<String, String> = shown
        .iter()
        .map(|g| (g.id.clone(), group_fingerprint(g)))
        .collect();
    let authorized_ids: Vec<String> = decision
        .authorized_ids
        .iter()
        .filter(|id| spans.contains_key(*id))
        .cloned()
        .collect();
    let authorized_work_ids: Vec<String> = decision
        .authorized_work_ids
        .iter()
        .filter(|id| spans.contains_key(*id))
        .cloned()
        .collect();
    let authorized_summary_ids: Vec<String> = decision
        .authorized_summary_ids
        .iter()
        .filter(|id| spans.contains_key(*id))
        .cloned()
        .collect();
    Some(Grant {
        user,
        spans,
        revision_only: decision.revision_only,
        preset,
        notice: render(&shown),
        retry: prior.is_some(),
        decision_mode: decision.mode,
        fold_only_authorized: decision.fold_only_authorized,
        authorized_ids,
        authorized_work_ids,
        authorized_summary_ids,
        retry_step: None,
        prefix_key: String::new(),
    })
}

/// groupsOf prefixes Pi entry IDs (eight hex digits or a UUID) with r or x.
/// Also accept the six-digit notice form used by DSH.
fn range_endpoint_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"^[rx](?:\d{6}|[a-f0-9]{8}(?:(?:-[a-f0-9]{4}){3}-[a-f0-9]{12})?)$")
            .unwrap()
    })
}

fn normalize_range(change: &mut serde_json::Value) -> Result<(), String> {
    let start_id = change
        .get("start_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !start_id.contains("..") {
        return Ok(());
    }
    if change.get("end_id").is_some() {
        return Err("Use a single start_id when end_id is provided. For A..B use {start_id: \"A\", end_id: \"B\"}.".into());
    }
    let ids: Vec<&str> = start_id.split("..").collect();
    if ids.len() != 2 || !ids.iter().all(|id| range_endpoint_re().is_match(id)) {
        return Err("Invalid start_id range. Use two listed IDs as start_id and end_id, or omit end_id for one group.".into());
    }
    let obj = change.as_object_mut().unwrap();
    obj.insert("start_id".into(), serde_json::json!(ids[0]));
    obj.insert("end_id".into(), serde_json::json!(ids[1]));
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub target: String,
    pub ids: Vec<String>,
    pub summary: Option<String>,
    pub correction: bool,
    pub override_: bool,
    pub observation: CompactionObservation,
    pub checksum: Option<String>,
    pub messages: Vec<serde_json::Value>,
}

pub fn plan_fold(
    groups: &[Group],
    grant: &Grant,
    changes: &[serde_json::Value],
) -> Result<Vec<Plan>, String> {
    if changes.is_empty() || changes.len() > 8 {
        return Err("Expected 1–8 changes".into());
    }
    let mut changes = changes.to_vec();
    for change in &mut changes {
        normalize_range(change)?;
    }
    if active_user(groups).as_deref() != Some(grant.user.as_str()) {
        return Err("No current fold notice".into());
    }
    let mut work: Vec<String> = Vec::new();
    let mut summaries: Vec<String> = Vec::new();
    let mut previous = -1i64;
    let experimental = grant.preset == Preset::Experimental;
    let mut plans = Vec::new();
    let archive_marker = regex::Regex::new(r"(?i)</?penro_directory>|\[shadow:fold:").unwrap();
    for change in changes.iter() {
        let allowed_keys = ["start_id", "end_id", "text", "correction", "override"];
        if let Some(obj) = change.as_object() {
            if obj.keys().any(|k| !allowed_keys.contains(&k.as_str())) {
                return Err("Invalid change".into());
            }
        }
        for flag in ["correction", "override"] {
            if let Some(v) = change.get(flag) {
                if !experimental || !v.is_boolean() {
                    return Err(
                        "Expected boolean correction or override in experimental only".into(),
                    );
                }
            }
        }
        let start_id = change
            .get("start_id")
            .and_then(|v| v.as_str())
            .ok_or("Invalid change")?;
        let end_id = change
            .get("end_id")
            .and_then(|v| v.as_str())
            .unwrap_or(start_id);
        let summary_text: Option<String> = match change.get("text") {
            Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(t))
                if !t.trim().is_empty()
                    && crate::plan::utf16_len(t) <= 32000
                    && !archive_marker.is_match(t) =>
            {
                Some(t.clone())
            }
            _ => {
                return Err("Invalid fold summary. Use nonempty text up to 32000 characters without archive markers, or null to delete.".into());
            }
        };
        let has_text = summary_text.is_some();
        let correction = change
            .get("correction")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let override_ = change
            .get("override")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let start = groups
            .iter()
            .position(|g| g.id == start_id)
            .ok_or("Unknown start_id. Copy the first ID of your range from the current notice.")?;
        let end = groups.iter().position(|g| g.id == end_id).ok_or("Unknown end_id. Copy the last ID of your range from the current notice or omit it for one group.")?;
        if (start as i64) <= previous {
            return Err("Fold ranges must be in notice order and cannot overlap.".into());
        }
        if end < start {
            return Err("Reversed fold range. end_id must follow start_id in notice order.".into());
        }
        if end >= groups.len() - 1 {
            return Err("Protected fold range. The current tool call cannot be folded.".into());
        }
        previous = end as i64;
        let span = &groups[start..=end];
        for g in span {
            if !g.complete
                || g.kind != span[0].kind
                || grant.spans.get(&g.id) != Some(&group_fingerprint(g))
            {
                return Err("Protected or stale range".into());
            }
        }
        // An intervening unselected summary is not part of either deletion boundary.
        let span_ids: Vec<String> = span.iter().map(|g| g.id.clone()).collect();
        let decision = reconstruct_decision(grant, &span_ids);
        if let Some(error) = deletion_boundary_error(&decision, &span_ids) {
            return Err(error);
        }
        let fold = span[0].kind == GroupKind::Summary;
        if fold {
            summaries.extend(span_ids.iter().cloned());
        } else {
            work.extend(span_ids.iter().cloned());
        }
        if grant.revision_only && fold && !correction && !override_ {
            return Err("Revision only".into());
        }
        if (correction || override_)
            && (!fold || span.len() != 1 || !has_text || (correction && override_))
        {
            return Err("Choose one correction mode for one summary".into());
        }
        if correction && changes.len() != 1 {
            return Err("Append one correction at a time".into());
        }
        let removed_tokens: f64 = span.iter().map(|g| g.tokens).sum();
        let last_user = groups
            .iter()
            .rposition(|g| g.kind == GroupKind::User)
            .unwrap_or(0);
        let pool = if fold {
            Pool::Fold
        } else if (start as i64) > last_user as i64 {
            Pool::Active
        } else {
            Pool::Done
        };
        plans.push(Plan {
            target: format!("fold:{}", uuid::Uuid::new_v4()),
            messages: span.iter().flat_map(|g| g.messages.clone()).collect(),
            ids: span.iter().flat_map(|g| g.ids.clone()).collect(),
            summary: summary_text,
            correction,
            override_,
            observation: CompactionObservation {
                kind: if !has_text {
                    ObsKind::Delete
                } else if fold {
                    ObsKind::Fold
                } else {
                    ObsKind::Append
                },
                pool: Some(pool),
                removed_tokens,
                summary_tokens: 0.0,
                removed_summary_count: if fold { span.len() as f64 } else { 0.0 },
                removed_summary_tokens: if fold { Some(removed_tokens) } else { None },
                compaction_output_tokens: None,
            },
            checksum: None,
        });
    }
    let deleted_info: Vec<(String, f64, Option<Pool>)> = plans
        .iter()
        .filter(|p| p.summary.is_none())
        .map(|p| {
            (
                p.target.clone(),
                p.observation.removed_tokens,
                p.observation.pool,
            )
        })
        .collect();
    let primary_idx = plans.iter().position(|p| p.summary.is_some());
    let primary_pool = primary_idx.and_then(|i| plans[i].observation.pool);
    let merge = primary_pool.is_some()
        && deleted_info
            .iter()
            .any(|(_, _, pool)| *pool == primary_pool);
    let ordered: Vec<String> = if !merge {
        let mut v = work.clone();
        v.extend(summaries.iter().cloned());
        v
    } else if plans[primary_idx.unwrap()].observation.pool == Some(Pool::Fold) {
        work.clone()
    } else {
        summaries.clone()
    };
    if !ordered.is_empty() {
        let decision = reconstruct_decision(grant, &[]);
        if let Some(error) = deletion_boundary_error(&decision, &ordered) {
            return Err(error);
        }
    }
    for (index, plan) in plans.iter_mut().enumerate() {
        if plan.summary.is_none() {
            continue;
        }
        let is_primary = Some(index) == primary_idx;
        let links: Vec<String> = if is_primary {
            deleted_info
                .iter()
                .map(|(t, _, _)| format!("- Merged stage → {t}:catalog"))
                .collect()
        } else {
            Vec::new()
        };
        let prefix = if plan.correction {
            format!(
                "Factual correction to {}: ",
                changes[0]
                    .get("start_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
            )
        } else {
            String::new()
        };
        let pages = directory(&plan.messages, &plan.target, true);
        let closing = "</penro_directory>";
        let replacement = if links.is_empty() {
            closing.to_string()
        } else {
            format!("{}\n{closing}", links.join("\n"))
        };
        let index_text = if let Some(at) = pages.text.find(closing) {
            format!(
                "{}{}{}",
                &pages.text[..at],
                replacement,
                &pages.text[at + closing.len()..]
            )
        } else {
            format!("{}{}", pages.text, replacement)
        };
        let summary = format!(
            "{}{}\n[shadow:{}]\n{}",
            prefix,
            plan.summary.clone().unwrap().trim(),
            plan.target,
            index_text
        );
        plan.observation.summary_tokens = estimate_tokens(&summary);
        plan.summary = Some(summary);
        let transferred = if is_primary {
            deleted_info.iter().map(|(_, t, _)| *t).sum()
        } else {
            0.0
        };
        let minimum = if plan.observation.kind == ObsKind::Fold {
            1.0
        } else {
            minimum_saving(plan.observation.removed_tokens)
        };
        if !plan.override_
            && !plan.correction
            && plan.observation.removed_tokens + transferred - plan.observation.summary_tokens
                < minimum
        {
            return Err("Insufficient net saving".into());
        }
    }
    Ok(plans)
}

/// Rebuild a boundary-check Decision from the grant's stored slices. The grant
/// only keeps the authorized subsets, which is exactly what the boundary check
/// consumes.
fn reconstruct_decision(grant: &Grant, _requested: &[String]) -> Decision {
    Decision {
        should_notify: true,
        mode: grant.decision_mode,
        urgent: false,
        piggyback_fold: false,
        emergency_tail_relaxed: false,
        tau_steps: 0.0,
        braking_margin: 0.0,
        protected_count: 0,
        protected_tokens: 0.0,
        active_older_tokens: 0.0,
        inventory: crate::policy::inventory_context(&[]),
        removable_tokens: 0.0,
        candidate_ids: vec![],
        authorized_ids: grant.authorized_ids.clone(),
        authorized_work_ids: grant.authorized_work_ids.clone(),
        authorized_summary_ids: grant.authorized_summary_ids.clone(),
        fold_only_authorized: grant.fold_only_authorized,
        allowed_up_to_id: grant.authorized_ids.last().cloned(),
        protected_tail_start_id: None,
        notice: String::new(),
        revision_only: grant.revision_only,
    }
}

pub fn archive_plans(
    plans: &mut [Plan],
    store: &ShadowStore,
    session_id: &str,
) -> Result<(), String> {
    for plan in plans.iter_mut() {
        let text = serde_json::to_string(&plan.messages)
            .map_err(|_| "Unavailable session archive".to_string())?;
        let checksum = sha256_hex(text.as_bytes());
        let result = store.remember_original(
            &crate::plan::Cut {
                target_id: plan.target.clone(),
                tool_call_id: plan.target.clone(),
                tool_name: "live_compact_context".into(),
                tokens: 0.0,
                card_text: String::new(),
                card_tokens: 0.0,
                replacement_content: vec![],
                is_error: false,
                full_output_path: None,
                text: text.clone(),
                call_arguments: None,
                pointer: false,
            },
            &crate::shadow::RememberCut {
                target_id: plan.target.clone(),
                tool_call_id: plan.target.clone(),
                tool_name: "live_compact_context".into(),
                text,
                archive_kind: Some("fold"),
                full_output_path: None,
            },
            session_id,
            None,
            false,
        );
        if result.status != crate::plan::BackupStatusKind::Stored {
            return Err("Shadow backup is full or unavailable".into());
        }
        plan.checksum = Some(checksum);
    }
    Ok(())
}

/// Compare the complete visible prefix, including intervening users, before commit.
pub fn prefix_key(groups: &[Group]) -> String {
    let payload: Vec<serde_json::Value> = groups
        .iter()
        .map(|g| serde_json::json!([g.ids, g.messages]))
        .collect();
    sha256_hex(
        serde_json::to_string(&canonicalize(&serde_json::Value::Array(payload)))
            .unwrap()
            .as_bytes(),
    )
}

/// rpi adaptation: each draft names the entry to rewrite at the turn boundary.
/// index 0 of a plan carries the replacement summary; the rest are hidden.
pub fn fold_drafts(plans: &[Plan]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for plan in plans {
        for (index, target_id) in plan.ids.iter().enumerate() {
            let replacement = if index == 0 {
                plan.summary.as_ref().map(
                    |summary| serde_json::json!({"content": [{"type": "text", "text": summary}]}),
                )
            } else {
                None
            };
            out.push(serde_json::json!({
                "type": "context_edit",
                "targetId": target_id,
                "replacement": replacement,
            }));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user_item(index: usize, id: &str, text: &str) -> Item {
        Item {
            index,
            source_id: id.into(),
            message: json!({"role": "user", "content": text}),
        }
    }
    fn work_round(index: usize, a_id: &str, call_id: &str, r_id: &str, text: &str) -> Vec<Item> {
        vec![
            Item {
                index,
                source_id: a_id.into(),
                message: json!({
                    "role": "assistant", "stopReason": "toolUse",
                    "content": [{"type": "toolCall", "id": call_id, "name": "bash", "arguments": {}}]
                }),
            },
            Item {
                index: index + 1,
                source_id: r_id.into(),
                message: json!({
                    "role": "toolResult", "toolCallId": call_id, "toolName": "bash",
                    "content": [{"type": "text", "text": text}]
                }),
            },
        ]
    }

    #[test]
    fn groups_classify_kinds() {
        let mut items = vec![user_item(0, "u1", "start")];
        items.extend(work_round(1, "a1", "c1", "e1", &"x".repeat(4000)));
        items.push(user_item(3, "u2", "next"));
        let groups = groups_of(&items);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].kind, GroupKind::User);
        assert_eq!(groups[1].kind, GroupKind::Work);
        assert_eq!(groups[1].id, "ra1");
        assert!(groups[1].complete);
        assert_eq!(groups[1].ids.len(), 2);
        assert!(groups[1].tokens > 1000.0);
    }

    #[test]
    fn incomplete_group_when_result_missing() {
        let items = vec![
            user_item(0, "u1", "start"),
            Item {
                index: 1,
                source_id: "a1".into(),
                message: json!({
                    "role": "assistant", "stopReason": "toolUse",
                    "content": [{"type": "toolCall", "id": "c1", "name": "bash", "arguments": {}}]
                }),
            },
        ];
        let groups = groups_of(&items);
        assert!(!groups[1].complete);
    }

    #[test]
    fn solo_call_enforcement() {
        let mut items = vec![user_item(0, "u1", "start")];
        items.extend(work_round(1, "a1", "c1", "e1", "done"));
        items.push(Item { index: 3, source_id: "a2".into(), message: json!({
            "role": "assistant", "stopReason": "toolUse",
            "content": [{"type": "toolCall", "id": "c2", "name": "live_compact_context", "arguments": {}}]
        })});
        let groups = groups_of(&items);
        assert!(solo_call(&groups, "c2", false).is_ok());
        assert!(solo_call(&groups, "wrong", false).is_err());
    }

    #[test]
    fn solo_call_rejects_earlier_dangling_calls() {
        let items = vec![
            user_item(0, "u1", "start"),
            Item {
                index: 1,
                source_id: "a1".into(),
                message: json!({
                    "role": "assistant", "stopReason": "toolUse",
                    "content": [{"type": "toolCall", "id": "dangling", "name": "bash", "arguments": {}}]
                }),
            },
            Item {
                index: 2,
                source_id: "a2".into(),
                message: json!({
                    "role": "assistant", "stopReason": "toolUse",
                    "content": [{"type": "toolCall", "id": "call2", "name": "live_compact_context", "arguments": {}}]
                }),
            },
        ];
        let groups = groups_of(&items);
        assert_eq!(
            solo_call(&groups, "call2", false).unwrap_err(),
            "Fold must be called alone"
        );
    }

    #[test]
    fn plan_fold_requires_text_key() {
        let items = vec![user_item(0, "u1", "start")];
        let groups = groups_of(&items);
        let grant = Grant {
            user: "ru1".into(),
            spans: HashMap::new(),
            revision_only: false,
            preset: Preset::Latest,
            notice: String::new(),
            retry: false,
            decision_mode: Mode::Done,
            fold_only_authorized: false,
            authorized_ids: vec!["ru1".into()],
            authorized_work_ids: vec!["ru1".into()],
            authorized_summary_ids: vec![],
            retry_step: None,
            prefix_key: String::new(),
        };
        let err = plan_fold(&groups, &grant, &[json!({"start_id": "ru1"})]).unwrap_err();
        assert!(err.starts_with("Invalid fold summary."));
        let err =
            plan_fold(&groups, &grant, &[json!({"start_id": "ru1", "text": "ok"})]).unwrap_err();
        assert!(
            err.contains("fold range")
                || err.contains("Protected")
                || err.contains("boundary")
                || err.contains("Unknown")
        );
    }

    #[test]
    fn prefix_key_stable() {
        let items = vec![user_item(0, "u1", "start")];
        let groups = groups_of(&items);
        assert_eq!(prefix_key(&groups), prefix_key(&groups));
        assert_eq!(prefix_key(&groups).len(), 64);
    }

    #[test]
    fn prefix_key_ignores_json_object_key_order() {
        let mut first = serde_json::Map::new();
        first.insert("role".into(), json!("user"));
        first.insert("content".into(), json!([{"type": "text", "text": "hi"}]));
        let mut second = serde_json::Map::new();
        second.insert("content".into(), json!([{"type": "text", "text": "hi"}]));
        second.insert("role".into(), json!("user"));
        let make = |message: serde_json::Value| {
            let items = vec![Item {
                index: 0,
                source_id: "u1".into(),
                message,
            }];
            groups_of(&items).remove(0)
        };
        let a = make(serde_json::Value::Object(first));
        let b = make(serde_json::Value::Object(second));
        assert_eq!(
            prefix_key(std::slice::from_ref(&a)),
            prefix_key(std::slice::from_ref(&b))
        );
        assert_eq!(group_fingerprint(&a), group_fingerprint(&b));
    }

    #[test]
    fn fold_drafts_shape() {
        let plan = Plan {
            target: "fold:abc".into(),
            ids: vec!["ra1".into(), "re1".into()],
            summary: Some("merged state".into()),
            correction: false,
            override_: false,
            observation: CompactionObservation {
                kind: ObsKind::Append,
                pool: Some(Pool::Done),
                removed_tokens: 1000.0,
                summary_tokens: 100.0,
                removed_summary_tokens: None,
                removed_summary_count: 0.0,
                compaction_output_tokens: None,
            },
            checksum: None,
            messages: vec![],
        };
        let drafts = fold_drafts(&[plan]);
        assert_eq!(drafts.len(), 2);
        assert_eq!(drafts[0]["type"], "context_edit");
        assert!(drafts[0]["replacement"]["content"][0]["text"] == "merged state");
        assert!(drafts[1]["replacement"].is_null());
    }
}
