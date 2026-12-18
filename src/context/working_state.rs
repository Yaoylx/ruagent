//! Session working memory: a goal, optional free-form notes and ordered
//! todos. Updates are constructed on the small `WorkingState` itself and
//! published by ContextRuntime only when they actually changed something —
//! a no-op update never clones the whole ContextState, never writes the
//! file and never advances the revision.
use super::budget::Usage;
use serde::{Deserialize, Serialize};

pub(crate) const GOAL_NOTES_TOKEN_LIMIT: u64 = 2048;
pub(crate) const GOAL_NOTES_BYTE_LIMIT: usize = 16384;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TodoStatus {
    Open,
    Done,
    Dropped,
}

// No serde defaults anywhere in the persisted shape: every field the
// program writes is required on read, so a truncated or hand-edited file
// (or the legacy shape missing the slim keys) fails loudly instead of
// being silently filled with empty values. `before_delivery` is written
// unconditionally, so it is required too.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Todo {
    pub id: String,
    pub body: String,
    pub status: TodoStatus,
    pub before_delivery: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkingState {
    pub revision: u64,
    pub goal: String,
    pub notes: String,
    pub todos: Vec<Todo>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TodoUpdate {
    pub id: Option<String>,
    pub body: Option<String>,
    pub status: Option<TodoStatus>,
    pub before_delivery: Option<bool>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkingStateUpdate {
    pub goal: Option<String>,
    pub notes: Option<String>,
    pub todos: Option<Vec<TodoUpdate>>,
}

#[derive(Debug, Serialize)]
pub(crate) struct UpdateReport {
    pub revision: u64,
    pub changed: bool,
    pub replaced_fields: Vec<&'static str>,
    pub todos: Vec<TodoOutcome>,
}

#[derive(Debug, Serialize)]
pub(crate) struct TodoOutcome {
    pub id: String,
    pub created: bool,
    pub status: TodoStatus,
}

/// Serialized the same way `Usage::measure` sees it: the pair goal+notes
/// is the budgeted object.
fn goal_notes_value(goal: &str, notes: &str) -> serde_json::Value {
    serde_json::json!({"goal": goal, "notes": notes})
}

fn measure_goal_notes(goal: &str, notes: &str) -> Result<(u64, usize), String> {
    let usage = Usage::measure(
        &goal_notes_value(goal, notes),
        GOAL_NOTES_TOKEN_LIMIT,
        GOAL_NOTES_BYTE_LIMIT,
    )
    .map_err(|e| e.to_string())?;
    Ok((usage.estimated_tokens, usage.bytes))
}

impl WorkingState {
    /// Structural invariants only — no budget: loading, saving and
    /// exporting an over-budget state must always work (§2.3).
    pub(crate) fn validate(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for todo in &self.todos {
            if todo.id.is_empty() || !seen.insert(&todo.id) {
                return Err("InvalidArguments: todo requires stable ID and body".into());
            }
            if todo.body.trim().is_empty() {
                return Err("InvalidArguments: todo requires stable ID and body".into());
            }
        }
        Ok(())
    }

    /// Applies one update on a copy. Null leaves a field unchanged, `""`
    /// clears goal/notes; todos upsert by ID in request order. Nothing
    /// changing means `changed:false` and no revision bump.
    pub(crate) fn update(
        &self,
        update: WorkingStateUpdate,
    ) -> Result<(Self, UpdateReport), String> {
        let mut candidate = self.clone();
        let mut replaced_fields: Vec<&'static str> = Vec::new();
        if let Some(goal) = update.goal {
            candidate.goal = goal;
            replaced_fields.push("goal");
        }
        if let Some(notes) = update.notes {
            candidate.notes = notes;
            replaced_fields.push("notes");
        }
        let goal_notes_changed = !replaced_fields.is_empty();
        let mut outcomes = Vec::new();
        let mut seen_in_request = std::collections::HashSet::new();
        for todo in update.todos.unwrap_or_default() {
            match todo.id {
                Some(id) => {
                    if id.is_empty() {
                        return Err("InvalidArguments: todo id must be non-empty; omit it to create one with an automatic ID".into());
                    }
                    if !seen_in_request.insert(id.clone()) {
                        return Err(format!(
                            "InvalidArguments: duplicate todo id `{id}` in one update; nothing was applied"
                        ));
                    }
                    if let Some(body) = &todo.body
                        && body.is_empty()
                    {
                        return Err(
                            "InvalidArguments: todo body cannot be cleared; omit it to keep the existing body".into(),
                        );
                    }
                    match candidate
                        .todos
                        .iter_mut()
                        .find(|existing| existing.id == id)
                    {
                        Some(existing) => {
                            if let Some(body) = todo.body {
                                existing.body = body;
                            }
                            if let Some(status) = todo.status {
                                existing.status = status.clone();
                            }
                            if let Some(before_delivery) = todo.before_delivery {
                                existing.before_delivery = before_delivery;
                            }
                            if existing.body.trim().is_empty() {
                                return Err("InvalidArguments: todo body must be non-empty".into());
                            }
                            outcomes.push(TodoOutcome {
                                id,
                                created: false,
                                status: existing.status.clone(),
                            });
                        }
                        None => {
                            let body = todo
                                .body
                                .filter(|body| !body.trim().is_empty())
                                .ok_or_else(|| {
                                    "InvalidArguments: todo body is required and must be non-empty when creating".to_owned()
                                })?;
                            let status = todo.status.unwrap_or(TodoStatus::Open);
                            let before_delivery = todo.before_delivery.unwrap_or(false);
                            candidate.todos.push(Todo {
                                id: id.clone(),
                                body,
                                status: status.clone(),
                                before_delivery,
                            });
                            outcomes.push(TodoOutcome {
                                id,
                                created: true,
                                status,
                            });
                        }
                    }
                }
                None => {
                    let body = todo
                        .body
                        .filter(|body| !body.trim().is_empty())
                        .ok_or_else(|| {
                            "InvalidArguments: todo body is required and must be non-empty when creating".to_owned()
                        })?;
                    let id = uuid::Uuid::new_v4().to_string();
                    let status = todo.status.unwrap_or(TodoStatus::Open);
                    let before_delivery = todo.before_delivery.unwrap_or(false);
                    candidate.todos.push(Todo {
                        id: id.clone(),
                        body,
                        status: status.clone(),
                        before_delivery,
                    });
                    outcomes.push(TodoOutcome {
                        id,
                        created: true,
                        status,
                    });
                }
            }
        }
        candidate.validate()?;
        // Budget: checked only when this update touched goal or notes, and
        // only when the result grew — shrinking, clearing and todo-only
        // updates always go through, so nothing can wedge (§2.3).
        if goal_notes_changed {
            let before = measure_goal_notes(&self.goal, &self.notes)?;
            let after = measure_goal_notes(&candidate.goal, &candidate.notes)?;
            let over = after.0 > GOAL_NOTES_TOKEN_LIMIT || after.1 > GOAL_NOTES_BYTE_LIMIT;
            let grew = after.0 > before.0 || after.1 > before.1;
            if over && grew {
                return Err(format!(
                    "BudgetExceeded: goal+notes would be {} tokens / {} bytes (limit {} / {}); shorten or clear notes first",
                    after.0, after.1, GOAL_NOTES_TOKEN_LIMIT, GOAL_NOTES_BYTE_LIMIT
                ));
            }
        }
        let changed = candidate != *self;
        if changed {
            candidate.revision = self.revision.checked_add(1).ok_or("revision overflow")?;
        }
        let report = UpdateReport {
            revision: candidate.revision,
            changed,
            replaced_fields,
            todos: outcomes,
        };
        Ok((candidate, report))
    }
}

/// The pre-slim persisted shape: baseline types verbatim, their original
/// validation rules, and the one-way conversion. Everything here exists
/// only so `ContextState::load` can accept old v5 files (§2.5); no live
/// code produces this shape.
pub(crate) mod legacy {
    use super::{Todo, TodoStatus};
    use crate::context::budget::Usage;
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;

    #[derive(Clone, Debug, Default, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct LegacyModelState {
        pub(crate) goal_interpretation: String,
        pub(crate) beliefs: Vec<LegacyBelief>,
        pub(crate) claims_to_verify: Vec<LegacyClaim>,
        pub(crate) open_questions: Vec<LegacyQuestion>,
        pub(crate) next_actions: Vec<LegacyNextAction>,
    }

    #[derive(Clone, Debug, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct LegacyBelief {
        pub(crate) text: String,
        pub(crate) evidence_refs: Vec<String>,
        pub(crate) confidence: Option<String>,
        pub(crate) uncertainties: Vec<String>,
        pub(crate) refutation_conditions: Vec<String>,
    }
    #[derive(Clone, Debug, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct LegacyClaim {
        pub(crate) text: String,
        pub(crate) source_refs: Vec<String>,
        pub(crate) verification_needed: String,
    }
    #[derive(Clone, Debug, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct LegacyQuestion {
        pub(crate) text: String,
        pub(crate) source_refs: Vec<String>,
    }
    #[derive(Clone, Debug, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct LegacyNextAction {
        pub(crate) text: String,
        pub(crate) task_id: Option<String>,
        pub(crate) evidence_refs: Vec<String>,
    }

    #[derive(Clone, Debug, Deserialize, Serialize)]
    #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
    pub(crate) enum LegacyTodoWhen {
        TaskReturned { task_id: String },
        BeforeDelivery,
    }

    #[derive(Clone, Debug, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct LegacyTodo {
        pub(crate) id: String,
        pub(crate) body: String,
        pub(crate) status: TodoStatus,
        pub(crate) when: Option<LegacyTodoWhen>,
    }

    #[derive(Clone, Debug, Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    pub(crate) struct LegacyWorkingState {
        pub(crate) revision: u64,
        pub(crate) model_state: LegacyModelState,
        #[serde(default)]
        pub(crate) todos: BTreeMap<String, LegacyTodo>,
    }

    /// The old rules verbatim (baseline `WorkingState::validate`): the
    /// model_state budget, map key equals todo id, nonempty id and body,
    /// and a parseable task_returned delivery ref. Reference resolution
    /// was never part of it.
    pub(crate) fn validate_legacy(state: &LegacyWorkingState) -> Result<(), String> {
        if Usage::measure(&state.model_state, 2048, 16384)
            .map_err(|e| e.to_string())?
            .exceeded()
        {
            return Err("BudgetExceeded: merged model state exceeds 2048 tokens / 16 KiB".into());
        }
        for (id, todo) in &state.todos {
            if id != &todo.id || id.is_empty() || todo.body.trim().is_empty() {
                return Err("InvalidArguments: todo requires stable ID and body".into());
            }
            if let Some(LegacyTodoWhen::TaskReturned { task_id }) = &todo.when {
                crate::context::identity::ObjectRef::parse(&format!("t{task_id}/delivery"))?;
            }
        }
        Ok(())
    }

    fn joined(refs: &[String]) -> String {
        refs.join(", ")
    }

    /// One-way conversion into the new shape (§2.5.4): goal from
    /// goal_interpretation, every nonempty legacy structure concatenated
    /// into notes in a fixed order, todos in the map's key order with
    /// id/body/status byte-identical. Task-returned bindings become a
    /// notes line each.
    pub(crate) fn convert(state: LegacyWorkingState) -> super::WorkingState {
        let mut sections = Vec::new();
        if !state.model_state.beliefs.is_empty() {
            let mut block = String::from("[Legacy Beliefs]");
            for belief in &state.model_state.beliefs {
                block.push_str(&format!(
                    "\n- {} | evidence: {} | confidence: {} | uncertainties: {} | refuted if: {}",
                    belief.text,
                    joined(&belief.evidence_refs),
                    belief.confidence.as_deref().unwrap_or(""),
                    joined(&belief.uncertainties),
                    joined(&belief.refutation_conditions)
                ));
            }
            sections.push(block);
        }
        if !state.model_state.claims_to_verify.is_empty() {
            let mut block = String::from("[Legacy Claims to Verify]");
            for claim in &state.model_state.claims_to_verify {
                block.push_str(&format!(
                    "\n- {} | sources: {} | verification needed: {}",
                    claim.text,
                    joined(&claim.source_refs),
                    claim.verification_needed
                ));
            }
            sections.push(block);
        }
        if !state.model_state.open_questions.is_empty() {
            let mut block = String::from("[Legacy Open Questions]");
            for question in &state.model_state.open_questions {
                block.push_str(&format!(
                    "\n- {} | sources: {}",
                    question.text,
                    joined(&question.source_refs)
                ));
            }
            sections.push(block);
        }
        if !state.model_state.next_actions.is_empty() {
            let mut block = String::from("[Legacy Next Actions]");
            for action in &state.model_state.next_actions {
                block.push_str(&format!(
                    "\n- {} | task: {} | evidence: {}",
                    action.text,
                    action.task_id.as_deref().unwrap_or(""),
                    joined(&action.evidence_refs)
                ));
            }
            sections.push(block);
        }
        let mut todos = Vec::new();
        let mut triggers = Vec::new();
        for (_, todo) in state.todos {
            match &todo.when {
                Some(LegacyTodoWhen::BeforeDelivery) => {
                    todos.push(Todo {
                        id: todo.id,
                        body: todo.body,
                        status: todo.status,
                        before_delivery: true,
                    });
                }
                Some(LegacyTodoWhen::TaskReturned { task_id }) => {
                    triggers.push(format!(
                        "- todo {}: remind when task {} returns (this trigger is retired; the todo itself is kept unchanged)",
                        todo.id, task_id
                    ));
                    todos.push(Todo {
                        id: todo.id,
                        body: todo.body,
                        status: todo.status,
                        before_delivery: false,
                    });
                }
                None => {
                    todos.push(Todo {
                        id: todo.id,
                        body: todo.body,
                        status: todo.status,
                        before_delivery: false,
                    });
                }
            }
        }
        if !triggers.is_empty() {
            let mut block = String::from("[Legacy Todo Triggers]");
            for line in triggers {
                block.push('\n');
                block.push_str(&line);
            }
            sections.push(block);
        }
        super::WorkingState {
            revision: state.revision,
            goal: state.model_state.goal_interpretation,
            notes: sections.join("\n"),
            todos,
        }
    }
}
