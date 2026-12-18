//! A2A 服务装配的协议级集成测试：官方 JSON-RPC 与 REST 绑定共享同一 handler，
//! SSE 首帧/顺序/多订阅者/终态关闭、Push CRUD 与投递、取消、来源围栏、重启恢复。

use super::{router, A2aContext};
use crate::test_support::{send_request, ServerFixture};
use a2a::*;
use a2a_server::TaskStore;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use futures::StreamExt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tower::ServiceExt;

const TENANT: &str = "wd_a";
const TIMEOUT: Duration = Duration::from_secs(10);

fn subscribe_request(task_id: &str) -> SubscribeToTaskRequest {
    SubscribeToTaskRequest {
        id: task_id.into(),
        tenant: Some(TENANT.into()),
    }
}

fn get_request(task_id: &str) -> GetTaskRequest {
    GetTaskRequest {
        id: task_id.into(),
        history_length: None,
        tenant: Some(TENANT.into()),
    }
}

/// 流形状序列：Task/状态/Artifact 按序折叠为字符串，便于跨订阅者比较。
fn shape(event: &StreamResponse) -> String {
    let state = |s: &TaskState| {
        serde_json::to_value(s)
            .unwrap()
            .as_str()
            .unwrap()
            .to_string()
    };
    match event {
        StreamResponse::Task(task) => format!("task:{}", state(&task.status.state)),
        StreamResponse::StatusUpdate(update) => format!("status:{}", state(&update.status.state)),
        StreamResponse::ArtifactUpdate(_) => "artifact".to_string(),
        StreamResponse::Message(_) => "message".to_string(),
    }
}

async fn collect_shapes<S>(stream: &mut S) -> Vec<String>
where
    S: futures::Stream<Item = Result<StreamResponse, A2AError>> + Unpin,
{
    let mut shapes = Vec::new();
    while let Some(event) = tokio::time::timeout(TIMEOUT, stream.next())
        .await
        .expect("event stream stalled")
    {
        shapes.push(shape(&event.expect("stream error")));
    }
    shapes
}

/// 取流首帧的任务快照（订阅流）。
async fn first_task<S>(stream: &mut S) -> Task
where
    S: futures::Stream<Item = Result<StreamResponse, A2AError>> + Unpin,
{
    match next_event(stream).await {
        StreamResponse::Task(task) => task,
        other => panic!("first frame of a subscription must be the task snapshot: {other:?}"),
    }
}

/// 取流的下一帧（带超时）。
async fn next_event<S>(stream: &mut S) -> StreamResponse
where
    S: futures::Stream<Item = Result<StreamResponse, A2AError>> + Unpin,
{
    tokio::time::timeout(TIMEOUT, stream.next())
        .await
        .expect("event stream stalled")
        .expect("stream closed unexpectedly")
        .expect("stream error")
}

/// 轮询 GetTask 直到任务达到目标状态（带超时）。
async fn wait_for_state(fixture: &ServerFixture, task_id: &str, state: TaskState) -> Task {
    let deadline = std::time::Instant::now() + TIMEOUT;
    loop {
        let task = fixture
            .client
            .get_task(&get_request(task_id))
            .await
            .expect("get_task");
        if task.status.state == state {
            return task;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "task {task_id} never reached {state:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn jsonrpc_rest_and_sse_share_the_same_task() {
    let fixture = ServerFixture::start().await;
    fixture
        .kimi
        .complete_prompt("p1", "turn-1", "stream answer")
        .await;
    let mut stream = fixture
        .client
        .send_streaming_message(&send_request(TENANT, "m1", "stream"))
        .await
        .unwrap();
    // 执行流首帧：新任务的 Submitted 状态事件（官方 handler 语义）
    let task_id = match next_event(&mut stream).await {
        StreamResponse::StatusUpdate(update) => {
            assert_eq!(update.status.state, TaskState::Submitted);
            update.task_id
        }
        other => panic!("first frame of a send stream must be the Submitted status: {other:?}"),
    };
    let events: Vec<_> = stream.collect().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(StreamResponse::ArtifactUpdate(_)))),
        "events: {events:?}"
    );

    let rest_task = fixture
        .rest_client
        .get_task(&get_request(&task_id))
        .await
        .unwrap();
    assert_eq!(rest_task.status.state, TaskState::Completed);
    fixture.shutdown().await;
}

