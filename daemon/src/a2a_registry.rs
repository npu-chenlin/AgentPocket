use crate::a2a_types::{SessionPage, Workspace};
use crate::kimi_web_api::KimiWebApi;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::sync::{Arc, RwLock};

pub const EXT_WORKSPACES_URI: &str = "urn:agentpocket:workspaces:1";
pub const EXT_KIMI_CONTEXT_URI: &str = "urn:agentpocket:kimi-context:1";
pub const EXT_INTERACTIONS_URI: &str = "urn:agentpocket:interactions:1";

#[derive(Clone)]
pub struct WorkspaceRegistry {
    api: KimiWebApi,
    public_base_url: String,
    workspaces: Arc<RwLock<Vec<Workspace>>>,
}

impl WorkspaceRegistry {
    pub fn new(api: KimiWebApi, public_base_url: String) -> Self {
        Self {
            api,
            public_base_url: public_base_url.trim_end_matches('/').to_string(),
            workspaces: Arc::new(RwLock::new(Vec::new())),
        }
    }

    pub fn card_for(workspace: &Workspace, public_base_url: &str) -> a2a::AgentCard {
        let base = public_base_url.trim_end_matches('/');
        let interface = |path: &str, binding: &str| a2a::AgentInterface {
            url: format!("{base}{path}"),
            protocol_binding: binding.to_string(),
            protocol_version: "1.0".to_string(),
            tenant: Some(workspace.id.clone()),
        };
        let extension = |uri: &str, description: &str| a2a::AgentExtension {
            uri: uri.to_string(),
            description: Some(description.to_string()),
            required: Some(false),
            params: None,
        };
        a2a::AgentCard {
            name: format!("AgentPocket Kimi workspace: {}", workspace.name),
            description: format!(
                "Kimi Code agent sessions scoped to workspace {} ({})",
                workspace.name, workspace.id
            ),
            version: "1.0.0".to_string(),
            supported_interfaces: vec![
                interface("/a2a/v1", "JSONRPC"),
                interface("/a2a/rest", "HTTP+JSON"),
            ],
            capabilities: a2a::AgentCapabilities {
                streaming: Some(true),
                push_notifications: Some(true),
                extensions: Some(vec![
                    extension(EXT_WORKSPACES_URI, "Kimi workspace catalog and tenancy"),
                    extension(EXT_KIMI_CONTEXT_URI, "Kimi session and turn context"),
                    extension(
                        EXT_INTERACTIONS_URI,
                        "Kimi approval and question interactions",
                    ),
                ]),
                extended_agent_card: None,
            },
            default_input_modes: vec!["text/plain".to_string(), "application/json".to_string()],
            default_output_modes: vec!["text/plain".to_string(), "application/json".to_string()],
            skills: vec![a2a::AgentSkill {
                id: "kimi-coding".to_string(),
                name: format!("Kimi coding agent ({})", workspace.name),
                description: "Runs Kimi Code agent turns inside this workspace".to_string(),
                tags: vec!["kimi".to_string(), "coding".to_string()],
                examples: None,
                input_modes: None,
                output_modes: None,
                security_requirements: None,
            }],
            provider: Some(a2a::AgentProvider {
                organization: "AgentPocket".to_string(),
                url: "https://github.com/AgentPocket".to_string(),
            }),
            documentation_url: Some(format!("{base}/agentpocket/v1/doc")),
            icon_url: None,
            security_schemes: None,
            security_requirements: None,
            signatures: None,
        }
    }

    pub async fn refresh(&self) -> Result<Vec<Workspace>, String> {
        let workspaces = self.api.list_workspaces().await?;
        *self.workspaces.write().expect("workspaces lock") = workspaces.clone();
        Ok(workspaces)
    }

    pub fn card(&self, workspace_id: &str) -> Option<a2a::AgentCard> {
        self.workspaces
            .read()
            .expect("workspaces lock")
            .iter()
            .find(|workspace| workspace.id == workspace_id)
            .map(|workspace| Self::card_for(workspace, &self.public_base_url))
    }

