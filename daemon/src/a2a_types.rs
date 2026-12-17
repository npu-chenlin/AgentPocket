use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const A2A_PORT: u16 = 48721;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub root: String,
    pub name: String,
    pub kind: String,
    pub additional_dirs: Vec<String>,
    pub session_count: u64,
    pub last_opened_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub workspace_id: String,
    pub title: Option<String>,
    pub activity: Option<String>,
    pub pending_interaction: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionPage {
    pub items: Vec<SessionInfo>,
    pub total: u64,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_page_token: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRef {
    pub server: String,
    pub workspace_id: String,
    pub task_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptAcceptance {
    pub prompt_id: String,
    pub user_message_id: String,
    pub status: String,
    pub accepted_as: String,
    pub turn_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InteractionRequest {
    pub interaction_id: String,
    pub agent_id: String,
    pub tool_call_id: Option<String>,
    pub kind: String,
    pub request: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InteractionResponse {
    pub outcome: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_page_omits_next_page_token_unless_present() {
        let page = SessionPage {
            items: vec![],
            total: 0,
            has_more: false,
            next_page_token: None,
        };
        let json = serde_json::to_value(&page).unwrap();
        assert_eq!(json["total"], 0);
        assert_eq!(json["has_more"], false);
        assert!(
            json.get("next_page_token").is_none(),
            "absent token must not be serialized: {json}"
        );
        let page = SessionPage {
            has_more: true,
            next_page_token: Some("tok2".to_string()),
            ..page
        };
        let json = serde_json::to_value(&page).unwrap();
        assert_eq!(json["next_page_token"], "tok2");
    }

    #[test]
    fn task_ref_round_trip_keeps_tenant() {
        let input = TaskRef {
            server: "gpu-b".into(),
            workspace_id: "wd_project_0123456789ab".into(),
            task_id: "task-1".into(),
        };
        let json = serde_json::to_string(&input).unwrap();
        let output: TaskRef = serde_json::from_str(&json).unwrap();
        assert_eq!(output, input);
        assert_eq!(output.workspace_id, "wd_project_0123456789ab");
    }
}
