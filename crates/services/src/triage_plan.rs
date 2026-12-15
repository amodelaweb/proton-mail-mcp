//! A batch of mailbox changes proposed in one go, approved in one go (or in part) and undone in one go
//! (`triage-plans.json`). A plan only holds changes that can be taken back: never delete or trash.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use pmb_core::file_lock::with_file_lock;
use pmb_core::js::iso_string;
use pmb_core::logger::logger;
use pmb_core::types::ProtonRuntimeConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashSet;

use crate::error::{Result, ServiceError};
use crate::store::{create_private_dir, read_json_store};

const SOURCE: &str = "TriagePlanService";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanAction {
    Archive,
    Move,
    MarkRead,
    Label,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanSource {
    Client,
    Scan,
    /// A label from categorize_inbox.
    Category,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanItem {
    pub email_id: String,
    pub from: String,
    pub subject: String,
    pub action: PlanAction,
    /// Folder for move, label name for label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub reason: String,
    pub source: PlanSource,
    /// Whether the message was already read / already carried the label: undo must not invent state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was_read: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub had_label: Option<bool>,
    /// Position in the plan, 1-based: what approve_plan refers to. Assigned by `create`; written last, as the
    /// reference's `{...item, n}` does.
    pub n: u32,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// What undo needs: where the message is now and how to put it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum PlanUndo {
    #[serde(rename_all = "camelCase")]
    Move {
        email_id: String,
        back_to: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    #[serde(rename_all = "camelCase")]
    Unread {
        email_id: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    #[serde(rename_all = "camelCase")]
    Unlabel {
        email_id: String,
        label: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedItem {
    pub n: u32,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<PlanUndo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone: Option<bool>,
    /// Applied, but no way back was recorded (the server gave no new id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_undoable: Option<String>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanStatus {
    Open,
    Applying,
    Applied,
    Undone,
}

impl PlanStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Applying => "applying",
            Self::Applied => "applied",
            Self::Undone => "undone",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TriagePlan {
    pub id: String,
    pub created_at: String,
    pub items: Vec<PlanItem>,
    pub status: PlanStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<Vec<AppliedItem>>,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclinedSender {
    pub sender: String,
    pub at: String,
    /// Keys this version does not know, kept as they were.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Raw, so a plan this version cannot read (a field of the wrong type) is kept as it is.
#[derive(Debug, Default, Serialize)]
struct TriageState {
    plans: Vec<Value>,
    /// Senders whose mail was left out of an approved plan (`DeclinedSender`): not proposed again by the scan.
    declined: Vec<Value>,
}

impl TriageState {
    fn position(&self, id: &str) -> Option<usize> {
        self.plans
            .iter()
            .position(|plan| plan.get("id").and_then(Value::as_str) == Some(id))
    }

    fn plan(&self, index: usize) -> Result<TriagePlan> {
        Ok(serde_json::from_value(self.plans[index].clone())?)
    }

    fn declined_senders(&self) -> HashSet<String> {
        self.declined
            .iter()
            .filter_map(|entry| entry.get("sender").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    }
}

pub const DEFAULT_MAX_PLANS: usize = 200;
const MAX_DECLINED: usize = 500;

pub struct TriagePlanService {
    store_path: PathBuf,
    max_plans: usize,
}

impl TriagePlanService {
    pub fn new(data_dir: impl AsRef<Path>, runtime: Option<&ProtonRuntimeConfig>) -> Self {
        Self {
            store_path: data_dir.as_ref().join("triage-plans.json"),
            max_plans: runtime
                .and_then(|runtime| runtime.max_triage_plans)
                .map_or(DEFAULT_MAX_PLANS, |max| max as usize),
        }
    }

    /// The most plans kept: applied ones are never dropped to make room.
    pub fn cap(&self) -> usize {
        self.max_plans
    }

    /// Stores a new open plan; each item's `n` is set to its 1-based position.
    pub fn create(&self, items: Vec<PlanItem>, now: DateTime<Utc>) -> Result<TriagePlan> {
        self.with_lock(|| {
            let mut state = self.load()?;
            let id = uuid::Uuid::new_v4().simple().to_string();
            let plan = TriagePlan {
                id: format!("plan-{}", &id[..8]),
                created_at: iso_string(now),
                items: items
                    .into_iter()
                    .zip(1..)
                    .map(|(item, n)| PlanItem { n, ..item })
                    .collect(),
                status: PlanStatus::Open,
                applied_at: None,
                applied: None,
                extra: Map::new(),
            };
            // Make room by dropping plans with no undo data first: an applied plan is the only way back, so it is never
            // dropped. If nothing can be dropped, refuse rather than lose undo data.
            while state.plans.len() >= self.max_plans {
                let Some(spare) = state.plans.iter().position(|candidate| {
                    !matches!(
                        candidate.get("status").and_then(Value::as_str),
                        Some("applied" | "applying")
                    )
                }) else {
                    return Err(ServiceError::message(format!(
                        "Cannot make a new plan: {} stored plans are all applied, and each is the only way to undo its changes (limit {}). list_plans shows which ones are stored; undo plans you no longer need with undo_plan, or raise PROTONMAIL_MAX_TRIAGE_PLANS.",
                        state.plans.len(),
                        self.max_plans
                    )));
                };
                state.plans.remove(spare);
            }
            state.plans.push(serde_json::to_value(&plan)?);
            self.save(&state)?;
            Ok(plan)
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<TriagePlan>> {
        let state = self.load()?;
        state
            .position(id)
            .map(|index| state.plan(index))
            .transpose()
    }

    /// The plans this version can read; one with a field of the wrong type is logged and left out.
    pub fn list(&self) -> Result<Vec<TriagePlan>> {
        let state = self.load()?;
        Ok((0..state.plans.len())
            .filter_map(|index| match state.plan(index) {
                Ok(plan) => Some(plan),
                Err(error) => {
                    logger().warn(
                        "Skipping an unreadable triage plan",
                        SOURCE,
                        Some(serde_json::json!({ "error": error.to_string() })),
                    );
                    None
                }
            })
            .collect())
    }

    pub fn declined_senders(&self) -> Result<HashSet<String>> {
        Ok(self.load()?.declined_senders())
    }

    /// Open -> applying, in one locked step: a retried approval must not run twice.
    pub fn begin_apply(&self, id: &str) -> Result<TriagePlan> {
        self.update(id, |plan, _| {
            if plan.status != PlanStatus::Open {
                return Err(ServiceError::message(format!(
                    "Plan {id} was already {}.",
                    plan.status.as_str()
                )));
            }
            plan.status = PlanStatus::Applying;
            Ok(())
        })
    }

    pub fn mark_applied(
        &self,
        id: &str,
        applied: Vec<AppliedItem>,
        declined_senders: &[String],
        now: DateTime<Utc>,
    ) -> Result<TriagePlan> {
        self.update(id, |plan, state| {
            let at = iso_string(now);
            plan.status = PlanStatus::Applied;
            plan.applied_at = Some(at.clone());
            plan.applied = Some(applied);
            // Known senders are taken once, before the loop, as in the reference.
            let known = state.declined_senders();
            for sender in declined_senders {
                if !sender.is_empty() && !known.contains(sender) {
                    state
                        .declined
                        .push(serde_json::json!({ "sender": sender, "at": at }));
                }
            }
            let excess = state.declined.len().saturating_sub(MAX_DECLINED);
            state.declined.drain(..excess);
            Ok(())
        })
    }

    pub fn mark_undone(&self, id: &str, applied: Vec<AppliedItem>) -> Result<TriagePlan> {
        self.update(id, |plan, _| {
            let all_back = applied
                .iter()
                .all(|item| !item.ok || item.undone == Some(true) || item.undo.is_none());
            plan.status = if all_back {
                PlanStatus::Undone
            } else {
                PlanStatus::Applied
            };
            plan.applied = Some(applied);
            Ok(())
        })
    }

    fn update(
        &self,
        id: &str,
        change: impl FnOnce(&mut TriagePlan, &mut TriageState) -> Result<()>,
    ) -> Result<TriagePlan> {
        self.with_lock(|| {
            let mut state = self.load()?;
            let index = state
                .position(id)
                .ok_or_else(|| ServiceError::message(format!("No plan {id}.")))?;
            let mut plan = state.plan(index)?;
            change(&mut plan, &mut state)?;
            state.plans[index] = serde_json::to_value(&plan)?;
            self.save(&state)?;
            Ok(plan)
        })
    }

    fn with_lock<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        if let Some(dir) = self.store_path.parent() {
            create_private_dir(dir)?;
        }
        with_file_lock(&self.store_path, f)
    }

    fn load(&self) -> Result<TriageState> {
        let parsed = read_json_store::<Value>(&self.store_path, SOURCE)?;
        let list = |key: &str| match parsed.as_ref().and_then(|file| file.get(key)) {
            Some(Value::Array(values)) => values.clone(),
            _ => Vec::new(),
        };
        Ok(TriageState {
            plans: list("plans"),
            declined: list("declined"),
        })
    }

    fn save(&self, state: &TriageState) -> Result<()> {
        pmb_core::atomic_write::write_file_atomic(
            &self.store_path,
            serde_json::to_string_pretty(state)?,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<PlanItem> {
        vec![PlanItem {
            n: 0,
            extra: Map::new(),
            email_id: "1".into(),
            from: "a@x.example".into(),
            subject: "S".into(),
            action: PlanAction::Archive,
            target: None,
            reason: "r".into(),
            source: PlanSource::Client,
            was_read: None,
            had_label: None,
        }]
    }

    fn service(dir: &Path, max: u32) -> TriagePlanService {
        let runtime = ProtonRuntimeConfig {
            max_triage_plans: Some(max),
            ..ProtonRuntimeConfig::default()
        };
        TriagePlanService::new(dir, Some(&runtime))
    }

    #[test]
    fn a_full_store_of_applied_plans_refuses_and_never_drops_undo_data() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), 3);
        for _ in 0..3 {
            let plan = service.create(items(), Utc::now()).unwrap();
            service.begin_apply(&plan.id).unwrap();
            service
                .mark_applied(&plan.id, vec![], &[], Utc::now())
                .unwrap();
        }
        let err = service.create(items(), Utc::now()).unwrap_err().to_string();
        let re = regex::Regex::new(
            r"(?s)all applied.*list_plans.*undo_plan.*PROTONMAIL_MAX_TRIAGE_PLANS",
        )
        .unwrap();
        assert!(re.is_match(&err), "{err}");
        let stored = service.list().unwrap();
        assert_eq!(stored.len(), 3);
        assert!(stored.iter().all(|plan| plan.status == PlanStatus::Applied));
    }

    #[test]
    fn below_the_cap_an_old_open_plan_is_the_one_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let service = service(dir.path(), 3);
        let open = service.create(items(), Utc::now()).unwrap();
        let mut applied = vec![];
        for _ in 0..2 {
            let plan = service.create(items(), Utc::now()).unwrap();
            service.begin_apply(&plan.id).unwrap();
            service
                .mark_applied(&plan.id, vec![], &[], Utc::now())
                .unwrap();
            applied.push(plan.id);
        }
        let fresh = service.create(items(), Utc::now()).unwrap();
        assert!(service.get(&fresh.id).unwrap().is_some());
        assert!(service.get(&open.id).unwrap().is_none());
        for id in &applied {
            assert!(service.get(id).unwrap().is_some());
        }
        assert_eq!(service.list().unwrap().len(), 3);
    }

    #[test]
    fn apply_twice_declined_senders_and_undo() {
        let dir = tempfile::tempdir().unwrap();
        let service = TriagePlanService::new(dir.path(), None);
        assert_eq!(service.cap(), DEFAULT_MAX_PLANS);
        let plan = service.create(items(), Utc::now()).unwrap();
        assert_eq!(plan.items[0].n, 1);
        assert!(plan.id.starts_with("plan-") && plan.id.len() == 13);
        service.begin_apply(&plan.id).unwrap();
        assert_eq!(
            service.begin_apply(&plan.id).unwrap_err().to_string(),
            format!("Plan {} was already applying.", plan.id)
        );
        assert_eq!(
            service.begin_apply("plan-x").unwrap_err().to_string(),
            "No plan plan-x."
        );
        let undo = PlanUndo::Move {
            email_id: "Archive::1".into(),
            back_to: "INBOX".into(),
            extra: Map::new(),
        };
        let applied = vec![AppliedItem {
            n: 1,
            ok: true,
            error: None,
            undo: Some(undo),
            undone: None,
            not_undoable: None,
            extra: Map::new(),
        }];
        let senders = [
            "b@x.example".to_owned(),
            String::new(),
            "b@x.example".to_owned(),
        ];
        service
            .mark_applied(&plan.id, applied.clone(), &senders, Utc::now())
            .unwrap();
        assert_eq!(
            service.declined_senders().unwrap(),
            ["b@x.example".to_owned()].into()
        );
        assert_eq!(
            service
                .mark_undone(&plan.id, applied.clone())
                .unwrap()
                .status,
            PlanStatus::Applied
        );
        let mut done = applied;
        done[0].undone = Some(true);
        assert_eq!(
            service.mark_undone(&plan.id, done).unwrap().status,
            PlanStatus::Undone
        );
        let raw: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("triage-plans.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["plans"][0]["applied"][0]["undo"]["kind"], "move");
        assert_eq!(raw["plans"][0]["applied"][0]["undo"]["backTo"], "INBOX");
        assert_eq!(raw["plans"][0]["items"][0]["action"], "archive");
        assert_eq!(raw["declined"][0]["sender"], "b@x.example");
    }
}