    pub fn default_card(&self) -> Option<a2a::AgentCard> {
        self.workspaces
            .read()
            .expect("workspaces lock")
            .iter()
            .max_by_key(|workspace| workspace.last_opened_at)
            .map(|workspace| Self::card_for(workspace, &self.public_base_url))
    }

    pub fn workspaces(&self) -> Vec<Workspace> {
        self.workspaces.read().expect("workspaces lock").clone()
    }

    pub async fn sessions(
        &self,
        workspace_id: &str,
        page_token: Option<&str>,
    ) -> Result<SessionPage, String> {
        self.refresh().await?;
        if !self.workspaces().iter().any(|w| w.id == workspace_id) {
            return Err(format!("unknown workspace: {workspace_id}"));
        }
        self.api.list_sessions(workspace_id, page_token).await
    }
}

#[derive(Deserialize)]
struct SessionsQuery {
    page_token: Option<String>,
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

async fn list_workspaces(State(registry): State<WorkspaceRegistry>) -> Response {
    match registry.refresh().await {
        Ok(workspaces) => {
            Json(json!({"items": workspaces, "total": workspaces.len()})).into_response()
        }
        Err(error) => error_response(StatusCode::BAD_GATEWAY, &error),
    }
}

async fn list_workspace_sessions(
    State(registry): State<WorkspaceRegistry>,
    Path(workspace_id): Path<String>,
    Query(query): Query<SessionsQuery>,
) -> Response {
    match registry
        .sessions(&workspace_id, query.page_token.as_deref())
        .await
    {
        Ok(page) => Json(page).into_response(),
        Err(error) if error.starts_with("unknown workspace") => {
            error_response(StatusCode::NOT_FOUND, &error)
        }
        Err(error) => error_response(StatusCode::BAD_GATEWAY, &error),
    }
}

async fn default_agent_card(State(registry): State<WorkspaceRegistry>) -> Response {
    if let Err(error) = registry.refresh().await {
        return error_response(StatusCode::BAD_GATEWAY, &error);
    }
    match registry.default_card() {
        Some(card) => Json(card).into_response(),
        None => error_response(StatusCode::NOT_FOUND, "no workspace registered"),
    }
}

async fn workspace_agent_card(
    State(registry): State<WorkspaceRegistry>,
    Path(workspace_id): Path<String>,
) -> Response {
    if let Err(error) = registry.refresh().await {
        return error_response(StatusCode::BAD_GATEWAY, &error);
    }
    match registry.card(&workspace_id) {
        Some(card) => Json(card).into_response(),
        None => error_response(
            StatusCode::NOT_FOUND,
            &format!("unknown workspace: {workspace_id}"),
        ),
    }
}

async fn agent_doc() -> Response {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/markdown; charset=utf-8",
        )],
        crate::agent_doc::AGENT_DOC,
    )
        .into_response()
}

pub fn router(registry: WorkspaceRegistry) -> Router {
    Router::new()
        .route("/agentpocket/v1/doc", get(agent_doc))
        .route("/agentpocket/v1/workspaces", get(list_workspaces))
        .route(
            "/agentpocket/v1/workspaces/{id}/sessions",
            get(list_workspace_sessions),
        )
        .route("/.well-known/agent-card.json", get(default_agent_card))
        .route(
            "/workspaces/{id}/.well-known/agent-card.json",
            get(workspace_agent_card),
        )
        .with_state(registry)
}

#[cfg(test)]
mod tests {
    use super::WorkspaceRegistry;
    use crate::a2a_types::Workspace;
    use crate::kimi_web_api::KimiWebApi;
    use std::sync::{Arc, Mutex};

    fn workspace(id: &str, name: &str) -> Workspace {
        Workspace {
            id: id.to_string(),
            root: "/srv/project".to_string(),
            name: name.to_string(),
            kind: "git".to_string(),
            additional_dirs: vec![],
            session_count: 0,
            last_opened_at: None,
        }
    }

