use crate::a2a_types::{PromptAcceptance, SessionInfo, Workspace};
use serde_json::{json, Value};

#[derive(Clone)]
pub struct KimiWebApi {
    client: reqwest::Client,
    base_url: String,
    token: Option<String>,
}

impl KimiWebApi {
    pub fn new(base_url: &str, token: Option<String>) -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: base_url.trim_end_matches('/').to_string(),
            token: token.filter(|t| !t.trim().is_empty()),
        }
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Value, String> {
        let request = match self.token.as_deref() {
            Some(token) => request.bearer_auth(token),
            None => request,
        };
        let response = request.send().await.map_err(|e| e.to_string())?;
        let status = response.status();
        let value: Value = match response.json().await {
            Ok(value) => value,
            Err(e) => return Err(format!("Kimi Web HTTP {status}: {e}")),
        };
        if value["code"].as_i64() != Some(0) {
            return Err(format!("Kimi Web {}: {}", value["code"], value["msg"]));
        }
        Ok(value["data"].clone())
    }

    fn encode_path(segments: &[&str]) -> String {
        let mut url = url::Url::parse("http://kimi.invalid").unwrap();
        {
            let mut path = url.path_segments_mut().unwrap();
            for segment in segments {
                path.push(segment);
            }
        }
        url.path().to_string()
    }

    async fn get(&self, path: &str) -> Result<Value, String> {
        self.send(self.client.get(format!("{}{path}", self.base_url)))
            .await
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        self.send(
            self.client
                .post(format!("{}{path}", self.base_url))
                .json(&body),
        )
        .await
    }

    async fn put(&self, path: &str, body: Value) -> Result<Value, String> {
        self.send(
            self.client
                .put(format!("{}{path}", self.base_url))
                .json(&body),
        )
        .await
    }

    pub async fn create_session(
        &self,
        workspace_id: &str,
        model: &str,
        title: &str,
    ) -> Result<Value, String> {
        self.post(
            "/api/v1/sessions",
            json!({
                "title": title,
                "workspace_id": workspace_id,
                "agent_config": {"model": model, "permission_mode": "manual"}
            }),
        )
        .await
    }

    pub async fn put_prompt(
        &self,
        session_id: &str,
        prompt_id: &str,
        text: &str,
    ) -> Result<PromptAcceptance, String> {
        let path = Self::encode_path(&["api", "v1", "sessions", session_id, "prompts", prompt_id]);
        let body = json!({
            "content": [{"type": "text", "text": text}],
            "delivery": "queue"
        });
        match self.put(&path, body).await {
            Ok(data) => serde_json::from_value(data).map_err(|e| e.to_string()),
            Err(error) if error.contains("PromptIdConflict") => {
                self.resolve_prompt_conflict(session_id, prompt_id, text, &error)
                    .await
            }
            Err(error) => Err(error),
        }
    }

    async fn resolve_prompt_conflict(
        &self,
        session_id: &str,
        prompt_id: &str,
        text: &str,
        original_error: &str,
    ) -> Result<PromptAcceptance, String> {
        let data = self
            .list_prompts(session_id)
            .await
            .map_err(|e| format!("{original_error}; failed to fetch stored prompts: {e}"))?;
        let stored = data["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| item["id"].as_str() == Some(prompt_id))
            .cloned()
            .ok_or_else(|| format!("{original_error}; no stored prompt {prompt_id} found"))?;
        let stored_texts: Vec<&str> = stored["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"].as_str() == Some("text"))
            .filter_map(|block| block["text"].as_str())
            .collect();
        if stored_texts != [text] {
            return Err(format!(
                "{original_error}; stored prompt {prompt_id} has different content"
            ));
        }
        Ok(PromptAcceptance {
            prompt_id: prompt_id.to_string(),
            user_message_id: stored["user_message_id"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            status: stored["status"].as_str().unwrap_or("queued").to_string(),
            accepted_as: "existing".to_string(),
            turn_id: stored["turn_id"].as_str().map(str::to_string),
        })
    }

    pub async fn list_prompts(&self, session_id: &str) -> Result<Value, String> {
        self.get(&Self::encode_path(&[
            "api", "v1", "sessions", session_id, "prompts",
        ]))
        .await
    }

    pub async fn list_turns(&self, session_id: &str) -> Result<Value, String> {
        self.get(&Self::encode_path(&[
            "api", "v1", "sessions", session_id, "agents", "main", "turns",
        ]))
        .await
    }

    pub async fn list_models(&self) -> Result<Vec<String>, String> {
        let data = self.get("/api/v1/models").await?;
        Ok(data["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["model"].as_str().map(str::to_string))
            .collect())
    }

    pub async fn list_workspaces(&self) -> Result<Vec<Workspace>, String> {
        let data = self.get("/api/v1/workspaces").await?;
        let items = data.get("items").cloned().unwrap_or(Value::Array(vec![]));
        serde_json::from_value(items).map_err(|e| e.to_string())
    }

    pub async fn list_sessions(
        &self,
        workspace_id: &str,
        page_token: Option<&str>,
    ) -> Result<Vec<SessionInfo>, String> {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("workspace_id", workspace_id);
        query.append_pair("archived", "false");
        query.append_pair("page_size", "100");
        if let Some(token) = page_token {
            query.append_pair("page_token", token);
        }
        let path = format!("/api/v1/sessions?{}", query.finish());
        let data = self.get(&path).await?;
        self.parse_sessions(&data)
    }

    pub async fn get_session(&self, session_id: &str) -> Result<Value, String> {
        self.get(&Self::encode_path(&["api", "v1", "sessions", session_id]))
            .await
    }

    fn parse_sessions(&self, data: &Value) -> Result<Vec<SessionInfo>, String> {
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut sessions = Vec::with_capacity(items.len());
        for mut item in items {
            let has_url = item
                .get("url")
                .and_then(Value::as_str)
                .map(|url| !url.is_empty())
                .unwrap_or(false);
            if !has_url {
                if !item.is_object() {
                    return Err(format!(
                        "Kimi Web session entry is not a JSON object: {item}"
                    ));
                }
                let object = item.as_object_mut().unwrap();
                let id = object
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                object.insert(
                    "url".to_string(),
                    Value::String(format!("{}/sessions/{id}", self.base_url)),
                );
            }
            sessions.push(serde_json::from_value(item).map_err(|e| e.to_string())?);
        }
        Ok(sessions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        url: String,
        body: serde_json::Value,
        authorization: Option<String>,
    }

    fn json_response(body: &str) -> String {
        body.to_string()
    }

    fn spawn_recording_server(
        responses: Vec<String>,
    ) -> (String, Arc<Mutex<Vec<RecordedRequest>>>) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = match server.server_addr() {
            tiny_http::ListenAddr::IP(addr) => addr.port(),
            _ => unreachable!(),
        };
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let output = recorded.clone();
        std::thread::spawn(move || {
            for response_body in responses {
                let mut request = server.recv().unwrap();
                let mut body = String::new();
                request.as_reader().read_to_string(&mut body).unwrap();
                let authorization = request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Authorization"))
                    .map(|h| h.value.as_str().to_string());
                output.lock().unwrap().push(RecordedRequest {
                    method: request.method().as_str().to_string(),
                    url: request.url().to_string(),
                    body: serde_json::from_str(&body).unwrap_or(serde_json::Value::Null),
                    authorization,
                });
                request
                    .respond(tiny_http::Response::from_string(response_body))
                    .unwrap();
            }
        });
        (format!("http://127.0.0.1:{port}"), recorded)
    }

    #[test]
    fn list_sessions_filters_by_workspace() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = match server.server_addr() {
            tiny_http::ListenAddr::IP(addr) => addr.port(),
            _ => unreachable!(),
        };
        let thread = std::thread::spawn(move || {
            let request = server.recv().unwrap();
            assert!(request.url().contains("workspace_id=wd_a_0123456789ab"));
            assert!(request.url().contains("archived=false"));
            assert!(!request.url().contains("cwd="));
            request.respond(tiny_http::Response::from_string(
                r#"{"code":0,"msg":"ok","data":{"items":[{"id":"s1","workspace_id":"wd_a_0123456789ab","title":"Existing","activity":"idle","url":"http://kimi/sessions/s1"}],"total":1,"has_more":false}}"#,
            )).unwrap();
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let sessions = runtime.block_on(async {
            KimiWebApi::new(&format!("http://127.0.0.1:{port}"), None)
                .list_sessions("wd_a_0123456789ab", None)
                .await
                .unwrap()
        });
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "s1");
        assert_eq!(sessions[0].workspace_id, "wd_a_0123456789ab");
        assert_eq!(sessions[0].title.as_deref(), Some("Existing"));
        assert_eq!(sessions[0].activity.as_deref(), Some("idle"));
        assert_eq!(sessions[0].url, "http://kimi/sessions/s1");
        thread.join().unwrap();
    }

    #[test]
    fn list_sessions_builds_url_when_missing() {
        let (base_url, _recorded) = spawn_recording_server(vec![
            r#"{"code":0,"msg":"ok","data":{"items":[{"id":"s9","workspace_id":"wd_1","title":null,"activity":null}],"total":1,"has_more":false}}"#.to_string(),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let sessions = runtime.block_on(async {
            KimiWebApi::new(&base_url, None)
                .list_sessions("wd_1", None)
                .await
                .unwrap()
        });
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].url, format!("{base_url}/sessions/s9"));
        assert!(sessions[0].title.is_none());
        assert!(sessions[0].pending_interaction.is_none());
        assert!(sessions[0].updated_at.is_none());
    }

    #[test]
    fn list_sessions_rejects_non_object_items() {
        let (base_url, _recorded) = spawn_recording_server(vec![
            r#"{"code":0,"msg":"ok","data":{"items":[{"id":"s1","workspace_id":"wd_1","url":"http://kimi/sessions/s1"},"oops"],"total":2,"has_more":false}}"#.to_string(),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime.block_on(async {
            KimiWebApi::new(&base_url, None)
                .list_sessions("wd_1", None)
                .await
                .unwrap_err()
        });
        assert!(
            error.contains("object"),
            "error should describe the malformed entry: {error}"
        );
    }

    #[test]
    fn list_sessions_encodes_page_token() {
        let (base_url, recorded) = spawn_recording_server(vec![
            r#"{"code":0,"msg":"ok","data":{"items":[],"total":0,"has_more":false}}"#.to_string(),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            KimiWebApi::new(&base_url, None)
                .list_sessions("wd_1", Some("tok=&next page"))
                .await
                .unwrap()
        });
        let requests = recorded.lock().unwrap();
        assert!(requests[0].url.contains("page_token=tok%3D%26next+page"));
    }

    #[test]
    fn list_workspaces_returns_items() {
        let (base_url, recorded) = spawn_recording_server(vec![
            r#"{"code":0,"msg":"ok","data":{"items":[{"id":"wd_1","root":"/home/u/proj","name":"proj","kind":"git","additional_dirs":["/tmp/extra"],"session_count":3,"last_opened_at":"2026-01-02T03:04:05Z"}],"total":1}}"#.to_string(),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let workspaces = runtime.block_on(async {
            KimiWebApi::new(&base_url, None)
                .list_workspaces()
                .await
                .unwrap()
        });
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].id, "wd_1");
        assert_eq!(workspaces[0].name, "proj");
        assert_eq!(workspaces[0].session_count, 3);
        assert_eq!(workspaces[0].additional_dirs, vec!["/tmp/extra"]);
        assert!(workspaces[0].last_opened_at.is_some());
        let requests = recorded.lock().unwrap();
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].url, "/api/v1/workspaces");
    }

    #[test]
    fn envelope_error_is_returned() {
        let (base_url, _recorded) = spawn_recording_server(vec![
            r#"{"code":401,"msg":"unauthorized","data":null}"#.to_string(),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime.block_on(async {
            KimiWebApi::new(&base_url, None)
                .list_workspaces()
                .await
                .unwrap_err()
        });
        assert!(error.contains("401"), "unexpected error: {error}");
        assert!(error.contains("unauthorized"), "unexpected error: {error}");
    }

    #[test]
    fn bearer_token_sent_when_configured() {
        let (base_url, recorded) = spawn_recording_server(vec![
            r#"{"code":0,"msg":"ok","data":{"items":[],"total":0}}"#.to_string(),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            KimiWebApi::new(&base_url, Some("secret-token".to_string()))
                .list_workspaces()
                .await
                .unwrap()
        });
        let requests = recorded.lock().unwrap();
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some("Bearer secret-token")
        );
    }

    #[test]
    fn no_authorization_header_without_token() {
        let (base_url, recorded) = spawn_recording_server(vec![
            r#"{"code":0,"msg":"ok","data":{"items":[],"total":0}}"#.to_string(),
            r#"{"code":0,"msg":"ok","data":{"items":[],"total":0}}"#.to_string(),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            KimiWebApi::new(&base_url, None)
                .list_workspaces()
                .await
                .unwrap();
            KimiWebApi::new(&base_url, Some(String::new()))
                .list_workspaces()
                .await
                .unwrap();
        });
        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].authorization.is_none());
        assert!(
            requests[1].authorization.is_none(),
            "empty token must not emit an Authorization header"
        );
    }

    #[test]
    fn get_session_hits_session_path() {
        let (base_url, recorded) = spawn_recording_server(vec![
            r#"{"code":0,"msg":"ok","data":{"id":"s1","workspace_id":"wd_1","title":"T"}}"#
                .to_string(),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let session = runtime.block_on(async {
            KimiWebApi::new(&base_url, None)
                .get_session("s1")
                .await
                .unwrap()
        });
        assert_eq!(session["id"], "s1");
        let requests = recorded.lock().unwrap();
        assert_eq!(requests[0].url, "/api/v1/sessions/s1");
    }

    #[test]
    fn create_session_uses_workspace_and_model() {
        let (url, requests) = spawn_recording_server(vec![json_response(
            r#"{"code":0,"data":{"id":"session-1","workspace_id":"wd_a_0123456789ab"}}"#,
        )]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let session = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .create_session("wd_a_0123456789ab", "kimi-code/k3", "[A2A] task")
                .await
                .unwrap()
        });
        assert_eq!(session["id"], "session-1");
        let requests = requests.lock().unwrap();
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].url, "/api/v1/sessions");
        assert_eq!(requests[0].body["workspace_id"], "wd_a_0123456789ab");
        assert_eq!(requests[0].body["agent_config"]["model"], "kimi-code/k3");
        assert_eq!(
            requests[0].body["agent_config"]["permission_mode"],
            "manual"
        );
        assert_eq!(requests[0].body["title"], "[A2A] task");
        assert!(requests[0].body.get("cwd").is_none());
        assert!(requests[0].body["metadata"].get("cwd").is_none());
    }

    #[test]
    fn put_prompt_uses_caller_id_and_queue_delivery() {
        let (url, requests) = spawn_recording_server(vec![json_response(
            r#"{"code":0,"msg":"ok","data":{"prompt_id":"task-1","user_message_id":"um-1","status":"queued","accepted_as":"new","turn_id":null}}"#,
        )]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let acceptance = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .put_prompt("session-1", "task-1", "summarize the repo")
                .await
                .unwrap()
        });
        assert_eq!(acceptance.prompt_id, "task-1");
        assert_eq!(acceptance.user_message_id, "um-1");
        assert_eq!(acceptance.status, "queued");
        assert_eq!(acceptance.accepted_as, "new");
        assert_eq!(acceptance.turn_id, None);
        let requests = requests.lock().unwrap();
        assert_eq!(requests[0].method, "PUT");
        assert_eq!(requests[0].url, "/api/v1/sessions/session-1/prompts/task-1");
        assert_eq!(requests[0].body["content"][0]["type"], "text");
        assert_eq!(requests[0].body["content"][0]["text"], "summarize the repo");
        assert_eq!(requests[0].body["delivery"], "queue");
    }

    #[test]
    fn put_prompt_conflict_retry_with_identical_content_succeeds() {
        let (url, requests) = spawn_recording_server(vec![
            json_response(
                r#"{"code":40901,"msg":"ErrorPromptIdConflict: prompt task-1 already exists","data":null}"#,
            ),
            json_response(
                r#"{"code":0,"msg":"ok","data":{"items":[{"id":"task-1","content":[{"type":"text","text":"summarize the repo"}],"user_message_id":"um-1","status":"queued","turn_id":"turn-1"}],"total":1}}"#,
            ),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let acceptance = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .put_prompt("session-1", "task-1", "summarize the repo")
                .await
                .unwrap()
        });
        assert_eq!(acceptance.prompt_id, "task-1");
        assert_eq!(acceptance.user_message_id, "um-1");
        assert_eq!(acceptance.status, "queued");
        assert_eq!(acceptance.accepted_as, "existing");
        assert_eq!(acceptance.turn_id.as_deref(), Some("turn-1"));
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].method, "GET");
        assert_eq!(requests[1].url, "/api/v1/sessions/session-1/prompts");
    }

    #[test]
    fn put_prompt_conflict_with_different_content_is_rejected() {
        let (url, requests) = spawn_recording_server(vec![
            json_response(
                r#"{"code":40901,"msg":"ErrorPromptIdConflict: prompt task-1 already exists","data":null}"#,
            ),
            json_response(
                r#"{"code":0,"msg":"ok","data":{"items":[{"id":"task-1","content":[{"type":"text","text":"something else"}]}],"total":1}}"#,
            ),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .put_prompt("session-1", "task-1", "summarize the repo")
                .await
                .unwrap_err()
        });
        assert!(
            error.contains("different content"),
            "error should flag the content mismatch: {error}"
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
    }

    #[test]
    fn put_prompt_conflict_without_stored_prompt_is_rejected() {
        let (url, _requests) = spawn_recording_server(vec![
            json_response(
                r#"{"code":40901,"msg":"ErrorPromptIdConflict: prompt task-1 already exists","data":null}"#,
            ),
            json_response(r#"{"code":0,"msg":"ok","data":{"items":[],"total":0}}"#),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .put_prompt("session-1", "task-1", "summarize the repo")
                .await
                .unwrap_err()
        });
        assert!(
            error.contains("no stored prompt"),
            "error should flag the missing stored prompt: {error}"
        );
    }

    #[test]
    fn put_prompt_other_envelope_error_is_not_retried() {
        let (url, requests) = spawn_recording_server(vec![json_response(
            r#"{"code":500,"msg":"session is busy","data":null}"#,
        )]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .put_prompt("session-1", "task-1", "summarize the repo")
                .await
                .unwrap_err()
        });
        assert!(error.contains("500"), "unexpected error: {error}");
        assert!(
            error.contains("session is busy"),
            "unexpected error: {error}"
        );
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "non-conflict errors must not trigger a lookup"
        );
    }

    #[test]
    fn list_prompts_and_list_turns_hit_expected_paths() {
        let (url, requests) = spawn_recording_server(vec![
            json_response(r#"{"code":0,"msg":"ok","data":{"items":[],"total":0}}"#),
            json_response(r#"{"code":0,"msg":"ok","data":{"items":[],"total":0}}"#),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let api = KimiWebApi::new(&url, None);
            api.list_prompts("session-1").await.unwrap();
            api.list_turns("session-1").await.unwrap();
        });
        let requests = requests.lock().unwrap();
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].url, "/api/v1/sessions/session-1/prompts");
        assert_eq!(requests[1].method, "GET");
        assert_eq!(
            requests[1].url,
            "/api/v1/sessions/session-1/agents/main/turns"
        );
    }

    #[test]
    fn list_models_returns_model_names() {
        let (url, requests) = spawn_recording_server(vec![json_response(
            r#"{"code":0,"msg":"ok","data":{"items":[{"model":"kimi-code/k3","label":"K3"},{"model":"kimi-code/k2"},{"label":"no model field"}]}}"#,
        )]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let models =
            runtime.block_on(async { KimiWebApi::new(&url, None).list_models().await.unwrap() });
        assert_eq!(models, vec!["kimi-code/k3", "kimi-code/k2"]);
        let requests = requests.lock().unwrap();
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].url, "/api/v1/models");
    }

    #[test]
    fn create_session_surfaces_http_errors() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = match server.server_addr() {
            tiny_http::ListenAddr::IP(addr) => addr.port(),
            _ => unreachable!(),
        };
        let thread = std::thread::spawn(move || {
            let request = server.recv().unwrap();
            request
                .respond(tiny_http::Response::from_string("gateway exploded").with_status_code(502))
                .unwrap();
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime.block_on(async {
            KimiWebApi::new(&format!("http://127.0.0.1:{port}"), None)
                .create_session("wd_1", "kimi-code/k3", "t")
                .await
                .unwrap_err()
        });
        assert!(
            error.contains("502"),
            "error should carry the HTTP status: {error}"
        );
        thread.join().unwrap();
    }

    #[test]
    fn dynamic_ids_are_percent_encoded_in_request_paths() {
        let session_id = "sess/?# a";
        let prompt_id = "task/?# b";
        let encoded_session = "sess%2F%3F%23%20a";
        let encoded_prompt = "task%2F%3F%23%20b";
        let (url, requests) = spawn_recording_server(vec![
            json_response(
                r#"{"code":0,"msg":"ok","data":{"prompt_id":"task/?# b","user_message_id":"um-1","status":"queued","accepted_as":"new","turn_id":null}}"#,
            ),
            json_response(r#"{"code":0,"msg":"ok","data":{"items":[],"total":0}}"#),
            json_response(r#"{"code":0,"msg":"ok","data":{"items":[],"total":0}}"#),
            json_response(r#"{"code":0,"msg":"ok","data":{"id":"sess/?# a"}}"#),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let api = KimiWebApi::new(&url, None);
            api.put_prompt(session_id, prompt_id, "hello")
                .await
                .unwrap();
            api.list_prompts(session_id).await.unwrap();
            api.list_turns(session_id).await.unwrap();
            api.get_session(session_id).await.unwrap();
        });
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests[0].url,
            format!("/api/v1/sessions/{encoded_session}/prompts/{encoded_prompt}")
        );
        assert_eq!(
            requests[1].url,
            format!("/api/v1/sessions/{encoded_session}/prompts")
        );
        assert_eq!(
            requests[2].url,
            format!("/api/v1/sessions/{encoded_session}/agents/main/turns")
        );
        assert_eq!(
            requests[3].url,
            format!("/api/v1/sessions/{encoded_session}")
        );
    }
}
