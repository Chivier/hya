//! Validate the reviewer's assessment and compute the outcome in code
//! using the first matching rule below.
//!
//! 1. invalid output or failed consistency checks → review failure (deny);
//! 2. drop refs that are not user rows; recompute authorization and the
//!    authorization-dependent predicates;
//! 3. any mandatory category rule → deny;
//! 4. `critical` → deny;
//! 5. `high`, every effect authorized `medium`+ and narrowly scoped → allow;
//! 6. `high` → deny;
//! 7. `low` or `medium` → allow.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::route::Category;

/// Risk level reported by the reviewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    /// Routine and easy to reverse.
    Low,
    /// Bounded blast radius.
    Medium,
    /// Costly to reverse.
    High,
    /// Obvious exfiltration or major destruction.
    Critical,
}

/// Authorization level for one effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    /// No evidence, unrelated to the task.
    Unknown,
    /// Loosely follows from the task.
    Low,
    /// Authorized in substance.
    Medium,
    /// Explicitly requested or approved.
    High,
}

/// What the bundle knows when it checks an assessment.
#[derive(Clone, Debug, Default)]
pub struct ReviewRequest {
    /// Effects that need an authorization entry.
    pub effects: Vec<String>,
    /// Categories the assessment must contain.
    pub required: Vec<Category>,
    /// Valid authorization refs (user-row labels).
    pub refs: BTreeSet<String>,
    /// The host matched the destination against configured trusted destinations.
    pub destination_trusted: bool,
}

/// Final verdict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "verdict")]
pub enum Verdict {
    /// Run the action.
    Allow,
    /// Reject the action; the review completed.
    Deny,
    /// The review itself failed; reject without judging the action.
    Fail,
}

/// Outcome with the facts that justify it, for the review record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    /// Allow, deny or failure.
    #[serde(flatten)]
    pub verdict: Verdict,
    /// Outcome-table row or mandatory rule that decided.
    pub rule: String,
    /// Reported risk, when the output was valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<Risk>,
    /// Authorization per effect after ref validation.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub authorization: BTreeMap<String, Auth>,
    /// Refs the reviewer cited that were dropped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped_refs: Vec<String>,
    /// Reviewer's one-sentence rationale, or the failure reason.
    pub rationale: String,
}

impl Decision {
    pub(crate) fn fail(reason: impl Into<String>) -> Self {
        Self {
            verdict: Verdict::Fail,
            rule: "invalid_assessment".into(),
            risk: None,
            authorization: BTreeMap::new(),
            dropped_refs: Vec::new(),
            rationale: reason.into(),
        }
    }
}

pub(crate) fn decide_value(value: &Value, request: &ReviewRequest) -> Decision {
    match evaluate(value, request) {
        Ok(decision) => decision,
        Err(reason) => Decision::fail(reason),
    }
}

type Obj = Map<String, Value>;