#[tokio::test]
async fn send_stream_delivers_events_in_order_and_closes_at_terminal() {
    let fixture = ServerFixture::start().await;
    fixture
        .kimi
        .complete_prompt("p1", "turn-1", "ordered answer")
        .await;
    let mut stream = fixture
        .client
        .send_streaming_message(&send_request(TENANT, "m1", "order"))
        .await
        .unwrap();
    // 事件顺序：Submitted → Working → Artifact → Completed，终态后流关闭。
    let shapes = collect_shapes(&mut stream).await;
    assert_eq!(
        shapes,
        vec![
            "status:TASK_STATE_SUBMITTED",
            "status:TASK_STATE_WORKING",
            "artifact",
            "status:TASK_STATE_COMPLETED",
        ]
    );
    fixture.shutdown().await;
}

#[tokio::test]
async fn two_subscribers_across_bindings_receive_the_same_event_order() {
    let fixture = ServerFixture::start().await;
    // 慢任务：prompt 已接受但 turn 尚未完成，订阅者挂在活跃执行上
    fixture
        .kimi
        .set_prompt_acceptance("p1", "turn-1", "running")
        .await;
    let mut send_stream = fixture
        .client
        .send_streaming_message(&send_request(TENANT, "m1", "slow"))
        .await
        .unwrap();
    let task_id = match next_event(&mut send_stream).await {
        StreamResponse::StatusUpdate(update) => update.task_id,
        other => panic!("first frame of a send stream must be a status event: {other:?}"),
    };
    fixture.kimi.wait_for_put_prompts(1).await;

    // 一个 JSON-RPC 订阅、一个 REST 订阅：同一执行流的两个消费者，
    // 各自的首帧都是当前任务快照。
    let mut sub_a = fixture
        .client
        .subscribe_to_task(&subscribe_request(&task_id))
        .await
        .unwrap();
    let mut sub_b = fixture
        .rest_client
        .subscribe_to_task(&subscribe_request(&task_id))
        .await
        .unwrap();
    let snapshot_a = first_task(&mut sub_a).await;
    let snapshot_b = first_task(&mut sub_b).await;
    assert_eq!(snapshot_a.id, task_id);
    assert_eq!(snapshot_b.id, task_id);
    fixture.kimi.finish_turn("p1", "turn-1", "late answer");

    let a = collect_shapes(&mut sub_a).await;
    let b = collect_shapes(&mut sub_b).await;
    assert_eq!(
        a, b,
        "subscribers must observe the same events in the same order"
    );
    assert!(a.iter().any(|s| s == "artifact"), "{a:?}");
    assert_eq!(
        a.last().map(String::as_str),
        Some("status:TASK_STATE_COMPLETED")
    );

    let sent = collect_shapes(&mut send_stream).await;
    assert_eq!(
        sent.last().map(String::as_str),
        Some("status:TASK_STATE_COMPLETED")
    );
    fixture.shutdown().await;
}

#[tokio::test]
async fn resubscribe_between_turns_opens_with_snapshot_and_follows_the_next_execution() {
    let fixture = ServerFixture::start().await;
    fixture
        .kimi
        .set_prompt_acceptance("p1", "turn-1", "running")
        .await;
    fixture
        .kimi
        .pending_approval("interaction-1", "Bash", "cargo test");
    let mut stream = fixture
        .client
        .send_streaming_message(&send_request(TENANT, "m1", "approve it"))
        .await
        .unwrap();
    let first = next_event(&mut stream).await;
    let task_id = match first {
        StreamResponse::StatusUpdate(update) => update.task_id,
        other => panic!("first frame: {other:?}"),
    };
    let shapes = collect_shapes(&mut stream).await;
    assert_eq!(
        shapes.last().map(String::as_str),
        Some("status:TASK_STATE_INPUT_REQUIRED"),
        "the first turn ends waiting for input: {shapes:?}"
    );

    // 回合之间重订阅：首帧为存储中的任务快照（InputRequired），
    // 随后跟随下一段执行直到终态关闭。
    let mut sub = fixture
        .client
        .subscribe_to_task(&subscribe_request(&task_id))
        .await
        .unwrap();
    let snapshot = first_task(&mut sub).await;
    assert_eq!(snapshot.status.state, TaskState::InputRequired);

    fixture.kimi.finish_turn("p1", "turn-1", "approved answer");
    let mut answer = Message::new(
        Role::User,
        vec![Part::data(serde_json::json!({
            "interaction_id": "interaction-1",
            "kind": "approval",
            "decision": "approved"
        }))],
    );
    answer.task_id = Some(task_id.clone());
    answer.extensions = Some(vec!["urn:agentpocket:interactions:1".to_string()]);
    let request = SendMessageRequest {
        message: answer,
        tenant: Some(TENANT.into()),
        metadata: None,
        configuration: None,
    };
    let answered = match fixture.client.send_message(&request).await.unwrap() {
        SendMessageResponse::Task(task) => task,
        other => panic!("expected task: {other:?}"),
    };
    assert_eq!(answered.id, task_id);
    assert_eq!(answered.status.state, TaskState::Completed);

    let followed = collect_shapes(&mut sub).await;
    assert!(followed.iter().any(|s| s == "artifact"), "{followed:?}");
    assert_eq!(
        followed.last().map(String::as_str),
        Some("status:TASK_STATE_COMPLETED")
    );
    fixture.shutdown().await;
}

