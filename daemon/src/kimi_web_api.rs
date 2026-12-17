use crate::a2a_types::{SessionInfo, Workspace};
use serde_json::Value;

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

    async fn get(&self, path: &str) -> Result<Value, String> {
        let request = self.client.get(format!("{}{path}", self.base_url));
        let request = match self.token.as_deref() {
            Some(token) => request.bearer_auth(token),
            None => request,
        };
        let response = request.send().await.map_err(|e| e.to_string())?;
        let value: Value = response.json().await.map_err(|e| e.to_string())?;
        if value["code"].as_i64() != Some(0) {
            return Err(format!("Kimi Web {}: {}", value["code"], value["msg"]));
        }
        Ok(value["data"].clone())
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
        self.get(&format!("/api/v1/sessions/{session_id}")).await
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
        #[allow(dead_code)] // read by write-path tests in later tasks
        body: serde_json::Value,
        authorization: Option<String>,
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
}
