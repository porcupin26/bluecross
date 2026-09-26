# BlueCross

Share one keyboard, mouse and clipboard across multiple Linux computers over the
network — like Barrier/Synergy. **Wayland only.**

The network link is **encrypted and mutually authenticated** with a pre-shared
key (Noise protocol), so keystrokes and clipboard contents are protected in
transit and a peer cannot connect or inject input without the shared secret.

## Features

- Single keyboard/mouse shared across machines, with edge-of-screen switching
- **Remote desktop mode**: view and control another machine's Wayland screen in
  a window (`rd-server` / `rd-client`), including headless servers
- Encrypted, PSK-authenticated transport (no plaintext keystrokes, clipboard or
  pixels on the wire)
- Clipboard sharing via `wl-clipboard`
- Low-latency input forwarding over the kernel evdev/uinput interfaces
- Damage-tracked, zstd-compressed screen streaming (no video codec needed)
- Single static binary, systemd user services, `.deb` / `.rpm` packages

## Platform support

BlueCross is **Linux + Wayland only**. It relies on Linux kernel interfaces
(`evdev` for capture, `EVIOCGRAB` for grabbing, `uinput` for injection) and on
`wl-clipboard` for the clipboard. **X11 is not supported**, and **Windows/macOS
are not supported** — those would require entirely different input backends.

Remote desktop screen capture has two backends, selected automatically:

- **wlr** — the `wlr-screencopy` protocol, for wlroots-family compositors
  (Sway, Hyprland, labwc, cage, Wayfire, river, ...). Built into every binary,
  including the portable static one.
- **portal** — `xdg-desktop-portal` ScreenCast over PipeWire, for **GNOME** and
  any other compositor without wlr-screencopy. Only in the `.deb`/`.rpm`
  packages (it links `libpipewire`); the **static binary does not include it**.

So a stock **Ubuntu/GNOME (Wayland)** desktop *can* host an rd-server — install
the `.deb`/`.rpm`, not the static binary. The KVM server/client modes and the
`rd-client` viewer work on every Wayland compositor regardless of backend.

## Requirements

- Linux with a Wayland session and `evdev`/`uinput` kernel support
- `wl-clipboard` for clipboard sharing:
  ```bash
  sudo apt install wl-clipboard      # Debian/Ubuntu
  sudo dnf install wl-clipboard      # Fedora
  ```