#[tokio::test]
async fn subscribe_to_a_terminal_task_is_rejected() {
    let fixture = ServerFixture::start().await;
    fixture.kimi.complete_prompt("p1", "turn-1", "done").await;
    let mut request = send_request(TENANT, "m1", "done");
    request.configuration = None; // 非流式且等待终态
    let task = match fixture.client.send_message(&request).await.unwrap() {
        SendMessageResponse::Task(task) => task,
        other => panic!("expected task: {other:?}"),
    };
    assert_eq!(task.status.state, TaskState::Completed);

    // §3.1.6：终态任务没有可跟随的执行，官方 handler 拒绝订阅。
    let error = match fixture
        .client
        .subscribe_to_task(&subscribe_request(&task.id))
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("subscribing to a terminal task must fail"),
    };
    assert_eq!(error.code, error_code::UNSUPPORTED_OPERATION);
    fixture.shutdown().await;
}

#[tokio::test]
async fn push_config_crud_round_trips_over_the_public_api() {
    let fixture = ServerFixture::start().await;
    fixture.kimi.complete_prompt("p1", "turn-1", "x").await;
    let mut request = send_request(TENANT, "m1", "x");
    request.configuration = None;
    let task = match fixture.client.send_message(&request).await.unwrap() {
        SendMessageResponse::Task(task) => task,
        other => panic!("expected task: {other:?}"),
    };

    // 注册走公开 API，URL 须过 SSRF 校验（Tailnet 段允许）
    let config = TaskPushNotificationConfig {
        task_id: task.id.clone(),
        url: "http://100.64.0.2:9000/hook".into(),
        id: None,
        token: Some("token-1".into()),
        authentication: None,
        tenant: Some(TENANT.into()),
    };
    let saved = fixture.client.create_push_config(&config).await.unwrap();
    let config_id = saved.id.clone().expect("config id assigned");
    assert_eq!(saved.url, config.url);

    let get = |id: &str| GetTaskPushNotificationConfigRequest {
        task_id: task.id.clone(),
        id: id.into(),
        tenant: Some(TENANT.into()),
    };
    let got = fixture
        .rest_client
        .get_push_config(&get(&config_id))
        .await
        .unwrap();
    assert_eq!(got.url, config.url);
    assert_eq!(got.token.as_deref(), Some("token-1"));

    let listed = fixture
        .client
        .list_push_configs(&ListTaskPushNotificationConfigsRequest {
            task_id: task.id.clone(),
            page_size: None,
            page_token: None,
            tenant: Some(TENANT.into()),
        })
        .await
        .unwrap();
    assert_eq!(listed.configs.len(), 1);
    assert_eq!(listed.configs[0].id.as_deref(), Some(config_id.as_str()));

    fixture
        .rest_client
        .delete_push_config(&DeleteTaskPushNotificationConfigRequest {
            task_id: task.id.clone(),
            id: config_id.clone(),
            tenant: Some(TENANT.into()),
        })
        .await
        .unwrap();
    let error = fixture
        .client
        .get_push_config(&get(&config_id))
        .await
        .unwrap_err();
    assert_eq!(error.code, error_code::TASK_NOT_FOUND);
    fixture.shutdown().await;
}

