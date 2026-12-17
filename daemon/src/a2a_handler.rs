use crate::{
    a2a_store::{A2aStore, ReserveOutcome},
    kimi_web_api::KimiWebApi,
};
use a2a::*;
use a2a_server::{middleware::ServiceParams, DefaultRequestHandler, RequestHandler};
use futures::{
    stream::{self, BoxStream},
    StreamExt,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;

type Events = BoxStream<'static, Result<StreamResponse, A2AError>>;

#[derive(Clone)]
pub struct A2aHandler {
    inner: Arc<DefaultRequestHandler>,
    store: A2aStore,
    api: KimiWebApi,
}

/// prepare 的结果：重放直接返回；新派发记录回滚所需信息。
struct Prepared {
    replay: Option<Task>,
    prior: Option<Task>,
    tenant: String,
    message_id: String,
}

impl A2aHandler {
    pub fn new(inner: DefaultRequestHandler, store: A2aStore, api: KimiWebApi) -> Self {
        Self {
            inner: Arc::new(inner),
            store,
            api,
        }
    }

    async fn authorize_task(&self, tenant: Option<&str>, id: &str) -> Result<(), A2AError> {
        let tenant = required_tenant(tenant)?;
        if self.store.task_tenant(id).await.as_deref() != Some(tenant) {
            return Err(A2AError::task_not_found(id));
        }
        Ok(())
    }

    async fn prepare(&self, req: &mut SendMessageRequest) -> Result<Prepared, A2AError> {
        let tenant = required_tenant(req.tenant.as_deref())?.to_owned();
        let (task_context, prior) = if let Some(id) = &req.message.task_id {
            self.authorize_task(Some(&tenant), id).await?;
            use a2a_server::TaskStore;
            let task = self
                .store
                .get(id)
                .await?
                .ok_or_else(|| A2AError::task_not_found(id))?;
            (Some(task.context_id.clone()), Some(task))
        } else {
            (None, None)
        };
        // 终态任务不可重开：后续消息作为同一 context 下的新任务，通过
        // referenceTaskIds 引用原任务。判定在去重之前，改写只在 Fresh 之后，
        // 使同一消息的重放仍按原始内容命中预留。
        let terminal_follow_up = prior
            .as_ref()
            .is_some_and(|task| task.status.state.is_terminal());
        if let Some(config) = req
            .configuration
            .as_ref()
            .and_then(|cfg| cfg.task_push_notification_config.as_ref())
        {
            if config.tenant.as_deref().is_some_and(|t| t != tenant) {
                return Err(A2AError::invalid_params(
                    "push tenant does not match message tenant",
                ));
            }
            validate_url(&config.url).await?;
        }
        // Hash caller input, before adding an opaque/inferred context. Metadata
        // contains HashMaps whose native serialization order is not stable.
        // recovery 标记仅限内部恢复使用，绝不由客户端触发。
        if let Some(metadata) = req.metadata.as_mut() {
            metadata.remove("recovery");
        }
        let mut value =
            serde_json::to_value(&req.message).map_err(|e| A2AError::internal(e.to_string()))?;
        value.sort_all_objects();
        let fingerprint = format!("sha256:{:x}", Sha256::digest(value.to_string().as_bytes()));
        let mut adopt = false;
        let context = match (&req.message.context_id, task_context) {
            (Some(ctx), Some(task_ctx)) if ctx != &task_ctx => {
                return Err(A2AError::invalid_params("task and context do not match"))
            }
            (_, Some(ctx)) => ctx,
            (None, None) => a2a::new_context_id(),
            (Some(ctx), None) => {
                match self.store.context_tenant(ctx).await.as_deref() {
                    Some(owner) if owner != tenant => {
                        return Err(A2AError::invalid_params(
                            "context does not belong to tenant",
                        ))
                    }
                    None => {
                        let session = self
                            .api
                            .get_session(ctx)
                            .await
                            .map_err(|_| A2AError::invalid_params("unknown A2A context"))?;
                        if session["workspace_id"].as_str() != Some(tenant.as_str())
                            || session["id"].as_str() != Some(ctx)
                        {
                            return Err(A2AError::invalid_params(
                                "session does not belong to tenant",
                            ));
                        }
                        adopt = true;
                    }
                    _ => (),
                }
                ctx.clone()
            }
        };
        let message_id = req.message.message_id.clone();
        let outcome = self
            .store
            .reserve_for_send(
                &tenant,
                &context,
                &message_id,
                &fingerprint,
                adopt,
                // 终态后续按新派发预留，不占原任务的绑定
                if terminal_follow_up {
                    None
                } else {
                    req.message.task_id.as_deref()
                },
            )
            .await?;
        let replay = match outcome {
            ReserveOutcome::Replay(task) => Some(task),
            ReserveOutcome::Fresh => {
                if terminal_follow_up {
                    let id = req
                        .message
                        .task_id
                        .clone()
                        .expect("a follow-up references its task");
                    req.message
                        .reference_task_ids
                        .get_or_insert_with(Vec::new)
                        .push(id);
                    req.message.task_id = None;
                }
                req.message.context_id = Some(context);
                None
            }
        };
        Ok(Prepared {
            replay,
            // 终态后续是新派发：回滚按无先验任务处理
            prior: if terminal_follow_up { None } else { prior },
            tenant,
            message_id,
        })
    }

    /// 派发未产生任何持久进展时回滚预留，使消息可重试；执行已推进则保留。
    async fn release(&self, prepared: &Prepared) {
        let _ = self
            .store
            .release_send(
                &prepared.tenant,
                &prepared.message_id,
                prepared.prior.as_ref(),
            )
            .await;
    }

    /// 重启恢复：对每个未终态任务，以同一 taskId/contextId 和
    /// metadata.recovery=true 的内部续跑重新进入官方 handler，使恢复事件
    /// 经过官方 execution manager、SSE 订阅、Push 与 TaskStore。执行器识别
    /// recovery 标记后只核对既有 prompt，绝不把标记暴露给 Kimi。
    pub async fn recover_unfinished(&self) -> Result<Vec<StreamResponse>, A2AError> {
        let mut events = Vec::new();
        for task in self.store.unfinished_tasks().await {
            let mut message = Message::new(
                Role::User,
                vec![Part::data(serde_json::json!({"recovery": true}))],
            );
            message.task_id = Some(task.id.clone());
            message.context_id = Some(task.context_id.clone());
            let request = SendMessageRequest {
                message,
                tenant: self.store.task_tenant(&task.id).await,
                metadata: Some(std::collections::HashMap::from([(
                    "recovery".to_string(),
                    serde_json::Value::Bool(true),
                )])),
                configuration: None,
            };
            let mut stream = self
                .inner
                .send_streaming_message(&ServiceParams::new(), request)
                .await?;
            while let Some(event) = stream.next().await {
                events.push(event?);
            }
        }
        Ok(events)
    }
}

fn required_tenant(tenant: Option<&str>) -> Result<&str, A2AError> {
    tenant
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| A2AError::invalid_params("tenant is required"))
}