- Your user in the `input` group (see [Permissions](#permissions))
- For hosting an rd-server on **GNOME**: a running `xdg-desktop-portal` with a
  ScreenCast backend and PipeWire (both present by default on GNOME desktops)

## Installation

### Debian / Ubuntu
```bash
sudo apt install ./bluecross_*.deb
```

### Fedora
```bash
sudo dnf install ./bluecross-*.rpm
```

### Portable static binary (any x86_64 Linux)
```bash
curl -L -o bluecross https://github.com/porcupin26/bluecross/releases/latest/download/bluecross-linux-x86_64
chmod +x bluecross
sudo mv bluecross /usr/local/bin/
```

### Build from source
```bash
# Requires the Rust toolchain (https://rustup.rs)
cargo build --release
sudo cp target/release/bluecross /usr/local/bin/
```

## Configuration

Create `~/.config/bluecross/bluecross.json`. The **same machine's file** can hold
any combination of the four sections; each subcommand reads only its own
(`bluecross server` → `server`, `bluecross rd-server` → `rd_server`, etc.).

```json
{
  "server": {
    "host": "0.0.0.0",
    "port": 12345,
    "edge_threshold": 5,
    "clipboard_sharing": true,
    "psk": "REPLACE-with-a-long-random-shared-secret",
    "clients": {
      "laptop": "left",
      "desktop2": "right"
    }
  },
  "client": {
    "server_host": "192.168.1.100",
    "server_port": 12345,
    "name": "laptop",
    "clipboard_sharing": true,
    "psk": "REPLACE-with-a-long-random-shared-secret"
  },
  "rd_server": {
    "host": "0.0.0.0",
    "port": 12346,
    "psk": "REPLACE-with-a-long-random-shared-secret"
  },
  "rd_client": {
    "server_host": "192.168.1.100",
    "server_port": 12346,
    "psk": "REPLACE-with-a-long-random-shared-secret"
  }
}
```

### The pre-shared key (`psk`) — required

BlueCross **will not start without a `psk`** of at least 16 characters, and the
server and every client must use the **same** value. Generate one with:

```bash
head -c 32 /dev/urandom | base64
```

The example placeholders (`CHANGE-ME-...` in the shipped `bluecross.json`,
`REPLACE-with-...` below) are rejected. A wrong key means the encrypted handshake
fails and no input or clipboard data is exchanged; clients then report
`handshake rejected by server ... PSK mismatch?`.

### Options

**Server**
- `host` — address to bind. Defaults to `127.0.0.1` (loopback). Set to your LAN
  IP or `0.0.0.0` to accept remote clients. Binding to all interfaces is logged
  as a warning; only the `psk` protects the listener, so use a trusted network.
- `port` — TCP port (default `12345`)
- `screen_width`, `screen_height` — auto-detected on Wayland if omitted
- `edge_threshold` — pixels from the edge that trigger a switch (default `5`)
- `clipboard_sharing` — enable/disable clipboard sync (default `true`)
- `psk` — shared secret (**required**)
- `clients` — map of client `name` → position (`left`/`right`/`top`/`bottom`)

**Client**
- `server_host`, `server_port` — where the server listens
- `name` — must match a key in the server's `clients` map
- `screen_width`, `screen_height` — auto-detected on Wayland if omitted
- `clipboard_sharing` — default `true`
- `psk` — shared secret (**required**, must match the server)

**rd_server** (remote desktop host — the machine whose screen is shared)
- `host` — address to bind, defaults to `127.0.0.1` (same warning as `server.host`)
- `port` — TCP port (default `12346`)
- `backend` — capture backend: `auto` (default; wlr if available, else portal),
  `wlr`, or `portal`. `portal` requires a package build (not the static binary)
- `output` — Wayland output name to capture (e.g. `"DP-1"`); empty = first
  output. Used by the **wlr** backend only; the portal backend captures the
  source picked in the (one-time) portal dialog
- `max_fps` — capture rate cap (default `60`)
- `compression` — zstd level 1–19 for frame tiles (default `3`; higher = smaller
  frames, more CPU)
- `clipboard_sharing` — default `true`
- `psk` — shared secret (**required**)

**rd_client** (viewer)
- `server_host`, `server_port` — where the rd-server listens (default port `12346`)
- `fullscreen` — open the viewer fullscreen (default `false`)
- `clipboard_sharing` — default `true`
- `psk` — shared secret (**required**, must match the rd-server)

Screen size auto-detection tries, in order: GNOME/Mutter (D-Bus), wlroots
(`wlr-randr`), and KDE Plasma (`kscreen-doctor`). Set the dimensions explicitly
if detection fails.

## Permissions

Input capture (server) and injection (client, rd-server) need device access.
Add your user to the `input` group, then log out and back in:

```bash
sudo usermod -aG input $USER
```

The packages install a udev rule granting the `input` group access to
`/dev/uinput`. If you installed the raw binary, add it yourself:

```bash
echo 'KERNEL=="uinput", MODE="0660", GROUP="input", OPTIONS+="static_node=uinput"' \
  | sudo tee /etc/udev/rules.d/99-bluecross-uinput.rules
sudo udevadm control --reload-rules && sudo udevadm trigger
```

## Usage

Run in the foreground while testing:

```bash
bluecross server -f      # on the machine with the keyboard/mouse
bluecross client -f      # on each secondary machine
```

Move the mouse to a configured edge to switch control to a client. To return,
push the mouse against the opposite edge on the client and hold for ~300 ms.

### Remote desktop

On the machine to be controlled:

```bash
bluecross rd-server -f
```

On a wlroots compositor this uses the wlr backend directly. On **GNOME**, it
uses the portal backend: the first start shows the system's screen-sharing
consent dialog once — approve it (choosing "remember"/persist). BlueCross saves
the returned token under `~/.local/state/bluecross/`, so every later start,
including the systemd service, runs without a prompt. (The portal backend needs
the `.deb`/`.rpm` build, not the static binary.)

On your desk machine (any Wayland compositor):

```bash
bluecross rd-client
```

A window opens showing the remote screen; keyboard and mouse inside the window
are forwarded. The remote cursor is composited into the stream and the local
cursor is hidden over the window, so you always see exactly where you are
clicking. Closing the window disconnects; one viewer can be connected at a time.

How it streams: the compositor reports damaged screen regions, only those tiles
are sent (zstd-compressed), and the next frame is captured only after the viewer
acknowledged the previous one — so latency stays flat and an idle screen sends
no traffic. Desktop work is smooth on a LAN; full-screen video playback is not
the target use case.

**Headless servers:** the rd-server captures a compositor, not hardware, so a
machine with no display works fine — start a headless compositor and point
BlueCross at it:

```bash
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 sway &
WAYLAND_DISPLAY=wayland-1 bluecross rd-server -f
```

(`cage` or `labwc` work the same way. Configure the virtual output size with
your compositor's usual output settings.)

### As a systemd user service (recommended)

The packages install user units to `/usr/lib/systemd/user/`:

```bash
systemctl --user daemon-reload
systemctl --user enable --now bluecross-server   # or bluecross-client / bluecross-rd
journalctl --user -u bluecross-server -f
```

Units use `Restart=always` with a backoff (3s growing to 5min on repeated
failures, systemd ≥ 254), and **upgrading the `.deb`/`.rpm` automatically
restarts any running BlueCross service** with the new binary. An invalid config
exits with status 78 and is not restarted: fix it, then
`systemctl --user restart` the unit. The client itself keeps retrying a lost or
failed connection (backing off from 1s to 30s) and only creates its virtual
keyboard/mouse once a server has accepted it. The server stays dormant until a client
connects: it only opens the local keyboards/mice (and starts watching the
clipboard) while at least one client is connected. To start at boot
without an interactive login: `sudo loginctl enable-linger $USER`.

### Control utility (daemon mode without systemd)

```bash
bluecross ctl start server      # start as a background daemon (also: rd-server)
bluecross ctl status
bluecross ctl logs server -f
bluecross ctl stop server
```

Backward-compatible symlinks `bluecross-server`, `bluecross-client` and
`bluecrossctl` are also installed.

## Security notes

- Always set a strong random `psk`. It is the only thing authenticating peers and
  keying the encryption.
- Prefer binding the server to a specific LAN interface rather than `0.0.0.0`.
- A client trusts input from whatever server it connects to; only connect to
  servers you control. The PSK prevents impostor servers.
- For untrusted networks, additionally tunnel over WireGuard/SSH.

## Troubleshooting

**Won't start — "no 'psk' configured":** set the same `psk` (≥ 16 chars) in both
the server and client config.

**Client logs "handshake rejected by server ... PSK mismatch?":** the client's
`psk` differs from the server's (the server logs `decrypt error`). Also check
that the client's `server_host`/`server_port` point at the intended server and
not at the local machine.

**"Permission denied":** ensure your user is in the `input` group and you've
logged out/in; for the client, confirm the `/dev/uinput` udev rule is active.

**Clipboard not syncing:** install `wl-clipboard` and keep `clipboard_sharing`
set to `true`. BlueCross is Wayland-only — there is no X11 clipboard fallback.

**Laggy movement:** check network latency between the machines.

**rd-server: "compositor does not support zwlr_screencopy_manager_v1 ... built
without the portal-capture feature":** you are running the static binary on
GNOME (or another non-wlroots compositor). Install the `.deb`/`.rpm` package,
which includes the portal backend, or set `"backend": "portal"` explicitly.

**rd-server on GNOME never captures / dialog reappears every start:** approve
the screen-sharing dialog and pick the persist/"remember" option so a restore
token is issued. If it keeps prompting, delete
`~/.local/state/bluecross/portal-restore-token` and approve once more.

**rd-client window shows nothing:** the first frame only arrives after the
secure handshake; a wrong `psk` makes the viewer report
`handshake rejected by server ... PSK mismatch?` (the rd-server logs
`decrypt error`).
