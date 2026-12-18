//! `agentpocket a2a` CLI：把参数映射到共享的 `RealOps` 调用。

use crate::a2a_ops::{Ops, RealOps};
use crate::callbacks::{self, CallbackStore};
use crate::paths;
use clap::Subcommand;
use serde_json::{json, Value};

#[derive(Subcommand)]
pub enum A2aAction {
    /// 列出配置中的 Kimi 节点和 Card URL
    Nodes,
    /// 列出节点上的 Kimi 工作区
    Workspaces { node: String },
    /// 列出工作区已有 Kimi 会话
    Sessions {
        node: String,
        workspace_id: String,
        /// 分页 token
        #[arg(long)]
        page_token: Option<String>,
    },
    /// 非阻塞派发 A2A 任务
    Dispatch {
        node: String,
        workspace_id: String,
        /// 任务提示词
        #[arg(long)]
        prompt: String,
        /// 续接已有 context/session
        #[arg(long)]
        context_id: Option<String>,
        /// 去重用的消息 id
        #[arg(long)]
        message_id: Option<String>,
        /// 显式指定模型（provider/name）
        #[arg(long)]
        model: Option<String>,
        /// 引用前序任务 id，可重复
        #[arg(long = "reference-task-id")]
        reference_task_ids: Vec<String>,
        /// 回调的原 Kimi 会话 ID；缺省读取 KIMI_CODE_SESSION_ID
        #[arg(long)]
        callback_session: Option<String>,
        /// 禁用任务完成后的原会话回调
        #[arg(long)]
        no_callback: bool,
    },
    /// 查询任务状态、历史和产物
    Get {
        /// 完整 TaskRef JSON
        #[arg(long)]
        task_ref: String,
        /// 历史消息截断长度
        #[arg(long)]
        history_length: Option<i32>,
    },
    /// 并发等待任务（默认 all）
    Wait {
        /// 完整 TaskRef JSON，可重复传入
        #[arg(long = "task-ref", required = true)]
        task_refs: Vec<String>,
        /// all 或 any
        #[arg(long, default_value = "all")]
        mode: String,
        /// 等待秒数，超时不取消远端任务
        #[arg(long, default_value_t = 60.0)]
        timeout_seconds: f64,
    },
    /// 回复任务：待输入任务续原任务，终态任务创建同上下文新任务
    Reply {
        #[arg(long)]
        task_ref: String,
        #[arg(long)]
        prompt: String,
    },
    /// 提交审批或问题回答
    Respond {
        #[arg(long)]
        task_ref: String,
        #[arg(long)]
        interaction_id: String,
        /// 完整 JSON 响应对象
        #[arg(long)]
        response: String,
    },
    /// 取消任务
    Cancel {
        #[arg(long)]
        task_ref: String,
    },
}

fn referenced_servers(args: &Value) -> Vec<String> {
    let mut servers = Vec::new();
    if let Some(server) = args.get("server").and_then(Value::as_str) {
        servers.push(server.to_string());
    }
    if let Some(server) = args.pointer("/task/server").and_then(Value::as_str) {
        servers.push(server.to_string());
    }
    if let Some(tasks) = args.get("tasks").and_then(Value::as_array) {
        for task in tasks {
            if let Some(server) = task.get("server").and_then(Value::as_str) {
                servers.push(server.to_string());
            }
        }
    }
    servers
}

fn env_session_id() -> Option<String> {
    std::env::var("KIMI_CODE_SESSION_ID")
        .ok()
        .map(|session| session.trim().to_string())
        .filter(|session| !session.is_empty())
}

