# AgentPocket Cross-Device A2A Orchestration Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the direct Kimi remote-call implementation with a standard A2A v1 star topology in which each worker daemon exposes workspace-scoped agents and the controller uses A2A through new MCP tools.

**Architecture:** A shared Tokio/Axum A2A server runs beside the existing mesh server. A request-handler wrapper owns tenant/context/deduplication, the official `DefaultRequestHandler` owns task execution and SSE/Push delivery, and a Kimi executor maps prompts, turns, interactions, and cancellation onto Kimi Web. The controller embeds the official A2A client in a completely new MCP tool surface.

**Tech Stack:** Rust 1.85+, Tokio, Axum 0.8, `a2a-lf 0.4.3`, `a2a-server-lf 0.6.0`, `a2a-client-lf 0.3.0`, reqwest 0.13 with rustls, serde/serde_json, existing tiny_http mesh, official `a2acli` for interoperability tests.

## Global Constraints

- Follow `docs/superpowers/specs/2026-12-17-a2a-star-orchestration-design.md` as the only behavioral contract.
- Do not retain `ask_remote`, old `check_remote`, old `cwd`, `remote-calls.json`, or direct controller-to-Kimi orchestration.
- Cover A2A v1 JSON-RPC, HTTP+JSON/REST, SSE, task operations, push configuration CRUD, and cancellation; do not add gRPC or SLIMRPC.
- Use `workspace_id` as A2A tenant. New A2A calls never accept a filesystem `cwd`.
- Use `TaskRef {server, workspace_id, task_id}` at every controller task boundary.
- Keep the existing mesh on 48720 and tiny_http. A2A listens on 48721 and only allows loopback and `100.64.0.0/10`.
- Kimi credentials remain on the worker and never appear in Agent Cards, A2A payloads, MCP results, logs, tests, specs, or committed files.
- Use TDD: each behavioral change first has a failing test with the stated command and failure.
- Run `cargo fmt --manifest-path daemon/Cargo.toml` and `cargo test --manifest-path daemon/Cargo.toml` before each commit.
- Approved simplification: keep official SDK code unmodified with no vendored crate or private hooks. In-flight or unresolved duplicate message IDs return an error; only completed/available results are replayed. Push uses the official default sender and SSRF policy, which permits public HTTP/HTTPS and Tailnet `100.64.0.0/10`. This overrides any Task 8/11 text about custom acceptance hooks, custom transports, or waiting duplicate subscriptions.

## File Map

- `daemon/src/a2a_types.rs`: workspace, session, prompt, interaction, and `TaskRef` data types.
- `daemon/src/test_support.rs`: test-only stateful Kimi, handler, server, client, and MCP fixtures.
- `daemon/src/kimi_web_api.rs`: async local Kimi Web API client.
- `daemon/src/a2a_store.rs`: persistent `TaskStore`, context mappings, deduplication, and recovery records.
- `daemon/src/a2a_push_store.rs`: persistent `PushConfigStore`.
- `daemon/src/a2a_registry.rs`: workspace registry, Agent Cards, and workspace/session catalog routes.
- `daemon/src/a2a_handler.rs`: tenant validation, context allocation, deduplication, and `RequestHandler` delegation.
- `daemon/src/a2a_executor.rs`: Kimi prompt lifecycle, artifacts, interactions, cancellation, and recovery.
- `daemon/src/a2a_server.rs`: shared handler, Axum routers, source filtering, and service lifecycle.
- `daemon/src/a2a_client.rs`: Agent Card resolution and typed A2A client operations.
- `daemon/src/mcp.rs`: bounded-concurrency newline JSON-RPC loop.
- `daemon/src/mcp_tools.rs`: new A2A-only MCP schemas and handlers.
- `daemon/src/main.rs`: module registration and A2A startup under `serve`.
- `daemon/src/mesh.rs`: expose the existing peer-IP predicate within the daemon crate.
- `daemon/src/paths.rs`: A2A storage path only; remove remote-call storage.
- `daemon/src/remote_agent.rs`: delete after replacement tests pass.
- `docs/daemon.md`: deployment and verification instructions.
- `skills/cross-device-a2a/SKILL.md`: fan-out/fan-in and multi-turn usage guidance.

---

### Task 1: Pin the SDK and Define Cross-Module Types

**Files:**
- Modify: `daemon/Cargo.toml`
- Create: `daemon/src/a2a_types.rs`
- Modify: `daemon/src/main.rs:1-12`

**Interfaces:**
- Produces: `A2A_PORT`, `Workspace`, `SessionInfo`, `PromptAcceptance`, `TaskRef`, `InteractionRequest`, `InteractionResponse`.

- [ ] **Step 1: Write the failing type test**

Create `daemon/src/a2a_types.rs` with only the test:

```rust
#[cfg(test)]
mod tests {
    use super::*;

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
```

- [ ] **Step 2: Verify the test fails**

Run: `cargo test --manifest-path daemon/Cargo.toml task_ref_round_trip_keeps_tenant`
Expected: FAIL with `cannot find type TaskRef in this scope`.

- [ ] **Step 3: Add pinned dependencies and complete domain types**

Add to `daemon/Cargo.toml`:

```toml
a2a = { package = "a2a-lf", version = "0.4.3" }
a2a-client = { package = "a2a-client-lf", version = "0.3.0", default-features = false, features = ["rustls-tls"] }
a2a-server = { package = "a2a-server-lf", version = "0.6.0", default-features = false, features = ["rustls-tls"] }
tokio = { version = "1", features = ["full"] }
async-trait = "0.1"
async-stream = "0.3"
futures = "0.3"
axum = "0.8"
tower = { version = "0.5", features = ["util"] }
reqwest = { version = "0.13", default-features = false, features = ["json", "stream", "rustls-tls"] }
sha2 = "0.10"
url = "2"
```

Place these complete types before the test module:

```rust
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
```

Register `mod a2a_types;` in `main.rs`.

- [ ] **Step 4: Verify the types and SDK compile**

Run: `cargo test --manifest-path daemon/Cargo.toml task_ref_round_trip_keeps_tenant`
Expected: PASS and Cargo resolves the three official A2A crates.

- [ ] **Step 5: Commit**

```bash
git add daemon/Cargo.toml daemon/Cargo.lock daemon/src/a2a_types.rs daemon/src/main.rs
git commit -m "feat: add A2A SDK and orchestration types"
```

---

### Task 2: Read Workspaces and Existing Sessions from Kimi Web

**Files:**
- Create: `daemon/src/kimi_web_api.rs`
- Modify: `daemon/src/main.rs`

**Interfaces:**
- Consumes: `Workspace` and `SessionInfo` from Task 1.
- Produces: `KimiWebApi::list_workspaces`, `KimiWebApi::list_sessions`, `KimiWebApi::get_session`.

- [ ] **Step 1: Write failing read-only API tests**

First define the shared test recorder inside `kimi_web_api.rs`'s test module:

```rust
use std::io::Read;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    url: String,
    body: serde_json::Value,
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
            output.lock().unwrap().push(RecordedRequest {
                method: request.method().as_str().to_string(),
                url: request.url().to_string(),
                body: serde_json::from_str(&body).unwrap_or(serde_json::Value::Null),
            });
            request.respond(tiny_http::Response::from_string(response_body)).unwrap();
        }
    });
    (format!("http://127.0.0.1:{port}"), recorded)
}
```

Use this mock to assert that workspace IDs are sent as query parameters and no cwd is sent:

```rust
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
        request.respond(tiny_http::Response::from_string(
            r#"{"code":0,"msg":"ok","data":{"items":[{"id":"s1","workspace_id":"wd_a_0123456789ab","title":"Existing","activity":"idle"}],"total":1,"has_more":false}}"#,
        )).unwrap();
    });
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let sessions = runtime.block_on(async {
        KimiWebApi::new(&format!("http://127.0.0.1:{port}"), None)
            .list_sessions("wd_a_0123456789ab", None)
            .await
            .unwrap()
    });
    assert_eq!(sessions[0].id, "s1");
    assert_eq!(sessions[0].workspace_id, "wd_a_0123456789ab");
    thread.join().unwrap();
}
```

- [ ] **Step 2: Verify the API test fails**

Run: `cargo test --manifest-path daemon/Cargo.toml list_sessions_filters_by_workspace`
Expected: FAIL with `cannot find KimiWebApi in this scope`.

- [ ] **Step 3: Implement the async envelope client and read methods**

Implement the following public surface with reqwest and defensive serde extraction:

