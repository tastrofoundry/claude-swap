//! Subscription plan labels (`· Max 20x`, `· Pro`, `· Team`).
//!
//! Read from the account profile and cached in
//! `cache/subscription_plans.json`, keyed by identity, for six hours. A plan
//! fetch never refreshes a token: it runs only when an unexpired access
//! token is already at hand.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::fsutil;
use crate::jsonio::{self, Object};
use crate::lock::FileLock;
use crate::oauth::PlanAnswer;

const PLAN_TTL_S: f64 = 21_600.0;
const FAILURE_RETRY_S: f64 = 900.0;
const MAX_RETRY_S: f64 = 86_400.0;

pub struct PlanStore {
    dir: PathBuf,
}

fn key(email: &str, org_uuid: &str) -> String {
    format!("{email}\n{org_uuid}")
}

/// The outcome of one plan fetch, stamped with when the request started.
pub enum PlanResult {
    Plan(Object),
    Failed { retry_after_s: Option<f64> },
}

impl PlanStore {
    pub fn new(cache_dir: &Path) -> Self {
        PlanStore { dir: cache_dir.to_path_buf() }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("subscription_plans.json")
    }

    pub fn load(&self) -> Object {
        jsonio::read_object_lenient(&self.file()).unwrap_or_default()
    }

    pub fn record<'a>(all: &'a Object, email: &str, org_uuid: &str) -> Option<&'a Object> {
        all.get(&key(email, org_uuid))?.as_object()
    }

    /// Whether a record should be fetched again.
    pub fn is_due(record: Option<&Object>, now: f64) -> bool {
        let Some(record) = record else { return true };
        if let Some(retry) = record.get("retryAt").and_then(Value::as_f64) {
            if now < retry && retry <= now + MAX_RETRY_S {
                return false;
            }
        }
        let has_plan = record.get("plan").and_then(Value::as_object).is_some_and(|p| p.contains_key("planDisplayName"));
        match record.get("fetchedAt").and_then(Value::as_f64) {
            Some(fetched) if has_plan => fetched > now || now - fetched >= PLAN_TTL_S,
            _ => true,
        }
    }

    /// Merge fetch results into the file. The newer reading wins, and a
    /// failure never erases a plan already known.
    pub fn merge(&self, results: Vec<(String, String, f64, PlanResult)>) {
        if results.is_empty() || fsutil::create_private_dir(&self.dir).is_err() {
            return;
        }
        let mut lock_name = self.file().into_os_string();
        lock_name.push(".lock");
        let Ok(_lock) = FileLock::acquire(Path::new(&lock_name)) else { return };
        let mut all = self.load();
        for (email, org_uuid, started_at, result) in results {
            let k = key(&email, &org_uuid);
            let mut record = all.get(&k).and_then(Value::as_object).cloned().unwrap_or_default();
            let stored_fetched = record.get("fetchedAt").and_then(Value::as_f64);
            let stored_attempt = record.get("attemptedAt").and_then(Value::as_f64);
            match result {
                PlanResult::Plan(plan) => {
                    if stored_fetched.is_some_and(|t| t > started_at) {
                        continue;
                    }
                    record.insert("plan".into(), Value::Object(plan));
                    record.insert("fetchedAt".into(), json!(started_at));
                    if !stored_attempt.is_some_and(|t| t > started_at) {
                        record.remove("retryAt");
                        record.remove("attemptedAt");
                    }
                }
                PlanResult::Failed { retry_after_s } => {
                    if stored_fetched.is_some_and(|t| t >= started_at) || stored_attempt.is_some_and(|t| t > started_at)
                    {
                        continue;
                    }
                    let wait = retry_after_s.unwrap_or(0.0).clamp(FAILURE_RETRY_S, MAX_RETRY_S);
                    record.insert("retryAt".into(), json!(started_at + wait));
                    record.insert("attemptedAt".into(), json!(started_at));
                }
            }
            all.insert(k, Value::Object(record));
        }
        let _ = jsonio::write_object(&self.file(), &all);
    }
}

