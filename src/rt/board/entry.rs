//! v1 `core/schemas.py` `TaskEntry` (line 229) serde shape.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Persistent task queue entry. Unknown fields are preserved in `extra` so
/// rewriting a row does not drop data written by another process.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TaskEntry {
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub ts: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub original_instruction: String,
    #[serde(default)]
    pub assignee: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub relay_chain: Vec<String>,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub meta: Map<String, Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl TaskEntry {
    pub fn from_json(raw: &str) -> anyhow::Result<Self> {
        Ok(serde_json::from_str(raw)?)
    }

    pub fn to_json(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    pub fn from_event(event: &Map<String, Value>) -> anyhow::Result<Self> {
        let mut obj = event.clone();
        obj.remove("_event");
        Ok(serde_json::from_value(Value::Object(obj))?)
    }

    /// Project an owner's entry for a viewer (`_visible_entry`).
    pub fn visible(mut self, viewer: &str, owner: &str, task_id: &str) -> Self {
        if owner != viewer {
            let original_task_id = self.task_id.clone();
            let original_status = self.status.clone();
            self.meta
                .insert("delegated_to".into(), Value::String(owner.to_string()));
            self.meta
                .insert("delegated_task_id".into(), Value::String(original_task_id));
            self.meta
                .insert("delegated_status".into(), Value::String(original_status));
            self.task_id = task_id.to_string();
            if self.status == "pending" || self.status == "in_progress" {
                self.status = "delegated".into();
            }
        }
        self
    }
}
