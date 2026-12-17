//! A2A 任务执行器：把任务执行为关联的 Kimi prompt/turn，绝不以会话中旧
//! turn 或全局最后一次结果作为新任务的完成证据。

use crate::{a2a_store::A2aStore, a2a_types::PromptAcceptance, kimi_web_api::KimiWebApi};
use a2a::*;
use a2a_server::{AgentExecutor, ExecutorContext};
use futures::{stream::BoxStream, StreamExt};
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub struct KimiExecutor {
    api: KimiWebApi,
    store: A2aStore,
    default_model: Option<String>,
    poll_interval: Duration,
}

impl KimiExecutor {
    #[allow(dead_code)] // 服务装配由后续任务接入
    pub fn new(api: KimiWebApi, store: A2aStore, default_model: Option<String>) -> Self {
        Self {
            api,
            store,
            default_model,
            poll_interval: DEFAULT_POLL_INTERVAL,
        }
    }

    #[allow(dead_code)] // 测试用小步长轮询
    pub(crate) fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// 模型解析：请求 metadata > 执行器默认 > 首个 kimi-code/* > 列表首项。
    async fn resolve_model(
        &self,
        metadata: Option<&HashMap<String, Value>>,
    ) -> Result<String, A2AError> {
        if let Some(model) = metadata
            .and_then(|m| m.get("model"))
            .and_then(Value::as_str)
            .filter(|m| !m.trim().is_empty())
        {
            return Ok(model.to_string());
        }
        if let Some(model) = &self.default_model {
            return Ok(model.clone());
        }
        let models = self.api.list_models().await.map_err(A2AError::internal)?;
        if let Some(model) = models.iter().find(|m| m.starts_with("kimi-code/")) {
            return Ok(model.clone());
        }
        models
            .into_iter()
            .next()
            .ok_or_else(|| A2AError::internal("no model available [model.not_configured]"))
    }

    /// 轮询当前 prompt/turn 直到终态或等待输入。只按本任务的 prompt/turn
    /// ID 关联结果；turn ID 未分配时按 prompt_id/user_message_id 匹配。
    fn poll_prompt(
        &self,
        task_id: &str,
        context_id: &str,
        session_id: &str,
        prompt_id: &str,
        accepted: &PromptAcceptance,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let this = self.clone();
        let task_id = task_id.to_string();
        let context_id = context_id.to_string();
        let session_id = session_id.to_string();
        let prompt_id = prompt_id.to_string();
        let user_message_id = accepted.user_message_id.clone();
        let mut turn_id = accepted.turn_id.clone();
        let mut last = if accepted.status == "queued" {
            TaskState::Submitted
        } else {
            TaskState::Working
        };
        Box::pin(async_stream::try_stream! {
            'poll: loop {
                // 待处理交互：映射为 InputRequired，携带完整交互内容后结束本轮执行流
                let interactions = this
                    .api
                    .list_interactions(&session_id)
                    .await
                    .map_err(A2AError::internal)?;
                if let Some(interaction) = interactions.into_iter().next() {
                    let data = serde_json::to_value(&interaction)
                        .map_err(|e| A2AError::internal(e.to_string()))?;
                    let mut message = Message::new(Role::Agent, vec![Part::data(data)]);
                    message.metadata = Some(HashMap::from([(
                        "interaction_id".to_string(),
                        Value::String(interaction.interaction_id.clone()),
                    )]));
                    yield status_event(&task_id, &context_id, TaskState::InputRequired, Some(message));
                    break 'poll;
                }
                let turns = this
                    .api
                    .list_turns(&session_id)
                    .await
                    .map_err(A2AError::internal)?;
                let turn = find_correlated_turn(
                    &turns,
                    turn_id.as_deref(),
                    &prompt_id,
                    &user_message_id,
                )
                .cloned();
                if let Some(turn) = turn {
                    if turn_id.is_none() {
                        turn_id = turn["turn_id"].as_str().map(str::to_string);
                        this.store
                            .record_turn(&task_id, turn_id.as_deref())
                            .await?;
                    }
                    match turn["outcome"].as_str() {
                        Some("completed") => {
                            let text = extract_assistant_text(&turn);
                            yield artifact_event(&task_id, &context_id, &turn, text);
                            yield status_event(&task_id, &context_id, TaskState::Completed, None);
                            break 'poll;
                        }
                        Some("failed") => {
                            let reason = failure_reason(&turn);
                            yield status_event(
                                &task_id,
                                &context_id,
                                TaskState::Failed,
                                Some(Message::new(Role::Agent, vec![Part::text(reason)])),
                            );
                            break 'poll;
                        }
                        _ => {
                            if last != TaskState::Working {
                                yield status_event(&task_id, &context_id, TaskState::Working, None);
                                last = TaskState::Working;
                            }
                        }
                    }
                } else {
                    // turn 未出现：只看本 prompt 的排队状态，绝不参考会话旧 turn
                    let prompts = this
                        .api
                        .list_prompts(&session_id)
                        .await
                        .map_err(A2AError::internal)?;
                    if prompt_is_active(&prompts, &prompt_id) && last == TaskState::Submitted {
                        yield status_event(&task_id, &context_id, TaskState::Working, None);
                        last = TaskState::Working;
                    }
                }
                tokio::time::sleep(this.poll_interval).await;
            }
        })
    }
}

