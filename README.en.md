# AgentPocket

[![Release](https://img.shields.io/github/v/release/npu-chenlin/AgentPocket?label=release&sort=semver)](https://github.com/npu-chenlin/AgentPocket/releases)
[![License](https://img.shields.io/github/license/npu-chenlin/AgentPocket)](LICENSE)
[![Stars](https://img.shields.io/github/stars/npu-chenlin/AgentPocket?style=flat&label=stars)](https://github.com/npu-chenlin/AgentPocket)
[![Components](https://img.shields.io/badge/components-Android%20%7C%20Desktop%20%7C%20Daemon-informational)](docs/feature-matrix.md)

[简体中文](README.md) | **English**

Use AgentPocket on your phone or desktop to access Kimi Code, DeepSeek Harness (dsh), and OpenCode across multiple computers. Get notified when tasks finish, fail, or need an answer or approval.

With [A2A across devices](#a2a-across-devices), your local agent can send tasks to Kimi Code on several machines in parallel, collect the results, or pick up an existing conversation.

| Android | Desktop |
| --- | --- |
| ![Phone](docs/demo.jpg) | ![Desktop split view](docs/desktop.png) |

## Installation

Download packages from [GitHub Releases](https://github.com/npu-chenlin/AgentPocket/releases). You can skip the daemon if you only want to open existing agent services on your phone or desktop.

| Component | Installation and features |
| --- | --- |
| [Android](docs/android.md) | Install the APK to switch between services, open sessions from the floating shortcut, and receive background notifications. |
| [Desktop](docs/desktop.md) | Monitor tasks from the tray, drag tabs into split views, and manage nodes. The Linux `deb` includes `/usr/local/bin/agentpocket`. See the desktop guide for Windows and macOS builds. |
| [Daemon](docs/daemon.md) | Run `agentpocket-x86_64-linux-musl` on a Linux node without the desktop app for A2A tasks, node discovery, Kimi config sync, and service management. |

## Connect to an agent service

Join the same tailnet on all devices with [Tailscale](https://tailscale.com/download). Start an agent service on the host computer and add a connection using its Tailscale IP. You can share connection lists between Android and Desktop by QR code.

| Backend | Service address | Token field |
| --- | --- | --- |
| Kimi Code | `http://<Tailscale IP>:58627` | Access token printed by Kimi Web at startup, if any |
| dsh | `http://<Tailscale IP>:3080` | Paste the full startup line from `dsh web` |
| OpenCode | `http://<Tailscale IP>:4096` | The value of `OPENCODE_SERVER_PASSWORD` |

<details>
<summary>Startup commands and connection troubleshooting</summary>

### Kimi Code (macOS / Linux)

```shell
curl -fsSL https://code.kimi.com/kimi-code/install.sh | bash
kimi web --host 0.0.0.0 --port 58627
```

### DeepSeek Harness (Node.js 18+)

Replace `100.64.0.2` with the host's Tailscale IP:

```shell
npx -y @deepseek-ai/dsh web --trusted-host 100.64.0.2
```

If dsh listens only on localhost, forward the port on the same computer:

```shell
socat TCP-LISTEN:3080,bind=100.64.0.2,reuseaddr,fork TCP:127.0.0.1:3080
```

### [OpenCode](https://opencode.ai) (Node.js 18+)

```shell
OPENCODE_SERVER_PASSWORD='your-password' opencode serve --hostname 0.0.0.0 --port 4096
```

</details>

## A2A across devices

Each remote Kimi workspace acts as an A2A v1 agent. Tasks run on the remote machine, where you can open the session in Kimi Web to review requests or continue the conversation.

**The controlling agent should run the `agentpocket a2a` CLI directly.** Do not hand-write A2A JSON-RPC, SSE, or callback requests with `curl`; the CLI and daemon handle node lookup, workspace tenancy, waiting, approvals, and completion callbacks. Run `agentpocket doc` for the full agent guide (clients without CLI access can read `GET http://<node>:48721/agentpocket/v1/doc`).

Run Kimi Web and `agentpocket serve` on the remote node, then add its Kimi connection in the local desktop app.

`a2a nodes` merges local config with live Tailscale discovery. `<node>` accepts a config alias, a Tailscale hostname, or a Tailscale IP.

For example, ask a remote agent for the latest commit in a Git project. Choose a node from `nodes`, then copy the project's `id` from `workspaces`:

```shell
agentpocket a2a nodes
node='worker'  # Replace with the node name or ID
agentpocket a2a workspaces "$node"
```

```shell
workspace='wd_example_0123456789ab'  # Replace with the workspace ID
agentpocket a2a dispatch "$node" "$workspace" \
  --prompt 'Use read-only Git commands to report the current branch and the latest commit hash, subject, and timestamp.'
```

`dispatch` returns immediately and, by default, calls back the current Kimi session (`KIMI_CODE_SESSION_ID`) when the task finishes; pass `--no-callback` to disable. Copy the complete `task_ref` object from the output into `ref`, including the server and workspace ID:

```shell
ref='{"server":"worker","workspace_id":"wd_example_0123456789ab","task_id":"example-task-id"}'
agentpocket a2a wait --task-ref "$ref" --timeout-seconds 60
agentpocket a2a get --task-ref "$ref"
```

- **Results:** Check `status.state` and `artifacts`. Repeat `--task-ref` to wait for multiple tasks with `--mode any` or `--mode all`. A timeout leaves the tasks running.
- **Follow-ups:** Use `reply` to ask a follow-up question. To resume an existing Kimi session, run `agentpocket a2a sessions "$node" "$workspace"` and pass `--context-id <session-id>` to `dispatch`. The session must belong to the selected workspace.
- **Approvals:** If the state is `TASK_STATE_INPUT_REQUIRED`, review `status.message` before answering with `respond` or in Kimi Web. Use `cancel` to stop a task.

[Daemon guide](docs/daemon.md) · [Concepts](docs/concepts.md) · [Feature matrix](docs/feature-matrix.md) · [MIT license](LICENSE)
