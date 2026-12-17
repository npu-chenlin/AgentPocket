use crate::{a2a_store::A2aStore, kimi_web_api::KimiWebApi};
use a2a::*;
use a2a_server::{middleware::ServiceParams, DefaultRequestHandler, RequestHandler};
use futures::{
    stream::{self, BoxStream},
    StreamExt,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

type Events = BoxStream<'static, Result<StreamResponse, A2AError>>;
type SendLocks = HashMap<(String, String), Weak<AsyncMutex<()>>>;

#[derive(Clone)]
pub struct A2aHandler {
    inner: Arc<DefaultRequestHandler>,
    store: A2aStore,
    api: KimiWebApi,
    sends: Arc<Mutex<SendLocks>>,
}

impl A2aHandler {
    pub fn new(inner: DefaultRequestHandler, store: A2aStore, api: KimiWebApi) -> Self {
        Self {
            inner: Arc::new(inner.with_push_sender(push::sender())),
            store,
            api,
            sends: Default::default(),
        }
    }

    async fn lock_message(&self, tenant: &str, id: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut sends = self.sends.lock().unwrap();
            sends.retain(|_, lock| lock.strong_count() != 0);
            let weak = sends.entry((tenant.to_owned(), id.to_owned())).or_default();
            weak.upgrade().unwrap_or_else(|| {
                let lock = Arc::new(AsyncMutex::new(()));
                *weak = Arc::downgrade(&lock);
                lock
            })
        };
        lock.lock_owned().await
    }

    async fn authorize_task(&self, tenant: Option<&str>, id: &str) -> Result<(), A2AError> {
        let tenant = required_tenant(tenant)?;
        if self.store.task_tenant(id).await.as_deref() != Some(tenant) {
            return Err(A2AError::task_not_found(id));
        }
        Ok(())
    }

    async fn prepare(&self, req: &mut SendMessageRequest) -> Result<Reservation, A2AError> {
        let tenant = required_tenant(req.tenant.as_deref())?;
        let task_context = if let Some(id) = &req.message.task_id {
            self.authorize_task(Some(tenant), id).await?;
            use a2a_server::TaskStore;
            Some(
                self.store
                    .get(id)
                    .await?
                    .ok_or_else(|| A2AError::task_not_found(id))?
                    .context_id,
            )
        } else {
            None
        };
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
        let message_id = req.message.message_id.clone();
        let guard = self.lock_message(tenant, &message_id).await;
        // Hash caller input, before adding an opaque/inferred context. Metadata
        // contains HashMaps whose native serialization order is not stable.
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
                        if session["workspace_id"].as_str() != Some(tenant)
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
        let existing = self
            .store
            .reserve_for_send(tenant, &context, &message_id, &fingerprint, adopt)
            .await?;
        req.message.context_id = Some(context);
        Ok(Reservation {
            existing,
            _guard: guard,
        })
    }
}

struct Reservation {
    existing: Option<Task>,
    _guard: OwnedMutexGuard<()>,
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
        let reservation = self.prepare(&mut req).await?;
        if let Some(t) = &reservation.existing {
            let task = self
                .inner
                .get_task(
                    params,
                    GetTaskRequest {
                        id: t.id.clone(),
                        tenant: req.tenant,
                        history_length: req.configuration.and_then(|c| c.history_length),
                    },
                )
                .await?;
            return Ok(SendMessageResponse::Task(task));
        }
        let inner = self.inner.clone();
        let params = params.clone();
        tokio::spawn(async move {
            let response = inner.begin_send_message(&params, req).await?;
            drop(reservation);
            response.await
        })
        .await
        .map_err(|e| A2AError::internal(e.to_string()))?
    }
    async fn send_streaming_message(
        &self,
        params: &ServiceParams,
        mut req: SendMessageRequest,
    ) -> Result<Events, A2AError> {
        let reservation = self.prepare(&mut req).await?;
        if let Some(t) = &reservation.existing {
            let get = GetTaskRequest {
                id: t.id.clone(),
                tenant: req.tenant.clone(),
                history_length: req.configuration.and_then(|c| c.history_length),
            };
            let subscribe = SubscribeToTaskRequest {
                id: t.id.clone(),
                tenant: req.tenant,
            };
            match self.inner.subscribe_to_task(params, subscribe).await {
                Err(err) if err.code == error_code::UNSUPPORTED_OPERATION => {
                    let task = self.inner.get_task(params, get).await?;
                    if !task.status.state.is_terminal() {
                        return Err(err);
                    }
                    return Ok(stream::iter([Ok(StreamResponse::Task(task))]).boxed());
                }
                Ok(events) => {
                    return Ok(events
                        .map(move |item| {
                            item.map(|mut event| {
                                if let StreamResponse::Task(task) = &mut event {
                                    crate::a2a_store::apply_history_length(
                                        task,
                                        get.history_length,
                                    );
                                }
                                event
                            })
                        })
                        .boxed());
                }
                Err(err) => return Err(err),
            }
        }
        let inner = self.inner.clone();
        let params = params.clone();
        tokio::spawn(async move {
            let events = inner.send_streaming_message(&params, req).await;
            drop(reservation);
            events
        })
        .await
        .map_err(|e| A2AError::internal(e.to_string()))?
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
        self.inner.cancel_task(p, r).await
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