/// 只读取关联 turn 的 assistant_message 项；turn 成功但无文本时返回空串
/// （调用方据此发出空 Artifact）。
pub(crate) fn extract_assistant_text(turn: &Value) -> String {
    turn["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"].as_str() == Some("assistant_message"))
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 按 turn_id 精确匹配；未分配时按 user_message 项的 prompt_ids 包含本
/// prompt、或 item_id 等于接受时的 user_message_id 匹配。
fn find_correlated_turn<'a>(
    turns: &'a Value,
    turn_id: Option<&str>,
    prompt_id: &str,
    user_message_id: &str,
) -> Option<&'a Value> {
    turns["turns"]
        .as_array()?
        .iter()
        .find(|turn| match turn_id {
            Some(id) => turn["turn_id"].as_str() == Some(id),
            None => turn["items"].as_array().into_iter().flatten().any(|item| {
                item["type"].as_str() == Some("user_message")
                    && (item["prompt_ids"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|p| p.as_str() == Some(prompt_id))
                        || (!user_message_id.is_empty()
                            && item["item_id"].as_str() == Some(user_message_id)))
            }),
        })
}

/// 失败原因优先取已核实的 error.message，其次 error_message/error_msg
/// 变体，并带上 error.code。
fn failure_reason(turn: &Value) -> String {
    let error = &turn["error"];
    let message = error["message"]
        .as_str()
        .or_else(|| error["error_message"].as_str())
        .or_else(|| error["error_msg"].as_str())
        .unwrap_or("turn failed");
    let code = error["code"]
        .as_str()
        .map(str::to_string)
        .or_else(|| error["code"].as_i64().map(|c| c.to_string()))
        .filter(|c| !c.is_empty());
    match code {
        Some(code) => format!("{code}: {message}"),
        None => message.to_string(),
    }
}

/// 本 prompt 是否处于服务端的 active 槽位（queued 数组中的不算）。
fn prompt_is_active(prompts: &Value, prompt_id: &str) -> bool {
    prompts["active"]["prompt_id"].as_str() == Some(prompt_id)
}

fn status_event(
    task_id: &str,
    context_id: &str,
    state: TaskState,
    message: Option<Message>,
) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
        task_id: task_id.to_string(),
        context_id: context_id.to_string(),
        status: TaskStatus {
            state,
            message,
            timestamp: Some(chrono::Utc::now()),
        },
        metadata: None,
    })
}

