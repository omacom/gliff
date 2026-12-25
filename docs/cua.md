# Computer use (CUA)

gliff can give an AI agent the desktop of a machine you reach over ssh. The
agent is any MCP client (Claude Code, Codex, Cursor, T3 Code, Claude
Desktop). It drives the host through [trycua's](https://github.com/trycua/cua)
`cua-driver`: screenshots, clicks, typing, windows. gliff carries the MCP
session over the same ssh you use for the remote desktop. Nothing new
listens on the network. Computer use is **on by default**, in the
`Background (Standard)` mode, for the ssh keys already authorized on the
host, and the host owner can turn it off at any time.

| Host | Server | Turn it off / on |
| --- | --- | --- |
| Linux (Hyprland) | `gliff-server` | `gliff-server --cua-disable` / `--cua-enable` |
| macOS | `gliff-osx` | the Gliff menu bar app (`--disable-cua` / `--allow-cua`) |
| Windows | `gliff-win` | `gliff-win --disable-cua` / `--allow-cua` |

All three answer the same ssh commands (`--cua-status`, `--cua-install`,
`--cua-mcp`, `--cua-stop`), so `gliff mcp` and the window work the same way
with each of them.

## Security model

### Who can drive the host

What an authorized ssh key already grants differs by host, and so does
what the computer-use setting protects:

- **Linux (`gliff-server` behind `sshd`).** An authorized key is already a
  shell as the host user, which can run anything the driver can, edit
  `cua.json`, or start its own driver. That is also why `--cua-enable` and
  `--cua-disable` work over ssh just as at the host: they are the host
  user's own commands. Turning computer use off here keeps agents from
  driving the desktop through gliff, and is a clear statement of the
  owner's intent, but it is not a boundary against someone who holds a key:
  that person has the user's shell anyway. Only the per-process overrides
  (`--allow-cua`, `--cua-permission-mode` without `--cua-enable`) are
  refused over ssh.
- **macOS and Windows (`gliff-osx`, `gliff-win`).** These run their own
  embedded ssh server, which answers only the gliff commands and has no
  shell. A key there grants the remote desktop and, while the host setting
  is on, computer use, and nothing else. The setting in the tray or on the
  command line is a hard boundary: while it is off, no client can turn it
  back on or reach the driver.

### The safeguards

- **On by default, off at any time.** Each host keeps its setting in
  `cua.json`: `~/.config/gliff/cua.json` on Linux,
  `~/Library/Application Support/gliff-osx/cua.json` on macOS, and
  `%ProgramData%\gliff-win\cua.json` on Windows. A missing file means enabled
  in `standard` mode; setting `enabled: false` (or using `--cua-disable` /
  the tray toggle) refuses every remote CUA request and cuts active agents.
  A damaged file counts as off, and the status says what is wrong with it.
- **Clients cannot override a disabled host.** While it is off on the host,
  `--cua-mcp` and `--cua-install` over ssh are refused, and the status
  check runs no driver at all. On Linux, `--allow-cua` and a
  `--cua-permission-mode` override work only in a local session, so a
  client cannot widen what the owner set. Turning it off always works, even
  over a damaged `cua.json`, and stops everything first.
- **Live enforcement.** Every running MCP session re-reads `cua.json` once
  a second. Turning computer use off, or changing the permission mode, ends
  the session within about a second with exit status 4 and stops its
  daemon, even when another process made the change (a second
  `gliff-server --cua-disable`, `gliff-win --disable-cua`, or an edit of
  the file). A daemon that finishes starting after such a change is
  stopped instead of being used.
- **Permission modes.** The host owner picks one:
  - **Background (Standard)** (`standard`, the default): routine automation
    runs without prompts, and cua-driver still asks before the actions it
    treats as sensitive.
  - **Full Control (Unrestricted)** (`unrestricted`): cua-driver runs with
    approvals bypassed. The owner accepts the risk that a prompt injection,
    such as text on a web page the agent reads, can make the agent do
    anything the user can. The status always says when this mode is on.

  A daemon keeps its mode until it stops, so changing the mode cuts every
  session and stops the daemon; the next session starts one in the new
  mode.
- **Private daemon, never adopted.** Each gliff server process runs its own
  `cua-driver serve` on an endpoint of its own, and never connects its
  sessions to a daemon it did not start:
  - Linux: `$XDG_RUNTIME_DIR/gliff-cua/p-<pid>.sock` (without
    `XDG_RUNTIME_DIR`, `~/.cache/gliff/cua/p-<pid>.sock`; never a shared
    name in `/tmp`). sshd starts a `gliff-server` per session, so each MCP
    session has its own daemon, and one session ending never cuts another.
  - macOS: `~/Library/Application Support/gliff/run/cua/p-<pid>.sock`,
    shared by the sessions of the running gliff-osx. It is not under
    `~/Library/Caches`, which cache cleaners may empty while the daemon
    runs.
  - Windows: the pipe `\\.\pipe\gliff-cua-<pid>-<random>`, shared by the
    sessions of the running gliff-win. The random part keeps another user
    from creating the name first. Its name is recorded in
    `%ProgramData%\gliff-win\.cua-endpoint` while the daemon runs, so
    another gliff-win process (`gliff-win --disable-cua`, `--install-cua`)
    can stop it. Nothing listens on, or is trusted at, the fixed name
    `\\.\pipe\gliff-cua`.

  The socket directories are private to the user (mode `0700`, owner
  checked). The daemon is told to exit when gliff does
  (`CUA_DRIVER_PARENT_LIVENESS_STDIN`), and stops as soon as its last
  session ends, so no idle daemon keeps the screen and input permissions.
  A daemon is first asked to shut down, so its helpers (the cursor overlay,
  `cua-driver-uia.exe`) clean up, and killed if it has not exited within
  half a second.
  Driver telemetry is off (`CUA_TELEMETRY=0`, `DO_NOT_TRACK=1`).
- **Kill switch.** Stop cuts every session and stops the daemon. On Linux it
  asks every session's daemon to shut down; on Windows it also stops the
  daemon recorded in `.cua-endpoint`, so a separate gliff-win process
  reaches the service's daemon. You can stop from the host
  (`gliff-server --cua-stop`), from your machine (`gliff mcp --stop host`),
  from the window, or by turning computer use off.
- **Verified, pinned driver.** `--cua-install` downloads the driver from the
  official trycua/cua GitHub releases. It installs the release gliff was
  tested with (0.73.7) unless you ask for another with
  `--cua-version VER`, or for the newest stable release with
  `--cua-version latest` (drafts and nightly or other pre-release tags are
  skipped).
  - **0.73.7** must match the SHA-256 of its archive compiled into gliff,
    for every platform. The checksum files published with the release are
    not consulted, so a changed release asset cannot replace it.
  - **Any other release** must match the SHA-256 published with that
    release, and the install logs a warning that only that checksum vouches
    for it. A missing or bad checksum fails the install.

  It goes to `~/.local/share/gliff/bin/cua-driver` on Linux. Next to the
  driver, `cua-driver.sha256` records the SHA-256 of the driver and of
  every helper the install wrote. The daemon is stopped first, and installs
  never overlap. Without an install, a `cua-driver` already on `PATH` is
  used, except by the gliff-win service. Running as SYSTEM, it only runs a
  driver from its own install directory or next to its executable, and
  ignores `PATH` and any `driver_bin` elsewhere. Before each start of a
  driver from its install directory (including `--version` for the status),
  it checks the driver and its helpers against `cua-driver.sha256`, and
  refuses to run one that is missing from it or does not match. Over ssh it
  only installs the pinned 0.73.7.

## Quickstart

### 1. Turn it on at the host

On Linux, at the host itself, or in an interactive ssh session to it:

```
gliff-server --cua-enable                                      # standard mode
gliff-server --cua-enable --cua-permission-mode unrestricted   # no approvals
gliff-server --cua-install                                     # verified cua-driver
gliff-server --cua-status                                      # one line of JSON
gliff-server --cua-disable                                     # off, and stop everything
```

On macOS, turn on computer use in the Gliff menu bar app. macOS then asks
you to allow Accessibility and Screen Recording for gliff. On Windows,
start `gliff-win --allow-cua`.

`gliff-server` finds the Hyprland session itself (`XDG_RUNTIME_DIR`,
`WAYLAND_DISPLAY`, `HYPRLAND_INSTANCE_SIGNATURE`,
`DBUS_SESSION_BUS_ADDRESS`), so a driver started over ssh works on the
desktop you see. `--instance` picks a session when several run; if the
named instance does not exist, the command fails instead of using another
session.

### 2. Check it from your machine

```
gliff mcp --status user@host       # a summary; add --json for the raw answer
gliff mcp --install user@host      # install the driver on the host
gliff mcp --stop user@host         # kill switch
```

The host can be an ssh config alias, or `host:port`. Without a port, if
the host refuses port 22 and accepts 2222, gliff connects on 2222 (the port
gliff-osx and gliff-win can serve ssh on). A port set in `~/.ssh/config`,
or a proxy, is always used as is. A host reached through that fallback
must already be in `known_hosts` as `[host]:2222`: gliff does not trust a
new key on a port you did not choose, so connect once with
`ssh -p 2222 user@host` to check and accept it.

### 3. Add it to your MCP client

`gliff mcp --config user@host` prints these, ready to paste:

```
claude mcp add gliff-user-host -- gliff mcp user@host
codex mcp add gliff-user-host -- gliff mcp user@host
```

For Claude Desktop, Cursor, T3 Code, and other clients with an
`mcpServers` file:

```json
{
  "mcpServers": {
    "gliff-user-host": { "command": "gliff", "args": ["mcp", "user@host"] }
  }
}
```

`gliff mcp user@host` is a plain stdio MCP server. It runs
`gliff-server --cua-mcp` on the host over ssh, and its stdout carries only
JSON-RPC. It exits with the remote status: 0 when the session ends, 2 if
computer use is off, 3 if the driver is not installed, and 4 if the host
pulled the kill switch. The client must find `gliff` on its `PATH`.
Otherwise, put the full path in `command`.

### From the window

When the tab you are looking at is an ssh machine, the computer button in
the title bar opens **CUA Agent Control**. Each time it opens, it asks the
host for its state: whether computer use is on, the OS, the driver version,
the permission mode, running agents, and the host's notes (such as the
Full Control warning). If computer use is off, it says how to turn it on
for that host's OS. Its buttons install the driver, copy the `mcpServers`
entry, stop every agent, and refresh. Its ssh never prompts (`BatchMode`):
use a key or an ssh agent. A query that takes longer than 15 seconds (3
minutes for an install) is cancelled.

