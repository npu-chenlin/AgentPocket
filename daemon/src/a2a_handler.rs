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
    net::IpAddr,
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
            inner: Arc::new(inner),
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
        req.message.context_id = Some(context.clone());
        Ok(Reservation {
            tenant: tenant.into(),
            context,
            message_id,
            fingerprint,
            existing,
            _guard: guard,
        })
    }
}

struct Reservation {
    tenant: String,
    context: String,
    message_id: String,
    fingerprint: String,
    existing: Option<Task>,
    _guard: OwnedMutexGuard<()>,
}
impl Reservation {
    async fn link(&self, store: &A2aStore, id: &str) -> Result<(), A2AError> {
        store
            .link_task(
                id,
                &self.tenant,
                &self.context,
                &self.message_id,
                &self.fingerprint,
            )
            .await
    }
}
fn required_tenant(tenant: Option<&str>) -> Result<&str, A2AError> {
    tenant
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| A2AError::invalid_params("tenant is required"))
}

async fn validate_url(raw: &str) -> Result<(), A2AError> {
    let denied = || {
        A2AError::invalid_params("push URL must be HTTP(S) without credentials and resolve only to loopback or 100.64.0.0/10")
    };
    let url = url::Url::parse(raw).map_err(|_| denied())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(denied());
    }
    fn allowed(ip: IpAddr) -> bool {
        ip.is_loopback()
            || matches!(ip, IpAddr::V4(v4) if u32::from(v4) >> 22 == u32::from_be_bytes([100,64,0,0]) >> 22)
    }
    let ok = match url.host().ok_or_else(denied)? {
        url::Host::Ipv4(v4) => allowed(v4.into()),
        url::Host::Ipv6(v6) => allowed(v6.into()),
        url::Host::Domain(name) => {
            let mut addresses =
                tokio::net::lookup_host((name, url.port_or_known_default().ok_or_else(denied)?))
                    .await
                    .map_err(|_| denied())?
                    .peekable();
            addresses.peek().is_some() && addresses.all(|a| allowed(a.ip()))
        }
    };
    if ok {
        Ok(())
    } else {
        Err(denied())
    }
}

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
        // TaskStore::create links new tasks before the executor starts.
        let Some(id) = req.message.task_id.clone() else {
            return self.inner.send_message(params, req).await;
        };
        // Finish linking a continuation even when its caller disconnects.
        let handler = self.clone();
        let params = params.clone();
        tokio::spawn(async move {
            let response = handler.inner.send_message(&params, req).await?;
            reservation.link(&handler.store, &id).await?;
            Ok(response)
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
        let continuation = req.message.task_id.clone();
        let events = self.inner.send_streaming_message(params, req).await?;
        if let Some(id) = continuation {
            reservation.link(&self.store, &id).await?;
        }
        Ok(events)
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
