# AgentPocket

[![Release](https://img.shields.io/github/v/release/npu-chenlin/AgentPocket?label=release&sort=semver)](https://github.com/npu-chenlin/AgentPocket/releases)
[![License](https://img.shields.io/github/license/npu-chenlin/AgentPocket)](LICENSE)
[![Stars](https://img.shields.io/github/stars/npu-chenlin/AgentPocket?style=flat&label=stars)](https://github.com/npu-chenlin/AgentPocket)
[![Platform](https://img.shields.io/badge/platform-Android%20%7C%20Desktop%20%7C%20Daemon-informational)](docs/feature-matrix.md)

[简体中文](README.md) | **English**

Kimi Code, DeepSeek Harness (dsh), and OpenCode run on your own machine. AgentPocket gets you into those services from your phone or another computer, tells you when a task needs attention, and keeps your Kimi Code setup in sync across machines. Connections go over Tailscale, with the devices on the same tailnet.

Model calls, workspaces, and sessions stay with Kimi, dsh, or OpenCode. AgentPocket handles connections, notifications, and node maintenance.

## What each piece does

| Component | What it does |
| --- | --- |
| Android | Embeds the agent web UI, stores several service connections, listens in the background and pushes task notifications, has a side floating entry, and swaps connection lists with the desktop app by QR code |
| Desktop (Electron) | Lives in the tray, monitors status and sends notifications, tabbed split workspace, floating ball panel, imports and exports service connections, phone pairing, node management |
| Daemon (Linux) | Node discovery, Kimi config distribution, Kimi CLI upgrades, Kimi Web lifecycle, self-update |

Supported backends: Kimi Code, DeepSeek Harness (dsh), OpenCode.

On the desktop app, each tab is its own `WebContentsView`, so sessions and drafts do not interfere. Drag a tab to a window edge to split left/right or top/bottom and run several agents side by side; while dragging, only a translucent tab ghost follows the cursor. The floating ball sits against a window edge and opens the service panel on click. Agent pages open in the app window. See [docs/desktop.md](docs/desktop.md).

## Screenshots

| Phone | Desktop |
| --- | --- |
| ![Phone](docs/demo.jpg) | ![Desktop](docs/desktop.jpg) |

## Getting started

### Prerequisites

Install [Tailscale](https://tailscale.com/download) on both the computer and the phone, and log both into the same tailnet. Then start one agent service on the computer.

Kimi Code (macOS / Linux):

```shell
curl -fsSL https://code.kimi.com/kimi-code/install.sh | bash
kimi web --dangerous-bypass-auth --host 0.0.0.0 --port 58627
```

`--dangerous-bypass-auth` turns off the agent service's own access check. Use it only on a trusted Tailscale network.

DeepSeek Harness (requires Node.js 18+):

```shell
npx -y @deepseek-ai/dsh web --trusted-host <Tailscale IP>
```

With a restricted network, use an npm mirror:

```shell
npx -y --registry=https://registry.npmmirror.com @deepseek-ai/dsh web --trusted-host <Tailscale IP>
```

dsh listens on `127.0.0.1` by default. If the phone cannot reach it, forward the Tailscale address to the local port on the computer:

```shell
socat TCP-LISTEN:3080,bind=<Tailscale IP>,reuseaddr,fork TCP:127.0.0.1:3080
```

OpenCode (install once with [OpenCode](https://opencode.ai); requires Node.js 18+):

```shell
OPENCODE_SERVER_PASSWORD='your-password' opencode serve --hostname 0.0.0.0 --port 4096
```

OpenCode also listens on `127.0.0.1` by default; `--hostname 0.0.0.0` makes it listen on the Tailscale address. Since v2, both the web UI and the API require a login. Once `OPENCODE_SERVER_PASSWORD` is set, clients must use HTTP Basic auth with the fixed username `opencode` (`OPENCODE_SERVER_USERNAME` is currently ignored by the server).

### Adding a service connection

| Backend | Example address | Token field |
| --- | --- | --- |
| Kimi | `http://<Tailscale IP>:58627` | Optional access token |
| dsh | `http://<Tailscale IP>:3080` | Startup line (`dsh web: http://…?token=…`); the client trades it for a session cookie |
| OpenCode | `http://<Tailscale IP>:4096` | Login password, or `user:password` (default user `opencode`) |

For dsh, paste the line `dsh web` prints into the token field. The client uses the launch token in it to get a session cookie from dsh. That cookie lasts 30 days and survives a dsh restart, so you normally fill this in once. You only need to paste the line again if the cookie expires or the address changes.

For OpenCode, the token field takes `OPENCODE_SERVER_PASSWORD`, either as `opencode:password` or as the bare password. On Android the WebView auth callback answers automatically; on Desktop, Electron attaches Basic credentials for that service's origin. Neither shows a login prompt, and the credentials are not sent to other sites. The OpenCode v2 frontend loads projects and sessions from `/api/project` and `/api/session` itself, so reaching it over a LAN or Tailscale IP needs no local project registry seeded by AgentPocket.

### Installing

Installers are on [GitHub Releases](https://github.com/npu-chenlin/AgentPocket/releases).

- Android: install the APK. It is signed with the same key as earlier releases, so it installs over them
- Linux desktop: install the `deb`, which bundles the `agentpocket` CLI at `/usr/local/bin/agentpocket`
- Linux nodes: skip the desktop app and run `agentpocket-x86_64-linux-musl`, or use the install script. See [docs/daemon.md](docs/daemon.md)
- Windows has a `Setup.exe`. macOS needs a local build. Neither has had a formal release test yet

More per platform: [Android](docs/android.md), [Desktop](docs/desktop.md), [Daemon](docs/daemon.md). The full capability matrix is in [docs/feature-matrix.md](docs/feature-matrix.md).

## Two kinds of config sync

Both features carry the word sync and cover different things:

- **Phone pairing / service connection sync**: Android and Desktop swap their saved service connection lists over a QR code. The exported payload may contain tokens; do not share it publicly.
- **Kimi config distribution between nodes**: the desktop node panel or the daemon runs `pull` / `push` on `~/.kimi-code/config.toml` inside the tailnet. This does not involve the phone and does not touch the service connection list on Android.

## Troubleshooting

- **Connection fails or no service is found**: check that the computer and phone are on the same tailnet, and that the address is `<Tailscale IP>` rather than `127.0.0.1`.
- **dsh will not open on the phone**: dsh only listens locally by default. Set up the `socat` forward on the computer first, as shown above.
- **OpenCode will not connect or spins forever**: confirm the server has `OPENCODE_SERVER_PASSWORD` set and that AgentPocket's token field holds the same password.
- **Do tokens get synced?**: yes. Service connection exports and QR codes include credentials. Treat them as secrets.

## Security boundaries

- AgentPocket is an unofficial client and is not affiliated with Moonshot AI/Kimi, DeepSeek, or OpenCode.
- Tailscale only provides reachability. Firewall rules, port forwarding, and trusting the network are up to you.
- Kimi's `--dangerous-bypass-auth`, the daemon's node endpoints, and Kimi config distribution all rely on the tailnet as the trust boundary. Mesh endpoints between nodes use plain HTTP with no separate authentication, so use them only inside a trusted tailnet.
- Service connection exports, desktop config, and QR codes may contain credentials, including the OpenCode login password. Do not commit them to a public repository or send them to anyone you do not trust.
- OpenCode v2 requires a login for its web UI and API by default. AgentPocket sends Basic credentials to the service addresses you configure and nowhere else.
- The daemon install script uses sudo to install a systemd service. Read the script, the release assets, and the target machine before you run it.
- The Windows and macOS desktop apps have not been through a formal release test.

## Documentation

- [Concepts and terminology](docs/concepts.md): nodes, agent services, service connections, sessions, tasks/turns, and the two kinds of sync
- [Android](docs/android.md): mobile usage, notifications, floating entry, QR scanning, and building
- [Desktop](docs/desktop.md): tray, status monitoring, connection management, phone pairing, node panel, and building
- [Daemon](docs/daemon.md): Linux node install, commands, Kimi management, and security boundaries
- [Feature matrix](docs/feature-matrix.md): what each component can and cannot do

## License

[MIT](LICENSE)