## Reference

`gliff mcp [--status | --install [--cua-version VER] | --stop | --config]
[--json] [--server-bin BIN] HOST`

`--server-bin` is shell text, as for the remote desktop, so it can carry
`env KEY=VALUE` assignments and the gliff session flags (`--low-bandwidth`,
`--full-chroma`, `--headless`, and `--video`, `--output`,
`--capture`, `--instance`, `--bitrate`, `--render-node` with a value) before
the `--cua-*` flag. gliff-osx and gliff-win accept those and refuse any other
flag or shell syntax. Quote a path with spaces, such as a Windows one, so
the host reads it as one word:

```
gliff mcp --server-bin '"C:\Program Files\gliff-win\gliff-win.exe"' user@pc
```

`gliff-server` flags:

| Flag | Does |
| --- | --- |
| `--cua-status` | Print the status as one line of JSON |
| `--cua-install [--cua-version VER]` | Install the verified driver (VER: a version or `latest`). Over ssh, refused while computer use is off |
| `--cua-mcp` | Bridge MCP on stdin and stdout; errors go to stderr |
| `--cua-stop` | Kill switch |
| `--cua-enable` / `--cua-disable` | Turn computer use on (the default) or off. Disabling also stops everything |
| `--cua-permission-mode MODE` | Saved with `--cua-enable`. Otherwise, a local override |
| `--allow-cua` | Turn it on for this process only (local sessions only) |

Exit codes: 0 ok, 1 error, 2 disabled, 3 not installed, and 4 stopped by
the host. A failed JSON command prints `{"ok":false,"code":…,"error":…}`.
