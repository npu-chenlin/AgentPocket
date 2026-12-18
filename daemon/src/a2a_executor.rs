//! A2A 任务执行器：把任务执行为关联的 Kimi prompt/turn，绝不以会话中旧
//! turn 或全局最后一次结果作为新任务的完成证据。

use crate::{
    a2a_store::{A2aStore, PromptLink},
    a2a_types::PromptAcceptance,
    kimi_web_api::KimiWebApi,
};
use a2a::*;
use a2a_server::{AgentExecutor, ExecutorContext};
use futures::{stream::BoxStream, StreamExt};
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// 结构化交互响应消息（Data Part）的扩展标记：续跑同一任务。
pub(crate) const INTERACTION_RESPONSE_URN: &str = "urn:agentpocket:interactions:1";

#[derive(Clone)]
pub struct KimiExecutor {
    api: KimiWebApi,
    store: A2aStore,
    default_model: Option<String>,
    permission_mode: String,
    poll_interval: Duration,
}

impl KimiExecutor {
    #[allow(dead_code)] // 服务装配由后续任务接入
    pub fn new(
        api: KimiWebApi,
        store: A2aStore,
        default_model: Option<String>,
        permission_mode: String,
    ) -> Self {
        Self {
            api,
            store,
            default_model,
            permission_mode,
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
                    yield input_required_event(&task_id, &context_id, &interaction)?;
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

    /// 结构化交互响应续跑：把 Data Part 路由到 respond_to_interaction，
    /// 随后按已记录的 prompt/turn 关联恢复轮询同一任务，绝不新建 prompt。
    fn continue_interaction(
        &self,
        ctx: &ExecutorContext,
        data: &Value,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let this = self.clone();
        let task_id = ctx.task_id.clone();
        let context_id = ctx.context_id.clone();
        let data = data.clone();
        Box::pin(async_stream::try_stream! {
            let Some(session_id) = this.store.session_for_context(&context_id).await else {
                Err::<(), A2AError>(A2AError::invalid_request(format!(
                    "task {task_id} has no bound Kimi session to answer"
                )))?;
                unreachable!()
            };
            let interaction_id = data["interaction_id"]
                .as_str()
                .ok_or_else(|| {
                    A2AError::invalid_params("interaction response requires an interaction_id")
                })?
                .to_string();
            crate::kimi_web_api::KimiWebApi::validate_interaction_response(&data)
                .map_err(A2AError::invalid_params)?;
            this.api
                .respond_to_interaction(&session_id, &interaction_id, data)
                .await
                .map_err(A2AError::internal)?;
            let Some(link) = this.store.current_prompt(&task_id).await else {
                Err::<(), A2AError>(A2AError::invalid_request(format!(
                    "task {task_id} has no recorded prompt to resume"
                )))?;
                unreachable!()
            };
            yield status_event(&task_id, &context_id, TaskState::Working, None);
            let accepted = acceptance_from_link(&link);
            let mut events =
                this.poll_prompt(&task_id, &context_id, &session_id, &link.prompt_id, &accepted);
            while let Some(event) = events.next().await {
                yield event?;
            }
        })
    }

    /// 重启恢复（metadata.recovery=true）：核对既有 prompt ID，绝不重复执行。
    /// 已接受的 prompt 只轮询；证明未被接受过的才以同一 ID+原文重试；
    /// 会话已删除则任务失败；关联缺失则保留未终态并给出诊断消息。
    fn recover(
        &self,
        ctx: &ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let this = self.clone();
        let task_id = ctx.task_id.clone();
        let context_id = ctx.context_id.clone();
        let history_text = ctx.stored_task.as_ref().and_then(|task| {
            task.history
                .as_ref()?
                .iter()
                .rev()
                .find(|m| m.role == Role::User)
                .and_then(|m| m.text())
                .map(str::to_string)
        });
        Box::pin(async_stream::try_stream! {
            let Some(session_id) = this.store.session_for_context(&context_id).await else {
                yield status_event(
                    &task_id,
                    &context_id,
                    TaskState::Failed,
                    Some(Message::new(Role::Agent, vec![Part::text(
                        "recovery: no Kimi session is bound to this context",
                    )])),
                );
                return;
            };
            if let Err(error) = this.api.get_session(&session_id).await {
                yield status_event(
                    &task_id,
                    &context_id,
                    TaskState::Failed,
                    Some(Message::new(Role::Agent, vec![Part::text(format!(
                        "recovery: Kimi session {session_id} is unavailable: {error}"
                    ))])),
                );
                return;
            }
            let Some(mut link) = this.store.current_prompt(&task_id).await else {
                // 崩溃发生在记录 prompt 之前：从未派发，可用历史原文安全重跑
                match history_text {
                    Some(text) => {
                        let prompt_id = uuid::Uuid::now_v7().to_string();
                        this.store.record_prompt(&task_id, &prompt_id, &text).await?;
                        let accepted = this
                            .api
                            .put_prompt(&session_id, &prompt_id, &text)
                            .await
                            .map_err(A2AError::internal)?;
                        this.store
                            .record_turn(&task_id, accepted.turn_id.as_deref())
                            .await?;
                        yield status_event(&task_id, &context_id, TaskState::Working, None);
                        let mut events = this.poll_prompt(
                            &task_id, &context_id, &session_id, &prompt_id, &accepted,
                        );
                        while let Some(event) = events.next().await {
                            yield event?;
                        }
                    }
                    None => {
                        yield status_event(
                            &task_id,
                            &context_id,
                            TaskState::Failed,
                            Some(Message::new(Role::Agent, vec![Part::text(
                                "recovery: task has no recorded prompt and no user text to resubmit",
                            )])),
                        );
                    }
                }
                return;
            };
            if link.status != "accepted" {
                // PUT 响应可能丢失：先核对服务端是否已静默接受，绝不盲目重发
                let turns = this.api.list_turns(&session_id).await.map_err(A2AError::internal)?;
                let prompts = this
                    .api
                    .list_prompts(&session_id)
                    .await
                    .map_err(A2AError::internal)?;
                let server_turn = find_correlated_turn(&turns, None, &link.prompt_id, "");
                let server_entry = find_prompt_entry(&prompts, &link.prompt_id);
                if server_turn.is_some() || server_entry.is_some() {
                    let turn_id = server_turn
                        .and_then(|turn| turn["turn_id"].as_str())
                        .or_else(|| server_entry.and_then(|entry| entry["turn_id"].as_str()));
                    this.store.record_turn(&task_id, turn_id).await?;
                    link = this
                        .store
                        .current_prompt(&task_id)
                        .await
                        .expect("prompt link was just reconciled");
                } else if link.text.is_empty() {
                    yield status_event(
                        &task_id,
                        &context_id,
                        TaskState::Working,
                        Some(Message::new(Role::Agent, vec![Part::text(format!(
                            "recovery: prompt {} was never accepted and its original text is \
                             unknown; task left unfinished",
                            link.prompt_id
                        ))])),
                    );
                    return;
                } else {
                    // 证明在接受前丢失：以同一 prompt ID 与原文幂等重试
                    let accepted = this
                        .api
                        .put_prompt(&session_id, &link.prompt_id, &link.text)
                        .await
                        .map_err(A2AError::internal)?;
                    this.store
                        .record_turn(&task_id, accepted.turn_id.as_deref())
                        .await?;
                    yield status_event(&task_id, &context_id, TaskState::Working, None);
                    let mut events = this.poll_prompt(
                        &task_id, &context_id, &session_id, &link.prompt_id, &accepted,
                    );
                    while let Some(event) = events.next().await {
                        yield event?;
                    }
                    return;
                }
            }
            // 已接受：单次探测后接续轮询，绝不重发
            let interactions = this
                .api
                .list_interactions(&session_id)
                .await
                .map_err(A2AError::internal)?;
            if let Some(interaction) = interactions.into_iter().next() {
                yield input_required_event(&task_id, &context_id, &interaction)?;
                return;
            }
            let turns = this.api.list_turns(&session_id).await.map_err(A2AError::internal)?;
            let turn = find_correlated_turn(&turns, link.turn_id.as_deref(), &link.prompt_id, "")
                .cloned();
            match turn {
                Some(turn) => match turn["outcome"].as_str() {
                    Some("completed") => {
                        let text = extract_assistant_text(&turn);
                        yield artifact_event(&task_id, &context_id, &turn, text);
                        yield status_event(&task_id, &context_id, TaskState::Completed, None);
                    }
                    Some("failed") => {
                        let reason = failure_reason(&turn);
                        yield status_event(
                            &task_id,
                            &context_id,
                            TaskState::Failed,
                            Some(Message::new(Role::Agent, vec![Part::text(reason)])),
                        );
                    }
                    _ => {
                        yield status_event(&task_id, &context_id, TaskState::Working, None);
                        let accepted = acceptance_from_link(&link);
                        let mut events = this.poll_prompt(
                            &task_id, &context_id, &session_id, &link.prompt_id, &accepted,
                        );
                        while let Some(event) = events.next().await {
                            yield event?;
                        }
                    }
                },
                None => {
                    let prompts = this
                        .api
                        .list_prompts(&session_id)
                        .await
                        .map_err(A2AError::internal)?;
                    if find_prompt_entry(&prompts, &link.prompt_id).is_some() {
                        yield status_event(&task_id, &context_id, TaskState::Working, None);
                        let accepted = acceptance_from_link(&link);
                        let mut events = this.poll_prompt(
                            &task_id, &context_id, &session_id, &link.prompt_id, &accepted,
                        );
                        while let Some(event) = events.next().await {
                            yield event?;
                        }
                    } else {
                        yield status_event(
                            &task_id,
                            &context_id,
                            TaskState::Working,
                            Some(Message::new(Role::Agent, vec![Part::text(format!(
                                "recovery: prompt {} has no correlated turn and is no longer \
                                 active or queued; task left unfinished",
                                link.prompt_id
                            ))])),
                        );
                    }
                }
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

/// 在已核实的 active/queued 形状中查找本 prompt 的条目。
fn find_prompt_entry<'a>(prompts: &'a Value, prompt_id: &str) -> Option<&'a Value> {
    std::iter::once(&prompts["active"])
        .chain(prompts["queued"].as_array().into_iter().flatten())
        .filter(|entry| !entry.is_null())
        .find(|entry| entry["prompt_id"].as_str() == Some(prompt_id))
}

/// 待处理交互映射为 InputRequired 状态事件，完整交互内容放 Data Part。
fn input_required_event(
    task_id: &str,
    context_id: &str,
    interaction: &crate::a2a_types::InteractionRequest,
) -> Result<StreamResponse, A2AError> {
    let data = serde_json::to_value(interaction).map_err(|e| A2AError::internal(e.to_string()))?;
    let mut message = Message::new(Role::Agent, vec![Part::data(data)]);
    message.metadata = Some(HashMap::from([(
        "interaction_id".to_string(),
        Value::String(interaction.interaction_id.clone()),
    )]));
    Ok(status_event(
        task_id,
        context_id,
        TaskState::InputRequired,
        Some(message),
    ))
}

/// 从持久化的 prompt 关联重建轮询所需的接受凭据（恢复/续跑用）。
fn acceptance_from_link(link: &PromptLink) -> PromptAcceptance {
    PromptAcceptance {
        prompt_id: link.prompt_id.clone(),
        user_message_id: String::new(),
        status: "running".to_string(),
        accepted_as: "existing".to_string(),
        turn_id: link.turn_id.clone(),
    }
}

/// 带 urn:agentpocket:interactions:1 扩展标记的消息中的 Data Part
/// 即结构化交互响应。
fn interaction_response_data(message: &Message) -> Option<&Value> {
    let tagged = message
        .extensions
        .as_ref()
        .is_some_and(|ext| ext.iter().any(|e| e == INTERACTION_RESPONSE_URN));
    if !tagged {
        return None;
    }
    message.parts.iter().find_map(|part| match &part.content {
        PartContent::Data(value) => Some(value),
        _ => None,
    })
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
            let recovery = ctx
                .metadata
                .as_ref()
                .and_then(|m| m.get("recovery"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let interaction_data = ctx.message.as_ref().and_then(interaction_response_data);
            let mut events = if recovery {
                this.recover(&ctx)
            } else if let Some(data) = interaction_data {
                this.continue_interaction(&ctx, data)
            } else {
                this.execute_new(ctx)
            };
            while let Some(event) = events.next().await {
                yield event?;
            }
        })
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let this = self.clone();
        Box::pin(async_stream::stream! {
            let Some(session_id) = this.store.session_for_context(&ctx.context_id).await else {
                yield Err(A2AError::task_not_found(&ctx.task_id));
                return;
            };
            match this.api.cancel_session(&session_id, true).await {
                // 成功时不发事件：官方 handler 已用 begin_cancel 提交了
                // Canceled（含其时间戳与消息），再发事件会违反终态不可变
                Ok(true) => (),
                Ok(false) => yield Err(A2AError::new(
                    a2a::error_code::TASK_NOT_CANCELABLE,
                    format!("task {} cannot be cancelled", ctx.task_id),
                )),
                Err(error) => yield Err(A2AError::internal(error)),
            }
        })
    }
}

impl KimiExecutor {
    fn execute_new(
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
                        .create_session(
                            &tenant,
                            &model,
                            "[A2A] task",
                            &this.permission_mode,
                        )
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
            this.store
                .record_prompt(&ctx.task_id, &prompt_id, &text)
                .await?;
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
}

#[cfg(test)]
mod tests {
    use super::{extract_assistant_text, INTERACTION_RESPONSE_URN};
    use crate::test_support::*;
    use a2a::*;
    use a2a_server::{middleware::ServiceParams, RequestHandler, TaskStore};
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

    // ------------------------------------------------------------------
    // 结构化交互续跑（approval/question 响应恢复同一任务）
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn approval_response_continues_the_same_task() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .pending_approval("interaction-1", "Bash", "cargo test");
        fixture
            .execute_until_input_required("task-1", "ctx-1", "run tests")
            .await;
        let response = json!({
            "kind": "approval", "decision": "approved", "interaction_id": "interaction-1"
        });
        let events = fixture
            .continue_with_data("task-1", "ctx-1", response)
            .await;
        assert!(events.iter().any(is_working), "{events:?}");
        assert_eq!(
            fixture.kimi.interaction_response("interaction-1").unwrap()["decision"],
            "approved"
        );
        assert_eq!(
            fixture.kimi.session_count(),
            1,
            "continuation must reuse the same session"
        );
    }

    #[tokio::test]
    async fn rejected_and_cancelled_decisions_continue_the_same_task() {
        for decision in ["rejected", "cancelled"] {
            let fixture = ExecutorFixture::new().await;
            fixture
                .kimi
                .pending_approval("interaction-1", "Bash", "cargo test");
            fixture
                .execute_until_input_required("task-1", "ctx-1", "run tests")
                .await;
            let response = json!({
                "kind": "approval", "decision": decision, "interaction_id": "interaction-1"
            });
            let events = fixture
                .continue_with_data("task-1", "ctx-1", response)
                .await;
            assert!(events.iter().any(is_working), "{decision}: {events:?}");
            assert_eq!(
                fixture.kimi.interaction_response("interaction-1").unwrap()["decision"],
                decision
            );
            assert_eq!(fixture.kimi.session_count(), 1);
        }
    }

    #[tokio::test]
    async fn question_answers_of_every_kind_continue_the_same_task() {
        let answers = vec![
            json!({"q1": {"kind": "single", "option_id": "a"}}),
            json!({"q1": {"kind": "multi", "option_ids": ["a", "b"]}}),
            json!({"q1": {"kind": "other", "text": "free form"}}),
            json!({"q1": {"kind": "multi_with_other", "option_ids": ["a"], "other_text": "more"}}),
            json!({"q1": {"kind": "skipped"}}),
        ];
        for (index, answer) in answers.iter().enumerate() {
            let fixture = ExecutorFixture::new().await;
            let interaction_id = format!("question-{index}");
            fixture.kimi.enqueue_interaction(json!({
                "interaction_id": interaction_id,
                "agent_id": "main",
                "tool_call_id": null,
                "kind": "question",
                "request": {"questions": [{"question_id": "q1", "kind": "single"}]}
            }));
            fixture
                .execute_until_input_required("task-1", "ctx-1", "choose")
                .await;
            let response = json!({
                "kind": "question", "interaction_id": interaction_id, "answers": answer
            });
            let events = fixture
                .continue_with_data("task-1", "ctx-1", response)
                .await;
            assert!(events.iter().any(is_working), "answer {index}: {events:?}");
            let posted = fixture
                .kimi
                .interaction_response(&interaction_id)
                .expect("question response must be posted");
            assert_eq!(
                &posted["answers"], answer,
                "answer {index} posted unchanged"
            );
            assert_eq!(fixture.kimi.session_count(), 1);
        }
    }

    #[tokio::test]
    async fn approved_approval_resumes_polling_the_same_prompt_to_completion() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .set_prompt_acceptance("p", "turn-1", "running")
            .await;
        fixture
            .kimi
            .pending_approval("interaction-1", "Bash", "cargo test");
        fixture.kimi.enqueue_turn(json!({
            "turn_id": "turn-1",
            "outcome": "completed",
            "error": null,
            "items": [
                {"type": "user_message", "item_id": "um-p", "prompt_ids": ["p"]},
                {"type": "assistant_message", "text": "tests passed"}
            ]
        }));
        fixture
            .execute_until_input_required("task-1", "ctx-1", "run tests")
            .await;
        let events = fixture
            .continue_with_data(
                "task-1",
                "ctx-1",
                json!({"kind": "approval", "decision": "approved", "interaction_id": "interaction-1"}),
            )
            .await;
        assert!(
            events.iter().any(is_artifact_with_text("tests passed")),
            "{events:?}"
        );
        assert!(events.iter().any(is_completed), "{events:?}");
        assert_eq!(
            fixture.kimi.put_prompt_count(),
            1,
            "structured continuation must not submit a new prompt"
        );
        let link = fixture.store.current_prompt("task-1").await.unwrap();
        assert_eq!(link.turn_id.as_deref(), Some("turn-1"));
    }

    #[tokio::test]
    async fn plain_text_continuation_submits_a_new_prompt_on_the_same_session() {
        let fixture = ExecutorFixture::new().await;
        fixture.kimi.pending_approval("interaction-1", "Bash", "ls");
        fixture
            .execute_until_input_required("task-1", "ctx-1", "do it")
            .await;
        fixture.kimi.resolve_interaction("interaction-1");
        fixture
            .kimi
            .complete_prompt("p2", "turn-2", "plain answer")
            .await;
        let events = fixture
            .execute_until_terminal("task-1", "ctx-1", "never mind, just say hi")
            .await;
        assert!(
            events.iter().any(is_artifact_with_text("plain answer")),
            "{events:?}"
        );
        assert!(events.iter().any(is_completed), "{events:?}");
        assert_eq!(
            fixture.kimi.session_count(),
            1,
            "same context keeps the session"
        );
        assert_eq!(
            fixture.kimi.put_prompt_count(),
            2,
            "plain text is a new prompt"
        );
        let link = fixture.store.current_prompt("task-1").await.unwrap();
        assert_eq!(link.turn_id.as_deref(), Some("turn-2"));
    }

    // ------------------------------------------------------------------
    // 取消
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn cancel_calls_kimi_cancel() {
        // 成功时执行器不再发事件：官方 handler 已用 begin_cancel 提交了
        // Canceled，执行器再发带新时间戳的 Canceled 事件会撞上存储的终态
        // 不可变校验
        let fixture = ExecutorFixture::new().await;
        fixture
            .store
            .bind_session("ctx-1", "session-1")
            .await
            .unwrap();
        let events = fixture.cancel("task-1", "ctx-1").await;
        assert!(events.is_empty(), "{events:?}");
        let requests = fixture.kimi.requests();
        let cancel = requests
            .iter()
            .find(|r| r.method == "POST" && r.path == "/api/v1/sessions/session-1:cancel")
            .expect("Kimi :cancel must be called");
        assert_eq!(cancel.body["agent_id"], "main");
        assert_eq!(cancel.body["include_background"], true);
    }

    #[tokio::test]
    async fn cancel_refused_by_kimi_is_task_not_cancelable() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .store
            .bind_session("ctx-1", "session-1")
            .await
            .unwrap();
        fixture.kimi.refuse_cancel();
        let events = fixture.cancel("task-1", "ctx-1").await;
        assert_eq!(events.len(), 1, "{events:?}");
        let error = events[0].as_ref().expect_err("refusal must be an error");
        assert_eq!(error.code, error_code::TASK_NOT_CANCELABLE, "{error}");
    }

    #[tokio::test]
    async fn cancel_without_bound_session_is_task_not_found() {
        let fixture = ExecutorFixture::new().await;
        let events = fixture.cancel("task-1", "ctx-unbound").await;
        assert_eq!(events.len(), 1, "{events:?}");
        let error = events[0].as_ref().expect_err("unbound context must fail");
        assert_eq!(error.code, error_code::TASK_NOT_FOUND, "{error}");
    }

    // ------------------------------------------------------------------
    // 经官方 handler 的取消：begin_cancel 先提交 Canceled，执行器结果被
    // 如实反映——拒绝时必须把任务恢复到取消前的精确快照
    // ------------------------------------------------------------------

    fn working_task_with_history(id: &str, context_id: &str) -> Task {
        let mut task = Task {
            id: id.into(),
            context_id: context_id.into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: Some(chrono::Utc::now()),
            },
            artifacts: Some(vec![Artifact {
                artifact_id: "art-1".into(),
                name: Some("partial".into()),
                description: None,
                parts: vec![Part::text("partial output")],
                metadata: None,
                extensions: None,
            }]),
            history: Some(vec![Message::new(
                Role::User,
                vec![Part::text("run tests")],
            )]),
            metadata: None,
        };
        task.history
            .as_mut()
            .unwrap()
            .push(Message::new(Role::Agent, vec![Part::text("on it")]));
        task
    }

    async fn seed_owned_task(fixture: &ExecutorFixture, task: Task) {
        fixture
            .store
            .bind_session(&task.context_id, "session-1")
            .await
            .unwrap();
        fixture
            .store
            .link_task(&task.id, "wd_test", &task.context_id, "m1", "sha256:x")
            .await
            .unwrap();
        fixture.store.create(task).await.unwrap();
    }

    fn cancel_request(id: &str) -> CancelTaskRequest {
        CancelTaskRequest {
            id: id.into(),
            tenant: Some("wd_test".into()),
            metadata: None,
        }
    }

    #[tokio::test]
    async fn refused_cancel_restores_the_prior_task_snapshot() {
        let fixture = ExecutorFixture::new().await;
        fixture.kimi.refuse_cancel();
        let prior = working_task_with_history("task-1", "ctx-1");
        seed_owned_task(&fixture, prior.clone()).await;
        let params = ServiceParams::new();
        let error = fixture
            .handler
            .cancel_task(&params, cancel_request("task-1"))
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::TASK_NOT_CANCELABLE, "{error}");
        let after = fixture
            .handler
            .get_task(
                &params,
                GetTaskRequest {
                    id: "task-1".into(),
                    tenant: Some("wd_test".into()),
                    history_length: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            after, prior,
            "a refused cancel must restore the exact pre-cancel snapshot"
        );
    }

    #[tokio::test]
    async fn successful_cancel_commits_canceled_through_the_handler() {
        let fixture = ExecutorFixture::new().await;
        let prior = working_task_with_history("task-1", "ctx-1");
        seed_owned_task(&fixture, prior).await;
        let params = ServiceParams::new();
        let canceled = fixture
            .handler
            .cancel_task(&params, cancel_request("task-1"))
            .await
            .unwrap();
        assert_eq!(canceled.status.state, TaskState::Canceled);
        let stored = fixture.store.get("task-1").await.unwrap().unwrap();
        assert_eq!(stored.status.state, TaskState::Canceled);
        // 重复取消幂等返回已取消任务
        let again = fixture
            .handler
            .cancel_task(&params, cancel_request("task-1"))
            .await
            .unwrap();
        assert_eq!(again.status.state, TaskState::Canceled);
    }

    #[tokio::test]
    async fn cancel_of_terminal_task_is_not_cancelable_and_leaves_it_untouched() {
        let fixture = ExecutorFixture::new().await;
        let mut terminal = working_task_with_history("task-1", "ctx-1");
        terminal.status.state = TaskState::Completed;
        seed_owned_task(&fixture, terminal.clone()).await;
        let params = ServiceParams::new();
        let error = fixture
            .handler
            .cancel_task(&params, cancel_request("task-1"))
            .await
            .unwrap_err();
        assert_eq!(error.code, error_code::TASK_NOT_CANCELABLE, "{error}");
        let after = fixture.store.get("task-1").await.unwrap().unwrap();
        assert_eq!(after, terminal, "a terminal task must not be modified");
        assert!(
            !fixture
                .kimi
                .requests()
                .iter()
                .any(|r| r.path.ends_with(":cancel")),
            "a terminal task must never reach Kimi :cancel"
        );
    }

    // ------------------------------------------------------------------
    // 恢复（重启后重新挂回官方 handler）
    // ------------------------------------------------------------------

    fn unfinished_task(id: &str, context_id: &str, text: &str) -> Task {
        Task {
            id: id.into(),
            context_id: context_id.into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: Some(chrono::Utc::now()),
            },
            artifacts: None,
            history: Some(vec![Message::new(Role::User, vec![Part::text(text)])]),
            metadata: None,
        }
    }