```rust
use crate::a2a_types::{SessionInfo, Workspace};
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
            token,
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
        serde_json::from_value(json!(data["items"])).map_err(|e| e.to_string())
    }

    pub async fn list_sessions(&self, workspace_id: &str, page_token: Option<&str>)
        -> Result<Vec<SessionInfo>, String>
    {
        let mut path = format!(
            "/api/v1/sessions?workspace_id={workspace_id}&archived=false&page_size=100"
        );
        if let Some(token) = page_token {
            path.push_str("&page_token=");
            path.push_str(token);
        }
        let data = self.get(&path).await?;
        serde_json::from_value(json!(data["items"])).map_err(|e| e.to_string())
    }

    pub async fn get_session(&self, session_id: &str) -> Result<Value, String> {
        self.get(&format!("/api/v1/sessions/{session_id}")).await
    }
}
```

`bearer_auth` must only be added when `token.is_some()`; an empty token must not emit an Authorization header. Parse `SessionInfo.url` from the session or construct it from `base_url` and the session ID. URL-encode query values with `url::form_urlencoded` rather than concatenating unescaped IDs.

- [ ] **Step 4: Verify read methods pass**

Run: `cargo test --manifest-path daemon/Cargo.toml kimi_web_api::tests`
Expected: PASS for workspace listing, session filtering, envelope errors, and optional authentication.

- [ ] **Step 5: Commit**

```bash
git add daemon/Cargo.toml daemon/Cargo.lock daemon/src/kimi_web_api.rs daemon/src/main.rs
git commit -m "feat: read Kimi workspaces and sessions asynchronously"
```

---

### Task 3: Create Sessions and Submit Idempotent Prompts

**Files:**
- Modify: `daemon/src/kimi_web_api.rs`

**Interfaces:**
- Produces: `create_session`, `put_prompt`, `list_prompts`, `list_turns`, `list_models`.
- `put_prompt` always uses caller-selected prompt IDs and `delivery=queue`.

- [ ] **Step 1: Write failing execution API tests**

Assert the exact request shapes:

```rust
#[test]
fn create_session_uses_workspace_and_model() {
    let (url, requests) = spawn_recording_server(vec![json_response(
        r#"{"code":0,"data":{"id":"session-1","workspace_id":"wd_a_0123456789ab"}}"#
    )]);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let session = runtime.block_on(async {
        KimiWebApi::new(&url, None)
            .create_session("wd_a_0123456789ab", "kimi-code/k3", "[A2A] task")
            .await.unwrap()
    });
    assert_eq!(session["id"], "session-1");
    let requests = requests.lock().unwrap();
    assert_eq!(requests[0].body["workspace_id"], "wd_a_0123456789ab");
    assert_eq!(requests[0].body["agent_config"]["model"], "kimi-code/k3");
    assert_eq!(requests[0].body["agent_config"]["permission_mode"], "manual");
    assert!(requests[0].body.get("cwd").is_none());
    assert!(requests[0].body["metadata"].get("cwd").is_none());
}
```

Add a second test asserting `PUT /api/v1/sessions/session-1/prompts/task-1` with a text content block and `delivery="queue"`.

- [ ] **Step 2: Verify execution tests fail**

Run: `cargo test --manifest-path daemon/Cargo.toml create_session_uses_workspace_and_model`
Expected: FAIL because `create_session` does not exist.

- [ ] **Step 3: Implement execution methods**

Use these exact public signatures and request bodies:

```rust
impl KimiWebApi {
    pub async fn create_session(
        &self,
        workspace_id: &str,
        model: &str,
        title: &str,
    ) -> Result<Value, String> {
        self.post("/api/v1/sessions", json!({
            "title": title,
            "workspace_id": workspace_id,
            "agent_config": {"model": model, "permission_mode": "manual"}
        })).await
    }

    pub async fn put_prompt(
        &self,
        session_id: &str,
        prompt_id: &str,
        text: &str,
    ) -> Result<crate::a2a_types::PromptAcceptance, String> {
        self.put(&format!("/api/v1/sessions/{session_id}/prompts/{prompt_id}"), json!({
            "content": [{"type": "text", "text": text}],
            "delivery": "queue"
        })).await.and_then(|data| serde_json::from_value(data).map_err(|e| e.to_string()))
    }

    pub async fn list_prompts(&self, session_id: &str) -> Result<Value, String> {
        self.get(&format!("/api/v1/sessions/{session_id}/prompts")).await
    }

    pub async fn list_turns(&self, session_id: &str) -> Result<Value, String> {
        self.get(&format!("/api/v1/sessions/{session_id}/agents/main/turns")).await
    }

    pub async fn list_models(&self) -> Result<Vec<String>, String> {
        let data = self.get("/api/v1/models").await?;
        Ok(data["items"].as_array().into_iter().flatten()
            .filter_map(|item| item["model"].as_str().map(str::to_string)).collect())
    }
}
```

Implement `post` and `put` using the same envelope validation as `get`, including HTTP errors and Kimi `ErrorPromptIdConflict`. Treat an identical retry of the same prompt ID as success only after fetching and comparing the stored content; never ignore a conflict blindly.

- [ ] **Step 4: Verify execution methods pass**

Run: `cargo test --manifest-path daemon/Cargo.toml kimi_web_api::tests`
Expected: PASS for workspace-only creation, prompt ID paths, queue delivery, model listing, and conflict handling.

- [ ] **Step 5: Commit**

```bash
git add daemon/src/kimi_web_api.rs
git commit -m "feat: add idempotent Kimi prompt submission"
```

---

### Task 4: Map Interactions and Real Cancellation

**Files:**
- Modify: `daemon/src/kimi_web_api.rs`

**Interfaces:**
- Produces: `list_interactions`, `respond_to_interaction`, `cancel_session`.
- Approval/question JSON is preserved losslessly for the executor.

- [ ] **Step 1: Write failing interaction tests**

Mock one approval and verify its details survive:

```rust
#[test]
fn approval_details_are_not_reduced_to_a_type_string() {
    let (url, _) = spawn_recording_server(vec![json_response(
        r#"{"code":0,"data":{"items":[{"interaction_id":"i1","session_id":"s1","agent_id":"main","kind":"approval","request":{"tool_name":"Bash","action":"run","tool_input_display":{"command":"nvidia-smi"},"expires_at":null}}]}}"#
    )]);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let interactions = runtime.block_on(async {
        KimiWebApi::new(&url, None).list_interactions("s1").await.unwrap()
    });
    assert_eq!(interactions[0].interaction_id, "i1");
    assert_eq!(interactions[0].request["tool_name"], "Bash");
    assert_eq!(interactions[0].request["tool_input_display"]["command"], "nvidia-smi");
}
```

Add tests that `respond_to_interaction` posts the full approval/question body and `cancel_session` returns `false` without changing it to `true`.

- [ ] **Step 2: Verify interaction tests fail**

Run: `cargo test --manifest-path daemon/Cargo.toml approval_details_are_not_reduced_to_a_type_string`
Expected: FAIL because `list_interactions` does not exist.

- [ ] **Step 3: Implement interactions and cancellation**

```rust
impl KimiWebApi {
    pub async fn list_interactions(&self, session_id: &str)
        -> Result<Vec<crate::a2a_types::InteractionRequest>, String>
    {
        let data = self.get(&format!("/api/v1/sessions/{session_id}/interactions")).await?;
        serde_json::from_value(json!(data["items"])).map_err(|e| e.to_string())
    }

    pub async fn respond_to_interaction(
        &self,
        session_id: &str,
        interaction_id: &str,
        response: Value,
    ) -> Result<crate::a2a_types::InteractionResponse, String> {
        self.post(
            &format!("/api/v1/sessions/{session_id}/interactions/{interaction_id}"),
            response,
        ).await.and_then(|data| serde_json::from_value(data).map_err(|e| e.to_string()))
    }

    pub async fn cancel_session(&self, session_id: &str, include_background: bool)
        -> Result<bool, String>
    {
        let data = self.post(
            &format!("/api/v1/sessions/{session_id}:cancel"),
            json!({"agent_id": "main", "include_background": include_background}),
        ).await?;
        Ok(data["cancelled"].as_bool() == Some(true))
    }
}
```

Validate approval responses with `kind=approval` and an allowed decision, and validate question responses with `kind=question` plus an `answers` object before sending them.

- [ ] **Step 4: Verify interaction tests pass**

Run: `cargo test --manifest-path daemon/Cargo.toml kimi_web_api::tests`
Expected: PASS for full approval details, all question answer shapes, rejected decisions, and truthful cancellation results.

- [ ] **Step 5: Commit**