fn artifact_event(task_id: &str, context_id: &str, turn: &Value, text: String) -> StreamResponse {
    let turn_id = turn["turn_id"].as_str().unwrap_or("turn");
    StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
        task_id: task_id.to_string(),
        context_id: context_id.to_string(),
        artifact: Artifact {
            artifact_id: format!("{turn_id}-assistant"),
            name: Some("assistant result".to_string()),
            description: None,
            parts: vec![Part::text(text)],
            metadata: None,
            extensions: None,
        },
        append: None,
        last_chunk: Some(true),
        metadata: None,
    })
}

#[async_trait::async_trait]
impl AgentExecutor for KimiExecutor {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let this = self.clone();
        Box::pin(async_stream::try_stream! {
            let tenant = ctx
                .tenant
                .clone()
                .ok_or_else(|| A2AError::invalid_params("tenant is required"))?;
            let text = ctx
                .message
                .as_ref()
                .and_then(|m| m.text())
                .map(str::to_string)
                .ok_or_else(A2AError::content_type_not_supported)?;
            let session_id = match this.store.session_for_context(&ctx.context_id).await {
                Some(id) => id,
                None => {
                    let model = this.resolve_model(ctx.metadata.as_ref()).await?;
                    let session = this
                        .api
                        .create_session(&tenant, &model, "[A2A] task")
                        .await
                        .map_err(|e| {
                            A2AError::internal(format!(
                                "create session with model {model} failed [model.not_configured]: {e}"
                            ))
                        })?;
                    let id = session["id"]
                        .as_str()
                        .ok_or_else(|| A2AError::internal("missing session id"))?
                        .to_string();
                    this.store.bind_session(&ctx.context_id, &id).await?;
                    id
                }
            };
            // prompt ID 一律由 daemon 生成，绝不复用客户端任务 ID
            let prompt_id = uuid::Uuid::now_v7().to_string();
            this.store.record_prompt(&ctx.task_id, &prompt_id).await?;
            yield status_event(&ctx.task_id, &ctx.context_id, TaskState::Submitted, None);
            let accepted = this
                .api
                .put_prompt(&session_id, &prompt_id, &text)
                .await
                .map_err(A2AError::internal)?;
            this.store
                .record_turn(&ctx.task_id, accepted.turn_id.as_deref())
                .await?;
            if accepted.status != "queued" {
                yield status_event(&ctx.task_id, &ctx.context_id, TaskState::Working, None);
            }
            let mut events = this.poll_prompt(
                &ctx.task_id,
                &ctx.context_id,
                &session_id,
                &prompt_id,
                &accepted,
            );
            while let Some(event) = events.next().await {
                yield event?;
            }
        })
    }

    fn cancel(
        &self,
        _ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        // 真实取消（调用 Kimi :cancel 并按结果迁移）由后续任务实现
        Box::pin(futures::stream::once(async {
            Err(A2AError::internal("cancellation is not supported yet"))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::extract_assistant_text;
    use crate::test_support::*;
    use a2a::*;
    use futures::StreamExt;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::time::Duration;

    #[tokio::test]
    async fn old_assistant_text_does_not_complete_new_task() {
        let fixture = ExecutorFixture::new().await;
        fixture.kimi.enqueue_turn(json!({
            "turn_id": "old-turn",
            "outcome": "completed",
            "error": null,
            "items": [
                {"type": "user_message", "item_id": "um-old", "prompt_ids": ["prompt-old"]},
                {"type": "assistant_message", "text": "old answer"}
            ]
        }));
        fixture
            .kimi
            .set_prompt_acceptance("new-prompt", "new-turn", "running")
            .await;
        let events = fixture
            .execute_until_stable("task-new", "ctx-new", "new request")
            .await;
        assert!(events.iter().any(is_working));
        assert!(!events.iter().any(is_completed));
        assert!(!events.iter().any(is_artifact_with_text("old answer")));
    }

    #[tokio::test]
    async fn correlated_turn_completion_emits_artifact_then_completed() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .complete_prompt("new-prompt", "new-turn", "new answer")
            .await;
        let events = fixture
            .execute_until_terminal("task-new", "ctx-new", "new request")
            .await;
        let completed = events.iter().position(is_completed).unwrap();
        let artifact = events
            .iter()
            .position(is_artifact_with_text("new answer"))
            .unwrap();
        assert!(artifact < completed);
    }

    #[tokio::test]
    async fn new_context_creates_session_with_workspace_and_daemon_prompt_id() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .complete_prompt("new-prompt", "new-turn", "done")
            .await;
        let events = fixture
            .execute_until_terminal("task-new", "ctx-new", "hello")
            .await;
        assert!(events.iter().any(is_completed));
        let requests = fixture.kimi.requests();
        let create = requests
            .iter()
            .find(|r| r.method == "POST" && r.path == "/api/v1/sessions")
            .expect("session must be created");
        assert_eq!(create.body["workspace_id"], "wd_test");
        assert_eq!(create.body["agent_config"]["model"], "kimi-code/k3");
        let put = requests
            .iter()
            .find(|r| r.method == "PUT")
            .expect("prompt must be submitted");
        let prompt_id = put.path.rsplit('/').next().unwrap();
        assert_ne!(
            prompt_id, "task-new",
            "prompt URL must carry a daemon-generated ID, not the task ID"
        );
        assert!(
            uuid::Uuid::parse_str(prompt_id).is_ok(),
            "prompt ID should be a daemon-generated UUID: {prompt_id}"
        );
        assert!(
            fixture.store.session_for_context("ctx-new").await.is_some(),
            "context must be bound to the created session"
        );
        let link = fixture.store.current_prompt("task-new").await.unwrap();
        assert_eq!(link.prompt_id, prompt_id);
        assert_eq!(link.turn_id.as_deref(), Some("new-turn"));
    }

    #[tokio::test]
    async fn bound_context_reuses_session_without_creating_one() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .store
            .bind_session("ctx-bound", "session-9")
            .await
            .unwrap();
        fixture.kimi.complete_prompt("p", "t", "ok").await;
        let events = fixture
            .execute_until_terminal("task-bound", "ctx-bound", "hi")
            .await;
        assert!(events.iter().any(is_completed));
        let requests = fixture.kimi.requests();
        assert!(
            !requests
                .iter()
                .any(|r| r.method == "POST" && r.path == "/api/v1/sessions"),
            "bound context must not create a new session"
        );
        let put = requests.iter().find(|r| r.method == "PUT").unwrap();
        assert!(
            put.path.starts_with("/api/v1/sessions/session-9/prompts/"),
            "prompt must go to the bound session: {}",
            put.path
        );
    }

    #[tokio::test]
    async fn model_resolution_prefers_metadata_then_default_then_kimi_code_then_first() {
        // 1) 请求 metadata 中的模型优先
        let fixture =
            ExecutorFixture::with_model_config(Some("default/d0"), &["kimi-code/k3"]).await;
        fixture
            .kimi
            .set_prompt_acceptance("p", "t", "running")
            .await;
        let mut metadata = HashMap::new();
        metadata.insert("model".to_string(), Value::String("kimi-code/k2".into()));
        let stream = fixture.execute_with_metadata("task-m1", "ctx-m1", "hi", Some(metadata));
        drop(tokio::time::timeout(Duration::from_millis(300), stream.collect::<Vec<_>>()).await);
        // 2) 执行器默认模型次之
        let fixture_default =
            ExecutorFixture::with_model_config(Some("default/d0"), &["kimi-code/k3"]).await;
        fixture_default
            .kimi
            .set_prompt_acceptance("p", "t", "running")
            .await;
        let stream = fixture_default.execute("task-m2", "ctx-m2", "hi");
        drop(tokio::time::timeout(Duration::from_millis(300), stream.collect::<Vec<_>>()).await);
        // 3) 列表中首个 kimi-code/* 模型
        let fixture_kimi_code =
            ExecutorFixture::with_model_config(None, &["other/a", "kimi-code/k2", "kimi-code/k3"])
                .await;
        fixture_kimi_code
            .kimi
            .set_prompt_acceptance("p", "t", "running")
            .await;
        let stream = fixture_kimi_code.execute("task-m3", "ctx-m3", "hi");
        drop(tokio::time::timeout(Duration::from_millis(300), stream.collect::<Vec<_>>()).await);
        // 4) 列表首项兜底
        let fixture_first = ExecutorFixture::with_model_config(None, &["other/a", "other/b"]).await;
        fixture_first
            .kimi
            .set_prompt_acceptance("p", "t", "running")
            .await;
        let stream = fixture_first.execute("task-m4", "ctx-m4", "hi");
        drop(tokio::time::timeout(Duration::from_millis(300), stream.collect::<Vec<_>>()).await);

        let model_of = |fixture: &ExecutorFixture| {
            fixture
                .kimi
                .requests()
                .into_iter()
                .find(|r| r.method == "POST" && r.path == "/api/v1/sessions")
                .unwrap()
                .body["agent_config"]["model"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(model_of(&fixture), "kimi-code/k2");
        assert_eq!(model_of(&fixture_default), "default/d0");
        assert_eq!(model_of(&fixture_kimi_code), "kimi-code/k2");
        assert_eq!(model_of(&fixture_first), "other/a");
    }

    #[tokio::test]
    async fn queued_prompt_stays_submitted_until_activated() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .set_prompt_acceptance("new-prompt", "new-turn", "queued")
            .await;
        let mut stream = fixture.execute("task-q", "ctx-q", "work");
        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(is_submitted(&first));
        assert!(
            tokio::time::timeout(Duration::from_millis(250), stream.next())
                .await
                .is_err(),
            "queued prompt must not advance to working"
        );
        fixture
            .kimi
            .set_prompt_status("new-prompt", "running")
            .await;
        let mut saw_working = false;
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_secs(2), stream.next()).await
        {
            let event = event.unwrap();
            if is_working(&event) {
                saw_working = true;
                break;
            }
        }
        assert!(saw_working, "activated prompt must emit Working");
    }

    #[tokio::test]
    async fn failed_turn_fails_task_with_reason() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .set_prompt_acceptance("new-prompt", "new-turn", "running")
            .await;
        fixture.kimi.enqueue_turn(json!({
            "turn_id": "new-turn",
            "outcome": "failed",
            "error": {"code": "model_overloaded", "error_message": "model exploded"},
            "items": [
                {"type": "user_message", "item_id": "um-new-prompt", "prompt_ids": ["new-prompt"]}
            ]
        }));
        let events = fixture
            .execute_until_terminal("task-f", "ctx-f", "boom")
            .await;
        assert!(!events.iter().any(is_completed));
        let failed = events
            .iter()
            .find(|e| matches!(e, StreamResponse::StatusUpdate(s) if s.status.state == TaskState::Failed))
            .expect("task must fail");
        let StreamResponse::StatusUpdate(update) = failed else {
            unreachable!()
        };
        let reason = update
            .status
            .message
            .as_ref()
            .and_then(Message::text)
            .unwrap();
        assert!(
            reason.contains("model exploded"),
            "failure must carry the turn reason: {reason}"
        );
    }

    #[tokio::test]
    async fn failed_turn_prefers_verified_error_message_field() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .set_prompt_acceptance("new-prompt", "new-turn", "running")
            .await;
        fixture.kimi.enqueue_turn(json!({
            "turn_id": "new-turn",
            "outcome": "failed",
            "error": {"code": "model.not_configured", "message": "Model not set"},
            "items": [
                {"type": "user_message", "item_id": "um-new-prompt", "prompt_ids": ["new-prompt"]}
            ]
        }));
        let events = fixture
            .execute_until_terminal("task-fm", "ctx-fm", "boom")
            .await;
        let failed = events
            .iter()
            .find(|e| matches!(e, StreamResponse::StatusUpdate(s) if s.status.state == TaskState::Failed))
            .expect("task must fail");
        let StreamResponse::StatusUpdate(update) = failed else {
            unreachable!()
        };
        let reason = update
            .status
            .message
            .as_ref()
            .and_then(Message::text)
            .unwrap();
        assert!(
            reason.contains("Model not set"),
            "reason must use the verified error.message field: {reason}"
        );
        assert!(
            reason.contains("model.not_configured"),
            "reason must carry the error code: {reason}"
        );
    }

    #[tokio::test]
    async fn pending_interaction_emits_input_required_with_full_interaction() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .set_prompt_acceptance("new-prompt", "new-turn", "running")
            .await;
        fixture.kimi.enqueue_interaction(json!({
            "interaction_id": "i1",
            "agent_id": "main",
            "tool_call_id": "tc-1",
            "kind": "approval",
            "request": {
                "tool_name": "Bash",
                "action": "run",
                "tool_input_display": {"command": "rm -rf /tmp/x"},
                "expires_at": null
            }
        }));
        let events = fixture
            .execute_until_terminal("task-i", "ctx-i", "do it")
            .await;
        assert!(!events.iter().any(is_completed));
        let input = events
            .iter()
            .find(|e| matches!(e, StreamResponse::StatusUpdate(s) if s.status.state == TaskState::InputRequired))
            .expect("pending interaction must require input");
        let StreamResponse::StatusUpdate(update) = input else {
            unreachable!()
        };
        let message = update.status.message.as_ref().expect("interaction message");
        let data = message
            .parts
            .iter()
            .find_map(|p| match &p.content {
                PartContent::Data(value) => Some(value.clone()),
                _ => None,
            })
            .expect("interaction must be carried as a data part");
        assert_eq!(data["interaction_id"], "i1");
        assert_eq!(data["kind"], "approval");
        assert_eq!(
            data["request"]["tool_input_display"]["command"],
            "rm -rf /tmp/x"
        );
    }

    #[tokio::test]
    async fn turn_matched_by_prompt_id_when_turn_id_unassigned() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .set_prompt_acceptance_without_turn("new-prompt", "running")
            .await;
        fixture.kimi.enqueue_turn(json!({
            "turn_id": "late-turn",
            "outcome": "completed",
            "error": null,
            "items": [
                {"type": "user_message", "item_id": "um-new-prompt", "prompt_ids": ["new-prompt"]},
                {"type": "assistant_message", "text": "late answer"}
            ]
        }));
        let events = fixture
            .execute_until_terminal("task-late", "ctx-late", "hi")
            .await;
        let completed = events.iter().position(is_completed).unwrap();
        let artifact = events
            .iter()
            .position(is_artifact_with_text("late answer"))
            .unwrap();
        assert!(artifact < completed);
        let link = fixture.store.current_prompt("task-late").await.unwrap();
        assert_eq!(
            link.turn_id.as_deref(),
            Some("late-turn"),
            "turn discovered by prompt correlation must be recorded"
        );
    }

    #[tokio::test]
    async fn completed_turn_without_assistant_text_emits_empty_artifact() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .set_prompt_acceptance("new-prompt", "new-turn", "running")
            .await;
        fixture.kimi.enqueue_turn(json!({
            "turn_id": "new-turn",
            "outcome": "completed",
            "error": null,
            "items": [
                {"type": "user_message", "item_id": "um-new-prompt", "prompt_ids": ["new-prompt"]}
            ]
        }));
        let events = fixture
            .execute_until_terminal("task-empty", "ctx-empty", "hi")
            .await;
        let completed = events.iter().position(is_completed).unwrap();
        let artifact = events
            .iter()
            .position(|e| matches!(e, StreamResponse::ArtifactUpdate(_)))
            .expect("successful turn without text still emits an artifact");
        assert!(artifact < completed);
        let StreamResponse::ArtifactUpdate(update) = &events[artifact] else {
            unreachable!()
        };
        assert_eq!(update.artifact.parts[0].as_text(), Some(""));
    }

    #[tokio::test]
    async fn verified_openapi_shapes_drive_prompt_and_turn_correlation() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .set_prompt_acceptance("new-prompt", "turn-100", "queued")
            .await;
        // 与已核实 OpenAPI 完全一致的旧完成 turn（不能成为新任务的结果）
        fixture.kimi.enqueue_turn(json!({
            "turn_id": "turn-099",
            "outcome": "completed",
            "error": null,
            "items": [
                {"type": "user_message", "item_id": "um-old", "prompt_ids": ["prompt-old"]},
                {"type": "assistant_message", "text": "previous answer"}
            ]
        }));
        let mut stream = fixture.execute("task-openapi", "ctx-openapi", "new request");
        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(is_submitted(&first));
        // 驱动流完成 prompt 提交；queued 期间不得产生新事件
        assert!(
            tokio::time::timeout(Duration::from_millis(250), stream.next())
                .await
                .is_err(),
            "queued prompt must not advance to working"
        );
        // 服务端激活 prompt 并落出关联的新 turn（queued → active）
        fixture
            .kimi
            .set_prompt_status("new-prompt", "running")
            .await;
        fixture.kimi.enqueue_turn(json!({
            "turn_id": "turn-100",
            "outcome": "completed",
            "error": null,
            "items": [
                {"type": "user_message", "item_id": "um-new-prompt", "prompt_ids": ["new-prompt"]},
                {"type": "assistant_message", "text": "fresh answer"}
            ]
        }));
        let mut events = vec![first];
        while let Some(event) = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("stream must terminate")
        {
            events.push(event.unwrap());
        }
        let completed = events.iter().position(is_completed).unwrap();
        let artifact = events
            .iter()
            .position(is_artifact_with_text("fresh answer"))
            .unwrap();
        assert!(artifact < completed);
        assert!(!events.iter().any(is_artifact_with_text("previous answer")));
        let StreamResponse::ArtifactUpdate(update) = &events[artifact] else {
            unreachable!()
        };
        assert!(
            update.artifact.artifact_id.starts_with("turn-100"),
            "artifact ID derives from the correlated turn_id: {}",
            update.artifact.artifact_id
        );

        // 模拟服务的原始文档形状与已核实 OpenAPI 一致
        let client = reqwest::Client::new();
        let base = fixture.kimi.url();
        let turns: Value = client
            .get(format!(
                "{base}/api/v1/sessions/session-1/agents/main/turns"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(turns["data"]["turns"].is_array(), "{turns}");
        assert!(turns["data"].get("items").is_none(), "{turns}");
        let prompts: Value = client
            .get(format!("{base}/api/v1/sessions/session-1/prompts"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(prompts["data"].get("active").is_some(), "{prompts}");
        assert!(prompts["data"]["queued"].is_array(), "{prompts}");
        assert!(prompts["data"].get("items").is_none(), "{prompts}");
    }

    #[test]
    fn extract_assistant_text_reads_only_assistant_message_items() {
        let turn = json!({
            "turn_id": "t",
            "outcome": "completed",
            "error": null,
            "items": [
                {"type": "user_message", "item_id": "um-1", "prompt_ids": ["p1"], "text": "question"},
                {"type": "assistant_message", "text": "answer"},
                {"type": "assistant_message", "text": "more"},
                {"type": "tool_call", "text": "trace"}
            ]
        });
        assert_eq!(extract_assistant_text(&turn), "answer\nmore");
        let silent = json!({"turn_id": "t", "outcome": "completed", "error": null, "items": []});
        assert_eq!(extract_assistant_text(&silent), "");
    }
}
