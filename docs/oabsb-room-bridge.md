# OABSB Room -> nearpushd -> iPhone -> Apple Watch

Runbook for the `oabsb-room` sender bridge (`nearpush oabsb-room`), introduced
for the away-from-desk pilot in `openabdev/nearpush#19`.

## Delivery chain

```mermaid
flowchart LR
  R["OABSB Room (tailnet)"] -->|"GET /chat/&lt;room&gt;/fetch<br/>(epoch, cursor)"| B["nearpush oabsb-room<br/>(always-on host)"]
  B -->|"in-process send()<br/>loopback + token"| D["nearpushd<br/>127.0.0.1:8787"]
  D -->|"Web Push (APNs)<br/>state-only payload"| I["iPhone Home Screen web app"]
  I -->|"notification mirroring"| W["Apple Watch"]
```

Accurate terminology for the last hop:

`nearpushd --Web Push (APNs)--> iPhone Home Screen web app --notification mirroring--> Apple Watch`

- **iOS requires the web app to be added to the Home Screen** for Web Push.
- Apple delivers the Web Push message to the **iPhone Home Screen web app**
  via APNs (`web.push.apple.com`), even when the app is closed.
- The **Apple Watch** does not receive Web Push directly; it mirrors the
  notification from the paired iPhone.

## Trust model and privacy

- `nearpushd` never connects to the OABSB Room and never holds Room credentials.
- `/push` stays loopback + bearer token only; tailnet viewers remain read/dismiss only.
- The bridge is a separate sender process (`sender = "oabsb-room"`), co-located
  with `nearpushd` on an always-on host (for example, `macmini`) so the
  away-from-desk scenario continues working when a laptop sleeps or travels.
- **No `sbcli` subprocess / no local `inbox.jsonl`**: the bridge calls the
  read-only `GET /chat/<room>/fetch` HTTP API directly and sends cards
  in-process through `nearpush`'s `send()` helper. No message bodies are ever
  written to local disk.
- **Privacy rule**: matching messages are deserialized with the `body` field
  omitted. Cards carry only a one-line summary
  (`Room mention in <room> from <sender>`) and an optional operator-configured
  backlink (`--url`). Full Room message bodies, Room secrets, and credentials
  never enter cards, logs, disk, or Web Push payloads. HTTP error paths log
  status codes only (never raw server response bodies).
- Room secrets are passed via `--secret-file` (never as raw CLI secret values).
  By default the bridge reads `~/.config/openab-sb/<room>.secret` (mode `0600`).
  Use `https://` for non-loopback `--base` URLs; the bridge warns loudly on
  cleartext `http://` for non-loopback hosts.

## Configuration

| Flag | Env var | Required | Default | Purpose |
| --- | --- | --- | --- | --- |
| `--base` | `SB_BASE` | yes | — | OABSB switchboard base URL (`http://` or `https://`, non-empty host) |
| `-r, --room` | `SB_ROOM` | yes | — | Room name (`[A-Za-z0-9._-]`) |
| `--mention` | `OABSB_MENTION` | yes | — | Owner mention target(s), repeatable or comma-separated |
| `--from` | `OABSB_FROM` | no | — | Optional sender allowlist |
| `--secret-file` | `SB_SECRET_FILE` | no | `~/.config/openab-sb/<room>.secret` | Path to Room secret file |
| `--ca-cert` | `SB_CA_CERT` | no | — | Extra PEM CA certificate |
| `--backlink-base` | `OABSB_BACKLINK_BASE` | no | — | `http`/`https` base URL for `--url` (supports `{room}` and `{id}`; else `<base>/rooms/<encoded-room>#msg-<id>`) |
| `--state-file` | `OABSB_STATE_FILE` | no | `~/.local/state/nearpush/oabsb-room-<room>.state.json` | Epoch-aware authoritative cursor file (mode `0600`) |
| `--start-at` | `OABSB_START_AT` | no | `latest` | Initial position when no state file exists yet (`latest` skips backlog; `beginning` replays) |
| `--wait` | `OABSB_WAIT` | no | `25` | Long-poll wait timeout in seconds (`1..=30`) |
| `--interval` | `OABSB_INTERVAL` | no | `1` | Sleep seconds between poll requests (`>= 1`) |
| `--limit` | `OABSB_LIMIT` | no | `100` | Maximum messages per fetch request (`1..=500`) |
| `--once` | — | no | `false` | Run one fetch iteration and exit |
| `--dry-run` | — | no | `false` | Print planned cards without sending or advancing the cursor |

Global `nearpush` flags (`--addr`, `--token-file`) are used by the in-process
`send()` call.

## Cursor, epoch, delivery guarantee, and crash durability

- **Single-instance rule**: run only **one** `nearpush oabsb-room` process per
  `--state-file`. Running two instances against the same state file will race
  `rename()` and cause duplicate cards.
- **At-least-once delivery**: if `send()` succeeds and `save_atomic()` fails
  (or the process crashes between them), the message is resent on restart by
  design rather than silently lost.
- **First-run behavior**: when no state file exists yet, `--start-at latest`
  (the default) snapshots `(epoch, latest)` instantly via `GET /room/<room>`
  (no long-poll wait, no backlog download) so live mentions arriving right
  after startup are not swallowed. Pass `--start-at beginning` only when you
  intentionally want to replay the room's backlog. In `--dry-run`, the
  snapshot is kept in memory only so subsequent rounds print would-be cards.
