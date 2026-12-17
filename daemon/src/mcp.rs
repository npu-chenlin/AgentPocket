//! stdio MCP server exposing only the new A2A orchestration tools.
//!
//! Protocol messages are newline-delimited JSON-RPC. stdout only carries
//! protocol messages; diagnostics go to stderr. Tool calls run concurrently
//! behind a fixed bound while ping/initialize/tools/list are answered inline.

use crate::mcp_tools::{tools_list_result, Ops, RealOps, TOOL_NAMES};
use crate::paths;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio::task::{AbortHandle, JoinSet};

const SUPPORTED_VERSIONS: &[&str] = &[
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];
const LATEST_VERSION: &str = "2025-11-25";
const MAX_CONCURRENT_TOOL_CALLS: usize = 16;

pub fn run() -> Result<(), String> {
    let ops = Arc::new(RealOps::load(paths::default_config_dir())?);
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    runtime.block_on(async move {
        let stdin = tokio::io::BufReader::new(tokio::io::stdin());
        let stdout = tokio::io::stdout();
        serve(stdin, stdout, ops).await
    })
}

fn initialize_result(requested: Option<&str>) -> Value {
    let version = requested
        .filter(|v| SUPPORTED_VERSIONS.contains(v))
        .unwrap_or(LATEST_VERSION);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}},
        "serverInfo": {"name": "agentpocket", "version": env!("CARGO_PKG_VERSION")},
    })
}

fn error_response(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message.into()}})
}

fn tool_result(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

fn request_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_default()
}

pub async fn serve<R, W>(reader: R, writer: W, ops: Arc<dyn Ops>) -> Result<(), String>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut lines = reader.lines();
    let writer = Arc::new(tokio::sync::Mutex::new(writer));
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_TOOL_CALLS));
    let inflight: Arc<Mutex<HashMap<String, AbortHandle>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut tasks = JoinSet::new();

    while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("[mcp] 无法解析的输入行：{error}");
                continue;
            }
        };
        if msg.is_array() {
            eprintln!("[mcp] 忽略批量请求（不支持）");
            continue;
        }
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();
        let Some(method) = method else {
            if let Some(id) = id {
                write_json(&writer, &error_response(id, -32600, "缺少 method 字段")).await?;
            }
            continue;
        };
        let Some(id) = id else {
            if method == "notifications/cancelled" {
                if let Some(key) = msg
                    .pointer("/params/requestId")
                    .map(request_key)
                    .and_then(|key| inflight.lock().unwrap().remove(&key))
                {
                    key.abort();
                }
            }
            continue;
        };

        match method {
            "initialize" => {
                let requested = msg
                    .pointer("/params/protocolVersion")
                    .and_then(Value::as_str);
                write_json(
                    &writer,
                    &json!({"jsonrpc": "2.0", "id": id, "result": initialize_result(requested)}),
                )
                .await?;
            }
            "ping" => {
                write_json(&writer, &json!({"jsonrpc": "2.0", "id": id, "result": {}})).await?;
            }
            "tools/list" => {
                write_json(
                    &writer,
                    &json!({"jsonrpc": "2.0", "id": id, "result": tools_list_result()}),
                )
                .await?;
            }
            "tools/call" => {
                let Some(name) = msg.pointer("/params/name").and_then(Value::as_str) else {
                    write_json(
                        &writer,
                        &error_response(id, -32602, "tools/call 缺少 params.name"),
                    )
                    .await?;
                    continue;
                };
                if !TOOL_NAMES.contains(&name) {
                    write_json(
                        &writer,
                        &error_response(id, -32602, format!("未知工具：{name}")),
                    )
                    .await?;
                    continue;
                }
                let args = msg
                    .pointer("/params/arguments")
                    .cloned()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                let ops = ops.clone();
                let writer = writer.clone();
                let permits = permits.clone();
                let task_inflight = inflight.clone();
                let key = request_key(&id);
                let task_key = key.clone();
                let name = name.to_string();
                let handle = tasks.spawn(async move {
                    let Ok(_permit) = permits.acquire_owned().await else {
                        return;
                    };
                    let response = match ops.call(&name, args).await {
                        Ok(value) => json!({
                            "jsonrpc": "2.0", "id": id,
                            "result": tool_result(value.to_string(), false)
                        }),
                        Err(error) => json!({
                            "jsonrpc": "2.0", "id": id,
                            "result": tool_result(error, true)
                        }),
                    };
                    task_inflight.lock().unwrap().remove(&task_key);
                    if let Err(error) = write_json(&writer, &response).await {
                        eprintln!("[mcp] 写入响应失败：{error}");
                    }
                });
                inflight.lock().unwrap().insert(key, handle);
            }
            other => {
                write_json(
                    &writer,
                    &error_response(id, -32601, format!("未知方法：{other}")),
                )
                .await?;
            }
        }
    }

    for handle in inflight.lock().unwrap().drain().map(|(_, handle)| handle) {
        handle.abort();
    }
    while tasks.join_next().await.is_some() {}
    Ok(())
}

