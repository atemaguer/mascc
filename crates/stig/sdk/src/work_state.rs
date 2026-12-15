//! Typed state views. Keep open sets of names as strings for forward compatibility.
use serde::Deserialize;
use serde_json::{Map, Value};

/// A state row from `Mascc::typed_state`. Optional fields can be unknown or private.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkState {
    pub level: String,
    pub work: StateWork,
    pub status: Option<String>,
    pub target: Option<String>,
    pub head: Option<String>,
    pub target_tip: Option<String>,
    pub behind: Option<StateBehind>,
    pub ahead: Option<StateAhead>,
    pub fits: Option<StateFits>,
    pub landing: StateLanding,
    pub lander: StateLander,
    pub as_of: StateAsOf,
    pub unknown: Vec<String>,
    #[serde(default)]
    pub private: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateWork {
    pub txn: Option<i64>,
    pub session: Option<String>,
    pub agent: Option<String>,
    pub owner: Option<String>,
    pub branch: Option<String>,
    pub workspace: Option<String>,
    pub workspace_name: Option<String>,
    pub task: Option<String>,
    pub published: Option<bool>,
    pub summary: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateBehind {
    pub count: u64,
    pub by: Vec<String>,
    pub commits: Vec<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateAhead {
    pub count: u64,
    pub commits: Vec<Value>,
    pub file_count: u64,
    pub files: Vec<String>,
    pub uncommitted: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateFits {
    pub clean: bool,
    pub units: Vec<Value>,
    pub at: Value,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateLanding {
    pub status: String,
    pub sentence: Option<String>,
    pub commit: Option<String>,
    pub at: Option<i64>,
    pub since: Option<i64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateLander {
    pub by: String,
    pub when: Option<String>,
    pub policy: Option<String>,
    pub how: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateAsOf {
    pub revision: Option<u64>,
    pub fetched_at: Option<i64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}