    #[tokio::test]
    async fn recovery_reconciles_prompt_id_after_response_loss() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .complete_prompt("prompt-1", "turn-1", "recovered result")
            .await;
        fixture
            .store
            .bind_session("ctx-1", "session-1")
            .await
            .unwrap();
        fixture
            .store
            .create(unfinished_task("task-1", "ctx-1", "run tests"))
            .await
            .unwrap();
        fixture
            .store
            .record_prompt("task-1", "prompt-1", "run tests")
            .await
            .unwrap();
        fixture
            .store
            .record_turn("task-1", Some("turn-1"))
            .await
            .unwrap();
        let events = fixture.handler.recover_unfinished().await.unwrap();
        assert!(
            events.iter().any(is_artifact_with_text("recovered result")),
            "{events:?}"
        );
        assert!(events.iter().any(is_completed), "{events:?}");
        assert_eq!(
            fixture.kimi.put_prompt_count(),
            0,
            "an accepted prompt must never be resubmitted"
        );
    }

    #[tokio::test]
    async fn recovery_fails_task_when_session_is_deleted() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .store
            .bind_session("ctx-1", "session-1")
            .await
            .unwrap();
        fixture
            .store
            .create(unfinished_task("task-1", "ctx-1", "run tests"))
            .await
            .unwrap();
        fixture
            .store
            .record_prompt("task-1", "prompt-1", "run tests")
            .await
            .unwrap();
        fixture
            .store
            .record_turn("task-1", Some("turn-1"))
            .await
            .unwrap();
        fixture.kimi.delete_session("session-1");
        let events = fixture.handler.recover_unfinished().await.unwrap();
        assert!(events.iter().any(is_failed), "{events:?}");
        let task = fixture.store.get("task-1").await.unwrap().unwrap();
        assert_eq!(task.status.state, TaskState::Failed);
        assert_eq!(fixture.kimi.put_prompt_count(), 0);
    }

    #[tokio::test]
    async fn recovery_leaves_task_unfinished_with_diagnostic_when_correlation_is_missing() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .store
            .bind_session("ctx-1", "session-1")
            .await
            .unwrap();
        fixture
            .store
            .create(unfinished_task("task-1", "ctx-1", "run tests"))
            .await
            .unwrap();
        fixture
            .store
            .record_prompt("task-1", "prompt-1", "run tests")
            .await
            .unwrap();
        fixture
            .store
            .record_turn("task-1", Some("turn-1"))
            .await
            .unwrap();
        let events = fixture.handler.recover_unfinished().await.unwrap();
        let diagnostic = events
            .iter()
            .find_map(|e| match e {
                StreamResponse::StatusUpdate(s) if s.status.state == TaskState::Working => {
                    s.status.message.as_ref().and_then(Message::text)
                }
                _ => None,
            })
            .expect("missing correlation must emit a diagnostic status message");
        assert!(diagnostic.contains("prompt-1"), "{diagnostic}");
        assert!(
            !events.iter().any(is_completed) && !events.iter().any(is_failed),
            "{events:?}"
        );
        let task = fixture.store.get("task-1").await.unwrap().unwrap();
        assert!(!task.status.state.is_terminal(), "task stays unfinished");
        assert_eq!(fixture.kimi.put_prompt_count(), 0);
        assert_eq!(fixture.store.unfinished_tasks().await.len(), 1);
    }

    #[tokio::test]
    async fn recovery_resubmits_prompt_proven_absent_with_identical_id_and_content() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .set_prompt_acceptance("prompt-1", "turn-1", "running")
            .await;
        fixture
            .store
            .bind_session("ctx-1", "session-1")
            .await
            .unwrap();
        fixture
            .store
            .create(unfinished_task("task-1", "ctx-1", "run tests"))
            .await
            .unwrap();
        // PUT 从未到达服务端：链接停留在 recorded
        fixture
            .store
            .record_prompt("task-1", "prompt-1", "run tests")
            .await
            .unwrap();
        let handler = fixture.handler.clone();
        let recovery = tokio::spawn(async move { handler.recover_unfinished().await });
        fixture.kimi.wait_for_put_prompts(1).await;
        fixture.kimi.enqueue_turn(json!({
            "turn_id": "turn-1",
            "outcome": "completed",
            "error": null,
            "items": [
                {"type": "user_message", "item_id": "um-prompt-1", "prompt_ids": ["prompt-1"]},
                {"type": "assistant_message", "text": "recovered result"}
            ]
        }));
        let events = recovery.await.unwrap().unwrap();
        assert!(
            events.iter().any(is_artifact_with_text("recovered result")),
            "{events:?}"
        );
        assert!(events.iter().any(is_completed), "{events:?}");
        assert_eq!(fixture.kimi.put_prompt_count(), 1);
        let put = fixture
            .kimi
            .requests()
            .into_iter()
            .find(|r| r.method == "PUT")
            .unwrap();
        assert!(
            put.path.ends_with("/prompts/prompt-1"),
            "retry must reuse the identical prompt ID: {}",
            put.path
        );
        assert_eq!(put.body["content"][0]["text"], "run tests");
        let link = fixture.store.current_prompt("task-1").await.unwrap();
        assert_eq!(link.turn_id.as_deref(), Some("turn-1"));
    }

    #[tokio::test]
    async fn recovery_resumes_polling_for_active_prompt() {
        let fixture = ExecutorFixture::new().await;
        fixture.kimi.seed_prompt("prompt-1", "run tests", "running");
        fixture
            .store
            .bind_session("ctx-1", "session-1")
            .await
            .unwrap();
        fixture
            .store
            .create(unfinished_task("task-1", "ctx-1", "run tests"))
            .await
            .unwrap();
        fixture
            .store
            .record_prompt("task-1", "prompt-1", "run tests")
            .await
            .unwrap();
        fixture.store.record_turn("task-1", None).await.unwrap();
        let handler = fixture.handler.clone();
        let recovery = tokio::spawn(async move { handler.recover_unfinished().await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        fixture.kimi.enqueue_turn(json!({
            "turn_id": "turn-9",
            "outcome": "completed",
            "error": null,
            "items": [
                {"type": "user_message", "item_id": "um-prompt-1", "prompt_ids": ["prompt-1"]},
                {"type": "assistant_message", "text": "late result"}
            ]
        }));
        let events = recovery.await.unwrap().unwrap();
        assert!(
            events.iter().any(is_artifact_with_text("late result")),
            "{events:?}"
        );
        assert!(events.iter().any(is_completed), "{events:?}");
        assert_eq!(fixture.kimi.put_prompt_count(), 0);
        let link = fixture.store.current_prompt("task-1").await.unwrap();
        assert_eq!(link.turn_id.as_deref(), Some("turn-9"));
    }

    // ------------------------------------------------------------------
    // 全链路：结构化响应经官方 handler 续跑同一任务
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn structured_response_through_handler_resumes_same_task_to_completion() {
        let fixture = ExecutorFixture::new().await;
        fixture
            .kimi
            .set_prompt_acceptance("p", "turn-1", "running")
            .await;
        fixture
            .kimi
            .pending_approval("interaction-1", "Bash", "cargo test");
        fixture.kimi.enqueue_turn(json!({
            "turn_id": "turn-1",
            "outcome": "completed",
            "error": null,
            "items": [
                {"type": "user_message", "item_id": "um-p", "prompt_ids": ["p"]},
                {"type": "assistant_message", "text": "tests passed"}
            ]
        }));
        let params = ServiceParams::new();
        let task = match fixture
            .handler
            .send_message(&params, send_request("wd_test", "m1", "run tests"))
            .await
            .unwrap()
        {
            SendMessageResponse::Task(task) => task,
            other => panic!("expected task: {other:?}"),
        };
        // 等待首轮执行落到 InputRequired 并退出执行管理器
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let current = fixture
                .handler
                .get_task(
                    &params,
                    GetTaskRequest {
                        id: task.id.clone(),
                        tenant: Some("wd_test".into()),
                        history_length: None,
                    },
                )
                .await
                .unwrap();
            if current.status.state == TaskState::InputRequired {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "task never required input"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        let mut message = Message::new(
            Role::User,
            vec![Part::data(json!({
                "kind": "approval", "decision": "approved", "interaction_id": "interaction-1"
            }))],
        );
        message.message_id = "m2".into();
        message.task_id = Some(task.id.clone());
        message.extensions = Some(vec![INTERACTION_RESPONSE_URN.to_string()]);
        let request = SendMessageRequest {
            message,
            tenant: Some("wd_test".into()),
            metadata: None,
            configuration: None,
        };
        let done = match fixture
            .handler
            .send_message(&params, request)
            .await
            .unwrap()
        {
            SendMessageResponse::Task(task) => task,
            other => panic!("expected task: {other:?}"),
        };
        assert_eq!(
            done.id, task.id,
            "structured response resumes the same task"
        );
        assert_eq!(done.status.state, TaskState::Completed, "{done:?}");
        assert_eq!(
            fixture.kimi.interaction_response("interaction-1").unwrap()["decision"],
            "approved"
        );
        assert_eq!(fixture.kimi.session_count(), 1);
        assert_eq!(fixture.kimi.put_prompt_count(), 1);
    }
}