    fn workspace_opened_at(id: &str, name: &str, opened: &str) -> Workspace {
        Workspace {
            last_opened_at: Some(chrono::DateTime::parse_from_rfc3339(opened).unwrap().into()),
            ..workspace(id, name)
        }
    }

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        url: String,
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
                output.lock().unwrap().push(RecordedRequest {
                    method: request.method().as_str().to_string(),
                    url: request.url().to_string(),
                });
                request
                    .respond(tiny_http::Response::from_string(response_body))
                    .unwrap();
            }
        });
        (format!("http://127.0.0.1:{port}"), recorded)
    }

    fn registry_for(base_url: &str) -> WorkspaceRegistry {
        WorkspaceRegistry::new(
            KimiWebApi::new(base_url, None),
            "http://100.64.0.2:48721".to_string(),
        )
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Runtime::new().unwrap()
    }

    const WORKSPACES_BODY: &str = r#"{"code":0,"msg":"ok","data":{"items":[
        {"id":"wd_a_0123456789ab","root":"/srv/a","name":"Project A","kind":"git","additional_dirs":[],"session_count":2,"last_opened_at":"2026-01-02T03:04:05Z"},
        {"id":"wd_b_0123456789ab","root":"/srv/b","name":"Project B","kind":"git","additional_dirs":[],"session_count":1,"last_opened_at":"2026-02-03T04:05:06Z"}
    ],"total":2}}"#;

    #[test]
    fn workspace_card_declares_tenant_bindings_and_extensions() {
        let workspace = workspace("wd_a_0123456789ab", "Project A");
        let card = WorkspaceRegistry::card_for(&workspace, "http://100.64.0.2:48721");
        assert_eq!(card.supported_interfaces[0].protocol_version, "1.0");
        assert_eq!(
            card.supported_interfaces[0].tenant.as_deref(),
            Some("wd_a_0123456789ab")
        );
        assert_eq!(card.capabilities.streaming, Some(true));
        assert_eq!(card.capabilities.push_notifications, Some(true));
        assert!(card
            .capabilities
            .extensions
            .iter()
            .flatten()
            .any(|ext| ext.uri == "urn:agentpocket:workspaces:1"));
        assert!(card
            .capabilities
            .extensions
            .iter()
            .flatten()
            .any(|ext| ext.uri == "urn:agentpocket:kimi-context:1"));
        assert!(card
            .capabilities
            .extensions
            .iter()
            .flatten()
            .any(|ext| ext.uri == "urn:agentpocket:interactions:1"));
        assert!(card
            .supported_interfaces
            .iter()
            .any(|i| i.protocol_binding == "JSONRPC"));
        assert!(card
            .supported_interfaces
            .iter()
            .any(|i| i.protocol_binding == "HTTP+JSON"));
        assert_eq!(
            card.documentation_url.as_deref(),
            Some("http://100.64.0.2:48721/agentpocket/v1/doc")
        );
    }

    #[test]
    fn workspace_card_advertises_only_supported_modes_and_no_credentials() {
        let workspace = workspace("wd_a_0123456789ab", "Project A");
        let card = WorkspaceRegistry::card_for(&workspace, "http://100.64.0.2:48721/");
        assert_eq!(
            card.default_input_modes,
            vec!["text/plain".to_string(), "application/json".to_string()]
        );
        assert_eq!(
            card.default_output_modes,
            vec!["text/plain".to_string(), "application/json".to_string()]
        );
        assert!(card
            .supported_interfaces
            .iter()
            .any(|i| i.url == "http://100.64.0.2:48721/a2a/v1"));
        assert!(card
            .supported_interfaces
            .iter()
            .any(|i| i.url == "http://100.64.0.2:48721/a2a/rest"));
        let json = serde_json::to_string(&card).unwrap();
        assert!(
            !json.contains("secret"),
            "card must not leak credentials: {json}"
        );
        assert!(
            !json.contains("/srv/project"),
            "card must not leak the workspace filesystem root: {json}"
        );
    }

    #[test]
    fn default_card_selects_most_recently_opened_workspace() {
        let (base_url, _recorded) = spawn_recording_server(vec![]);
        let registry = registry_for(&base_url);
        *registry.workspaces.write().unwrap() = vec![
            workspace_opened_at("wd_a_0123456789ab", "Project A", "2026-01-02T03:04:05Z"),
            workspace_opened_at("wd_b_0123456789ab", "Project B", "2026-02-03T04:05:06Z"),
        ];
        let card = registry.default_card().expect("default card");
        assert_eq!(
            card.supported_interfaces[0].tenant.as_deref(),
            Some("wd_b_0123456789ab")
        );
    }

    #[test]
    fn default_card_is_none_without_workspaces() {
        let (base_url, _recorded) = spawn_recording_server(vec![]);
        let registry = registry_for(&base_url);
        assert!(registry.default_card().is_none());
    }

    #[test]
    fn card_returns_none_for_unknown_workspace() {
        let (base_url, _recorded) = spawn_recording_server(vec![]);
        let registry = registry_for(&base_url);
        *registry.workspaces.write().unwrap() = vec![workspace("wd_a_0123456789ab", "Project A")];
        assert!(registry.card("wd_a_0123456789ab").is_some());
        assert!(registry.card("wd_missing").is_none());
    }

    #[test]
    fn refresh_replaces_cache_atomically() {
        let (base_url, _recorded) = spawn_recording_server(vec![
            WORKSPACES_BODY.to_string(),
            r#"{"code":0,"msg":"ok","data":{"items":[
                {"id":"wd_c_0123456789ab","root":"/srv/c","name":"Project C","kind":"git","additional_dirs":[],"session_count":0,"last_opened_at":null}
            ],"total":1}}"#
                .to_string(),
        ]);
        let registry = registry_for(&base_url);
        runtime().block_on(async {
            let first = registry.refresh().await.unwrap();
            assert_eq!(first.len(), 2);
            assert_eq!(
                registry
                    .workspaces()
                    .iter()
                    .map(|w| w.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["wd_a_0123456789ab", "wd_b_0123456789ab"]
            );
            let second = registry.refresh().await.unwrap();
            assert_eq!(second.len(), 1);
            assert_eq!(registry.workspaces()[0].id, "wd_c_0123456789ab");
            assert!(registry.card("wd_a_0123456789ab").is_none());
            assert!(registry.card("wd_c_0123456789ab").is_some());
        });
    }

    #[test]
    fn sessions_forward_page_token_and_workspace() {
        let (base_url, recorded) = spawn_recording_server(vec![
            WORKSPACES_BODY.to_string(),
            r#"{"code":0,"msg":"ok","data":{"items":[{"id":"s1","workspace_id":"wd_a_0123456789ab","title":"Existing","activity":"idle","url":"http://kimi/sessions/s1"}],"total":1,"has_more":false}}"#
                .to_string(),
        ]);
        let registry = registry_for(&base_url);
        let page = runtime().block_on(async {
            registry
                .sessions("wd_a_0123456789ab", Some("tok=&next page"))
                .await
                .unwrap()
        });
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, 1);
        assert!(!page.has_more);
        assert!(page.next_page_token.is_none());
        assert_eq!(page.items[0].id, "s1");
        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].url, "/api/v1/workspaces");
        assert_eq!(requests[1].method, "GET");
        assert!(requests[1].url.contains("workspace_id=wd_a_0123456789ab"));
        assert!(requests[1].url.contains("page_token=tok%3D%26next+page"));
        assert!(!requests[1].url.contains("cwd="));
    }

    #[test]
    fn sessions_reject_unknown_workspace_without_fallback() {
        let (base_url, recorded) = spawn_recording_server(vec![WORKSPACES_BODY.to_string()]);
        let registry = registry_for(&base_url);
        let error =
            runtime().block_on(async { registry.sessions("wd_missing", None).await.unwrap_err() });
        assert!(
            error.contains("wd_missing"),
            "error should name the missing workspace: {error}"
        );
        let requests = recorded.lock().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "a missing workspace must not trigger a sessions call: {requests:?}"
        );
    }

    mod routes {
        use super::*;
        use axum::body::{to_bytes, Body};
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        async fn get(router: axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
            let response = router
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::String(
                String::from_utf8_lossy(&bytes).into(),
            ));
            (status, body)
        }

        #[test]
        fn workspaces_route_lists_real_workspaces() {
            let (base_url, _recorded) = spawn_recording_server(vec![WORKSPACES_BODY.to_string()]);
            let registry = registry_for(&base_url);
            let (status, body) = runtime().block_on(async {
                get(super::super::router(registry), "/agentpocket/v1/workspaces").await
            });
            assert_eq!(status, StatusCode::OK);
            let ids: Vec<&str> = body["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|w| w["id"].as_str())
                .collect();
            assert_eq!(ids, vec!["wd_a_0123456789ab", "wd_b_0123456789ab"]);
        }

        #[test]
        fn sessions_route_lists_workspace_sessions() {
            let (base_url, _recorded) = spawn_recording_server(vec![
                WORKSPACES_BODY.to_string(),
                r#"{"code":0,"msg":"ok","data":{"items":[{"id":"s1","workspace_id":"wd_b_0123456789ab","title":"T","activity":"idle","url":"http://kimi/sessions/s1"}],"total":1,"has_more":false}}"#
                    .to_string(),
            ]);
            let registry = registry_for(&base_url);
            let (status, body) = runtime().block_on(async {
                get(
                    super::super::router(registry),
                    "/agentpocket/v1/workspaces/wd_b_0123456789ab/sessions",
                )
                .await
            });
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["items"][0]["id"], "s1");
            assert_eq!(body["items"][0]["workspace_id"], "wd_b_0123456789ab");
            assert_eq!(body["total"], 1);
            assert_eq!(body["has_more"], false);
            assert!(
                body.get("next_page_token").is_none(),
                "token must be omitted when the server does not provide one: {body}"
            );
        }

        #[test]
        fn sessions_route_unknown_workspace_is_json_404() {
            let (base_url, recorded) = spawn_recording_server(vec![WORKSPACES_BODY.to_string()]);
            let registry = registry_for(&base_url);
            let (status, body) = runtime().block_on(async {
                get(
                    super::super::router(registry),
                    "/agentpocket/v1/workspaces/wd_missing/sessions",
                )
                .await
            });
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!(
                body["error"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("wd_missing"),
                "404 body should be JSON naming the workspace: {body}"
            );
            assert_eq!(recorded.lock().unwrap().len(), 1);
        }

        #[test]
        fn sessions_route_exposes_next_page_token_for_pagination() {
            let (base_url, recorded) = spawn_recording_server(vec![
                WORKSPACES_BODY.to_string(),
                r#"{"code":0,"msg":"ok","data":{"items":[{"id":"s1","workspace_id":"wd_a_0123456789ab","url":"http://kimi/sessions/s1"}],"total":2,"has_more":true,"next_page_token":"tok=&2"}}"#
                    .to_string(),
                WORKSPACES_BODY.to_string(),
                r#"{"code":0,"msg":"ok","data":{"items":[{"id":"s2","workspace_id":"wd_a_0123456789ab","url":"http://kimi/sessions/s2"}],"total":2,"has_more":false}}"#
                    .to_string(),
            ]);
            let registry = registry_for(&base_url);
            runtime().block_on(async {
                let (status, page1) = get(
                    super::super::router(registry.clone()),
                    "/agentpocket/v1/workspaces/wd_a_0123456789ab/sessions",
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(page1["has_more"], true);
                assert_eq!(page1["next_page_token"], "tok=&2");
                assert_eq!(page1["items"][0]["id"], "s1");

                let (status, page2) = get(
                    super::super::router(registry),
                    "/agentpocket/v1/workspaces/wd_a_0123456789ab/sessions?page_token=tok%3D%262",
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(page2["has_more"], false);
                assert_eq!(page2["items"][0]["id"], "s2");
                assert!(
                    page2.get("next_page_token").is_none(),
                    "last page must omit the token: {page2}"
                );
            });
            let requests = recorded.lock().unwrap();
            assert_eq!(requests.len(), 4);
            assert!(requests[3].url.contains("page_token=tok%3D%262"));
        }

        #[test]
        fn doc_route_serves_embedded_markdown() {
            let (base_url, _recorded) = spawn_recording_server(vec![]);
            let registry = registry_for(&base_url);
            runtime().block_on(async {
                let response = super::super::router(registry)
                    .oneshot(
                        Request::builder()
                            .uri("/agentpocket/v1/doc")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    response.headers()[axum::http::header::CONTENT_TYPE],
                    "text/markdown; charset=utf-8"
                );
                let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
                let text = String::from_utf8(bytes.to_vec()).unwrap();
                assert!(text.contains("agentpocket a2a dispatch"));
                assert!(text.contains("/agentpocket/v1/doc"));
                assert_eq!(text, crate::agent_doc::AGENT_DOC);
            });
        }

        #[test]
        fn well_known_card_route_serves_default_workspace() {
            let (base_url, _recorded) = spawn_recording_server(vec![WORKSPACES_BODY.to_string()]);
            let registry = registry_for(&base_url);
            let (status, body) = runtime().block_on(async {
                get(
                    super::super::router(registry),
                    "/.well-known/agent-card.json",
                )
                .await
            });
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                body["supportedInterfaces"][0]["tenant"],
                "wd_b_0123456789ab"
            );
            assert_eq!(body["capabilities"]["streaming"], true);
            assert_eq!(body["capabilities"]["pushNotifications"], true);
        }

        #[test]
        fn well_known_card_route_without_workspaces_is_404() {
            let (base_url, _recorded) = spawn_recording_server(vec![
                r#"{"code":0,"msg":"ok","data":{"items":[],"total":0}}"#.to_string(),
            ]);
            let registry = registry_for(&base_url);
            let (status, body) = runtime().block_on(async {
                get(
                    super::super::router(registry),
                    "/.well-known/agent-card.json",
                )
                .await
            });
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!(body["error"].is_string(), "404 body should be JSON: {body}");
        }

        #[test]
        fn workspace_card_route_scopes_tenant_and_404s_unknown_ids() {
            let (base_url, _recorded) = spawn_recording_server(vec![
                WORKSPACES_BODY.to_string(),
                WORKSPACES_BODY.to_string(),
            ]);
            let registry = registry_for(&base_url);
            runtime().block_on(async {
                let (status, body) = get(
                    super::super::router(registry.clone()),
                    "/workspaces/wd_a_0123456789ab/.well-known/agent-card.json",
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(
                    body["supportedInterfaces"][0]["tenant"],
                    "wd_a_0123456789ab"
                );

                let (status, body) = get(
                    super::super::router(registry),
                    "/workspaces/wd_missing/.well-known/agent-card.json",
                )
                .await;
                assert_eq!(status, StatusCode::NOT_FOUND);
                assert!(
                    body["error"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("wd_missing"),
                    "missing ids must 404 without falling back to another workspace: {body}"
                );
            });
        }

        #[test]
        fn card_routes_return_502_when_refresh_fails() {
            let (base_url, _recorded) = spawn_recording_server(vec![
                r#"{"code":500,"msg":"kimi web down","data":null}"#.to_string(),
                r#"{"code":500,"msg":"kimi web down","data":null}"#.to_string(),
            ]);
            let registry = registry_for(&base_url);
            runtime().block_on(async {
                let (status, body) = get(
                    super::super::router(registry.clone()),
                    "/.well-known/agent-card.json",
                )
                .await;
                assert_eq!(status, StatusCode::BAD_GATEWAY);
                assert!(
                    body["error"].as_str().unwrap_or_default().contains("500"),
                    "502 body should carry the upstream error: {body}"
                );

                let (status, body) = get(
                    super::super::router(registry),
                    "/workspaces/wd_a_0123456789ab/.well-known/agent-card.json",
                )
                .await;
                assert_eq!(status, StatusCode::BAD_GATEWAY);
                assert!(body["error"].is_string(), "502 body should be JSON: {body}");
            });
        }
    }
}
