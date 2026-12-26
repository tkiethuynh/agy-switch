# agy-switch

A lightweight, single-binary Rust web UI and HTTP switcher for the official Antigravity CLI remote-control daemon (`antigravity-cli-daemon.service`).

<p align="center">
  <img src="docs/screenshot.png" alt="agy-switch web UI preview" width="520" />
</p>

It wraps only `agy remote-control status`, `agy login --no-browser` (over a PTY), `agy logout`, and `systemctl --user` — identical to switching accounts manually over SSH, with a clean mobile-friendly interface.

## Features

- **Single static binary** with the web UI embedded (`include_str!`) — zero runtime dependencies.
- **TCP or Unix domain socket** (`--listen 127.0.0.1:8080` by default, or `--socket /path/to/agy-switch.sock`).
- **OAuth switching via PTY** — spawns `agy login --no-browser`, extracts the Google sign-in URL, accepts the pasted code/callback URL, and restarts the daemon.
- **Daemon telemetry & controls** — live state, account handle/email, instance name, memory, uptime, PID, plus Start / Restart / Stop / Sign out actions.
- **Graceful shutdown** — cleans up any active login PTY and unlinks the Unix socket on `SIGINT`/`SIGTERM`.

## Installation

### Prebuilt static Linux binaries

Download the latest archive for `x86_64` or `aarch64` from [GitHub Releases](https://github.com/tkiethuynh/agy-switch/releases):

```bash
# Example (x86_64)
curl -fsSL https://github.com/tkiethuynh/agy-switch/releases/latest/download/agy-switch-v0.1.0-x86_64-unknown-linux-musl.tar.gz | tar -xz
install -m 0755 agy-switch-*/agy-switch ~/.local/bin/agy-switch
```

### Build from source

```bash
cargo install --git https://github.com/tkiethuynh/agy-switch
```

## Usage

```bash
# Default: listen on http://127.0.0.1:8080
agy-switch

# Listen on a Unix domain socket (mode 0660)
agy-switch --socket /run/user/$(id -u)/agy-switch.sock

# Override agy binary, unit name, or UI host label
agy-switch --agy-bin ~/.local/bin/agy --unit antigravity-cli-daemon.service --host-label oracle
```

### CLI flags & environment variables

| Flag | Environment variable | Default |
|:-----|:---------------------|:--------|
| `--listen <ADDR>` | `AGY_SWITCH_LISTEN` | `127.0.0.1:8080` |
| `--socket <PATH>` | `AGY_SWITCH_SOCK` | *(unset; overrides `--listen` when set)* |
| `--socket-mode <OCTAL>` | `AGY_SWITCH_SOCKET_MODE` | `0660` |
| `--agy-bin <PATH>` | `AGY_SWITCH_BIN` | `agy` in `PATH`, else `~/.local/bin/agy` |
| `--unit <NAME>` | `AGY_SWITCH_UNIT` | `antigravity-cli-daemon.service` |
| `--host-label <NAME>` | `AGY_SWITCH_HOST` | System hostname |

> [!IMPORTANT]
> `agy-switch` has no built-in authentication. Always bind to `127.0.0.1`, a private Tailscale interface, or a Unix socket behind an authenticated reverse proxy (such as Cloudflare Access).

## Deployment

- **systemd user service:** see [`contrib/agy-switch.service`](contrib/agy-switch.service).
- **Docker + `nginx:alpine` bridge** (for Cloudflare Tunnel / Docker-network ingress to a host Unix socket): see [`contrib/docker-nginx/`](contrib/docker-nginx/).

## HTTP API

| Method & Path | Description |
|:--------------|:------------|
| `GET /` or `GET /index.html` | Embedded web UI |
| `GET /api/status` | Daemon state, account metadata, memory, uptime, PID, and host label |
| `GET /healthz` | Health check (`{"ok": true}`) |
| `POST /api/login/start` | Starts a PTY `agy login --no-browser` session and returns `{"ok": true, "url": "..."}` |
| `POST /api/login/submit` | Submits `{"code": "..."}` to the active PTY session and restarts the daemon |
| `POST /api/login/cancel` | Terminates any active login session |
| `POST /api/daemon/{start,restart,stop,logout}` | Runs daemon lifecycle actions |

## License

[MIT](LICENSE)