async fn write_json<W>(writer: &Arc<tokio::sync::Mutex<W>>, value: &Value) -> Result<(), String>
where
    W: AsyncWrite + Unpin,
{
    let mut line = serde_json::to_string(value).map_err(|e| e.to_string())?;
    line.push('\n');
    let mut output = writer.lock().await;
    output
        .write_all(line.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    output.flush().await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct MockOps;
    #[async_trait::async_trait]
    impl Ops for MockOps {
        async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
            match name {
                "wait_tasks" => {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    Ok(json!({"completed": args["tasks"]}))
                }
                "dispatch_task" => Ok(json!({"task_ref": {
                    "server": args["server"], "workspace_id": args["workspace_id"], "task_id": "t1"
                }})),
                _ => Err(format!("unexpected tool {name}")),
            }
        }
    }

    #[test]
    fn tools_are_a2a_only_and_use_object_schemas() {
        let list = tools_list_result();
        let tools = list["tools"].as_array().unwrap();
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, TOOL_NAMES);
        assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"));
        let text = list.to_string();
        assert!(!text.contains("ask_remote"));
        assert!(!text.contains("check_remote"));
        assert!(!text.contains("\"cwd\""));
    }

    #[tokio::test]
    async fn ping_is_answered_while_slow_tool_is_pending() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server);
        let serving = tokio::spawn(serve(
            tokio::io::BufReader::new(server_read),
            server_write,
            Arc::new(MockOps),
        ));
        let (mut read, mut write) = tokio::io::split(client);
        let slow = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"wait_tasks","arguments":{"tasks":[{"server":"b","workspace_id":"w","task_id":"t"}]}
        }});
        write
            .write_all(format!("{slow}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let ping = json!({"jsonrpc":"2.0","id":"p","method":"ping"});
        write
            .write_all(format!("{ping}\n").as_bytes())
            .await
            .unwrap();
        let mut first = String::new();
        tokio::io::AsyncBufReadExt::read_line(
            &mut tokio::io::BufReader::new(&mut read),
            &mut first,
        )
        .await
        .unwrap();
        let response: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(response["id"], "p");
        serving.abort();
        let _ = client;
    }

    #[tokio::test]
    async fn cancellation_aborts_only_the_requested_local_wait() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server);
        let serving = tokio::spawn(serve(
            tokio::io::BufReader::new(server_read),
            server_write,
            Arc::new(MockOps),
        ));
        let (mut read, mut write) = tokio::io::split(client);
        let slow = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{
            "name":"wait_tasks","arguments":{"tasks":[{"server":"b","workspace_id":"w","task_id":"t"}]}
        }});
        let dispatch = json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{
            "name":"dispatch_task","arguments":{"server":"b","workspace_id":"w","prompt":"hi"}
        }});
        write
            .write_all(format!("{slow}\n{dispatch}\n").as_bytes())
            .await
            .unwrap();
        write.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":7}}\n").await.unwrap();
        let mut reader = tokio::io::BufReader::new(&mut read);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], 8);
        assert!(response.get("error").is_none());
        serving.abort();
    }
}