/// Accept a plan answer only if every uuid the slot records matches, and at
/// least one is recorded: a plan must never be filed under the wrong account.
pub fn answer_matches(answer: &PlanAnswer, slot_uuid: &str, slot_org: &str) -> bool {
    let uuid_ok = slot_uuid.is_empty() || answer.account_uuid.as_deref() == Some(slot_uuid);
    let org_ok = slot_org.is_empty() || answer.organization_uuid.as_deref() == Some(slot_org);
    uuid_ok && org_ok && !(slot_uuid.is_empty() && slot_org.is_empty())
}

/// `Pro`, `Team`, `Max 20x`, `Free`, ... from a stored plan.
pub fn label(plan: &Object) -> String {
    let tier = jsonio::get_str(plan, "tier");
    let by_org = match jsonio::get_str(plan, "organizationType") {
        "claude_team" => Some("Team"),
        "claude_enterprise" => Some("Enterprise"),
        "claude_pro" => Some("Pro"),
        _ => None,
    };
    let base = by_org.map(str::to_string).unwrap_or_else(|| {
        match tier {
            "default_claude_ai" => "Free",
            "default_claude_max_5x" => "Max 5x",
            "default_claude_max_20x" => "Max 20x",
            other => other,
        }
        .to_string()
    });
    // A display name replaces the derived label unless the label already
    // starts with it: "Ultra" beats "Max 20x", "Max" does not beat "Max 5x".
    match plan.get("planDisplayName").and_then(Value::as_str).filter(|n| !n.is_empty()) {
        Some(name) if !base.starts_with(name) => name.to_string(),
        _ => base,
    }
}

/// A subscription that has lapsed back to the free tier.
pub fn expired(plan: &Object) -> bool {
    jsonio::get_str(plan, "subscriptionStatus") == "canceled" && jsonio::get_str(plan, "tier") == "default_claude_ai"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(v: Value) -> Object {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn labels() {
        assert_eq!(label(&plan(json!({"tier": "default_claude_max_20x", "planDisplayName": null}))), "Max 20x");
        assert_eq!(label(&plan(json!({"tier": "default_claude_max_20x", "planDisplayName": "Ultra"}))), "Ultra");
        assert_eq!(label(&plan(json!({"tier": "default_claude_max_5x", "planDisplayName": "Max"}))), "Max 5x");
        assert_eq!(label(&plan(json!({"tier": "x", "organizationType": "claude_team"}))), "Team");
        assert_eq!(label(&plan(json!({"tier": "default_claude_ai"}))), "Free");
        assert!(expired(&plan(json!({"tier": "default_claude_ai", "subscriptionStatus": "canceled"}))));
        assert!(!expired(&plan(json!({"tier": "default_claude_max_5x", "subscriptionStatus": "canceled"}))));
    }

    #[test]
    fn due_rules_and_merge() {
        let dir = tempfile::tempdir().unwrap();
        let store = PlanStore::new(dir.path());
        let now = 1_000_000.0;
        assert!(PlanStore::is_due(None, now));
        store.merge(vec![(
            "a@x.com".into(),
            String::new(),
            now,
            PlanResult::Plan(plan(json!({"tier": "default_claude_max_5x", "planDisplayName": null}))),
        )]);
        let all = store.load();
        let record = PlanStore::record(&all, "a@x.com", "");
        assert!(!PlanStore::is_due(record, now + 60.0));
        assert!(PlanStore::is_due(record, now + PLAN_TTL_S + 1.0));
        // A later failure keeps the plan and schedules a retry.
        store.merge(vec![(
            "a@x.com".into(),
            String::new(),
            now + 30_000.0,
            PlanResult::Failed { retry_after_s: None },
        )]);
        let all = store.load();
        let record = PlanStore::record(&all, "a@x.com", "").unwrap();
        assert!(record.contains_key("plan"));
        assert!(!PlanStore::is_due(Some(record), now + 30_100.0));
    }

    #[test]
    fn answers_must_match_a_recorded_uuid() {
        let answer =
            PlanAnswer { plan: Object::new(), account_uuid: Some("u".into()), organization_uuid: Some("o".into()) };
        assert!(answer_matches(&answer, "u", "o"));
        assert!(answer_matches(&answer, "u", ""));
        assert!(!answer_matches(&answer, "other", "o"));
        assert!(!answer_matches(&answer, "", ""));
    }
}
