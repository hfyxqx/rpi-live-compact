// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop).
// Apache-2.0, see NOTICE and LICENSE-PENRO. Adapted for DSH Live Compact.
//! Preset resolution and policy settings (port of penro-presets.js).

pub const DEFAULT_ACTIVE_WORK_HYSTERESIS: f64 = 2.0;

pub const FIDELITY_CONTRACT: &str = "\
Preserve the latest request and all binding constraints.
Keep exact names, numbers, units and source references.
Distinguish observations from assumptions and proposals.
Record unresolved questions, failures and next actions.
Check original evidence before correcting a fact.";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Preset {
    Latest,
    PaperV1,
    Experimental,
}

impl Preset {
    pub fn resolve(value: &str) -> Result<Preset, String> {
        match value {
            "vnext" => Ok(Preset::Latest),
            "latest" => Ok(Preset::Latest),
            "paper-v1" => Ok(Preset::PaperV1),
            "experimental" => Ok(Preset::Experimental),
            _ => Err("Unknown preset. Choose latest, vnext, experimental or paper-v1.".into()),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Preset::Latest => "latest",
            Preset::PaperV1 => "paper-v1",
            Preset::Experimental => "experimental",
        }
    }
}

/// DeepSeek Flash-class models get lambda 2 by default.
pub fn resolve_default_lambda(model: &str) -> u32 {
    let lower = model.to_lowercase();
    if lower.contains("deepseek") && lower.contains("flash") {
        2
    } else {
        1
    }
}

pub struct RentInput<'a> {
    pub pool: &'a str,
    pub input_tokens: i64,
    pub saved_tokens: i64,
    pub usable_window: i64,
}

pub type RentCostFn = std::sync::Arc<dyn Fn(&RentInput) -> f64 + Send + Sync>;

#[derive(Clone)]
pub struct PolicySettings {
    pub preset: Preset,
    pub lambda: f64,
    pub active_work_hysteresis: f64,
    pub rent_cost: Option<RentCostFn>,
}

/// Port of `policySettings` from penro-presets.js. Validation messages verbatim.
pub fn policy_settings(
    preset: Preset,
    lambda: Option<f64>,
    conservatism: Option<f64>,
    rent_cost: Option<RentCostFn>,
    hysteresis: f64,
    default_lambda: u32,
) -> Result<PolicySettings, String> {
    if preset == Preset::PaperV1 {
        return Ok(PolicySettings {
            preset,
            lambda: 1.0,
            active_work_hysteresis: DEFAULT_ACTIVE_WORK_HYSTERESIS,
            rent_cost: None,
        });
    }
    if !hysteresis.is_finite() || hysteresis <= 0.0 {
        return Err("Invalid activeWorkHysteresis: expected a positive finite number".into());
    }
    if let (Some(l), Some(c)) = (lambda, conservatism) {
        if l != c {
            return Err("Conflicting conservatism and lambda".into());
        }
    }
    let multiplier = conservatism.or(lambda).unwrap_or(default_lambda as f64);
    if !multiplier.is_finite() || multiplier <= 0.0 {
        return Err("Invalid conservatism".into());
    }
    Ok(PolicySettings {
        preset,
        lambda: multiplier,
        active_work_hysteresis: hysteresis,
        rent_cost,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_presets() {
        assert_eq!(Preset::resolve("vnext").unwrap(), Preset::Latest);
        assert_eq!(Preset::resolve("latest").unwrap(), Preset::Latest);
        assert_eq!(Preset::resolve("paper-v1").unwrap(), Preset::PaperV1);
        assert_eq!(
            Preset::resolve("experimental").unwrap(),
            Preset::Experimental
        );
        assert!(Preset::resolve("nope").is_err());
    }

    #[test]
    fn default_lambda() {
        assert_eq!(resolve_default_lambda("deepseek-v4-flash"), 2);
        assert_eq!(resolve_default_lambda("DeepSeek/Flash"), 2);
        assert_eq!(resolve_default_lambda("gpt-5.4"), 1);
    }

    #[test]
    fn paper_v1_pins_lambda() {
        let s = policy_settings(Preset::PaperV1, Some(9.0), None, None, 5.0, 2).unwrap();
        assert_eq!(s.lambda, 1.0);
        assert_eq!(s.active_work_hysteresis, DEFAULT_ACTIVE_WORK_HYSTERESIS);
    }

    #[test]
    fn rejects_bad_inputs() {
        assert!(policy_settings(Preset::Latest, None, None, None, 0.0, 1).is_err());
        assert!(policy_settings(Preset::Latest, Some(2.0), Some(3.0), None, 2.0, 1).is_err());
        assert!(policy_settings(Preset::Latest, Some(-1.0), None, None, 2.0, 1).is_err());
    }

    #[test]
    fn fidelity_contract_lines() {
        assert!(FIDELITY_CONTRACT.starts_with("Preserve the latest request"));
        assert!(FIDELITY_CONTRACT.ends_with("Check original evidence before correcting a fact."));
    }
}