```bash
git add daemon/src/kimi_web_api.rs
git commit -m "feat: map Kimi interactions and cancellation"
```

---

### Task 5: Implement the Persistent A2A TaskStore

**Files:**
- Create: `daemon/src/a2a_store.rs`
- Modify: `daemon/src/paths.rs`
- Modify: `daemon/src/main.rs`

**Interfaces:**
- Produces: `A2aStore` implementing `a2a_server::TaskStore`.
- Produces `reserve_message`, `link_task`, `bind_session`, `task_tenant`, `session_for_context`, `unfinished_tasks`.
- All mutations are serialized and persisted with `agentpocket_core::config::atomic_write`.

- [ ] **Step 1: Write failing persistence and tenant-isolation tests**

```rust
fn task(id: &str, context: &str, state: TaskState) -> Task {
    Task {
        id: id.into(), context_id: context.into(),
        status: TaskStatus { state, message: None, timestamp: Some(chrono::Utc::now()) },
        artifacts: None, history: Some(vec![]), metadata: None,
    }
}

fn list_request(tenant: Option<&str>) -> ListTasksRequest {
    ListTasksRequest {
        context_id: None, status: None, page_size: None, page_token: None,
        history_length: None, status_timestamp_after: None,
        include_artifacts: None, tenant: tenant.map(str::to_string),
    }
}

#[tokio::test]
async fn restart_recovers_tasks_and_tenant_mappings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a2a.json");
    let store = A2aStore::open(&path).unwrap();
    store.reserve_message("wd_a", "ctx-a", "message-1", "sha256:one").await.unwrap();
    store.link_task("task-1", "wd_a", "ctx-a", "message-1", "sha256:one").await.unwrap();
    store.bind_session("ctx-a", "session-a").await.unwrap();
    store.create(task("task-1", "ctx-a", TaskState::Working)).await.unwrap();

    let recovered = A2aStore::open(&path).unwrap();
    assert_eq!(recovered.task_tenant("task-1").await.as_deref(), Some("wd_a"));
    assert_eq!(recovered.session_for_context("ctx-a").await.as_deref(), Some("session-a"));
    assert_eq!(recovered.get("task-1").await.unwrap().unwrap().status.state, TaskState::Working);
}

#[tokio::test]
async fn list_scopes_tenant_and_uses_cursor_pagination() {
    let store = A2aStore::memory();
    for (id, tenant) in [("a1", "wd_a"), ("a2", "wd_a"), ("b1", "wd_b")] {
        store.link_task(id, tenant, id, id, "sha256:x").await.unwrap();
        store.create(task(id, id, TaskState::Working)).await.unwrap();
    }
    let first = store.list(&ListTasksRequest {
        tenant: Some("wd_a".into()), page_size: Some(1), ..list_request(None)
    }).await.unwrap();
    assert_eq!(first.tasks.len(), 1);
    assert!(!first.next_page_token.is_empty());
    let second = store.list(&ListTasksRequest {
        tenant: Some("wd_a".into()), page_size: Some(1),
        page_token: Some(first.next_page_token), ..list_request(None)
    }).await.unwrap();
    assert_eq!(second.tasks.len(), 1);
    assert!(second.tasks.iter().all(|task| task.id != "b1"));
}
```

