# OABSB Room -> nearpushd -> iPhone -> Apple Watch

Runbook for the `oabsb-room` sender bridge (`nearpush oabsb-room`), introduced
for the away-from-desk pilot in `openabdev/nearpush#19`.

## Delivery chain

```mermaid
flowchart LR
  R["OABSB Room (tailnet)"] -->|"sbcli poll --mention &lt;owner&gt;"| B["nearpush oabsb-room<br/>(always-on host)"]
  B -->|"nearpush send<br/>loopback + token"| D["nearpushd<br/>127.0.0.1:8787"]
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
- The bridge is a separate sender process (`--sender oabsb-room`), co-located
  with `nearpushd` on an always-on host (for example, `macmini`) so the
  away-from-desk scenario continues working when a laptop sleeps or travels.
- **Privacy rule**: matching messages are parsed with the `body` field ignored.
  Cards carry only a one-line summary (`Room mention in <room> from <sender>`)
  and an optional operator-configured backlink (`--url`). Full Room message
  bodies, Room secrets, and credentials never enter cards, logs, or Web Push
  payloads.
- Room secrets are passed via `--secret-file` (never as raw CLI secret values).
  By default `sbcli` reads `~/.config/openab-sb/<room>.secret` (mode `0600`).

## Configuration

| Flag | Env var | Required | Default | Purpose |
| --- | --- | --- | --- | --- |
| `--base` | `SB_BASE` | yes | — | OABSB switchboard base URL |
| `-r, --room` | `SB_ROOM` | yes | — | Room name (e.g., `oab-coord`, `agy-muse`) |
| `-s, --session` | `SB_SESSION` | no | `nearpush-bridge` | `sbcli` watermark/inbox session name |
| `--mention` | `OABSB_MENTION` | yes | — | Owner mention target(s), repeatable or comma-separated |
| `--from` | `OABSB_FROM` | no | — | Optional sender allowlist |
| `--secret-file` | `SB_SECRET_FILE` | no | `sbcli` default | Path to Room secret file (`~/.config/openab-sb/<room>.secret`) |
| `--ca-cert` | `SB_CA_CERT` | no | — | Extra PEM CA certificate for `sbcli` |
| `--backlink-base` | `OABSB_BACKLINK_BASE` | no | — | `http`/`https` base URL for `--url` (supports `{room}` and `{id}`; else `<base>/rooms/<room>#msg-<id>`) |
| `--state-file` | `OABSB_STATE_FILE` | no | `~/.local/state/nearpush/oabsb-room-<room>.state.json` | Atomic restart-safe dedupe/cursor file (mode `0600`) |
| `--watermark` | `SB_WATERMARK` | no | `sbcli` default | `sbcli` watermark file path |
| `--inbox` | `SB_INBOX` | no | `sbcli` default | `sbcli` inbox JSONL file path |
| `--sbcli-cmd` | `SBCLI_CMD` | no | `sbcli` | Path to `sbcli` binary |
| `--nearpush-cmd` | `NEARPUSH_CMD` | no | `nearpush` | Path to `nearpush` binary |
| `--wait` | `OABSB_WAIT` | no | `25` | `sbcli poll --wait` seconds |
| `--interval` | `OABSB_INTERVAL` | no | `1` | `sbcli poll --interval` seconds |
| `--limit` | `OABSB_LIMIT` | no | `100` | `sbcli poll --limit` |
| `--once` | — | no | `false` | Run one `sbcli poll --once` iteration and exit |
| `--dry-run` | — | no | `false` | Print planned `nearpush send` commands without sending or advancing state |

Global `nearpush` flags (`--addr`, `--token-file`) are forwarded to `nearpush send`.

## Running on an always-on host

Example dry-run check (single iteration):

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

Example long-running invocation co-located with `nearpushd`:

```sh
nearpush oabsb-room \
  --base https://p1sb.<tailnet>.ts.net \
  --room oab-coord \
  --session nearpush-bridge \
  --mention <owner> \
  --secret-file "$HOME/.config/openab-sb/oab-coord.secret" \
  --backlink-base https://<room-ui-host>
```

Each matching message emits:

```sh
nearpush send \
  --state your_turn \
  --sender oabsb-room \
  --app "OABSB Room" \
  --session "room#<msg-id>" \
  --title "Room mention in <room> from <sender>" \
  --url "<backlink>"
```

Dedupe and restart safety:

- `sbcli poll` maintains its own server-side cursor via `--watermark`.
- `nearpush oabsb-room` keeps a bounded set of forwarded Room message ids in
  `--state-file`, written atomically (sibling temp file + `fsync` + `rename`,
  mode `0600`), and advances state only after `nearpush send` exits `0`.

## Away-from-desk pilot checklist (`openabdev/nearpush#19`)

Before starting the live pilot:

1. **Web Push real-device gate (Phase 1)**: confirm the iPhone Home Screen web
   app receives APNs Web Push from `nearpushd` and mirrors it to the paired
   Apple Watch while locked/away.
2. **Sender contract v1 (Phase 2 Issue 2)**: align any final `oabsb-room`
   profile/icon or session naming updates.
3. Confirm `nearpushd` and `nearpush oabsb-room` run on an always-on host
   (e.g., `macmini`), with Room secret stored at
   `~/.config/openab-sb/<room>.secret` (`0600`).

During the pilot (one Room, one mention target):

- [ ] Send a real mention to `<owner>` while away from the desk.
- [ ] Record Room mention timestamp.
- [ ] Record bridge log timestamp (`room#<msg-id>`).
- [ ] Confirm card renders with summary + backlink only (no body, no secret).
- [ ] Confirm iPhone Home Screen web app received Web Push (APNs).
- [ ] Confirm Apple Watch received mirrored notification.
- [ ] Report missed / duplicate / false-wake counts back on `openabdev/nearpush#19`.
