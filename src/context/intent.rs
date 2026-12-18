use super::state::ContextState;
use super::working_state::TodoStatus;
use serde_json::{Value, json};

impl ContextState {
    /// Open before-delivery todos in storage order: the notification a
    /// final answer gets while they are still open. The task_returned
    /// trigger no longer exists; delivery-bound todos are the only kind.
    pub(super) fn pending_delivery_intents(&self) -> Vec<Value> {
        self.working_state
            .todos
            .iter()
            .filter(|todo| todo.status == TodoStatus::Open && todo.before_delivery)
            .map(|todo| {
                json!({"ref":format!("todo/{}",todo.id),"body":todo.body,"status":"仍待处理"})
            })
            .collect()
    }
}
