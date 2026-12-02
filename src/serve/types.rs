//! Request and response types for the HTTP trigger server.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Body for `POST /lanes/{name}/trigger`.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct TriggerRequest {
    pub params: BTreeMap<String, serde_json::Value>,
    pub dry_run: bool,
}

/// Body for `POST /runs`.
#[derive(Debug, Deserialize)]
pub struct CreateRunRequest {
    pub lane: String,
    #[serde(default)]
    pub params: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub dry_run: bool,
}

/// Lifecycle state of a queued/executed lane run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
}

/// Response returned by `POST /lanes/{name}/trigger` and `POST /runs`.
#[derive(Debug, Clone, Serialize)]
pub struct TriggerResponse {
    pub id: String,
    pub lane: String,
    pub status: RunStatus,
    pub created_at_ms: u64,
}

/// Summary item returned in `GET /runs`.
#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    pub id: String,
    pub lane: String,
    pub status: RunStatus,
    pub created_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

/// Full run record returned by `GET /runs/{id}`.
#[derive(Debug, Clone, Serialize)]
pub struct RunDetail {
    pub id: String,
    pub lane: String,
    pub params: BTreeMap<String, String>,
    pub dry_run: bool,
    pub status: RunStatus,
    pub created_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub output: String,
    pub output_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Response returned by `GET /runs`.
#[derive(Debug, Clone, Serialize)]
pub struct RunsListResponse {
    pub runs: Vec<RunSummary>,
}

/// Response returned by `GET /health`.
#[derive(Debug, Clone, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub version: &'static str,
    pub queued: usize,
    pub running: usize,
}

/// Response returned by `GET /lanes`.
#[derive(Debug, Clone, Serialize)]
pub struct LanesResponse {
    pub lanes: Vec<LaneInfo>,
}

/// Public lane metadata exposed by `GET /lanes`.
#[derive(Debug, Clone, Serialize)]
pub struct LaneInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    pub params: BTreeMap<String, ParamInfo>,
}

/// Parameter specification metadata exposed by `GET /lanes`.
#[derive(Debug, Clone, Serialize)]
pub struct ParamInfo {
    #[serde(rename = "type")]
    pub param_type: String,
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Standard JSON error payload.
#[derive(Debug, Clone, Serialize)]
pub struct ErrorResponse {
    pub error: String,
    pub code: u16,
}