- The bridge owns the single authoritative delivery cursor `(epoch, cursor)` in
  `--state-file`. Because `GET /chat/<room>/fetch` is read-only and stateless,
  failed sends, malformed responses, backlink errors, and `--dry-run` runs
  never consume mentions or advance the cursor.
- When the server signals `reset: true` or the room `epoch` changes, the bridge
  resets the cursor to `0` so new messages starting from id `1` are delivered.
  If a previously observed `epoch` disappears from a server response, the
  bridge fails closed without advancing the cursor.
- Card session ids are formatted as `room/<room>/e<epoch>#<msg-id>` so pending
  cards never collide across rooms or across epoch resets.
- In-memory state is never mutated until `save_atomic()` succeeds.
- `save_atomic()` writes a sibling temp file with mode `0600` (Unix), calls
  `sync_all()` on the temp file, atomically `rename()`s it into place, and
  calls `sync_all()` on the parent directory (Unix).
- `BridgeState::load()` enforces a 64 KiB max file size and checks the state
  schema version before accepting persisted state.
- HTTP responses are read with a bounded 2 MiB cap (64 KiB for `GET /room/<room>`);
  if a `/fetch` page exceeds 2 MiB, the bridge adaptively halves `limit` (down
  to `1`) and retries to guarantee forward progress. Once reduced, the learned
  limit stays sticky in-process for subsequent polls (not persisted in state).
  Transient errors use bounded exponential backoff (up to 60s); final `3xx`
  redirects (after reqwest redirect following) and permanent `4xx` errors
  (except `408` and `429`) exit non-zero immediately.

## Running on an always-on host

Dry-run check (single iteration, does not send or advance cursor):

```sh
nearpush oabsb-room \
  --base https://p1sb.<tailnet>.ts.net \
  --room oab-coord \
  --mention <owner> \
  --secret-file "$HOME/.config/openab-sb/oab-coord.secret" \
  --backlink-base https://<room-ui-host> \
  --once \
  --dry-run
```

> **Note:** On a fresh state (no state file yet) with the default
> `--start-at latest`, `--once --dry-run` performs **only** the `GET /room/<room>`
> metadata snapshot and exits. That validates auth and connectivity, **not**
> `/fetch` or card rendering. To exercise `/fetch` and dry-run card rendering,
> pass `--start-at beginning`, or omit `--once` and let the bridge run two loop
> iterations (iteration 1 snapshots in memory; iteration 2 calls `/fetch`).

Long-running invocation co-located with `nearpushd`:

```sh
nearpush oabsb-room \
  --base https://p1sb.<tailnet>.ts.net \
  --room oab-coord \
  --mention <owner> \
  --secret-file "$HOME/.config/openab-sb/oab-coord.secret" \
  --backlink-base https://<room-ui-host>
```

Each matching message emits a `your_turn` card with:

- `sender`: `oabsb-room`
- `app`: `OABSB Room`
- `session`: `room/<room>/e<epoch>#<msg-id>`
- `title`: `Room mention in <room> from <sender>`
- `url`: optional percent-encoded backlink (no `body`)

### Supervisor snippets

**systemd (Linux, user unit `~/.config/systemd/user/nearpush-oabsb-room.service`):**

```ini
[Unit]
Description=nearpush oabsb-room mention bridge
After=network-online.target nearpushd.service
Wants=network-online.target

[Service]
Type=simple
ExecStart=%h/.local/bin/nearpush oabsb-room --base https://p1sb.<tailnet>.ts.net --room oab-coord --mention <owner> --secret-file %h/.config/openab-sb/oab-coord.secret
Restart=always
RestartSec=5

[Install]
WantedBy=default.target
```

**launchd (macOS, `~/Library/LaunchAgents/dev.openab.nearpush-oabsb-room.plist`):**

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.openab.nearpush-oabsb-room</string>
  <key>ProgramArguments</key>
  <array>
    <string>/usr/local/bin/nearpush</string>
    <string>oabsb-room</string>
    <string>--base</string><string>https://p1sb.&lt;tailnet&gt;.ts.net</string>
    <string>--room</string><string>oab-coord</string>
    <string>--mention</string><string>&lt;owner&gt;</string>
    <string>--secret-file</string><string>/Users/&lt;user&gt;/.config/openab-sb/oab-coord.secret</string>
  </array>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>5</integer>
</dict>
</plist>
```

## Away-from-desk pilot checklist (`openabdev/nearpush#19`)

Before starting the live pilot:

1. **Web Push real-device gate (Phase 1)**: confirm the iPhone Home Screen web
   app receives APNs Web Push from `nearpushd` and mirrors it to the paired
   Apple Watch while locked/away.
2. **Sender contract v1 (Phase 2 Issue 2)**: align any final `oabsb-room`
   profile/icon or session naming updates.
3. Confirm `nearpushd` and a single `nearpush oabsb-room` instance run on an
   always-on host (e.g., `macmini`), with Room secret stored at
   `~/.config/openab-sb/<room>.secret` (`0600`).
4. Confirm first-run uses default `--start-at latest` so existing room history
   is not flooded on startup (only new mentions after initialization emit cards).

During the pilot (one Room, one mention target):

- [ ] Send a real mention to `<owner>` while away from the desk.
- [ ] Record Room mention timestamp.
- [ ] Record bridge log timestamp (`room/<room>/e<epoch>#<msg-id>`).
- [ ] Confirm card renders with summary + backlink only (no body, no secret).
- [ ] Confirm iPhone Home Screen web app received Web Push (APNs).
- [ ] Confirm Apple Watch received mirrored notification.
- [ ] Report missed / duplicate / false-wake counts back on `openabdev/nearpush#19`.
