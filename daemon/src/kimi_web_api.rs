use crate::a2a_types::{PromptAcceptance, SessionInfo, SessionPage, Workspace};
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
        permission_mode: &str,
    ) -> Result<Value, String> {
        self.post(
            "/api/v1/sessions",
            json!({
                "title": title,
                "workspace_id": workspace_id,
                "agent_config": {"model": model, "permission_mode": permission_mode}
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
        // 已核实 API 形状：active（可空）+ queued 数组；找不到条目或条目
        // 不带可比对 content 时都拒绝认领，绝不盲目复用冲突的 prompt ID。
        let stored = std::iter::once(&data["active"])
            .chain(data["queued"].as_array().into_iter().flatten())
            .filter(|entry| !entry.is_null())
            .find(|entry| entry["prompt_id"].as_str() == Some(prompt_id))
            .ok_or_else(|| format!("{original_error}; no stored prompt {prompt_id} found"))?;
        let content = stored["content"].as_array().ok_or_else(|| {
            format!(
                "{original_error}; stored prompt {prompt_id} does not expose content for verification"
            )
        })?;
        let stored_texts: Vec<&str> = content
            .iter()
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
    ) -> Result<SessionPage, String> {
        let path = {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            query.append_pair("workspace_id", workspace_id);
            query.append_pair("archived", "false");
            query.append_pair("page_size", "100");
            if let Some(token) = page_token {
                query.append_pair("page_token", token);
            }
            format!("/api/v1/sessions?{}", query.finish())
        };
        let data = self.get(&path).await?;
        let items = self.parse_sessions(&data)?;
        Ok(SessionPage {
            total: data["total"].as_u64().unwrap_or(items.len() as u64),
            has_more: data["has_more"].as_bool().unwrap_or(false),
            next_page_token: data["next_page_token"]
                .as_str()
                .filter(|token| !token.is_empty())
                .map(str::to_string),
            items,
        })
    }

    pub async fn get_session(&self, session_id: &str) -> Result<Value, String> {
        self.get(&Self::encode_path(&["api", "v1", "sessions", session_id]))
            .await
    }

    pub async fn list_interactions(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::a2a_types::InteractionRequest>, String> {
        let path = Self::encode_path(&["api", "v1", "sessions", session_id, "interactions"]);
        let data = self.get(&path).await?;
        serde_json::from_value(json!(data["items"])).map_err(|e| e.to_string())
    }

    pub async fn respond_to_interaction(
        &self,
        session_id: &str,
        interaction_id: &str,
        response: Value,
    ) -> Result<crate::a2a_types::InteractionResponse, String> {
        Self::validate_interaction_response(&response)?;
        let path = Self::encode_path(&[
            "api",
            "v1",
            "sessions",
            session_id,
            "interactions",
            interaction_id,
        ]);
        self.post(&path, response)
            .await
            .and_then(|data| serde_json::from_value(data).map_err(|e| e.to_string()))
    }

    pub(crate) fn validate_interaction_response(response: &Value) -> Result<(), String> {
        match response["kind"].as_str() {
            Some("approval") => match response["decision"].as_str() {
                Some("approved") | Some("rejected") | Some("cancelled") => Ok(()),
                other => Err(format!(
                    "invalid approval decision: {other:?}; expected approved, rejected or cancelled"
                )),
            },
            Some("question") => {
                let answers = response["answers"]
                    .as_object()
                    .ok_or_else(|| "question response requires an answers object".to_string())?;
                if answers.is_empty() {
                    return Err("question response requires a non-empty answers object".to_string());
                }
                for (question_id, answer) in answers {
                    Self::validate_question_answer(question_id, answer)?;
                }
                Ok(())
            }
            other => Err(format!(
                "unknown interaction response kind: {other:?}; expected approval or question"
            )),
        }
    }

    fn validate_question_answer(question_id: &str, answer: &Value) -> Result<(), String> {
        let object = answer
            .as_object()
            .ok_or_else(|| format!("answer for question {question_id} must be an object"))?;
        let allowed_fields: &[&str] = match answer["kind"].as_str() {
            Some("single") => &["kind", "option_id"],
            Some("multi") => &["kind", "option_ids"],
            Some("other") => &["kind", "text"],
            Some("multi_with_other") => &["kind", "option_ids", "other_text"],
            Some("skipped") => &["kind"],
            other => {
                return Err(format!(
                    "invalid answer kind {other:?} for question {question_id}"
                ))
            }
        };
        for field in object.keys() {
            if !allowed_fields.contains(&field.as_str()) {
                return Err(format!(
                    "unexpected field {field:?} in answer for question {question_id}"
                ));
            }
        }
        let require_string = |field: &str| -> Result<(), String> {
            match answer[field].as_str() {
                Some(value) if !value.is_empty() => Ok(()),
                _ => Err(format!(
                    "answer for question {question_id} requires a non-empty string field {field:?}"
                )),
            }
        };
        let require_option_ids = || -> Result<(), String> {
            let valid = answer["option_ids"]
                .as_array()
                .map(|ids| !ids.is_empty() && ids.iter().all(|id| id.is_string()))
                .unwrap_or(false);
            if valid {
                Ok(())
            } else {
                Err(format!(
                    "answer for question {question_id} requires a non-empty string array field \"option_ids\""
                ))
            }
        };
        match answer["kind"].as_str() {
            Some("single") => require_string("option_id"),
            Some("multi") => require_option_ids(),
            Some("other") => require_string("text"),
            Some("multi_with_other") => {
                require_option_ids().and_then(|_| require_string("other_text"))
            }
            _ => Ok(()),
        }
    }

    pub async fn cancel_session(
        &self,
        session_id: &str,
        include_background: bool,
    ) -> Result<bool, String> {
        let path = format!(
            "{}:cancel",
            Self::encode_path(&["api", "v1", "sessions", session_id])
        );
        let data = self
            .post(
                &path,
                json!({"agent_id": "main", "include_background": include_background}),
            )
            .await?;
        data["cancelled"].as_bool().ok_or_else(|| {
            format!("Kimi Web cancel response is missing a boolean 'cancelled' field: {data}")
        })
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
        let page = runtime.block_on(async {
            KimiWebApi::new(&format!("http://127.0.0.1:{port}"), None)
                .list_sessions("wd_a_0123456789ab", None)
                .await
                .unwrap()
        });
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, 1);
        assert!(!page.has_more);
        assert!(page.next_page_token.is_none());
        assert_eq!(page.items[0].id, "s1");
        assert_eq!(page.items[0].workspace_id, "wd_a_0123456789ab");
        assert_eq!(page.items[0].title.as_deref(), Some("Existing"));
        assert_eq!(page.items[0].activity.as_deref(), Some("idle"));
        assert_eq!(page.items[0].url, "http://kimi/sessions/s1");
        thread.join().unwrap();
    }

    #[test]
    fn list_sessions_builds_url_when_missing() {
        let (base_url, _recorded) = spawn_recording_server(vec![
            r#"{"code":0,"msg":"ok","data":{"items":[{"id":"s9","workspace_id":"wd_1","title":null,"activity":null}],"total":1,"has_more":false}}"#.to_string(),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let page = runtime.block_on(async {
            KimiWebApi::new(&base_url, None)
                .list_sessions("wd_1", None)
                .await
                .unwrap()
        });
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].url, format!("{base_url}/sessions/s9"));
        assert!(page.items[0].title.is_none());
        assert!(page.items[0].pending_interaction.is_none());
        assert!(page.items[0].updated_at.is_none());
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
    fn list_sessions_surfaces_next_page_token_only_when_provided() {
        let (base_url, _recorded) = spawn_recording_server(vec![
            r#"{"code":0,"msg":"ok","data":{"items":[{"id":"s1","workspace_id":"wd_1","url":"http://kimi/sessions/s1"}],"total":5,"has_more":true,"next_page_token":"tok=&2"}}"#
                .to_string(),
            r#"{"code":0,"msg":"ok","data":{"items":[{"id":"s2","workspace_id":"wd_1","url":"http://kimi/sessions/s2"}],"total":5,"has_more":false}}"#
                .to_string(),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (first, last) = runtime.block_on(async {
            let api = KimiWebApi::new(&base_url, None);
            let first = api.list_sessions("wd_1", None).await.unwrap();
            let last = api.list_sessions("wd_1", Some("tok=&2")).await.unwrap();
            (first, last)
        });
        assert!(first.has_more);
        assert_eq!(first.next_page_token.as_deref(), Some("tok=&2"));
        assert_eq!(first.total, 5);
        assert!(!last.has_more);
        assert!(last.next_page_token.is_none());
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
                .create_session("wd_a_0123456789ab", "kimi-code/k3", "[A2A] task", "manual")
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
        // 已核实 API 形状：active（可空）+ queued 数组
        let (url, requests) = spawn_recording_server(vec![
            json_response(
                r#"{"code":40901,"msg":"ErrorPromptIdConflict: prompt task-1 already exists","data":null}"#,
            ),
            json_response(
                r#"{"code":0,"msg":"ok","data":{"active":null,"queued":[{"prompt_id":"task-1","status":"queued","content":[{"type":"text","text":"summarize the repo"}],"user_message_id":"um-1","turn_id":"turn-1"}]}}"#,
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
    fn put_prompt_conflict_adopts_active_entry_with_matching_content() {
        let (url, _requests) = spawn_recording_server(vec![
            json_response(
                r#"{"code":40901,"msg":"ErrorPromptIdConflict: prompt task-1 already exists","data":null}"#,
            ),
            json_response(
                r#"{"code":0,"msg":"ok","data":{"active":{"prompt_id":"task-1","status":"running","content":[{"type":"text","text":"summarize the repo"}],"user_message_id":"um-1","turn_id":"turn-7"},"queued":[]}}"#,
            ),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let acceptance = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .put_prompt("session-1", "task-1", "summarize the repo")
                .await
                .unwrap()
        });
        assert_eq!(acceptance.accepted_as, "existing");
        assert_eq!(acceptance.status, "running");
        assert_eq!(acceptance.turn_id.as_deref(), Some("turn-7"));
    }

    #[test]
    fn put_prompt_conflict_with_different_content_is_rejected() {
        let (url, requests) = spawn_recording_server(vec![
            json_response(
                r#"{"code":40901,"msg":"ErrorPromptIdConflict: prompt task-1 already exists","data":null}"#,
            ),
            json_response(
                r#"{"code":0,"msg":"ok","data":{"active":null,"queued":[{"prompt_id":"task-1","status":"queued","content":[{"type":"text","text":"something else"}]}]}}"#,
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
    fn put_prompt_conflict_without_verifiable_content_is_rejected() {
        // 条目不带 content 时无法证实同一份内容，宁可报错也不盲目认领
        let (url, requests) = spawn_recording_server(vec![
            json_response(
                r#"{"code":40901,"msg":"ErrorPromptIdConflict: prompt task-1 already exists","data":null}"#,
            ),
            json_response(
                r#"{"code":0,"msg":"ok","data":{"active":{"prompt_id":"task-1","status":"running"},"queued":[]}}"#,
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
            error.contains("content"),
            "error should flag the unverifiable content: {error}"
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
            json_response(r#"{"code":0,"msg":"ok","data":{"active":null,"queued":[]}}"#),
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
                .create_session("wd_1", "kimi-code/k3", "t", "manual")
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

    #[test]
    fn approval_details_are_not_reduced_to_a_type_string() {
        let (url, _) = spawn_recording_server(vec![json_response(
            r#"{"code":0,"data":{"items":[{"interaction_id":"i1","session_id":"s1","agent_id":"main","tool_call_id":"tc-1","kind":"approval","request":{"tool_name":"Bash","action":"run","tool_input_display":{"command":"nvidia-smi"},"expires_at":null}}]}}"#,
        )]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let interactions = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .list_interactions("s1")
                .await
                .unwrap()
        });
        assert_eq!(interactions.len(), 1);
        assert_eq!(interactions[0].interaction_id, "i1");
        assert_eq!(interactions[0].agent_id, "main");
        assert_eq!(interactions[0].tool_call_id.as_deref(), Some("tc-1"));
        assert_eq!(interactions[0].kind, "approval");
        assert_eq!(interactions[0].request["tool_name"], "Bash");
        assert_eq!(
            interactions[0].request["tool_input_display"]["command"],
            "nvidia-smi"
        );
    }

    #[test]
    fn approval_response_posts_full_body() {
        let (url, requests) = spawn_recording_server(vec![json_response(
            r#"{"code":0,"msg":"ok","data":{"outcome":"resolved"}}"#,
        )]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let response = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .respond_to_interaction(
                    "s1",
                    "i1",
                    json!({
                        "kind": "approval",
                        "decision": "approved",
                        "interaction_id": "i1",
                        "scope": "session",
                        "feedback": "looks safe",
                        "selected_label": "Allow once"
                    }),
                )
                .await
                .unwrap()
        });
        assert_eq!(response.outcome, "resolved");
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].url, "/api/v1/sessions/s1/interactions/i1");
        assert_eq!(requests[0].body["kind"], "approval");
        assert_eq!(requests[0].body["decision"], "approved");
        assert_eq!(requests[0].body["scope"], "session");
        assert_eq!(requests[0].body["feedback"], "looks safe");
        assert_eq!(requests[0].body["selected_label"], "Allow once");
    }

    #[test]
    fn approval_response_rejects_unknown_decision() {
        let (url, requests) = spawn_recording_server(vec![]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .respond_to_interaction(
                    "s1",
                    "i1",
                    json!({"kind": "approval", "decision": "maybe"}),
                )
                .await
                .unwrap_err()
        });
        assert!(
            error.contains("decision"),
            "error should name the invalid decision: {error}"
        );
        assert!(
            requests.lock().unwrap().is_empty(),
            "an invalid decision must not be sent"
        );
    }

    #[test]
    fn approval_response_accepts_rejected_and_cancelled_decisions() {
        let (url, requests) = spawn_recording_server(vec![
            json_response(r#"{"code":0,"msg":"ok","data":{"outcome":"resolved"}}"#),
            json_response(r#"{"code":0,"msg":"ok","data":{"outcome":"resolved"}}"#),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let api = KimiWebApi::new(&url, None);
            api.respond_to_interaction(
                "s1",
                "i1",
                json!({"kind": "approval", "decision": "rejected", "feedback": "too risky"}),
            )
            .await
            .unwrap();
            api.respond_to_interaction(
                "s1",
                "i2",
                json!({"kind": "approval", "decision": "cancelled"}),
            )
            .await
            .unwrap();
        });
        let requests = requests.lock().unwrap();
        assert_eq!(requests[0].body["decision"], "rejected");
        assert_eq!(requests[1].body["decision"], "cancelled");
    }

    #[test]
    fn question_response_posts_every_answer_shape() {
        let (url, requests) = spawn_recording_server(vec![
            json_response(r#"{"code":0,"msg":"ok","data":{"outcome":"resolved"}}"#),
            json_response(r#"{"code":0,"msg":"ok","data":{"outcome":"resolved"}}"#),
            json_response(r#"{"code":0,"msg":"ok","data":{"outcome":"resolved"}}"#),
            json_response(r#"{"code":0,"msg":"ok","data":{"outcome":"resolved"}}"#),
            json_response(r#"{"code":0,"msg":"ok","data":{"outcome":"resolved"}}"#),
        ]);
        let bodies = vec![
            json!({"kind":"question","answers":{"q1":{"kind":"single","option_id":"a"}}}),
            json!({"kind":"question","answers":{"q1":{"kind":"multi","option_ids":["a","b"]}}}),
            json!({"kind":"question","answers":{"q1":{"kind":"other","text":"free form"}}}),
            json!({"kind":"question","answers":{"q1":{"kind":"multi_with_other","option_ids":["a"],"other_text":"and more"}}}),
            json!({"kind":"question","answers":{"q1":{"kind":"skipped"}}}),
        ];
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let api = KimiWebApi::new(&url, None);
            for (index, body) in bodies.iter().enumerate() {
                api.respond_to_interaction("s1", &format!("i{index}"), body.clone())
                    .await
                    .unwrap();
            }
        });
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), bodies.len());
        for (index, body) in bodies.iter().enumerate() {
            assert_eq!(
                &requests[index].body, body,
                "answer shape {index} must be posted unchanged"
            );
        }
    }

    #[test]
    fn question_response_requires_answers_object() {
        let (url, requests) = spawn_recording_server(vec![]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let missing = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .respond_to_interaction("s1", "i1", json!({"kind": "question"}))
                .await
                .unwrap_err()
        });
        assert!(
            missing.contains("answers"),
            "error should name the missing answers: {missing}"
        );
        let not_object = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .respond_to_interaction("s1", "i1", json!({"kind": "question", "answers": "yes"}))
                .await
                .unwrap_err()
        });
        assert!(
            not_object.contains("answers"),
            "error should name the malformed answers: {not_object}"
        );
        assert!(
            requests.lock().unwrap().is_empty(),
            "a malformed question response must not be sent"
        );
    }

    #[test]
    fn question_response_rejects_unknown_answer_shape() {
        let (url, requests) = spawn_recording_server(vec![]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .respond_to_interaction(
                    "s1",
                    "i1",
                    json!({"kind": "question", "answers": {"q1": {"kind": "bogus"}}}),
                )
                .await
                .unwrap_err()
        });
        assert!(
            error.contains("bogus"),
            "error should name the unknown answer shape: {error}"
        );
        assert!(
            requests.lock().unwrap().is_empty(),
            "an unknown answer shape must not be sent"
        );
    }

    #[test]
    fn question_response_rejects_empty_answers() {
        let (url, requests) = spawn_recording_server(vec![]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .respond_to_interaction("s1", "i1", json!({"kind": "question", "answers": {}}))
                .await
                .unwrap_err()
        });
        assert!(
            error.contains("answers"),
            "error should name the empty answers: {error}"
        );
        assert!(
            requests.lock().unwrap().is_empty(),
            "empty answers must not be sent"
        );
    }

    #[test]
    fn question_response_rejects_missing_required_answer_fields() {
        let (url, requests) = spawn_recording_server(vec![]);
        let bodies = vec![
            json!({"kind":"question","answers":{"q1":{"kind":"single"}}}),
            json!({"kind":"question","answers":{"q1":{"kind":"multi","option_ids":"a"}}}),
            json!({"kind":"question","answers":{"q1":{"kind":"other"}}}),
            json!({"kind":"question","answers":{"q1":{"kind":"multi_with_other","option_ids":["a"]}}}),
            json!({"kind":"question","answers":{"q1":{"kind":"multi_with_other","other_text":"x"}}}),
        ];
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for body in bodies {
            let error = runtime.block_on(async {
                KimiWebApi::new(&url, None)
                    .respond_to_interaction("s1", "i1", body.clone())
                    .await
                    .unwrap_err()
            });
            assert!(
                error.contains("q1"),
                "error should name the malformed answer for {body}: {error}"
            );
        }
        assert!(
            requests.lock().unwrap().is_empty(),
            "answers missing required fields must not be sent"
        );
    }

    #[test]
    fn question_response_rejects_unexpected_answer_fields() {
        let (url, requests) = spawn_recording_server(vec![]);
        let bodies = vec![
            json!({"kind":"question","answers":{"q1":{"kind":"skipped","text":"x"}}}),
            json!({"kind":"question","answers":{"q1":{"kind":"single","option_id":"a","option_ids":["a"]}}}),
            json!({"kind":"question","answers":{"q1":{"kind":"single","option_id":"a","type":"single"}}}),
            json!({"kind":"question","answers":{"q1":{"kind":"other","text":"x","extra":1}}}),
        ];
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for body in bodies {
            let error = runtime.block_on(async {
                KimiWebApi::new(&url, None)
                    .respond_to_interaction("s1", "i1", body.clone())
                    .await
                    .unwrap_err()
            });
            assert!(
                error.contains("unexpected"),
                "error should flag the unexpected field for {body}: {error}"
            );
        }
        assert!(
            requests.lock().unwrap().is_empty(),
            "answers with unexpected fields must not be sent"
        );
    }

    #[test]
    fn respond_to_interaction_rejects_unknown_kind() {
        let (url, requests) = spawn_recording_server(vec![]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let error = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .respond_to_interaction("s1", "i1", json!({"kind": "note", "text": "hi"}))
                .await
                .unwrap_err()
        });
        assert!(
            error.contains("kind"),
            "error should name the unknown kind: {error}"
        );
        assert!(
            requests.lock().unwrap().is_empty(),
            "an unknown response kind must not be sent"
        );
    }

    #[test]
    fn cancel_session_returns_server_truth() {
        let (url, requests) = spawn_recording_server(vec![
            json_response(r#"{"code":0,"msg":"ok","data":{"cancelled":true}}"#),
            json_response(r#"{"code":0,"msg":"ok","data":{"cancelled":false}}"#),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (cancelled, refused) = runtime.block_on(async {
            let api = KimiWebApi::new(&url, None);
            let cancelled = api.cancel_session("s1", true).await.unwrap();
            let refused = api.cancel_session("s1", false).await.unwrap();
            (cancelled, refused)
        });
        assert!(cancelled, "cancelled=true must be reported as true");
        assert!(!refused, "cancelled=false must be reported as false");
        let requests = requests.lock().unwrap();
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].url, "/api/v1/sessions/s1:cancel");
        assert_eq!(requests[0].body["agent_id"], "main");
        assert_eq!(requests[0].body["include_background"], true);
        assert_eq!(requests[1].body["include_background"], false);
    }

    #[test]
    fn cancel_session_rejects_malformed_cancelled_field() {
        let (url, requests) = spawn_recording_server(vec![
            json_response(r#"{"code":0,"msg":"ok","data":{}}"#),
            json_response(r#"{"code":0,"msg":"ok","data":{"cancelled":"true"}}"#),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let missing = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .cancel_session("s1", true)
                .await
                .unwrap_err()
        });
        assert!(
            missing.contains("cancelled"),
            "error should name the missing field: {missing}"
        );
        let non_boolean = runtime.block_on(async {
            KimiWebApi::new(&url, None)
                .cancel_session("s1", true)
                .await
                .unwrap_err()
        });
        assert!(
            non_boolean.contains("cancelled"),
            "error should name the non-boolean field: {non_boolean}"
        );
        assert_eq!(
            requests.lock().unwrap().len(),
            2,
            "both malformed responses still reached the server"
        );
    }

    #[test]
    fn interaction_and_cancel_paths_are_percent_encoded() {
        let session_id = "sess/?# a";
        let interaction_id = "i/?# b";
        let encoded_session = "sess%2F%3F%23%20a";
        let encoded_interaction = "i%2F%3F%23%20b";
        let (url, requests) = spawn_recording_server(vec![
            json_response(r#"{"code":0,"msg":"ok","data":{"items":[]}}"#),
            json_response(r#"{"code":0,"msg":"ok","data":{"outcome":"resolved"}}"#),
            json_response(r#"{"code":0,"msg":"ok","data":{"cancelled":true}}"#),
        ]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let api = KimiWebApi::new(&url, None);
            api.list_interactions(session_id).await.unwrap();
            api.respond_to_interaction(
                session_id,
                interaction_id,
                json!({"kind": "approval", "decision": "approved"}),
            )
            .await
            .unwrap();
            api.cancel_session(session_id, false).await.unwrap();
        });
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests[0].url,
            format!("/api/v1/sessions/{encoded_session}/interactions")
        );
        assert_eq!(
            requests[1].url,
            format!("/api/v1/sessions/{encoded_session}/interactions/{encoded_interaction}")
        );
        assert_eq!(
            requests[2].url,
            format!("/api/v1/sessions/{encoded_session}:cancel")
        );
    }
}