pub fn run(action: A2aAction) -> Result<String, String> {
    let callback_target = match &action {
        A2aAction::Dispatch {
            callback_session,
            no_callback,
            ..
        } if !*no_callback => callback_session.clone().or_else(env_session_id),
        _ => None,
    };
    let (name, mut args) = to_call(action)?;
    let config_dir = paths::default_config_dir();
    let mut ops = RealOps::load(config_dir.clone())?;
    if name == "list_nodes"
        || referenced_servers(&args)
            .iter()
            .any(|server| !ops.knows_server(server))
    {
        ops = RealOps::load_with_discovery(config_dir)?;
    }
    let store = CallbackStore::new(paths::a2a_callbacks_file());
    let mut registration: Option<String> = None;
    if let Some(session_id) = callback_target {
        let server = args
            .get("server")
            .and_then(Value::as_str)
            .ok_or_else(|| "缺少 server".to_string())?
            .to_string();
        let workspace = args
            .get("workspace_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "缺少 workspace_id".to_string())?
            .to_string();
        let base = callbacks::callback_base_url()?;
        let record = store.register(&server, &workspace, &session_id)?;
        args["callback"] = json!({
            "id": record.id,
            "url": callbacks::callback_url(&base, &record.id),
            "token": record.token,
        });
        registration = Some(record.id);
    }
    let runtime = tokio::runtime::Runtime::new().map_err(|e| format!("创建运行时失败：{e}"))?;
    let value = runtime.block_on(async { ops.call(name, args.clone()).await })?;
    if let Some(record_id) = &registration {
        if let Some(task_ref_value) = value.get("task_ref") {
            let task_ref: crate::a2a_types::TaskRef = serde_json::from_value(
                task_ref_value.clone(),
            )
            .map_err(|e| format!("task_ref 无效：{e}"))?;
            if let Err(error) = store.attach_task(record_id, &task_ref) {
                return Err(format!(
                    "任务已派发但回调关联失败：{error}；task_ref={task_ref_value}"
                ));
            }
        }
    }
    if let Some(session_id) = env_session_id() {
        suppress_consumed_callback(&store, &session_id, name, &args, &value);
    }
    serde_json::to_string_pretty(&value).map_err(|e| e.to_string())
}

fn task_ref_arg(args: &Value) -> Option<crate::a2a_types::TaskRef> {
    serde_json::from_value(args.get("task")?.clone()).ok()
}

fn suppress_consumed_callback(
    store: &CallbackStore,
    session_id: &str,
    name: &str,
    args: &Value,
    value: &Value,
) {
    match name {
        "get_task" | "cancel_task" => {
            if let Some(task_ref) = task_ref_arg(args) {
                let _ = store.suppress_for_task(session_id, &task_ref, value);
            }
        }
        "reply_task" | "respond_interaction" => {
            if let (Some(task_ref), Some(task)) = (task_ref_arg(args), value.get("task")) {
                let _ = store.suppress_for_task(session_id, &task_ref, task);
            }
        }
        "wait_tasks" => {
            let input: Vec<crate::a2a_types::TaskRef> = args
                .get("tasks")
                .and_then(|value| serde_json::from_value(value.clone()).ok())
                .unwrap_or_default();
            if let Some(tasks) = value.get("tasks").and_then(Value::as_array) {
                for task in tasks {
                    if let Some(id) = task.get("id").and_then(Value::as_str) {
                        if let Some(task_ref) = input.iter().find(|item| item.task_id == id) {
                            let _ = store.suppress_for_task(session_id, task_ref, task);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn parse_task_ref(raw: &str) -> Result<Value, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|e| format!("--task-ref 不是合法 JSON：{e}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "--task-ref 必须是 TaskRef JSON 对象".to_string())?;
    for key in ["server", "workspace_id", "task_id"] {
        let valid = object
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
        if !valid {
            return Err(format!("--task-ref 缺少非空字符串字段 {key}"));
        }
    }
    Ok(value)
}

fn parse_response(raw: &str) -> Result<Value, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|e| format!("--response 不是合法 JSON：{e}"))?;
    if !value.is_object() {
        return Err("--response 必须是 JSON 对象".to_string());
    }
    Ok(value)
}

fn to_call(action: A2aAction) -> Result<(&'static str, Value), String> {
    Ok(match action {
        A2aAction::Nodes => ("list_nodes", json!({})),
        A2aAction::Workspaces { node } => ("list_workspaces", json!({ "server": node })),
        A2aAction::Sessions {
            node,
            workspace_id,
            page_token,
        } => (
            "list_sessions",
            json!({
                "server": node,
                "workspace_id": workspace_id,
                "page_token": page_token,
            }),
        ),
        A2aAction::Dispatch {
            node,
            workspace_id,
            prompt,
            context_id,
            message_id,
            model,
            reference_task_ids,
            ..
        } => (
            "dispatch_task",
            json!({
                "server": node,
                "workspace_id": workspace_id,
                "prompt": prompt,
                "context_id": context_id,
                "message_id": message_id,
                "model": model,
                "reference_task_ids": if reference_task_ids.is_empty() {
                    Value::Null
                } else {
                    json!(reference_task_ids)
                },
            }),
        ),
        A2aAction::Get {
            task_ref,
            history_length,
        } => (
            "get_task",
            json!({
                "task": parse_task_ref(&task_ref)?,
                "history_length": history_length,
            }),
        ),
        A2aAction::Wait {
            task_refs,
            mode,
            timeout_seconds,
        } => {
            let tasks = task_refs
                .iter()
                .map(|raw| parse_task_ref(raw))
                .collect::<Result<Vec<_>, _>>()?;
            (
                "wait_tasks",
                json!({
                    "tasks": tasks,
                    "mode": mode,
                    "timeout_seconds": timeout_seconds,
                }),
            )
        }
        A2aAction::Reply { task_ref, prompt } => (
            "reply_task",
            json!({
                "task": parse_task_ref(&task_ref)?,
                "prompt": prompt,
            }),
        ),
        A2aAction::Respond {
            task_ref,
            interaction_id,
            response,
        } => (
            "respond_interaction",
            json!({
                "task": parse_task_ref(&task_ref)?,
                "interaction_id": interaction_id,
                "response": parse_response(&response)?,
            }),
        ),
        A2aAction::Cancel { task_ref } => (
            "cancel_task",
            json!({
                "task": parse_task_ref(&task_ref)?,
            }),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TASK_REF: &str =
        r#"{"server":"node-a","workspace_id":"wd_a","task_id":"task-1"}"#;

    #[test]
    fn dispatch_maps_args_and_optional_fields() {
        let (name, args) = to_call(A2aAction::Dispatch {
            node: "node-a".into(),
            workspace_id: "wd_a".into(),
            prompt: "hello".into(),
            context_id: None,
            message_id: Some("m1".into()),
            model: Some("kimi/k2".into()),
            reference_task_ids: vec!["t0".into()],
            callback_session: None,
            no_callback: false,
        })
        .unwrap();
        assert_eq!(name, "dispatch_task");
        assert_eq!(args["server"], "node-a");
        assert_eq!(args["workspace_id"], "wd_a");
        assert_eq!(args["prompt"], "hello");
        assert_eq!(args["message_id"], "m1");
        assert_eq!(args["model"], "kimi/k2");
        assert_eq!(args["reference_task_ids"], json!(["t0"]));
    }

    #[test]
    fn wait_maps_multiple_task_refs() {
        let other =
            r#"{"server":"node-b","workspace_id":"wd_b","task_id":"task-2"}"#.to_string();
        let (name, args) = to_call(A2aAction::Wait {
            task_refs: vec![TASK_REF.into(), other],
            mode: "any".into(),
            timeout_seconds: 12.5,
        })
        .unwrap();
        assert_eq!(name, "wait_tasks");
        assert_eq!(args["tasks"].as_array().unwrap().len(), 2);
        assert_eq!(args["mode"], "any");
        assert_eq!(args["timeout_seconds"], 12.5);
    }

    #[test]
    fn task_commands_validate_task_ref_and_response() {
        let error = to_call(A2aAction::Get {
            task_ref: "not-json".into(),
            history_length: None,
        })
        .unwrap_err();
        assert!(error.contains("合法 JSON"), "{error}");

        let error = to_call(A2aAction::Get {
            task_ref: r#"{"server":"a"}"#.into(),
            history_length: None,
        })
        .unwrap_err();
        assert!(error.contains("workspace_id"), "{error}");

        let error = to_call(A2aAction::Respond {
            task_ref: TASK_REF.into(),
            interaction_id: "i1".into(),
            response: "[]".into(),
        })
        .unwrap_err();
        assert!(error.contains("JSON 对象"), "{error}");

        let (name, args) = to_call(A2aAction::Respond {
            task_ref: TASK_REF.into(),
            interaction_id: "i1".into(),
            response: r#"{"kind":"approval","decision":"approved"}"#.into(),
        })
        .unwrap();
        assert_eq!(name, "respond_interaction");
        assert_eq!(args["task"]["task_id"], "task-1");
        assert_eq!(args["response"]["decision"], "approved");
    }
}