mod push;
use push::validate_url;

#[async_trait::async_trait]
impl RequestHandler for A2aHandler {
    async fn send_message(
        &self,
        params: &ServiceParams,
        mut req: SendMessageRequest,
    ) -> Result<SendMessageResponse, A2AError> {
        let prepared = self.prepare(&mut req).await?;
        if let Some(t) = &prepared.replay {
            let task = self
                .inner
                .get_task(
                    params,
                    GetTaskRequest {
                        id: t.id.clone(),
                        tenant: req.tenant,
                        history_length: req.configuration.as_ref().and_then(|c| c.history_length),
                    },
                )
                .await?;
            return Ok(SendMessageResponse::Task(task));
        }
        match self.inner.send_message(params, req).await {
            Ok(response) => Ok(response),
            Err(error) => {
                self.release(&prepared).await;
                Err(error)
            }
        }
    }
    async fn send_streaming_message(
        &self,
        params: &ServiceParams,
        mut req: SendMessageRequest,
    ) -> Result<Events, A2AError> {
        let prepared = self.prepare(&mut req).await?;
        if let Some(t) = &prepared.replay {
            // 重放只发生在已有可用结果时：直接返回任务快照，不订阅执行流。
            let task = self
                .inner
                .get_task(
                    params,
                    GetTaskRequest {
                        id: t.id.clone(),
                        tenant: req.tenant.clone(),
                        history_length: req.configuration.as_ref().and_then(|c| c.history_length),
                    },
                )
                .await?;
            return Ok(stream::iter([Ok(StreamResponse::Task(task))]).boxed());
        }
        match self.inner.send_streaming_message(params, req).await {
            Ok(events) => Ok(events),
            Err(error) => {
                self.release(&prepared).await;
                Err(error)
            }
        }
    }
    async fn get_task(&self, p: &ServiceParams, r: GetTaskRequest) -> Result<Task, A2AError> {
        self.authorize_task(r.tenant.as_deref(), &r.id).await?;
        self.inner.get_task(p, r).await
    }
    async fn list_tasks(
        &self,
        p: &ServiceParams,
        r: ListTasksRequest,
    ) -> Result<ListTasksResponse, A2AError> {
        required_tenant(r.tenant.as_deref())?;
        self.inner.list_tasks(p, r).await
    }
    async fn cancel_task(&self, p: &ServiceParams, r: CancelTaskRequest) -> Result<Task, A2AError> {
        self.authorize_task(r.tenant.as_deref(), &r.id).await?;
        // 官方 handler 先 begin_cancel 再让执行器取消；Kimi 拒绝
        // （TASK_NOT_CANCELABLE）时必须把任务恢复到取消前的精确快照，
        // 否则任务停留在 Canceled 与远端实况相悖。其他错误不恢复：
        // 远端结果未知，不得盲目回滚。
        let prior = {
            use a2a_server::TaskStore;
            self.store.get(&r.id).await?
        };
        let id = r.id.clone();
        match self.inner.cancel_task(p, r).await {
            Err(error) if error.code == a2a::error_code::TASK_NOT_CANCELABLE => {
                if let Some(prior) = prior {
                    let _ = self.store.restore_failed_cancel(&id, &prior).await;
                }
                Err(error)
            }
            other => other,
        }
    }
    async fn subscribe_to_task(
        &self,
        p: &ServiceParams,
        r: SubscribeToTaskRequest,
    ) -> Result<Events, A2AError> {
        self.authorize_task(r.tenant.as_deref(), &r.id).await?;
        self.inner.subscribe_to_task(p, r).await
    }
    async fn create_push_config(
        &self,
        p: &ServiceParams,
        r: TaskPushNotificationConfig,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.authorize_task(r.tenant.as_deref(), &r.task_id).await?;
        validate_url(&r.url).await?;
        self.inner.create_push_config(p, r).await
    }
    async fn get_push_config(
        &self,
        p: &ServiceParams,
        r: GetTaskPushNotificationConfigRequest,
    ) -> Result<TaskPushNotificationConfig, A2AError> {
        self.authorize_task(r.tenant.as_deref(), &r.task_id).await?;
        self.inner.get_push_config(p, r).await
    }
    async fn list_push_configs(
        &self,
        p: &ServiceParams,
        r: ListTaskPushNotificationConfigsRequest,
    ) -> Result<ListTaskPushNotificationConfigsResponse, A2AError> {
        self.authorize_task(r.tenant.as_deref(), &r.task_id).await?;
        self.inner.list_push_configs(p, r).await
    }
    async fn delete_push_config(
        &self,
        p: &ServiceParams,
        r: DeleteTaskPushNotificationConfigRequest,
    ) -> Result<(), A2AError> {
        self.authorize_task(r.tenant.as_deref(), &r.task_id).await?;
        self.inner.delete_push_config(p, r).await
    }
    async fn get_extended_agent_card(
        &self,
        p: &ServiceParams,
        r: GetExtendedAgentCardRequest,
    ) -> Result<AgentCard, A2AError> {
        self.inner.get_extended_agent_card(p, r).await
    }
}

#[cfg(test)]
mod tests;