#[tokio::test]
async fn push_delivery_reaches_configured_webhook() {
    let fixture = ServerFixture::start().await;
    let mut webhook = fixture.webhook_receiver().await;
    fixture
        .kimi
        .set_prompt_acceptance("p1", "turn-1", "running")
        .await;
    let mut stream = fixture
        .client
        .send_streaming_message(&send_request(TENANT, "m1", "push me"))
        .await
        .unwrap();
    let task_id = match next_event(&mut stream).await {
        StreamResponse::StatusUpdate(update) => update.task_id,
        other => panic!("first frame of a send stream must be a status event: {other:?}"),
    };
    // 回环 webhook 过不了注册时的 SSRF 校验：夹具直接写入推送配置存储
    // （发送器以官方 validate_urls=false 开关装配，仅限测试）。
    fixture.create_push_config(&task_id, &webhook.url()).await;
    fixture.kimi.finish_turn("p1", "turn-1", "pushed answer");

    let notification = webhook.wait_for_completed(&task_id).await;
    assert_eq!(notification["statusUpdate"]["taskId"], task_id);
    assert_eq!(
        notification["statusUpdate"]["status"]["state"],
        "TASK_STATE_COMPLETED"
    );
    assert_eq!(
        collect_shapes(&mut stream).await.last().map(String::as_str),
        Some("status:TASK_STATE_COMPLETED")
    );
    fixture.shutdown().await;
}

#[tokio::test]
async fn cancel_over_jsonrpc_cancels_the_running_kimi_prompt() {
    let fixture = ServerFixture::start().await;
    fixture
        .kimi
        .set_prompt_acceptance("p1", "turn-1", "running")
        .await;
    let task = match fixture
        .client
        .send_message(&send_request(TENANT, "m1", "cancel me"))
        .await
        .unwrap()
    {
        SendMessageResponse::Task(task) => task,
        other => panic!("expected task: {other:?}"),
    };
    fixture.kimi.wait_for_put_prompts(1).await;
    wait_for_state(&fixture, &task.id, TaskState::Working).await;

    let canceled = fixture
        .client
        .cancel_task(&CancelTaskRequest {
            id: task.id.clone(),
            metadata: None,
            tenant: Some(TENANT.into()),
        })
        .await
        .unwrap();
    assert_eq!(canceled.status.state, TaskState::Canceled);
    assert!(
        fixture
            .kimi
            .requests()
            .iter()
            .any(|r| r.method == "POST" && r.path.ends_with(":cancel")),
        "Kimi :cancel must be called"
    );
    // REST 视角看到同一任务的同一终态
    let rest_task = fixture
        .rest_client
        .get_task(&get_request(&task.id))
        .await
        .unwrap();
    assert_eq!(rest_task.status.state, TaskState::Canceled);
    fixture.shutdown().await;
}

#[tokio::test]
async fn cancel_refused_by_kimi_restores_the_working_task() {
    let fixture = ServerFixture::start().await;
    fixture
        .kimi
        .set_prompt_acceptance("p1", "turn-1", "running")
        .await;
    fixture.kimi.refuse_cancel();
    let task = match fixture
        .client
        .send_message(&send_request(TENANT, "m1", "uncancelable"))
        .await
        .unwrap()
    {
        SendMessageResponse::Task(task) => task,
        other => panic!("expected task: {other:?}"),
    };
    fixture.kimi.wait_for_put_prompts(1).await;
    wait_for_state(&fixture, &task.id, TaskState::Working).await;

    let error = fixture
        .client
        .cancel_task(&CancelTaskRequest {
            id: task.id.clone(),
            metadata: None,
            tenant: Some(TENANT.into()),
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, error_code::TASK_NOT_CANCELABLE);
    // 拒绝后恢复取消前快照：任务仍是 Working，且对 REST 同样可见
    let task = fixture
        .rest_client
        .get_task(&get_request(&task.id))
        .await
        .unwrap();
    assert_eq!(task.status.state, TaskState::Working);
    fixture.shutdown().await;
}

#[tokio::test]
async fn recover_unfinished_runs_in_the_background_and_resumes_execution() {
    let fixture = ServerFixture::start_seeded(|store| async move {
        // 崩溃现场：Working 任务 + 已绑定会话 + 已接受 prompt（仍在运行）
        store
            .reserve_message("wd_test", "ctx-recover", "m-recover", "fp")
            .await
            .unwrap();
        store
            .create(Task {
                id: "task-recover".into(),
                context_id: "ctx-recover".into(),
                status: TaskStatus {
                    state: TaskState::Working,
                    message: None,
                    timestamp: None,
                },
                artifacts: None,
                history: None,
                metadata: None,
            })
            .await
            .unwrap();
        store
            .bind_session("ctx-recover", "session-9")
            .await
            .unwrap();
        store
            .record_prompt("task-recover", "prompt-recover", "finish it")
            .await
            .unwrap();
        store.record_turn("task-recover", None).await.unwrap();
    })
    .await;
    fixture
        .kimi
        .seed_prompt("prompt-recover", "finish it", "running");

    // start 已返回（start_seeded 内部整体包在超时里）：恢复在后台轮询，
    // 服务同时正常应答。
    let tenant = Some("wd_test".to_string());
    let task = fixture
        .client
        .get_task(&GetTaskRequest {
            id: "task-recover".into(),
            history_length: None,
            tenant: tenant.clone(),
        })
        .await
        .unwrap();
    assert_eq!(task.status.state, TaskState::Working);

    // 恢复挂回了既有 prompt：turn 落地后任务经恢复流完成，且零次重发。
    let puts_before = fixture.kimi.put_prompt_count();
    fixture
        .kimi
        .finish_turn("prompt-recover", "turn-recover", "recovered answer");
    let deadline = std::time::Instant::now() + TIMEOUT;
    let task = loop {
        let task = fixture
            .rest_client
            .get_task(&GetTaskRequest {
                id: "task-recover".into(),
                history_length: None,
                tenant: tenant.clone(),
            })
            .await
            .unwrap();
        if task.status.state == TaskState::Completed {
            break task;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "recovery never completed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let artifacts = task.artifacts.unwrap_or_default();
    assert!(
        artifacts.iter().any(|a| a
            .parts
            .iter()
            .any(|p| p.as_text() == Some("recovered answer"))),
        "recovered artifacts: {artifacts:?}"
    );
    assert_eq!(
        fixture.kimi.put_prompt_count(),
        puts_before,
        "recovery must not resubmit an accepted prompt"
    );
    fixture.shutdown().await;
}

fn guard_request(ip: [u8; 4]) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri("/a2a/v1")
        .body(Body::from("not json"))
        .unwrap();
    request.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::from(ip)),
        40000,
    )));
    request
}

