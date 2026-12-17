use super::A2aHandler;
use crate::{a2a_push_store::A2aPushStore, a2a_store::A2aStore, kimi_web_api::KimiWebApi};
use a2a::*;
use a2a_server::{
    middleware::ServiceParams, AgentExecutor, DefaultRequestHandler, ExecutorContext,
    RequestHandler, TaskStore,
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
        if ctx.message.as_ref().unwrap().text() == Some("fail") {
            return stream::iter([Err(A2AError::internal("executor failed"))]).boxed();
        }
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
async fn concurrent_duplicates_execute_once_and_completed_results_replay() {
    let f = Fixture::new(OFFLINE);
    let req = request("wd_a", "m", "hello");
    let (a, b) = tokio::join!(f.send(req.clone()), f.send(req.clone()));
    let results = [a, b];
    let oks = results.iter().filter(|r| r.is_ok()).count();
    let errs: Vec<_> = results.into_iter().filter_map(|r| r.err()).collect();
    assert_eq!(oks, 1, "exactly one duplicate executes: {errs:?}");
    assert_eq!(errs.len(), 1);
    assert_eq!(errs[0].code, error_code::INVALID_REQUEST);
    // Completed results replay the original task.
    let first = f.send(req.clone()).await.unwrap();
    let replay = f.send(req).await.unwrap();
    assert_eq!(replay.id, first.id);
    assert!(replay.status.state.is_terminal());
    // Conflicting fingerprints remain errors.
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
        let push = json!({"taskId":t.id,"tenant":tenant,"id":"cfg","url":"https://192.0.2.1/"});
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
    // The official SSRF policy allows public HTTP/HTTPS and Tailnet 100.64.0.0/10.
    for url in [
        "https://192.0.2.1/cb",
        "http://100.64.0.0",
        "https://100.127.255.255",
        "http://100.63.255.255",
    ] {
        f.h.create_push_config(&f.p, config(url)).await.unwrap();
    }
    for url in [
        "http://127.0.0.1/cb",
        "http://localhost/cb",
        "https://[::1]:9000/cb",
        "http://10.0.0.1",
        "https://192.168.1.1/cb",
        "http://169.254.169.254/latest/meta-data",
        "https://user:pass@192.0.2.1/",
        "ftp://192.0.2.1",
        "not a url",
    ] {
        assert_eq!(
            f.h.create_push_config(&f.p, config(url))
                .await
                .unwrap_err()
                .code,
            error_code::INVALID_PARAMS,
            "{url}"
        );
    }
    let mut req = request("wd_a", "inline", "x");
    req.configuration = Some(
        from_value(json!({"taskPushNotificationConfig":config("http://127.0.0.1:9000/cb")}))
            .unwrap(),
    );
    assert_eq!(
        f.send(req).await.unwrap_err().code,
        error_code::INVALID_PARAMS
    );
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failed_setup_is_retryable_for_both_send_methods() {
    for streaming in [false, true] {
        let store = A2aStore::memory();
        let calls = Arc::new(AtomicUsize::new(0));
        let h = A2aHandler::new(
            DefaultRequestHandler::new(EchoExecutor(calls.clone()), store.clone()),
            store.clone(),
            KimiWebApi::new(OFFLINE, None),
        );
        let p = ServiceParams::new();
        let good = request("wd_a", "m", "hello");
        let mut bad = good.clone();
        bad.configuration = Some(
            from_value(json!({"taskPushNotificationConfig":{"url":"https://192.0.2.1/hook"}}))
                .unwrap(),
        );
        let err = if streaming {
            h.send_streaming_message(&p, bad).await.err().unwrap()
        } else {
            h.send_message(&p, bad).await.unwrap_err()
        };
        assert_eq!(err.code, A2AError::push_notification_not_supported().code);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(
            store.unfinished_tasks().await.is_empty(),
            "setup left an orphan"
        );
        assert!(
            matches!(h.send_message(&p,good).await.unwrap(),SendMessageResponse::Task(t) if t.status.state==TaskState::Completed)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
#[tokio::test]
async fn failed_dispatched_continuation_replays_for_both_send_methods() {
    for streaming in [false, true] {
        let f = Fixture::new(OFFLINE);
        let task = f.send(request("wd_a", "first", "question")).await.unwrap();
        let mut req = request("wd_a", "next", "fail");
        req.message.task_id = Some(task.id.clone());
        if streaming {
            let mut events = f.h.send_streaming_message(&f.p, req.clone()).await.unwrap();
            assert!(events.next().await.unwrap().is_err());
        } else {
            assert!(f.send(req.clone()).await.is_err());
        }
        let replay = f.send(req).await.unwrap();
        assert_eq!(
            (replay.id, replay.status.state),
            (task.id, TaskState::Failed)
        );
        assert_eq!(f.calls.load(Ordering::SeqCst), 2);
    }
}
#[tokio::test]
async fn terminal_follow_up_creates_new_task_with_reference_task_ids() {
    let f = Fixture::new(OFFLINE);
    let first = f.send(request("wd_a", "m1", "hello")).await.unwrap();
    assert_eq!(first.status.state, TaskState::Completed);

    let mut follow = request("wd_a", "m2", "and then?");
    follow.message.task_id = Some(first.id.clone());
    let second = f.send(follow).await.unwrap();
    assert_ne!(second.id, first.id, "terminal tasks are never reopened");
    assert_eq!(
        second.context_id, first.context_id,
        "the follow-up stays in the same context"
    );
    assert_eq!(second.status.state, TaskState::Completed);

    let stored = f.store.get(&second.id).await.unwrap().unwrap();
    let triggering = &stored.history.as_ref().unwrap()[0];
    assert_eq!(
        triggering.reference_task_ids.as_deref(),
        Some(&[first.id.clone()][..]),
        "the follow-up references the terminal task"
    );
    let original = f.store.get(&first.id).await.unwrap().unwrap();
    assert_eq!(original.status.state, TaskState::Completed);
    assert_eq!(original.history.as_ref().unwrap().len(), 1);
}

#[tokio::test]
async fn client_supplied_recovery_metadata_is_stripped_before_execution() {
    use std::sync::Mutex;
    struct MetadataProbe(Arc<Mutex<Option<serde_json::Value>>>);
    impl AgentExecutor for MetadataProbe {
        fn execute(&self, ctx: ExecutorContext) -> Events {
            let seen = ctx
                .metadata
                .as_ref()
                .and_then(|m| m.get("recovery").cloned());
            *self.0.lock().unwrap() = seen;
            stream::iter([Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id: ctx.task_id,
                context_id: ctx.context_id,
                status: TaskStatus {
                    state: TaskState::Completed,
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
    let seen = Arc::new(Mutex::new(None));
    let store = A2aStore::memory();
    let h = A2aHandler::new(
        DefaultRequestHandler::new(MetadataProbe(seen.clone()), store.clone()),
        store,
        KimiWebApi::new(OFFLINE, None),
    );
    let mut req = request("wd_a", "m", "hello");
    req.metadata = Some(
        [("recovery".to_string(), serde_json::Value::Bool(true))]
            .into_iter()
            .collect(),
    );
    h.send_message(&ServiceParams::new(), req).await.unwrap();
    assert_eq!(
        *seen.lock().unwrap(),
        None,
        "the internal recovery marker must never reach the executor from a client"
    );
}

struct BlockedExecutor {
    calls: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
impl AgentExecutor for BlockedExecutor {
    fn execute(&self, ctx: ExecutorContext) -> Events {
        if ctx.message.as_ref().and_then(Message::text) == Some("question") {
            return EchoExecutor(self.calls.clone()).execute(ctx);
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        let release = self.release.clone();
        stream::once(async move {
            release.notified().await;
            Ok(StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
                task_id: ctx.task_id,
                context_id: ctx.context_id,
                status: TaskStatus {
                    state: TaskState::Completed,
                    message: None,
                    timestamp: None,
                },
                metadata: None,
            }))
        })
        .boxed()
    }
    fn cancel(&self, _: ExecutorContext) -> Events {
        stream::iter([Err(A2AError::internal("cancel failed after commit"))]).boxed()
    }
}
struct BlockedFixture {
    h: A2aHandler,
    calls: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    p: ServiceParams,
}
impl BlockedFixture {
    fn new() -> Self {
        let store = A2aStore::memory();
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let h = A2aHandler::new(
            DefaultRequestHandler::new(
                BlockedExecutor {
                    calls: calls.clone(),
                    started: started.clone(),
                    release: release.clone(),
                },
                store.clone(),
            ),
            store,
            KimiWebApi::new(OFFLINE, None),
        );
        Self {
            h,
            calls,
            started,
            release,
            p: ServiceParams::new(),
        }
    }
}
#[tokio::test]
async fn duplicate_of_in_flight_unary_send_errors_immediately() {
    let f = BlockedFixture::new();
    let req = request("wd_a", "blocking", "wait");
    let unary = tokio::spawn({
        let h = f.h.clone();
        let req = req.clone();
        async move { h.send_message(&ServiceParams::new(), req).await }
    });
    f.started.notified().await;
    // In-flight duplicates fail fast; the caller uses the task id from the
    // original response with GetTask/SubscribeToTask instead.
    for streaming in [false, true] {
        let err = if streaming {
            f.h.send_streaming_message(&f.p, req.clone())
                .await
                .err()
                .expect("in-flight duplicate must fail")
        } else {
            f.h.send_message(&f.p, req.clone()).await.unwrap_err()
        };
        assert_eq!(err.code, error_code::INVALID_REQUEST, "{err}");
    }
    f.release.notify_one();
    let SendMessageResponse::Task(task) = unary.await.unwrap().unwrap() else {
        panic!("expected task")
    };
    assert_eq!(task.status.state, TaskState::Completed);
    let SendMessageResponse::Task(replay) = f.h.send_message(&f.p, req).await.unwrap() else {
        panic!("expected task")
    };
    assert_eq!(replay.id, task.id);
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn streaming_duplicate_errors_in_flight_and_replays_after_completion() {
    let f = BlockedFixture::new();
    let req = request("wd_a", "m", "wait");
    let first = f.h.send_streaming_message(&f.p, req.clone()).await.unwrap();
    f.started.notified().await;
    let mut retry = req.clone();
    retry.configuration = Some(from_value(json!({"historyLength":0})).unwrap());
    let err =
        f.h.send_streaming_message(&f.p, retry.clone())
            .await
            .err()
            .expect("in-flight duplicate must fail");
    assert_eq!(err.code, error_code::INVALID_REQUEST, "{err}");
    f.release.notify_one();
    let events: Vec<_> = first.collect().await;
    let Some(Ok(StreamResponse::StatusUpdate(done))) = events.last() else {
        panic!("expected completion: {events:?}")
    };
    assert_eq!(done.status.state, TaskState::Completed);
    // Completed results replay the original task; historyLength applies.
    let mut replay = f.h.send_streaming_message(&f.p, retry).await.unwrap();
    let Some(Ok(StreamResponse::Task(snapshot))) = replay.next().await else {
        panic!("expected snapshot")
    };
    assert_eq!(snapshot.id, done.task_id);
    assert!(snapshot.status.state.is_terminal());
    assert!(
        snapshot.history.unwrap_or_default().is_empty(),
        "historyLength applies to replay snapshots"
    );
    assert!(replay.next().await.is_none());
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn cancellation_error_preserves_accepted_continuation_after_client_disconnect() {
    for streaming in [false, true] {
        let f = BlockedFixture::new();
        let SendMessageResponse::Task(task) =
            f.h.send_message(&f.p, request("wd_a", "first", "question"))
                .await
                .unwrap()
        else {
            panic!("expected task")
        };
        let mut req = request("wd_a", "continue", "wait");
        req.message.task_id = Some(task.id.clone());
        let client = tokio::spawn({
            let req = req.clone();
            let h = f.h.clone();
            async move {
                let p = ServiceParams::new();
                if streaming {
                    drop(h.send_streaming_message(&p, req).await.unwrap());
                } else {
                    let _ = h.send_message(&p, req).await;
                }
            }
        });
        f.started.notified().await;
        client.abort();
        let error =
            f.h.cancel_task(
                &f.p,
                from_value(json!({"tenant":"wd_a","id": task.id})).unwrap(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, A2AError::internal("cancel failed").code);
        let replay = f.h.send_message(&f.p, req).await.unwrap();
        assert!(
            matches!(replay,SendMessageResponse::Task(t) if t.id == task.id && t.status.state == TaskState::Canceled)
        );
        assert_eq!(f.calls.load(Ordering::SeqCst), 2);
        f.release.notify_one();
    }
}