- [ ] **Step 2: Verify TaskStore tests fail**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_store::tests`
Expected: FAIL with `cannot find A2aStore in this scope`.

- [ ] **Step 3: Implement the snapshot and SDK TaskStore**

Use these records and public methods:

```rust
use a2a::*;
use a2a_server::{TaskStore, TaskVersion};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct TaskRecord {
    task: Task,
    tenant: String,
    message_id: String,
    fingerprint: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct TaskLink {
    tenant: String,
    message_id: String,
    fingerprint: String,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct Snapshot {
    tasks: BTreeMap<String, TaskRecord>,
    links: BTreeMap<String, TaskLink>,
    contexts: BTreeMap<String, String>,
    messages: BTreeMap<String, String>,
    versions: BTreeMap<String, TaskVersion>,
}

#[derive(Clone)]
pub struct A2aStore {
    path: Option<PathBuf>,
    state: Arc<RwLock<Snapshot>>,
}

impl A2aStore {
    pub async fn reserve_message(&self, tenant: &str, context_id: &str,
        message_id: &str, fingerprint: &str) -> Result<Option<Task>, A2AError>;
    pub async fn link_task(&self, task_id: &str, tenant: &str, context_id: &str,
        message_id: &str, fingerprint: &str) -> Result<(), A2AError>;
    pub async fn bind_session(&self, context_id: &str, session_id: &str)
        -> Result<(), A2AError>;
    pub async fn task_tenant(&self, task_id: &str) -> Option<String>;
    pub async fn session_for_context(&self, context_id: &str) -> Option<String>;
    pub async fn unfinished_tasks(&self) -> Vec<Task>;
}
```

`reserve_message` uses the key `tenant + "\n" + message_id`; an existing key with a different fingerprint returns `INVALID_PARAMS`, while an identical one returns the linked Task when available. It also stores a context reservation containing tenant/message/fingerprint. `create` derives the TaskRecord from that reservation, allowing the official handler to create a Task before the wrapper learns its generated ID. `link_task` then binds the generated task ID to the reservation. `update` and `begin_cancel` require an existing task record. `begin_cancel` holds the same write lock across the terminal check, state change, version increment, and disk write.

`list` must filter by tenant/context/status/timestamp, sort by `status.timestamp` descending with task ID tie-break, use an opaque `timestamp|task_id` cursor, apply `history_length`, omit artifacts unless requested, and return total size before pagination.

Add `paths::a2a_store_file()` returning `default_config_dir().join("a2a-tasks.json")`. Use a temp file, fsync, and atomic rename through the existing core helper; tests use `A2aStore::memory()`.

- [ ] **Step 4: Verify storage behavior passes**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_store::tests`
Expected: PASS for persistence, tenant filtering, filtering combinations, history/artifact projection, cursor pagination, duplicate messages, and atomic cancellation.

- [ ] **Step 5: Commit**

```bash
git add daemon/src/a2a_store.rs daemon/src/paths.rs daemon/src/main.rs
git commit -m "feat: persist A2A tasks with tenant isolation"
```

---

### Task 6: Persist Push Notification Configurations

**Files:**
- Create: `daemon/src/a2a_push_store.rs`
- Modify: `daemon/src/main.rs`

**Interfaces:**
- Consumes: the same atomic-write conventions from Task 5.
- Produces: `A2aPushStore` implementing `a2a_server::PushConfigStore`.

- [ ] **Step 1: Write failing push-store tests**

```rust
#[tokio::test]
async fn push_configs_survive_restart_and_delete_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("push.json");
    let store = A2aPushStore::open(&path).unwrap();
    let saved = store.save(TaskPushNotificationConfig {
        task_id: "task-1".into(), url: "http://100.64.0.2:9000/hook".into(),
        id: Some("cfg-1".into()), token: Some("token-1".into()),
        authentication: None, tenant: Some("wd_a".into()),
    }).await.unwrap();
    assert_eq!(saved.id.as_deref(), Some("cfg-1"));

    let recovered = A2aPushStore::open(&path).unwrap();
    assert_eq!(recovered.list("task-1").await.unwrap().len(), 1);
    recovered.delete("task-1", "cfg-1").await.unwrap();
    recovered.delete("task-1", "cfg-1").await.unwrap();
    assert!(recovered.list("task-1").await.unwrap().is_empty());
}
```

- [ ] **Step 2: Verify push-store tests fail**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_push_store::tests`
Expected: FAIL with `cannot find A2aPushStore in this scope`.

- [ ] **Step 3: Implement PushConfigStore with a 50-config limit**

```rust
use a2a::*;
use a2a_server::PushConfigStore;

#[derive(Clone)]
pub struct A2aPushStore {
    path: Option<std::path::PathBuf>,
    configs: std::sync::Arc<tokio::sync::RwLock<
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, TaskPushNotificationConfig>>
    >>,
}
```

Implement all five trait methods with their exact SDK signatures. `save` validates nonempty task ID and URL, generates UUIDv7 when ID is absent, allows replacement at the cap, and rejects a 51st distinct config with `INVALID_PARAMS`. `get` returns `TASK_NOT_FOUND` for an absent config. `delete` and `delete_all` are idempotent. Persist every mutation before returning. Add `paths::a2a_push_store_file()` returning `default_config_dir().join("a2a-push.json")` and modify `daemon/src/paths.rs` in this task.

- [ ] **Step 4: Verify push storage passes**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_push_store::tests`
Expected: PASS for restart, replacement, cap enforcement, missing configs, and idempotent deletion.

- [ ] **Step 5: Commit**

```bash
git add daemon/src/a2a_push_store.rs daemon/src/main.rs
git commit -m "feat: persist A2A push configurations"
```

---

### Task 7: Expose Workspace Agent Cards and Session Catalogs

**Files:**
- Create: `daemon/src/a2a_registry.rs`
- Modify: `daemon/src/main.rs`

**Interfaces:**
- Consumes: `KimiWebApi` read methods and `A2A_PORT`.
- Produces: `WorkspaceRegistry::refresh`, `WorkspaceRegistry::card`, `WorkspaceRegistry::workspaces`, `WorkspaceRegistry::sessions`.
- Produces extension URIs `urn:agentpocket:workspaces:1`, `urn:agentpocket:kimi-context:1`, `urn:agentpocket:interactions:1`.

- [ ] **Step 1: Write failing Agent Card tests**

```rust
#[test]
fn workspace_card_declares_tenant_bindings_and_extensions() {
    let workspace = workspace("wd_a_0123456789ab", "Project A");
    let card = WorkspaceRegistry::card_for(&workspace, "http://100.64.0.2:48721");
    assert_eq!(card.supported_interfaces[0].protocol_version, "1.0");
    assert_eq!(card.supported_interfaces[0].tenant.as_deref(), Some("wd_a_0123456789ab"));
    assert_eq!(card.capabilities.streaming, Some(true));
    assert_eq!(card.capabilities.push_notifications, Some(true));
    assert!(card.capabilities.extensions.iter().flatten().any(|ext| ext.uri.as_deref() == Some("urn:agentpocket:workspaces:1")));
    assert!(card.supported_interfaces.iter().any(|i| i.protocol_binding == "JSONRPC"));
    assert!(card.supported_interfaces.iter().any(|i| i.protocol_binding == "HTTP+JSON"));
}
```

- [ ] **Step 2: Verify Agent Card tests fail**

Run: `cargo test --manifest-path daemon/Cargo.toml workspace_card_declares_tenant_bindings_and_extensions`
Expected: FAIL with `cannot find WorkspaceRegistry in this scope`.

- [ ] **Step 3: Implement registry and catalog handlers**

```rust
#[derive(Clone)]
pub struct WorkspaceRegistry {
    api: KimiWebApi,
    public_base_url: String,
    workspaces: std::sync::Arc<std::sync::RwLock<Vec<Workspace>>>,
}

impl WorkspaceRegistry {
    pub async fn refresh(&self) -> Result<Vec<Workspace>, String>;
    pub fn card(&self, workspace_id: &str) -> Option<a2a::AgentCard>;
    pub fn workspaces(&self) -> Vec<Workspace>;
    pub async fn sessions(&self, workspace_id: &str, page_token: Option<&str>)
        -> Result<Vec<SessionInfo>, String>;
}
```

`card_for` creates one JSONRPC interface at `/a2a/v1` and one HTTP+JSON interface at `/a2a/rest`, each with `protocol_version="1.0"` and the workspace tenant. Advertise only `text/plain` and `application/json` when those mappings are implemented. `refresh` replaces the cache atomically; catalog calls refresh before reading. The default card selects the most recently opened workspace and returns `None` when no workspace is registered.

Add Axum GET handlers for `/agentpocket/v1/workspaces`, `/agentpocket/v1/workspaces/{id}/sessions`, `/.well-known/agent-card.json`, and `/workspaces/{id}/.well-known/agent-card.json`. Missing IDs return 404 JSON without falling back to another workspace.

- [ ] **Step 4: Verify registry and routes pass**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_registry::tests`
Expected: PASS for card declarations, default selection, refresh, missing workspaces, and paginated sessions.

- [ ] **Step 5: Commit**

```bash
git add daemon/src/a2a_registry.rs daemon/src/main.rs
git commit -m "feat: expose workspace-scoped A2A agent cards"
```

---

### Task 8: Add Tenant, Context, and Deduplication Around the Official Handler

**Files:**
- Create: `daemon/src/a2a_handler.rs`
- Modify: `daemon/src/main.rs`

**Interfaces:**
- Consumes: `A2aStore`, `DefaultRequestHandler`, `KimiWebApi`.
- Produces: `A2aHandler` implementing `a2a_server::RequestHandler`.
- New contexts use `a2a::new_context_id()`; existing raw Kimi session IDs are accepted only after workspace ownership validation.

- [ ] **Step 1: Write failing deduplication and tenant tests**

Use an `EchoExecutor` that completes immediately:

```rust
#[tokio::test]
async fn duplicate_message_returns_original_task_without_second_execution() {
    let fixture = HandlerFixture::new().await;
    let first = fixture.send(send_request("wd_a", "message-1", "hello")).await.unwrap();
    let second = fixture.send(send_request("wd_a", "message-1", "hello")).await.unwrap();
    assert_eq!(task_id(first), task_id(second));
    assert_eq!(fixture.executor.calls(), 1);
}

#[tokio::test]
async fn task_from_another_tenant_is_not_accessible() {
    let fixture = HandlerFixture::new().await;
    let task = fixture.send(send_request("wd_a", "message-1", "hello")).await.unwrap();
    let error = fixture.handler.get_task(&ServiceParams::new(), GetTaskRequest {
        id: task_id(task), tenant: Some("wd_b".into()), history_length: None,
    }).await.unwrap_err();
    assert_eq!(error.code, a2a::error_code::TASK_NOT_FOUND);
}
```

Also test that a missing context is allocated before executor invocation and that `session-b` cannot be adopted through `wd_a` when Kimi reports it belongs to another workspace.

- [ ] **Step 2: Verify handler tests fail**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_handler::tests`
Expected: FAIL with `cannot find A2aHandler in this scope`.

- [ ] **Step 3: Implement the wrapper and complete RequestHandler delegation**

```rust
#[derive(Clone)]
pub struct A2aHandler {
    inner: std::sync::Arc<DefaultRequestHandler>,
    store: A2aStore,
    api: KimiWebApi,
}

impl A2aHandler {
    async fn prepare(&self, mut req: SendMessageRequest) -> Result<SendMessageRequest, A2AError> {
        let tenant = req.tenant.clone().ok_or_else(|| A2AError::invalid_params("tenant is required"))?;
        let supplied_context = req.message.context_id.clone();
        let context = supplied_context.clone().unwrap_or_else(a2a::new_context_id);
        req.message.context_id = Some(context.clone());
        let fingerprint = fingerprint_message(&req.message);
        self.store.reserve_message(&tenant, &context, &req.message.message_id, &fingerprint).await?;
        if supplied_context.is_some() && self.store.session_for_context(&context).await.is_none() {
            let session = self.api.get_session(&context).await
                .map_err(|_| A2AError::invalid_params("unknown A2A context"))?;
            if session["workspace_id"].as_str() != Some(tenant.as_str()) {
                return Err(A2AError::invalid_params("context does not belong to tenant"));
            }
            self.store.bind_session(&context, &context).await?;
        }
        Ok(req)
    }

    async fn authorize_task(&self, tenant: Option<&str>, task_id: &str) -> Result<(), A2AError> {
        let tenant = tenant.ok_or_else(|| A2AError::invalid_params("tenant is required"))?;
        match self.store.task_tenant(task_id).await.as_deref() {
            Some(owner) if owner == tenant => Ok(()),
            _ => Err(A2AError::task_not_found(task_id)),
        }
    }
}
```

Use a deterministic fingerprint for deduplication:

```rust
fn fingerprint_message(message: &a2a::Message) -> String {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(message).unwrap();
    format!("sha256:{:x}", Sha256::digest(bytes))
}
```

A newly allocated context must be marked as pending in `A2aStore`; `prepare` only calls `get_session` for a raw session ID supplied by the caller. Do not require a new opaque A2A context to already exist in Kimi.

Implement `send_message` and `send_streaming_message` by checking `reserve_message`, returning the existing Task/subscription on duplicate, calling the inner handler, and storing the resulting task link. Implement `get_task`, `list_tasks`, `cancel_task`, `subscribe_to_task`, and all four push-config methods by validating the task tenant before delegating. Push create additionally parses the webhook URL and permits only http/https URLs whose resolved addresses are loopback or `100.64.0.0/10`; reject credentials in URLs and all other destinations. `get_extended_agent_card` delegates unchanged and returns the SDK unsupported error because the capability is false. Keep the exact SDK signatures for all methods.

- [ ] **Step 4: Verify wrapper behavior passes**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_handler::tests`
Expected: PASS for identical and conflicting duplicates, streaming duplicates, tenant-scoped get/list/cancel/subscribe/push, new context allocation, and existing-session adoption.

- [ ] **Step 5: Commit**

```bash
git add daemon/src/a2a_handler.rs daemon/src/a2a_store.rs daemon/src/main.rs
git commit -m "feat: enforce A2A tenant and message semantics"
```

---

### Task 9: Execute New Tasks Through Kimi Prompt and Turn Correlation

**Files:**
- Create: `daemon/src/a2a_executor.rs`
- Create: `daemon/src/test_support.rs`
- Modify: `daemon/src/a2a_store.rs`
- Modify: `daemon/src/main.rs`

**Interfaces:**
- Consumes: all Kimi execution methods and `A2aStore` mappings.
- Produces: `KimiExecutor` implementing `AgentExecutor::execute`.
- Produces `record_prompt`, `current_prompt`, `extract_assistant_text`, `resolve_model`.

- [ ] **Step 1: Write failing lifecycle tests**

Build a mock Kimi server with one old completed turn and one new prompt:

```rust
#[tokio::test]
async fn old_assistant_text_does_not_complete_new_task() {
    let fixture = ExecutorFixture::new().await;
    fixture.kimi.enqueue_turn(json!({
        "id": "old-turn", "outcome": "completed",
        "parts": [{"type":"text","text":"old answer"}]
    })).await;
    fixture.kimi.set_prompt_acceptance("new-prompt", "new-turn", "running").await;
    let events = fixture.execute_until_stable("task-new", "ctx-new", "new request").await;
    assert!(events.iter().any(is_working));
    assert!(!events.iter().any(is_completed));
    assert!(!events.iter().any(is_artifact_with_text("old answer")));
}

#[tokio::test]
async fn correlated_turn_completion_emits_artifact_then_completed() {
    let fixture = ExecutorFixture::new().await;
    fixture.kimi.complete_prompt("new-prompt", "new-turn", "new answer").await;
    let events = fixture.execute_until_terminal("task-new", "ctx-new", "new request").await;
    let completed = events.iter().position(is_completed).unwrap();
    let artifact = events.iter().position(is_artifact_with_text("new answer")).unwrap();
    assert!(artifact < completed);
}
```

Verify the mock received `workspace_id` at session creation and that the prompt URL contains the daemon-generated prompt ID, never a client task ID supplied for a new task.

- [ ] **Step 2: Verify executor lifecycle tests fail**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_executor::tests`
Expected: FAIL with `cannot find KimiExecutor in this scope`.

- [ ] **Step 3: Implement execute and prompt tracking**

Add durable `PromptLink {task_id,prompt_id,turn_id,status}` records to `A2aStore`. Implement the executor with this flow:

```rust
#[derive(Clone)]
pub struct KimiExecutor {
    api: KimiWebApi,
    store: A2aStore,
    default_model: Option<String>,
}

#[async_trait::async_trait]
impl AgentExecutor for KimiExecutor {
    fn execute(&self, ctx: ExecutorContext)
        -> futures::stream::BoxStream<'static, Result<StreamResponse, A2AError>>
    {
        let this = self.clone();
        Box::pin(async_stream::try_stream! {
            let tenant = ctx.tenant.clone().ok_or_else(|| A2AError::invalid_params("tenant is required"))?;
            let text = ctx.message.as_ref().and_then(|m| m.text())
                .ok_or_else(|| A2AError::content_type_not_supported())?;
            let session_id = match this.store.session_for_context(&ctx.context_id).await {
                Some(id) => id,
                None => {
                    let model = this.resolve_model(&tenant, ctx.metadata.as_ref()).await?;
                    let session = this.api.create_session(&tenant, &model, "[A2A] task").await
                        .map_err(A2AError::internal)?;
                    let id = session["id"].as_str().ok_or_else(|| A2AError::internal("missing session id"))?.to_string();
                    this.store.bind_session(&ctx.context_id, &id).await?;
                    id
                }
            };
            let prompt_id = uuid::Uuid::now_v7().to_string();
            this.store.record_prompt(&ctx.task_id, &prompt_id).await?;
            yield Ok(status_event(&ctx, TaskState::Submitted, None));
            let accepted = this.api.put_prompt(&session_id, &prompt_id, text).await
                .map_err(A2AError::internal)?;
            this.store.record_turn(&ctx.task_id, accepted.turn_id.as_deref()).await?;
            yield Ok(status_event(&ctx, TaskState::Working, None));
            let mut events = this.poll_prompt(&ctx, &session_id, &prompt_id, accepted.turn_id.as_deref());
            while let Some(event) = events.next().await {
                yield event;
            }
        })
    }
}
```

`poll_prompt` is also a `BoxStream`, so Submitted, Working, InputRequired, Artifact, and terminal events are yielded as they occur rather than collected into a `Vec`.

Use this event constructor consistently:

```rust
fn status_event(ctx: &ExecutorContext, state: TaskState, message: Option<Message>) -> StreamResponse {
    StreamResponse::StatusUpdate(a2a::event::TaskStatusUpdateEvent {
        task_id: ctx.task_id.clone(), context_id: ctx.context_id.clone(),
        status: TaskStatus { state, message, timestamp: Some(chrono::Utc::now()) },
        metadata: None,
    })
}
```

Before the tests, implement `test_support.rs` with `HandlerFixture`, `ExecutorFixture`, `ServerFixture`, `ClientFixture`, and `McpFixture`, plus `EchoExecutor`, `workspace`, `send_request`, `task_id`, and the event predicates used by the tests. Each fixture owns an Axum mock server, an `A2aStore::memory()`, and the component under test. `EchoExecutor` emits one text Artifact and Completed and records its invocation count. `ExecutorFixture` exposes the exact methods used in Tasks 9-10 and a `MockKimi` state API for turns, prompt acceptance, interactions, and request counts. Event predicates `is_working`, `is_completed`, and `is_artifact_with_text` pattern-match `StreamResponse::StatusUpdate` and `StreamResponse::ArtifactUpdate`; `send_request` sets `return_immediately=Some(true)` with all other configuration fields set to `None`. Register the module under `#[cfg(test)]` in `main.rs`.

`resolve_model` uses request metadata model, then the executor default, then the first `kimi-code/*` model, then the first model. `poll_prompt` uses only the current prompt/turn IDs. It emits `Submitted` for queued, `Working` for active, `InputRequired` plus the complete interaction for pending work, `Failed` for the correlated failed turn, and an Artifact followed by `Completed` for the correlated successful turn. When a turn ID is not yet assigned, match by `prompt_id`/`user_message_id`; never use the last global session outcome as completion evidence.

Return the stream using `async_stream::stream!` and yield each `StreamResponse` in order. `extract_assistant_text` reads only assistant parts from the correlated turn and returns an empty artifact only when the turn itself succeeded without text.

- [ ] **Step 4: Verify lifecycle behavior passes**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_executor::tests`
Expected: PASS for new session creation, model resolution, queued/active transitions, old-result isolation, prompt/turn correlation, artifact ordering, and failure reasons.

- [ ] **Step 5: Commit**

```bash
git add daemon/src/a2a_executor.rs daemon/src/a2a_store.rs daemon/src/main.rs
git commit -m "feat: execute A2A tasks through correlated Kimi turns"
```

---

### Task 10: Continue Tasks, Answer Interactions, Cancel, and Recover

**Files:**
- Modify: `daemon/src/a2a_executor.rs`
- Modify: `daemon/src/a2a_store.rs`

**Interfaces:**
- Produces: structured interaction continuation, `AgentExecutor::cancel`, and `A2aHandler::recover_unfinished`.
- Terminal tasks remain immutable; terminal follow-ups use a new task with `referenceTaskIds`.

- [ ] **Step 1: Write failing continuation and recovery tests**

```rust
#[tokio::test]
async fn approval_response_continues_the_same_task() {
    let fixture = ExecutorFixture::new().await;
    fixture.kimi.pending_approval("interaction-1", "Bash", "cargo test").await;
    fixture.execute_until_input_required("task-1", "ctx-1", "run tests").await;
    let response = json!({
        "kind":"approval", "decision":"approved", "interaction_id":"interaction-1"
    });
    let events = fixture.continue_with_data("task-1", "ctx-1", response).await;
    assert!(events.iter().any(is_working));
    assert_eq!(fixture.kimi.interaction_response("interaction-1")["decision"], "approved");
    assert_eq!(fixture.kimi.created_tasks(), vec!["task-1"]);
}

#[tokio::test]
async fn recovery_reconciles_prompt_id_after_response_loss() {
    let fixture = ExecutorFixture::new().await;
    fixture.kimi.complete_prompt("prompt-1", "turn-1", "recovered result").await;
    fixture.store.record_prompt("task-1", "prompt-1").await.unwrap();
    fixture.store.record_turn("task-1", Some("turn-1")).await.unwrap();
    let events = fixture.handler.recover_unfinished().await.unwrap();
    assert!(events.iter().any(is_artifact_with_text("recovered result")));
    assert!(events.iter().any(is_completed));
    assert_eq!(fixture.kimi.put_prompt_count(), 0);
}
```

Add tests for approved/rejected/cancelled decisions, every question answer kind, `cancelled=false` producing `TaskNotCancelableError`, and a new post-terminal task carrying `referenceTaskIds` rather than reopening the completed task.

- [ ] **Step 2: Verify continuation tests fail**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_executor::tests`
Expected: FAIL because continuation and recovery paths are absent.

- [ ] **Step 3: Implement continuation, cancellation, and recovery**

For `input_required`, emit the interaction and end the current executor stream without marking a terminal state. On the next `execute`, route a Data Part tagged `urn:agentpocket:interactions:1` to `respond_to_interaction`, then resume polling the same task. Plain-text input to an input-required task creates a new prompt linked to the same A2A task.

Implement cancellation truthfully:

```rust
fn cancel(&self, ctx: ExecutorContext)
    -> futures::stream::BoxStream<'static, Result<StreamResponse, A2AError>>
{
    Box::pin(async_stream::stream! {
        let Some(session_id) = self.store.session_for_context(&ctx.context_id).await else {
            yield Err(A2AError::task_not_found(&ctx.task_id));
            return;
        };
        match self.api.cancel_session(&session_id, true).await {
            Ok(true) => yield Ok(status_event(&ctx, TaskState::Canceled, None)),
            Ok(false) => yield Err(A2AError::new(
                a2a::error_code::TASK_NOT_CANCELABLE,
                format!("task {} cannot be cancelled", ctx.task_id),
            )),
            Err(error) => yield Err(A2AError::internal(error)),
        }
    })
}
```

`recover_unfinished` lives on `A2aHandler` so recovery events pass through the official execution manager, SSE subscribers, Push, and TaskStore. For each `A2aStore::unfinished_tasks` entry it calls the official handler with an internal continuation containing the same taskId/contextId and `metadata.recovery=true`; the executor recognizes this marker and polls the existing prompt without submitting it or exposing the marker to Kimi. Only a prompt proven absent before any acceptance may be retried with the identical prompt ID and fingerprint. A deleted session marks the task failed; a missing turn correlation leaves it unfinished and emits a diagnostic status message.

- [ ] **Step 4: Verify continuation and recovery pass**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_executor::tests`
Expected: PASS for all interaction shapes, same-task continuation, terminal refinement, cancellation outcomes, prompt recovery, deleted sessions, and missing correlation.

- [ ] **Step 5: Commit**

```bash
git add daemon/src/a2a_executor.rs daemon/src/a2a_store.rs
git commit -m "feat: support A2A continuation cancellation and recovery"
```

---

### Task 11: Assemble the A2A Server and Verify SSE and Push End to End

**Files:**
- Create: `daemon/src/a2a_server.rs`
- Modify: `daemon/src/main.rs:110-133`
- Modify: `daemon/src/mesh.rs`
- Modify: `daemon/src/paths.rs`

**Interfaces:**
- Consumes: executor, handler, registry, persistent stores.
- Produces: `a2a_server::start(ctx, port)` returning `A2aHandle` with `port()` and `shutdown()`.
- Reuses the official handler's subscription and `HttpPushSender` delivery.

- [ ] **Step 1: Write failing protocol integration tests**

Start the router on an ephemeral port and use the official client:

```rust
#[tokio::test]
async fn jsonrpc_rest_and_sse_share_the_same_task() {
    let fixture = ServerFixture::start().await;
    let mut stream = fixture.client.send_streaming_message(&SendMessageRequest {
        message: Message::new(Role::User, vec![Part::text("stream")]),
        configuration: Some(SendMessageConfiguration {
            accepted_output_modes: None,
            task_push_notification_config: None,
            history_length: None,
            return_immediately: Some(true),
        }),
        metadata: None, tenant: Some("wd_a".into()),
    }).await.unwrap();
    let first = stream.next().await.unwrap().unwrap();
    let task = match first { StreamResponse::Task(task) => task, _ => panic!("missing initial Task") };
    let events = stream.collect::<Vec<_>>().await;
    assert!(events.iter().any(|event| matches!(event, Ok(StreamResponse::ArtifactUpdate(_)))));

    let rest_task = fixture.rest_client.get_task(&GetTaskRequest {
        id: task.id, history_length: None, tenant: Some("wd_a".into()),
    }).await.unwrap();
    assert_eq!(rest_task.status.state, TaskState::Completed);
}

#[tokio::test]
async fn push_delivery_reaches_configured_webhook() {
    let fixture = ServerFixture::start().await;
    let webhook = fixture.webhook_receiver();
    fixture.create_push_config("task-1", webhook.url()).await;
    fixture.complete_task("task-1").await;
    let notification = webhook.next_notification().await;
    assert_eq!(notification["statusUpdate"]["taskId"], "task-1");
    assert_eq!(notification["statusUpdate"]["status"]["state"], "TASK_STATE_COMPLETED");
}
```

Also test subscription first frames, two subscribers receiving the same order, terminal stream closure, cancel success/failure, and rejection of a non-tailnet source address at router middleware level.

- [ ] **Step 2: Verify server integration tests fail**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_server::tests`
Expected: FAIL with `cannot find ServerFixture in this scope`.

- [ ] **Step 3: Implement server assembly and startup**

Build one shared handler and mount both official bindings:

```rust
pub struct A2aContext {
    pub api: KimiWebApi,
    pub store_path: PathBuf,
    pub push_store_path: PathBuf,
    pub default_model: Option<String>,
    pub public_base_url: String,
    pub push_sender: a2a_server::HttpPushSender,
    pub extensions: Option<Vec<a2a::AgentExtension>>,
}

pub struct A2aHandle {
    port: u16,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    join: tokio::task::JoinHandle<()>,
}

impl A2aHandle {
    pub fn port(&self) -> u16 { self.port }
    pub async fn shutdown(mut self) {
        if let Some(sender) = self.shutdown.take() { let _ = sender.send(()); }
        let _ = self.join.await;
    }
}

pub async fn router(ctx: A2aContext) -> Result<axum::Router, String> {
    let store = A2aStore::open(&ctx.store_path).map_err(|e| e.to_string())?;
    let push_store = A2aPushStore::open(&ctx.push_store_path).map_err(|e| e.to_string())?;
    let executor = KimiExecutor::new(ctx.api.clone(), store.clone(), ctx.default_model.clone());
    let default_handler = DefaultRequestHandler::new(executor, store.clone())
        .with_push_notifications(push_store, ctx.push_sender)
        .with_capabilities(AgentCapabilities {
            streaming: Some(true), push_notifications: Some(true),
            extended_agent_card: Some(false), extensions: ctx.extensions.clone(),
        })
        .with_default_input_modes(vec!["text/plain".into(), "application/json".into()]);
    let handler = Arc::new(A2aHandler::new(default_handler, store, ctx.api.clone()));
    let registry = WorkspaceRegistry::new(ctx.api, ctx.public_base_url);
    Ok(axum::Router::new()
        .nest("/a2a/v1", a2a_server::jsonrpc::jsonrpc_router(handler.clone()))
        .nest("/a2a/rest", a2a_server::rest::rest_router(handler))
        .merge(registry.routes())
        .layer(axum::middleware::from_fn(peer_source_guard)))
}
```

`peer_source_guard` calls the existing `mesh::is_peer_allowed` after making it `pub(crate)`. `start` binds `0.0.0.0:48721`, invokes `recover_unfinished` before accepting requests, and returns a handle with a graceful shutdown channel. Use `into_make_service_with_connect_info::<SocketAddr>()` so the guard can inspect the peer address. `main.rs` starts A2A before `handle.wait()` and reports a fatal bind error instead of silently continuing without A2A.

Use the official `HttpPushSender` with `validate_urls: true` in production. Its default SSRF policy permits public HTTP/HTTPS and Tailnet `100.64.0.0/10`; do not add a custom transport. Loopback webhook tests may use the official `validate_urls: false` switch only inside test fixtures.

- [ ] **Step 4: Verify server integration passes**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_server::tests`
Expected: PASS for JSON-RPC, REST, SSE subscribe/resubscribe, multi-subscriber ordering, push CRUD/delivery, cancellation, source filtering, and recovery before listen.

- [ ] **Step 5: Commit**

```bash
git add daemon/src/a2a_server.rs daemon/src/main.rs daemon/src/mesh.rs daemon/src/paths.rs
git commit -m "feat: serve complete A2A HTTP and SSE bindings"
```

---

### Task 12: Implement the Typed A2A Client

**Files:**
- Create: `daemon/src/a2a_client.rs`
- Modify: `daemon/src/main.rs`

**Interfaces:**
- Consumes: `TaskRef`, official `A2AClientFactory`, workspace Agent Cards.
- Produces: `A2aRemote::connect`, `dispatch`, `reply`, `get`, `respond_interaction`, `cancel`.
- Produces `A2aClientPool::from_servers`, `A2aClientPool::remote`, and `A2aClientPool::wait` for cross-node operations.
- Every `TaskRef.workspace_id` is copied into the selected Agent Interface tenant.

- [ ] **Step 1: Write failing client contract tests**

```rust
#[tokio::test]
async fn dispatch_returns_complete_task_ref_and_requests_immediate_task() {
    let fixture = ClientFixture::start().await;
    let remote = A2aRemote::connect("gpu-b", "wd_a", &fixture.card_url("wd_a")).await.unwrap();
    let dispatched = remote.dispatch(DispatchInput {
        workspace_id: "wd_a".into(), prompt: "run in parallel".into(),
        context_id: None, reference_task_ids: None,
        message_id: Some("message-1".into()), model: None,
    }).await.unwrap();
    assert_eq!(dispatched.task_ref.server, "gpu-b");
    assert_eq!(dispatched.task_ref.workspace_id, "wd_a");
    assert!(!dispatched.context_id.is_empty());
    let request = fixture.last_send_request();
    assert_eq!(request.configuration.unwrap().return_immediately, Some(true));
    assert_eq!(request.tenant.as_deref(), Some("wd_a"));
}

#[tokio::test]
async fn wait_any_crosses_two_nodes() {
    let first = ClientFixture::start().await;
    let second = ClientFixture::start().await;
    let pool = A2aClientPool::from_servers(&[
        ServerConfig::new("first", "first", &first.host(), first.port(), "", Backend::Kimi),
        ServerConfig::new("second", "second", &second.host(), second.port(), "", Backend::Kimi),
    ]);
    let tasks = vec![first.task_ref("slow"), second.task_ref("fast")];
    let result = pool.wait(tasks, WaitMode::Any, Duration::from_secs(2)).await;
    assert_eq!(result.completed[0].task_id, "fast");
    assert_eq!(result.pending[0].task_id, "slow");
}
```

- [ ] **Step 2: Verify client contract tests fail**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_client::tests`
Expected: FAIL with `cannot find A2aRemote in this scope`.

- [ ] **Step 3: Implement Agent Card resolution and operations**

```rust
use agentpocket_core::model::{Backend, ServerConfig};

pub struct DispatchInput {
    pub workspace_id: String,
    pub prompt: String,
    pub context_id: Option<String>,
    pub reference_task_ids: Option<Vec<String>>,
    pub message_id: Option<String>,
    pub model: Option<String>,
}

pub struct DispatchResult {
    pub task_ref: TaskRef,
    pub context_id: String,
    pub task: a2a::Task,
}

pub enum WaitMode { Any, All }

pub struct A2aClientPool {
    card_urls: std::collections::BTreeMap<String, String>,
}

impl A2aClientPool {
    pub fn from_servers(servers: &[ServerConfig]) -> Self {
        let mut card_urls = std::collections::BTreeMap::new();
        for server in servers {
            let url = format!("http://{}:48721/.well-known/agent-card.json", server.host);
            card_urls.insert(server.id.clone(), url.clone());
            card_urls.insert(server.name.clone(), url);
        }
        Self { card_urls }
    }

    pub async fn remote(&self, server: &str, workspace_id: &str) -> Result<A2aRemote, String> {
        let base = self.card_urls.get(server).ok_or_else(|| format!("unknown A2A node: {server}"))?;
        let url = base.replace("/.well-known/agent-card.json", &format!("/workspaces/{workspace_id}/.well-known/agent-card.json"));
        A2aRemote::connect(server, workspace_id, &url).await
    }

    pub async fn wait(&self, tasks: Vec<TaskRef>, mode: WaitMode, timeout: Duration)
        -> Result<WaitResult, String>
    {
        let clients = futures::future::try_join_all(tasks.iter().map(|task| self.remote(&task.server, &task.workspace_id))).await?;
        wait_with_clients(clients, tasks, mode, timeout).await
    }
}

pub struct A2aRemote {
    server: String,
    client: a2a_client::A2AClient<Box<dyn a2a_client::Transport>>,
}

impl A2aRemote {
    pub async fn connect(server: &str, workspace_id: &str, card_url: &str) -> Result<Self, String> {
        let card = reqwest::Client::new().get(card_url).send().await
            .map_err(|e| e.to_string())?.error_for_status().map_err(|e| e.to_string())?
            .json::<a2a::AgentCard>().await.map_err(|e| e.to_string())?;
        if !card.supported_interfaces.iter().any(|interface| interface.tenant.as_deref() == Some(workspace_id)) {
            return Err(format!("Agent Card for {server} does not declare tenant {workspace_id}"));
        }
        let client = a2a_client::A2AClientFactory::builder().build()
            .create_from_card(&card).await.map_err(|e| e.to_string())?;
        Ok(Self { server: server.to_string(), client })
    }

    pub async fn get(&self, task: &TaskRef, history_length: Option<i32>) -> Result<a2a::Task, String> {
        self.client.get_task(&a2a::GetTaskRequest {
            id: task.task_id.clone(), history_length,
            tenant: Some(task.workspace_id.clone()),
        }).await.map_err(|e| e.to_string())
    }

    pub async fn cancel(&self, task: &TaskRef) -> Result<a2a::Task, String> {
        self.client.cancel_task(&a2a::CancelTaskRequest {
            id: task.task_id.clone(), metadata: None,
            tenant: Some(task.workspace_id.clone()),
        }).await.map_err(|e| e.to_string())
    }
}
```

`dispatch` creates a user Message with `Part::text`, optional context/reference IDs, optional caller message ID, and `SendMessageConfiguration {accepted_output_modes: None, task_push_notification_config: None, history_length: None, return_immediately: Some(true)}`. It returns `DispatchResult {task_ref, context_id, task}`. `reply` loads the task: a nonterminal input-required task keeps its task ID; a terminal task clears task ID, preserves context ID, and sets `referenceTaskIds`.

`respond_interaction` sends `Part::data` tagged `urn:agentpocket:interactions:1` with the full response. Define `WaitResult {completed: Vec<TaskRef>, pending: Vec<TaskRef>, tasks: Vec<a2a::Task>}`. `A2aClientPool::wait` resolves every node first, then `wait_with_clients` uses `FuturesUnordered` over all TaskRefs regardless of server, returning immediately on `input_required` for `any`, and returning all states on timeout without cancelling remote work.

- [ ] **Step 4: Verify client operations pass**

Run: `cargo test --manifest-path daemon/Cargo.toml a2a_client::tests`
Expected: PASS for tenant propagation, immediate dispatch, terminal and nonterminal replies, interaction data, cancellation, and cross-node any/all waits.

- [ ] **Step 5: Commit**

```bash
git add daemon/src/a2a_client.rs daemon/src/main.rs
git commit -m "feat: add typed cross-node A2A client"
```

---

### Task 13: Replace MCP with A2A-Only Tools and Bounded Concurrency

**Files:**
- Replace: `daemon/src/mcp.rs`
- Create: `daemon/src/mcp_tools.rs`
- Modify: `daemon/src/mcp_setup.rs`
- Modify: `daemon/src/paths.rs`
- Delete: `daemon/src/remote_agent.rs`

**Interfaces:**
- Consumes: `A2aRemote` operations from Task 12.
- Produces: `list_nodes`, `list_workspaces`, `list_sessions`, `dispatch_task`, `reply_task`, `get_task`, `wait_tasks`, `respond_interaction`, `cancel_task`.
- Produces bounded concurrent `tools/call` execution with immediate ping/initialize responses.

- [ ] **Step 1: Write failing MCP surface and concurrency tests**

```rust
#[test]
fn tools_are_a2a_only() {
    let tools = tools_list_result();
    let names = tools["tools"].as_array().unwrap().iter()
        .map(|tool| tool["name"].as_str().unwrap()).collect::<Vec<_>>();
    for expected in ["list_nodes", "list_workspaces", "list_sessions", "dispatch_task",
        "reply_task", "get_task", "wait_tasks", "respond_interaction", "cancel_task"] {
        assert!(names.contains(&expected));
    }
    assert!(!names.contains(&"ask_remote"));
    assert!(!names.contains(&"check_remote"));
    assert!(!tools.to_string().contains("cwd"));
}

#[tokio::test]
async fn slow_wait_does_not_block_second_dispatch() {
    let fixture = McpFixture::new().await;
    let slow = fixture.call("wait_tasks", json!({"tasks": [fixture.slow_task()], "timeout_seconds": 2})).await;
    let fast = fixture.call("dispatch_task", fixture.fast_dispatch()).await;
    let fast_result = tokio::time::timeout(Duration::from_millis(500), fast).await.unwrap().unwrap();
    assert!(!fast_result["result"]["isError"].as_bool().unwrap());
    drop(slow);
}
```

Add a protocol test that `ping` receives a response while a tool call is blocked and that every JSON-RPC response ID matches its request even when responses complete out of order.

- [ ] **Step 2: Verify MCP tests fail**

Run: `cargo test --manifest-path daemon/Cargo.toml mcp`
Expected: FAIL because the new tool surface and bounded executor do not exist.

- [ ] **Step 3: Implement tools and replace the stdio loop**

Define a mockable application trait:

```rust
#[async_trait::async_trait]
pub trait Orchestration: Send + Sync + 'static {
    async fn nodes(&self) -> Result<Value, String>;
    async fn workspaces(&self, server: &str) -> Result<Value, String>;
    async fn sessions(&self, server: &str, workspace_id: &str) -> Result<Value, String>;
    async fn dispatch(&self, input: DispatchInput) -> Result<Value, String>;
    async fn reply(&self, task: TaskRef, prompt: String) -> Result<Value, String>;
    async fn get(&self, task: TaskRef, history_length: Option<i32>) -> Result<Value, String>;
    async fn wait(&self, tasks: Vec<TaskRef>, mode: WaitMode, timeout: Duration) -> Result<Value, String>;
    async fn respond(&self, task: TaskRef, interaction_id: String, response: Value) -> Result<Value, String>;
    async fn cancel(&self, task: TaskRef) -> Result<Value, String>;
}
```

`dispatch_task` requires server/workspace_id/prompt and optional context_id/reference_task_ids/message_id/model. All subsequent tools require a complete TaskRef; `wait_tasks` accepts an array of TaskRefs across nodes. `list_sessions` returns real existing Kimi sessions and never creates one.

Replace the single worker with a bounded Tokio `Semaphore` and one spawned task per `tools/call`. Keep a synchronous stdin reader, respond to ping/initialize/tools/list inline, and serialize stdout through one `Mutex<Stdout>`. Use a per-request cancellation map so `notifications/cancelled` stops only the local wait and never calls remote CancelTask. Bound concurrent tool calls at 16 and return a JSON-RPC error when the process is shutting down.

Update `mcp_setup` descriptions to the A2A tool surface. Remove `remote_agent` from `main.rs`, delete `remote_agent.rs`, and remove `remote_calls_file` from `paths.rs`; do not leave dead wrappers or environment compatibility switches.

- [ ] **Step 4: Verify MCP and all daemon tests pass**

Run: `cargo test --manifest-path daemon/Cargo.toml`
Expected: PASS for new schemas, argument validation, fan-out/fan-in, cross-node TaskRefs, approvals, cancellation, bounded concurrency, ping liveness, out-of-order responses, and all previous daemon tests unrelated to remote_agent.

- [ ] **Step 5: Commit**

```bash
git add daemon/src/mcp.rs daemon/src/mcp_tools.rs daemon/src/mcp_setup.rs daemon/src/main.rs daemon/src/paths.rs daemon/src/remote_agent.rs daemon/Cargo.lock
git commit -m "feat: replace MCP with concurrent A2A orchestration"
```

---

### Task 14: Add the Collaboration Skill, Documentation, and Real Interoperability Gates

**Files:**
- Create: `skills/cross-device-a2a/SKILL.md`
- Modify: `docs/daemon.md`
- Modify: `README.md`
- Modify: `README.en.md`
- Modify: `scripts/check-versions.sh` only if it validates daemon documentation versions

**Interfaces:**
- Consumes: the complete A2A server, client, and MCP tools.
- Produces: user-facing deployment and a repeatable fan-out/fan-in workflow.

- [ ] **Step 1: Write failing end-to-end acceptance checks**

Create a local acceptance script outside the committed test suite only for this run. It must assert:

```text
1. GET /.well-known/agent-card.json returns a tenant-bearing A2A 1.0 card.
2. Official a2acli sends a nonblocking task and gets the same task through JSON-RPC and REST.
3. Two worker fixtures start overlapping executions; wall time proves they are not serialized.
4. The worker Kimi Web session contains the exact A2A prompt and assistant result.
5. An approval appears as input_required with full request details and can be answered from the controller.
6. A completed task followed by another prompt creates a new task in the same context.
7. MCP and daemon restarts preserve GetTask recovery.
8. Push CRUD, webhook receipt, streaming subscribe, and cancellation all succeed.
9. tools/list contains only the nine new MCP tools.
```

Run the corresponding new tests first and confirm they fail against any missing acceptance path:
`cargo test --manifest-path daemon/Cargo.toml`
Expected: all implementation tests PASS before real-device checks; any unimplemented real path is a release blocker.

- [ ] **Step 2: Write the Skill and deployment documentation**

The Skill frontmatter and workflow:

```markdown
---
name: cross-device-a2a
description: Orchestrate independent agents on other AgentPocket devices with parallel dispatch, multi-turn continuation, approvals, and result collection.
---

# Cross-device A2A

1. Call `list_nodes`, then `list_workspaces` for each selected node.
2. To continue existing work, call `list_sessions` and pass its session ID as `context_id`.
3. Call `dispatch_task` once per independent worker. Save every complete TaskRef.
4. Call `wait_tasks` with the full cross-node TaskRef array. Use `any` when one result unblocks progress and `all` for aggregation.
5. On `input_required`, show the full approval/question to the user and call `respond_interaction` with the user's decision.
6. For terminal follow-ups, call `reply_task`; it creates a refinement task in the same context. Never reuse a terminal task ID for a new execution.
7. Collect Artifacts and summarize result references. Let agents agree on Git, files, or return values per task.
8. Use `cancel_task` only for an explicit remote-cancellation request. A local wait timeout does not cancel remote work.
```

Document in `docs/daemon.md` and both READMEs: A2A port 48721, workspace-based Agent Cards, tailnet-only trust, required Kimi Web version with workspaces/prompt PUT/interactions/cancel, `agentpocket serve` startup, `a2acli` discovery example, and the deliberate removal of old remote MCP tools. Do not include real tokens, hostnames, workspace names, or local paths from the development machine.

- [ ] **Step 3: Run official interoperability and real Kimi acceptance**

Run:

```bash
cargo test --manifest-path daemon/Cargo.toml
cargo install a2a-cli
a2acli -a http://127.0.0.1:48721/.well-known/agent-card.json card get --validate
a2acli -a http://127.0.0.1:48721/.well-known/agent-card.json send "Return a short A2A acceptance result" --async
```

Use a dedicated disposable Kimi workspace for write tests. Verify the session in Kimi Web, answer one real approval, cancel one separate task, restart daemon during another task, and subscribe with one additional official-language SDK. Then perform the three-device test: two independent dispatches run concurrently on two workers and the controller aggregates both results.

- [ ] **Step 4: Run formatting, complete tests, and release build**

Run:

```bash
cargo fmt --manifest-path daemon/Cargo.toml -- --check
cargo test --manifest-path daemon/Cargo.toml
./scripts/check-versions.sh
./scripts/build-daemon.sh x86_64
```

Expected: all tests pass, no obsolete remote-agent references remain except historical design documents, and the musl binary builds successfully. Remove temporary acceptance scripts, mock logs, and generated files that are not required deliverables.

- [ ] **Step 5: Commit**

```bash
git add skills/cross-device-a2a/SKILL.md docs/daemon.md README.md README.en.md docs/superpowers/specs/2026-12-17-a2a-star-orchestration-design.md docs/superpowers/plans/2026-12-17-a2a-star-orchestration.md
git commit -m "feat: complete cross-device A2A orchestration"
```