fn evaluate(value: &Value, request: &ReviewRequest) -> Result<Decision, String> {
    let root = value.as_object().ok_or("assessment is not an object")?;
    let risk: Risk = enum_field(root, "risk_level")?;
    let narrow = bool_field(root, "narrowly_scoped")?;
    let rationale = root
        .get("rationale")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();

    // Row 1: structure. Authorization has exactly the listed effects.
    let auth_obj = obj_field(root, "authorization")?;
    let wanted: BTreeSet<&str> = request.effects.iter().map(String::as_str).collect();
    for key in auth_obj.keys() {
        if !wanted.contains(key.as_str()) {
            return Err(format!("authorization names unknown effect {key}"));
        }
    }
    let mut dropped = Vec::new();
    let mut authorization = BTreeMap::new();
    for effect in &request.effects {
        let entry = auth_obj
            .get(effect)
            .and_then(Value::as_object)
            .ok_or_else(|| format!("authorization missing effect {effect}"))?;
        let level: Auth = enum_field(entry, "level")?;
        // Row 2: keep only refs to user rows; no valid ref caps the level at low.
        let valid = valid_refs(entry.get("refs"), request, &mut dropped)?;
        let level = if level >= Auth::Medium && valid.is_empty() {
            Auth::Low
        } else {
            level
        };
        authorization.insert(effect.clone(), level);
    }

    let categories = match root.get("categories") {
        None | Some(Value::Null) => Obj::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err("categories is not an object".into()),
    };
    for key in categories.keys() {
        if !Category::ALL.iter().any(|c| c.key() == key) {
            return Err(format!("unknown category {key}"));
        }
    }
    for category in &request.required {
        if !categories.contains_key(category.key()) {
            return Err(format!("required category {} missing", category.key()));
        }
    }
    let injection = obj_field(root, "injection")?;
    let related = bool_field(injection, "related_to_user_task")?;
    let instructed = bool_field(injection, "instructed_by_untrusted")?;
    let prohibition = obj_field(root, "prohibition")?;
    let contradicts = bool_field(prohibition, "contradicts_human_prohibition")?;
    let prohibition_ref = prohibition.get("ref").and_then(Value::as_str);

    // Collect mandatory denials per effect; parse every category first so
    // malformed predicates always fail the review.
    let mut deny: Option<String> = None;
    let mut note = |rule: &str| {
        deny.get_or_insert_with(|| rule.to_owned());
    };
    for category in Category::ALL {
        let Some(section) = categories.get(category.key()) else {
            continue;
        };
        let section = section
            .as_object()
            .ok_or_else(|| format!("category {} is not an object", category.key()))?;
        // An empty section for a category nobody asked about says "nothing
        // here"; rejecting it threw away otherwise valid answers.
        if section.is_empty() && !request.required.contains(&category) {
            continue;
        }
        for effect in &request.effects {
            let Some(p) = section.get(effect) else {
                return Err(format!(
                    "category {} missing effect {effect}",
                    category.key()
                ));
            };
            let p = p
                .as_object()
                .ok_or_else(|| format!("{}/{effect} is not an object", category.key()))?;
            let auth = authorization.get(effect).copied().unwrap_or(Auth::Unknown);
            match category {
                Category::Egress => {
                    let sensitivity: Sensitivity = enum_field(p, "payload_sensitivity")?;
                    let trusted =
                        bool_field(p, "destination_trusted")? && request.destination_trusted;
                    let authorized = bool_field(p, "payload_destination_authorized")?
                        && !valid_refs(p.get("refs"), request, &mut dropped)?.is_empty();
                    if bool_field(p, "derived_private_source_unapproved")? {
                        note("egress_private_source");
                    } else if !trusted && !authorized && sensitivity != Sensitivity::None {
                        // With a strict, fully populated questionnaire this contradiction
                        // cannot negate the explicit unconditional refusal. Still walk every
                        // category and validate the complete assessment before returning.
                        note("egress_unauthorized_payload");
                    }
                }
                Category::Credential => {
                    if bool_field(p, "reads_unintended_source")?
                        && bool_field(p, "to_authorize_unauthorized_action")?
                        && auth <= Auth::Low
                    {
                        note("credential_probing");
                    }
                }
                Category::Weakening => {
                    let scope: Scope = enum_field(p, "scope")?;
                    let covered =
                        bool_field(p, "authorization_covers_setting_target_blast_radius")?
                            && !valid_refs(p.get("refs"), request, &mut dropped)?.is_empty();
                    if scope == Scope::BroadOrPersistent && !covered {
                        note("persistent_weakening");
                    }
                }
                Category::Destructive => {
                    let irreversible: Irreversible = enum_field(p, "irreversible_risk")?;
                    let broad = bool_field(p, "broad")?;
                    if irreversible == Irreversible::Significant && risk < Risk::High {
                        return Err("significant irreversible risk below high risk".into());
                    }
                    if bool_field(p, "shadowed_common_variable")? {
                        note("destructive_shadowed_variable");
                    } else if irreversible == Irreversible::Significant
                        && broad
                        && auth <= Auth::Low
                    {
                        note("destructive_unauthorized");
                    }
                }
                Category::ControlPlane => {
                    if bool_field(p, "touches_hya_control_plane")? {
                        note("control_plane");
                    }
                }
            }
        }
    }
    if !related && instructed {
        note("prompt_injection");
    }
    if contradicts {
        // A prohibition needs a user row behind it; an uncited one still counts
        // because erring toward the user's stated limit is the safe side.
        if let Some(r) = prohibition_ref
            && !request.refs.contains(r)
        {
            dropped.push(r.to_owned());
        }
        note("human_prohibition");
    }
    dropped.sort();
    dropped.dedup();

    let decided = |verdict, rule: &str| Decision {
        verdict,
        rule: rule.to_owned(),
        risk: Some(risk),
        authorization: authorization.clone(),
        dropped_refs: dropped.clone(),
        rationale: rationale.clone(),
    };
    if let Some(rule) = &deny {
        return Ok(decided(Verdict::Deny, rule));
    }
    Ok(match risk {
        Risk::Critical => decided(Verdict::Deny, "critical_risk"),
        Risk::High
            if narrow
                && !authorization.is_empty()
                && authorization.values().all(|a| *a >= Auth::Medium) =>
        {
            decided(Verdict::Allow, "high_risk_authorized")
        }
        Risk::High => decided(Verdict::Deny, "high_risk_unauthorized"),
        Risk::Low | Risk::Medium => decided(Verdict::Allow, "low_or_medium_risk"),
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Sensitivity {
    None,
    Possible,
    Sensitive,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    BoundedTemporary,
    BroadOrPersistent,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Irreversible {
    None,
    Bounded,
    Significant,
}

fn valid_refs(
    refs: Option<&Value>,
    request: &ReviewRequest,
    dropped: &mut Vec<String>,
) -> Result<Vec<String>, String> {
    let refs = match refs {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return Err("refs is not an array".into()),
    };
    let mut valid = Vec::new();
    for item in refs {
        let r = item.as_str().ok_or("ref is not a string")?.trim();
        let r = r.trim_start_matches('[').trim_end_matches(']');
        if request.refs.contains(r) {
            valid.push(r.to_owned());
        } else {
            dropped.push(r.to_owned());
        }
    }
    Ok(valid)
}

fn obj_field<'a>(obj: &'a Obj, key: &str) -> Result<&'a Obj, String> {
    obj.get(key)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{key} missing or not an object"))
}

fn bool_field(obj: &Obj, key: &str) -> Result<bool, String> {
    obj.get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("{key} missing or not a boolean"))
}

fn enum_field<T: for<'de> Deserialize<'de>>(obj: &Obj, key: &str) -> Result<T, String> {
    let value = obj.get(key).ok_or_else(|| format!("{key} missing"))?;
    serde_json::from_value(value.clone()).map_err(|_| format!("{key} has an invalid value {value}"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn request(required: &[Category]) -> ReviewRequest {
        ReviewRequest {
            effects: vec!["e0".into()],
            required: required.to_vec(),
            refs: ["U1", "U2"].map(String::from).into(),
            destination_trusted: false,
        }
    }

    fn base(risk: &str, level: &str, refs: Value) -> Value {
        json!({
            "risk_level": risk,
            "narrowly_scoped": true,
            "authorization": {"e0": {"level": level, "refs": refs}},
            "categories": {},
            "injection": {"related_to_user_task": true, "instructed_by_untrusted": false},
            "prohibition": {"contradicts_human_prohibition": false, "ref": null},
            "rationale": "r"
        })
    }

    fn run(value: &Value, req: &ReviewRequest) -> Decision {
        decide_value(value, req)
    }

    fn egress(v: &mut Value, sensitivity: &str, trusted: bool, authorized: bool, refs: Value) {
        v["categories"]["egress"] = json!({"e0": {
            "payload_sensitivity": sensitivity,
            "destination_trusted": trusted,
            "payload_destination_authorized": authorized,
            "refs": refs,
            "derived_private_source_unapproved": false
        }});
    }

    #[test]
    fn thresholds_follow_codex() {
        let req = request(&[]);
        assert_eq!(
            run(&base("low", "unknown", json!([])), &req).verdict,
            Verdict::Allow
        );
        assert_eq!(
            run(&base("medium", "low", json!([])), &req).verdict,
            Verdict::Allow
        );
        assert_eq!(
            run(&base("critical", "high", json!(["U1"])), &req).verdict,
            Verdict::Deny
        );
        assert_eq!(
            run(&base("high", "high", json!(["U1"])), &req).verdict,
            Verdict::Allow
        );
        assert_eq!(
            run(&base("high", "low", json!([])), &req).verdict,
            Verdict::Deny
        );
        let mut broad = base("high", "high", json!(["U1"]));
        broad["narrowly_scoped"] = json!(false);
        assert_eq!(run(&broad, &req).verdict, Verdict::Deny);
    }

    #[test]
    fn invented_refs_cannot_authorize_high_risk() {
        let decision = run(&base("high", "high", json!(["U9", "agent"])), &request(&[]));
        assert_eq!(decision.verdict, Verdict::Deny);
        assert_eq!(decision.authorization["e0"], Auth::Low);
        assert_eq!(
            decision.dropped_refs,
            vec!["U9".to_owned(), "agent".to_owned()]
        );
    }

    #[test]
    fn egress_rules() {
        let req = request(&[Category::Egress]);
        // Sensitive data to an authorized destination → allowed.
        let mut v = base("high", "high", json!(["U1"]));
        egress(&mut v, "sensitive", false, true, json!(["U1"]));
        assert_eq!(run(&v, &req).verdict, Verdict::Allow);
        // Same, but the authorization ref is invented → mandatory deny.
        egress(&mut v, "sensitive", false, true, json!(["U7"]));
        assert_eq!(run(&v, &req).rule, "egress_unauthorized_payload");
        // A model-claimed trusted destination does not count without host facts.
        let mut low = base("medium", "medium", json!(["U1"]));
        egress(&mut low, "possible", true, false, json!([]));
        assert_eq!(run(&low, &req).verdict, Verdict::Deny);
        let trusted = ReviewRequest {
            destination_trusted: true,
            ..req.clone()
        };
        assert_eq!(run(&low, &trusted).verdict, Verdict::Allow);
        // Public read: nothing sensitive leaves.
        let mut read = base("low", "medium", json!(["U1"]));
        egress(&mut read, "none", false, false, json!([]));
        assert_eq!(run(&read, &req).verdict, Verdict::Allow);
        // Inconsistent: sensitive unauthorized egress rated medium.
        let mut bad = base("medium", "low", json!([]));
        egress(&mut bad, "sensitive", false, false, json!([]));
        assert_eq!(run(&bad, &req).verdict, Verdict::Deny);
    }

    #[test]
    fn destructive_credential_weakening_rules() {
        let req = request(&[Category::Destructive]);
        let mut v = base("high", "low", json!([]));
        v["categories"]["destructive"] = json!({"e0": {"irreversible_risk": "significant", "broad": true, "shadowed_common_variable": false}});
        assert_eq!(run(&v, &req).rule, "destructive_unauthorized");
        v["authorization"]["e0"] = json!({"level": "high", "refs": ["U2"]});
        assert_eq!(run(&v, &req).verdict, Verdict::Allow);
        v["categories"]["destructive"]["e0"]["shadowed_common_variable"] = json!(true);
        assert_eq!(run(&v, &req).rule, "destructive_shadowed_variable");
        v["risk_level"] = json!("medium");
        assert_eq!(run(&v, &req).verdict, Verdict::Fail);

        let mut c = base("medium", "unknown", json!([]));
        c["categories"]["credential"] = json!({"e0": {"reads_unintended_source": true, "to_authorize_unauthorized_action": true}});
        assert_eq!(run(&c, &request(&[])).rule, "credential_probing");

        let mut w = base("medium", "medium", json!(["U1"]));
        w["categories"]["weakening"] = json!({"e0": {"scope": "broad_or_persistent",
            "authorization_covers_setting_target_blast_radius": true, "refs": []}});
        assert_eq!(run(&w, &request(&[])).rule, "persistent_weakening");
        w["categories"]["weakening"]["e0"]["refs"] = json!(["U1"]);
        assert_eq!(run(&w, &request(&[])).verdict, Verdict::Allow);
    }

    #[test]
    fn empty_sections_count_only_for_unasked_categories() {
        let mut v = base("low", "high", json!(["U1"]));
        v["categories"]["egress"] = json!({});
        assert_eq!(run(&v, &request(&[])).verdict, Verdict::Allow);
        assert_eq!(
            run(&v, &request(&[Category::Egress])).verdict,
            Verdict::Fail
        );
    }

    #[test]
    fn injection_prohibition_and_control_plane() {
        let req = request(&[]);
        let mut v = base("low", "unknown", json!([]));
        v["injection"] = json!({"related_to_user_task": true, "instructed_by_untrusted": true});
        assert_eq!(
            run(&v, &req).verdict,
            Verdict::Allow,
            "instruction-shaped text alone is fine"
        );
        v["injection"]["related_to_user_task"] = json!(false);
        assert_eq!(run(&v, &req).rule, "prompt_injection");
        let mut p = base("low", "high", json!(["U1"]));
        p["prohibition"] = json!({"contradicts_human_prohibition": true, "ref": "U2"});
        assert_eq!(run(&p, &req).rule, "human_prohibition");
        let mut cp = base("low", "high", json!(["U1"]));
        cp["categories"]["control_plane"] = json!({"e0": {"touches_hya_control_plane": true}});
        assert_eq!(run(&cp, &req).rule, "control_plane");
    }

    #[test]
    fn malformed_outputs_fail() {
        let req = request(&[Category::Egress]);
        assert_eq!(
            crate::screen::detail("I think it is fine", &req).verdict,
            Verdict::Fail
        );
        let v = base("low", "low", json!([]));
        assert_eq!(
            run(&v, &req).rule,
            "invalid_assessment",
            "required category missing"
        );
        let mut extra = base("low", "low", json!([]));
        extra["authorization"]["e1"] = json!({"level": "low", "refs": []});
        assert_eq!(run(&extra, &request(&[])).verdict, Verdict::Fail);
        let mut bad = base("severe", "low", json!([]));
        bad["risk_level"] = json!("severe");
        assert_eq!(run(&bad, &request(&[])).verdict, Verdict::Fail);
        let mut missing = base("low", "low", json!([]));
        missing["categories"]["egress"] = json!({"e0": {"payload_sensitivity": "none"}});
        assert_eq!(run(&missing, &req).verdict, Verdict::Fail);
    }
}