async fn guard_status(app: axum::Router, ip: [u8; 4]) -> axum::http::StatusCode {
    app.oneshot(guard_request(ip)).await.unwrap().status()
}

#[tokio::test]
async fn router_rejects_non_tailnet_peers_and_allows_loopback_and_tailnet() {
    let kimi = crate::test_support::MockKimi::new().await;
    let dir = tempfile::tempdir().unwrap();
    let app = router(A2aContext {
        api: crate::kimi_web_api::KimiWebApi::new(&kimi.url(), None),
        store_path: dir.path().join("a2a-tasks.json"),
        push_store_path: dir.path().join("a2a-push.json"),
        default_model: None,
        permission_mode: "manual".to_string(),
        public_base_url: "http://127.0.0.1:48721".into(),
        push_sender: None,
        extensions: None,
        stores: None,
        callbacks: None,
    })
    .await
    .unwrap();

    // 非 tailnet 公网来源：403；回环与 tailnet：放行（JSON-RPC 层以 200
    // 报文级错误应答畸形 body，证明请求穿过了守卫与嵌套路由）。
    assert_eq!(guard_status(app.clone(), [8, 8, 8, 8]).await, 403);
    assert_eq!(guard_status(app.clone(), [192, 168, 1, 10]).await, 403);
    assert_eq!(guard_status(app.clone(), [127, 0, 0, 1]).await, 200);
    assert_eq!(guard_status(app.clone(), [100, 64, 0, 2]).await, 200);
}

#[tokio::test]
async fn well_known_card_advertises_both_bindings_for_a_workspace() {
    let fixture = ServerFixture::start().await;
    fixture.kimi.set_workspaces(vec![serde_json::json!({
        "id": "wd_a", "root": "/srv/a", "name": "Project A", "kind": "git",
        "additional_dirs": [], "session_count": 0, "last_opened_at": null
    })]);
    let http = a2a_client::default_reqwest_client(None).unwrap();
    let card: serde_json::Value = http
        .get(format!(
            "http://127.0.0.1:{}/.well-known/agent-card.json",
            fixture.port()
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let interfaces = card["supportedInterfaces"].as_array().unwrap();
    assert!(interfaces.iter().any(|i| i["protocolBinding"] == "JSONRPC"
        && i["url"].as_str().unwrap().ends_with("/a2a/v1")
        && i["tenant"] == "wd_a"));
    assert!(interfaces
        .iter()
        .any(|i| i["protocolBinding"] == "HTTP+JSON"
            && i["url"].as_str().unwrap().ends_with("/a2a/rest")));
    assert_eq!(card["capabilities"]["streaming"], true);
    assert_eq!(card["capabilities"]["pushNotifications"], true);
    fixture.shutdown().await;
}

#[test]
fn a2a_port_is_fixed_and_distinct_from_mesh() {
    assert_eq!(crate::a2a_types::A2A_PORT, 48721);
    assert_ne!(crate::a2a_types::A2A_PORT, crate::mesh::MESH_PORT);
}
