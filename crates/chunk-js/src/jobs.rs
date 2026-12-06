use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ScheduleIntent {
    RunAt { id: Option<String>, at: i64, function: String, arguments: serde_json::Value },
    Cancel { id: String },
    Retry { id: String, at: i64, acknowledge_possible_effects: bool },
}
