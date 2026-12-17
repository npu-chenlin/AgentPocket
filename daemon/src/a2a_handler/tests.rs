use super::A2aHandler;
use crate::{a2a_push_store::A2aPushStore, a2a_store::A2aStore, kimi_web_api::KimiWebApi};
use a2a::*;
use a2a_server::{
    middleware::ServiceParams, AgentExecutor, DefaultRequestHandler, ExecutorContext,
    RequestHandler,
};
use futures::{
    stream::{self, BoxStream},
    StreamExt,
};
use serde_json::{from_value, json};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

type Events = BoxStream<'static, Result<StreamResponse, A2AError>>;
struct EchoExecutor(Arc<AtomicUsize>);
impl AgentExecutor for EchoExecutor {
    fn execute(&self, ctx: ExecutorContext) -> Events {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            ctx.message.as_ref().unwrap().context_id.as_ref(),
            Some(&ctx.context_id)
        );
        let state = if ctx.message.unwrap().text() == Some("question") {
            TaskState::InputRequired
        } else {
            TaskState::Completed
        };
        stream::iter([Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
            task_id: ctx.task_id,
            context_id: ctx.context_id,
            status: TaskStatus {
                state,
                message: None,
                timestamp: None,
            },
            metadata: None,
        }))])
        .boxed()
    }
    fn cancel(&self, _: ExecutorContext) -> Events {
        stream::empty().boxed()
    }
}
struct Fixture {
    h: A2aHandler,
    calls: Arc<AtomicUsize>,
    store: A2aStore,
    p: ServiceParams,
}
impl Fixture {
    fn new(url: &str) -> Self {
        let calls = Arc::new(AtomicUsize::new(0));
        let store = A2aStore::memory();
        let inner = DefaultRequestHandler::new(EchoExecutor(calls.clone()), store.clone())
            .with_capabilities(AgentCapabilities {
                extended_agent_card: Some(false),
                ..Default::default()
            })
            .with_push_config_store(A2aPushStore::memory());
        Self {
            h: A2aHandler::new(inner, store.clone(), KimiWebApi::new(url, None)),
            calls,
            store,
            p: ServiceParams::new(),
        }
    }
    async fn send(&self, req: SendMessageRequest) -> Result<Task, A2AError> {
        match self.h.send_message(&self.p, req).await? {
            SendMessageResponse::Task(t) => Ok(t),
            x => panic!("expected task: {x:?}"),
        }
    }
}
fn request(tenant: &str, id: &str, text: &str) -> SendMessageRequest {
    let mut message = Message::new(Role::User, vec![Part::text(text)]);
    message.message_id = id.into();
    SendMessageRequest {
        message,
        tenant: Some(tenant.into()),
        metadata: None,
        configuration: None,
    }
}
const OFFLINE: &str = "http://127.0.0.1:1";
#[tokio::test]
async fn concurrent_retries_and_conflicting_fingerprints() {
    let f = Fixture::new(OFFLINE);
    let req = request("wd_a", "m", "hello");
    let (a, b) = tokio::join!(f.send(req.clone()), f.send(req));
    assert_eq!(a.unwrap().id, b.unwrap().id);
    assert_eq!(
        f.send(request("wd_a", "m", "changed"))
            .await
            .unwrap_err()
            .code,
        error_code::INVALID_PARAMS
    );
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn streaming_retry_before_first_poll_and_after_completion() {
    let f = Fixture::new(OFFLINE);
    let req = request("wd_a", "m", "hello");
    let first = f.h.send_streaming_message(&f.p, req.clone()).await.unwrap();
    let mut retry = req.clone();
    retry.configuration = Some(from_value(json!({"historyLength":0})).unwrap());
    let mut replay = f.h.send_streaming_message(&f.p, retry).await.unwrap();
    let StreamResponse::Task(snapshot) = replay.next().await.unwrap().unwrap() else {
        panic!("expected snapshot")
    };
    assert!(
        snapshot.history.unwrap_or_default().is_empty(),
        "historyLength applies to replay snapshots"
    );
    let events: Vec<_> = first.collect().await;
    assert!(
        matches!(events.last(),Some(Ok(StreamResponse::StatusUpdate(e))) if e.task_id == snapshot.id)
    );
    let mut replay = f.h.send_streaming_message(&f.p, req).await.unwrap();
    assert!(
        matches!(replay.next().await,Some(Ok(StreamResponse::Task(t))) if t.id == snapshot.id && t.status.state.is_terminal())
    );
    assert!(replay.next().await.is_none());
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn pending_context_and_task_continuations_keep_owner_and_all_message_links() {
    let f = Fixture::new(OFFLINE);
    let first = request("wd_a", "m1", "question");
    let t = f.send(first.clone()).await.unwrap();
    assert!(!t.context_id.is_empty());
    assert!(f.store.session_for_context(&t.context_id).await.is_none());
    let mut other = request("wd_b", "m2", "x");
    other.message.context_id = Some(t.context_id.clone());
    assert_eq!(
        f.send(other.clone()).await.unwrap_err().code,
        error_code::INVALID_PARAMS
    );
    other.tenant = Some("wd_a".into());
    let separate = f.send(other).await.unwrap();
    assert_ne!(separate.id, t.id);
    assert_eq!(separate.context_id, t.context_id);
    let mut next = request("wd_a", "m3", "answer");
    next.message.task_id = Some(t.id.clone());
    assert_eq!(f.send(next.clone()).await.unwrap().id, t.id);
    assert_eq!(f.send(first).await.unwrap().id, t.id);
    assert_eq!(f.send(next).await.unwrap().id, t.id);
    assert_eq!(f.calls.load(Ordering::SeqCst), 3);
}
#[tokio::test]
async fn raw_session_requires_workspace_match_before_claiming_context() {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let f = Fixture::new(&format!("http://{}", server.server_addr()));
    let worker = std::thread::spawn(move || {
        for _ in 0..2 {
            let req = server
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(req.url(), "/api/v1/sessions/session-b");
            req.respond(tiny_http::Response::from_string(
                r#"{"code":0,"data":{"id":"session-b","workspace_id":"wd_b"}}"#,
            ))
            .unwrap();
        }
    });
    let mut req = request("wd_a", "m", "x");
    req.message.context_id = Some("session-b".into());
    assert_eq!(
        f.send(req.clone()).await.unwrap_err().code,
        error_code::INVALID_PARAMS
    );
    assert!(f.store.session_for_context("session-b").await.is_none());
    req.tenant = Some("wd_b".into());
    assert_eq!(f.send(req.clone()).await.unwrap().context_id, "session-b");
    assert_eq!(
        f.store.session_for_context("session-b").await.as_deref(),
        Some("session-b")
    );
    req.tenant = Some("wd_a".into());
    assert_eq!(
        f.send(req).await.unwrap_err().code,
        error_code::INVALID_PARAMS
    );
    worker.join().unwrap();
}
#[tokio::test]
async fn all_task_operations_require_the_owner() {
    let f = Fixture::new(OFFLINE);
    let t = f.send(request("wd_a", "m", "hello")).await.unwrap();
    let h = &f.h;
    let p = &f.p;
    for (tenant, code) in [
        (Some("wd_b"), error_code::TASK_NOT_FOUND),
        (None, error_code::INVALID_PARAMS),
    ] {
        let task = json!({"id":t.id,"tenant":tenant});
        let push = json!({"taskId":t.id,"tenant":tenant,"id":"cfg","url":"http://localhost/"});
        let mut req = request("wd_b", "new", "hello");
        req.tenant = tenant.map(str::to_owned);
        req.message.task_id = Some(t.id.clone());
        macro_rules! check {
            ($result:expr) => {
                assert_eq!($result.await.err().expect("operation must fail").code, code)
            };
        }
        check!(h.send_message(p, req.clone()));
        check!(h.send_streaming_message(p, req));
        check!(h.get_task(p, from_value(task.clone()).unwrap()));
        check!(h.cancel_task(p, from_value(task.clone()).unwrap()));
        check!(h.subscribe_to_task(p, from_value(task).unwrap()));
        check!(h.create_push_config(p, from_value(push.clone()).unwrap()));
        check!(h.get_push_config(p, from_value(push.clone()).unwrap()));
        check!(h.list_push_configs(p, from_value(push.clone()).unwrap()));
        check!(h.delete_push_config(p, from_value(push).unwrap()));
    }
    for (tenant, count) in [("wd_a", 1), ("wd_b", 0)] {
        assert_eq!(
            h.list_tasks(p, from_value(json!({"tenant":tenant})).unwrap())
                .await
                .unwrap()
                .total_size,
            count
        );
    }
    assert_eq!(
        h.list_tasks(p, from_value(json!({})).unwrap())
            .await
            .unwrap_err()
            .code,
        error_code::INVALID_PARAMS
    );
    assert_eq!(
        h.get_extended_agent_card(p, GetExtendedAgentCardRequest { tenant: None })
            .await
            .unwrap_err()
            .code,
        error_code::UNSUPPORTED_OPERATION
    );
}
#[tokio::test]
async fn push_registration_checks_destinations_including_inline_config() {
    let f = Fixture::new(OFFLINE);
    let t = f.send(request("wd_a", "m", "hello")).await.unwrap();
    let config = |url| -> TaskPushNotificationConfig {
        from_value(json!({"taskId":t.id,"tenant":"wd_a","url":url})).unwrap()
    };
    for url in [
        "http://localhost/cb",
        "https://[::1]:9000/cb",
        "http://100.64.0.0",
        "https://100.127.255.255",
    ] {
        f.h.create_push_config(&f.p, config(url)).await.unwrap();
    }
    for url in [
        "https://100.63.255.255",
        "http://100.128.0.0",
        "http://10.0.0.1",
        "https://user:pass@127.0.0.1/",
        "ftp://127.0.0.1",
        "not a url",
    ] {
        assert_eq!(
            f.h.create_push_config(&f.p, config(url))
                .await
                .unwrap_err()
                .code,
            error_code::INVALID_PARAMS
        );
    }
    let mut req = request("wd_a", "inline", "x");
    req.configuration =
        Some(from_value(json!({"taskPushNotificationConfig":config("http://192.0.2.1")})).unwrap());
    assert_eq!(
        f.send(req).await.unwrap_err().code,
        error_code::INVALID_PARAMS
    );
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
}
