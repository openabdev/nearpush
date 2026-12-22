//! `nearpush oabsb-room`: sender bridge from an OABSB Room to `nearpushd`.
//!
//! Fetches mention-filtered messages directly from the OABSB Room HTTP API
//! (`GET /chat/<room>/fetch`) with an explicit bridge-owned `(epoch, cursor)`.
//! On a fresh state with `--start-at latest` (default), snapshots `(epoch, latest)`
//! via `GET /room/<room>` (no long-poll wait, no backlog download) before polling.
//! Message `body` fields are omitted at deserialization time and never written
//! to disk, logged, or included in cards or Web Push payloads.
//!
//! Delivery uses `nearpush`'s in-process `send()` path (no child processes)
//! and is **at-least-once**: the persisted `(epoch, cursor)` advances only
//! after a send succeeds and the updated state file is durably saved (temp
//! file + `fsync` + `rename` + parent directory `fsync` on Unix, mode `0600`).
//!
//! Trust model: `nearpushd` never connects to the Room and never holds Room
//! credentials. Room secrets live in `--secret-file` (defaulting to
//! `~/.config/openab-sb/<room>.secret`).

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use clap::{Args, ValueEnum};
use reqwest::{Certificate, Client, StatusCode};
use serde::{Deserialize, Serialize};

use crate::{AgentState, Payload};

pub const SENDER_NAME: &str = "oabsb-room";
pub const APP_NAME: &str = "OABSB Room";
const MAX_LABEL_CHARS: usize = 48;
const MAX_WAIT_SECS: u64 = 30;
const MAX_LIMIT: usize = 500;
const MAX_BACKOFF_SECS: u64 = 60;
const MAX_STATE_BYTES: u64 = 64 * 1024;
/// Bounded HTTP response size. If a `/fetch` page exceeds this cap, the bridge
/// adaptively halves the effective `limit` (down to 1) and retries.
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_META_BYTES: usize = 64 * 1024;
const STATE_VERSION: u32 = 1;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Initial cursor behavior when no state file exists yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum StartAt {
    /// Snapshot `(epoch, latest)` via `GET /room/<room>` without sending historical backlog.
    #[default]
    Latest,
    /// Start from cursor `0` and replay historical mentions.
    Beginning,
}

#[derive(Args, Debug, Clone)]
pub struct OabsbRoomArgs {
    /// Switchboard base URL (http:// or https://; required via --base or SB_BASE).
    #[arg(long, env = "SB_BASE")]
    pub base: String,

    /// OABSB chat room name ([A-Za-z0-9._-]).
    #[arg(short = 'r', long, env = "SB_ROOM")]
    pub room: String,

    /// Mention target(s) passed as `mention=` query filters (repeatable or comma-separated).
    #[arg(long, env = "OABSB_MENTION", value_delimiter = ',', required = true)]
    pub mention: Vec<String>,

    /// Optional sender allowlist passed as `from=` query filters (repeatable or comma-separated).
    #[arg(long, env = "OABSB_FROM", value_delimiter = ',')]
    pub from: Vec<String>,

    /// Path to room secret file [default: ~/.config/openab-sb/<room>.secret].
    /// Secrets are never accepted as CLI values to avoid exposing them in process args.
    #[arg(long, env = "SB_SECRET_FILE")]
    pub secret_file: Option<PathBuf>,

    /// Extra PEM CA certificate file to trust in addition to OS/webpki roots.
    #[arg(long, env = "SB_CA_CERT")]
    pub ca_cert: Option<PathBuf>,

    /// Optional http/https backlink base URL used to build `--url` on cards.
    /// Supports `{room}` and `{id}` placeholders; otherwise appends `/rooms/<room>#msg-<id>`.
    #[arg(long, env = "OABSB_BACKLINK_BASE")]
    pub backlink_base: Option<String>,

    /// Persisted cursor/epoch state file path
    /// [default: ~/.local/state/nearpush/oabsb-room-<room>.state.json].
    #[arg(long, env = "OABSB_STATE_FILE")]
    pub state_file: Option<PathBuf>,

    /// Where to start when no state file exists yet (`latest` skips backlog; `beginning` replays).
    #[arg(long, env = "OABSB_START_AT", value_enum, default_value_t = StartAt::Latest)]
    pub start_at: StartAt,

    /// Long-poll wait timeout in seconds (1..=30).
    #[arg(long, env = "OABSB_WAIT", default_value_t = 25)]
    pub wait: u64,

    /// Sleep seconds between poll requests (must be >= 1).
    #[arg(long, env = "OABSB_INTERVAL", default_value_t = 1)]
    pub interval: u64,

    /// Maximum number of messages per poll request (1..=500).
    #[arg(long, env = "OABSB_LIMIT", default_value_t = 100)]
    pub limit: usize,

    /// Run a single fetch iteration and exit.
    #[arg(long)]
    pub once: bool,

    /// Log planned cards without sending or advancing the persisted cursor.
    #[arg(long)]
    pub dry_run: bool,
}

/// Subset of the `openab-sb` `Message` JSON payload.
///
/// The `body` field is intentionally omitted so message contents are dropped
/// during deserialization and can never leak into cards, logs, disk, or Web Push.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RoomMessage {
    pub id: u64,
    pub from: String,
    #[serde(default)]
    pub ts: String,
}

/// Metadata returned by `GET /room/<room>` (instant, no message bodies).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RoomMeta {
    pub latest: u64,
    pub epoch: u64,
}

/// Subset of the `openab-sb` `/chat/<room>/fetch` JSON response.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct FetchPage {
    pub messages: Vec<RoomMessage>,
    #[serde(default)]
    pub latest: Option<u64>,
    #[serde(default)]
    pub epoch: Option<u64>,
    #[serde(default)]
    pub reset: bool,
    #[serde(default)]
    pub cursor: Option<u64>,
}

/// Restart-safe, epoch-aware authoritative delivery cursor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BridgeState {
    pub version: u32,
    /// Room epoch associated with `cursor` (None before the first observed epoch).
    #[serde(default)]
    pub epoch: Option<u64>,
    /// Highest Room message id confirmed delivered (or scanned with no matching mentions).
    pub cursor: u64,
}

impl Default for BridgeState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            epoch: None,
            cursor: 0,
        }
    }
}

impl BridgeState {
    #[cfg(test)]
    pub fn load(path: &Path) -> Result<Self, String> {
        let (state, _existed) = Self::load_with_status(path)?;
        Ok(state)
    }

    /// Loads state from disk and reports whether a state file already existed.
    pub fn load_with_status(path: &Path) -> Result<(Self, bool), String> {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Self::default(), false));
            }
            Err(e) => return Err(format!("cannot read state file {}: {e}", path.display())),
        };
        let meta = file
            .metadata()
            .map_err(|e| format!("cannot stat state file {}: {e}", path.display()))?;
        if meta.len() > MAX_STATE_BYTES {
            return Err(format!(
                "state file {} exceeds max size of {MAX_STATE_BYTES} bytes",
                path.display()
            ));
        }
        let mut raw = String::new();
        file.take(MAX_STATE_BYTES + 1)
            .read_to_string(&mut raw)
            .map_err(|e| format!("cannot read state file {}: {e}", path.display()))?;
        if raw.len() as u64 > MAX_STATE_BYTES {
            return Err(format!(
                "state file {} exceeds max size of {MAX_STATE_BYTES} bytes",
                path.display()
            ));
        }
        let state: Self = serde_json::from_str(&raw)
            .map_err(|e| format!("invalid state file {}: {e}", path.display()))?;
        if state.version != STATE_VERSION {
            return Err(format!(
                "unsupported state file version {} in {}",
                state.version,
                path.display()
            ));
        }
        Ok((state, true))
    }

    /// Persist state atomically via sibling temp file + fsync + rename + parent dir fsync (Unix).
    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create state dir {}: {e}", parent.display()))?;

        let json = serde_json::to_vec_pretty(self)
            .map_err(|e| format!("cannot serialize bridge state: {e}"))?;

        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("oabsb-room.state.json");
        let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{n}", std::process::id()));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        let write_result = (|| -> Result<(), std::io::Error> {
            let mut file = opts.open(&tmp_path)?;
            file.write_all(&json)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(e) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "cannot write temp state file {}: {e}",
                tmp_path.display()
            ));
        }

        if let Err(e) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "cannot replace state file {} with {}: {e}",
                path.display(),
                tmp_path.display()
            ));
        }

        #[cfg(unix)]
        {
            let dir = File::open(parent).map_err(|e| {
                format!("cannot open state dir {} for fsync: {e}", parent.display())
            })?;
            dir.sync_all()
                .map_err(|e| format!("cannot fsync state dir {}: {e}", parent.display()))?;
        }
        Ok(())
    }
}

pub fn default_state_file(room: &str) -> Result<PathBuf, String> {
    let base = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            let home = std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .ok_or("HOME is not set; pass --state-file")?;
            PathBuf::from(home).join(".local/state")
        }
    };
    let mut safe_room = String::with_capacity(room.len());
    for b in room.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => {
                safe_room.push(b as char);
            }
            _ => safe_room.push_str(&format!("%{b:02X}")),
        }
    }
    Ok(base
        .join("nearpush")
        .join(format!("oabsb-room-{safe_room}.state.json")))
}

fn default_secret_file(room: &str) -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or("HOME is not set; pass --secret-file")?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("openab-sb")
        .join(format!("{room}.secret")))
}

fn load_secret(path: &Path) -> Result<String, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("cannot read room secret file {}: {e}", path.display()))?;
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
        return Err(format!("room secret file {} is empty", path.display()));
    }
    Ok(trimmed)
}

fn validate_identifier(kind: &str, value: &str) -> Result<(), String> {
    if value.is_empty()
        || value.starts_with('.')
        || value.contains("..")
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(format!(
            "invalid {kind} {value:?}: must be non-empty, not start with '.', not contain '..', and use only [A-Za-z0-9._-]"
        ));
    }
    Ok(())
}

fn url_host(url: &str) -> Option<&str> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let host_port = rest.split(['/', '?', '#']).next()?.trim();
    if host_port.is_empty() {
        return None;
    }
    Some(host_port)
}

fn is_loopback_http(url: &str) -> bool {
    let trimmed = url.trim();
    let Some(rest) = trimmed.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

fn validate_http_url(label: &str, url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://") && !trimmed.starts_with("http://") {
        return Err(format!("{label} must start with http:// or https://"));
    }
    if url_host(trimmed).is_none() {
        return Err(format!("{label} must include a non-empty host"));
    }
    Ok(())
}

fn is_terminal_status(status: StatusCode) -> bool {
    status.is_redirection()
        || (status.is_client_error()
            && !matches!(
                status,
                StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
            ))
}

/// RFC 3986 percent-encoding for unreserved characters (`A-Za-z0-9-_.~`).
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn sanitize_label(input: &str, fallback: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return fallback.to_string();
    }
    let mut out = String::new();
    for (i, ch) in cleaned.chars().enumerate() {
        if i >= MAX_LABEL_CHARS {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Unique card session id scoped by room, epoch, and message id (`room/<room>/e<epoch>#<id>`).
pub fn session_id(room: &str, epoch: u64, msg_id: u64) -> String {
    format!("room/{room}/e{epoch}#{msg_id}")
}

/// Formats the privacy-safe one-line summary for a matching Room mention.
/// Never includes message body content.
pub fn format_summary(room: &str, msg: &RoomMessage) -> String {
    let room = sanitize_label(room, "room");
    let from = sanitize_label(&msg.from, "someone");
    format!("Room mention in {room} from {from}")
}

/// Builds an optional operator-configured backlink URL.
/// Rejects non-http(s) URLs and percent-encodes the `room` segment.
pub fn build_backlink(backlink_base: &str, room: &str, msg_id: u64) -> Result<String, String> {
    let base = backlink_base.trim();
    validate_http_url("--backlink-base", base)?;
    let encoded_room = percent_encode(room);
    if base.contains("{room}") || base.contains("{id}") {
        Ok(base
            .replace("{room}", &encoded_room)
            .replace("{id}", &msg_id.to_string()))
    } else {
        Ok(format!(
            "{}/rooms/{encoded_room}#msg-{msg_id}",
            base.trim_end_matches('/')
        ))
    }
}

/// Builds a privacy-safe `your_turn` card payload (no body).
pub fn build_payload(
    cfg: &OabsbRoomArgs,
    epoch: u64,
    msg: &RoomMessage,
) -> Result<Payload, String> {
    let url = match cfg.backlink_base.as_deref().map(str::trim) {
        Some(base) if !base.is_empty() => Some(build_backlink(base, &cfg.room, msg.id)?),
        _ => None,
    };
    Ok(Payload {
        title: format_summary(&cfg.room, msg),
        body: None,
        state: Some(AgentState::YourTurn),
        sender: Some(SENDER_NAME.to_string()),
        app: Some(APP_NAME.to_string()),
        session: Some(session_id(&cfg.room, epoch, msg.id)),
        url,
        ..Default::default()
    })
}

pub fn build_meta_url(cfg: &OabsbRoomArgs) -> String {
    format!(
        "{}/room/{}",
        cfg.base.trim_end_matches('/'),
        percent_encode(&cfg.room),
    )
}

pub fn build_fetch_url(
    cfg: &OabsbRoomArgs,
    after: u64,
    epoch: Option<u64>,
    limit: usize,
) -> String {
    let mut url = format!(
        "{}/chat/{}/fetch?after={after}&limit={limit}&wait={}",
        cfg.base.trim_end_matches('/'),
        percent_encode(&cfg.room),
        cfg.wait,
    );
    if let Some(ep) = epoch {
        url.push_str(&format!("&epoch={ep}"));
    }
    for value in &cfg.from {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            url.push_str("&from=");
            url.push_str(&percent_encode(trimmed));
        }
    }
    for value in &cfg.mention {
        let trimmed = value.trim();
        let normalized = trimmed.strip_prefix('@').unwrap_or(trimmed).trim();
        if !normalized.is_empty() {
            url.push_str("&mention=");
            url.push_str(&percent_encode(normalized));
        }
    }
    url
}

pub fn parse_fetch_page(raw: &str) -> Result<FetchPage, String> {
    serde_json::from_str(raw).map_err(|e| format!("invalid /fetch JSON response: {e}"))
}

pub fn parse_room_meta(raw: &str) -> Result<RoomMeta, String> {
    serde_json::from_str(raw).map_err(|e| format!("invalid /room JSON response: {e}"))
}

pub fn validate_args(cfg: &OabsbRoomArgs) -> Result<(), String> {
    validate_http_url("--base", &cfg.base)?;
    validate_identifier("room", cfg.room.trim())?;
    let has_mention = cfg
        .mention
        .iter()
        .map(|m| m.trim().strip_prefix('@').unwrap_or(m.trim()).trim())
        .any(|m| !m.is_empty());
    if !has_mention {
        return Err("at least one non-empty --mention target is required".into());
    }
    if cfg.wait == 0 || cfg.wait > MAX_WAIT_SECS {
        return Err(format!(
            "--wait must be between 1 and {MAX_WAIT_SECS} seconds"
        ));
    }
    if cfg.interval == 0 {
        return Err("--interval must be >= 1 second".into());
    }
    if cfg.limit == 0 || cfg.limit > MAX_LIMIT {
        return Err(format!("--limit must be between 1 and {MAX_LIMIT}"));
    }
    if let Some(base) = cfg.backlink_base.as_deref() {
        if !base.trim().is_empty() {
            let _ = build_backlink(base, cfg.room.trim(), 0)?;
        }
    }
    Ok(())
}

/// Categorized error returned by fetch/run_once so the loop can stop on terminal failures
/// or adaptively halve `limit` on oversized `/fetch` responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeError {
    Terminal(String),
    Transient(String),
    ResponseTooLarge(String),
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Terminal(msg) | Self::Transient(msg) | Self::ResponseTooLarge(msg) => {
                f.write_str(msg)
            }
        }
    }
}

/// Source of Room metadata and mention-filtered pages (HTTP in production, fake in tests).
pub trait RoomSource {
    async fn fetch_meta(&mut self) -> Result<RoomMeta, BridgeError>;
    async fn fetch(
        &mut self,
        after: u64,
        epoch: Option<u64>,
        limit: usize,
    ) -> Result<FetchPage, BridgeError>;
}

/// Destination for sanitized `your_turn` cards (in-process `crate::send` in production).
pub trait CardSender {
    async fn send(&mut self, payload: &Payload) -> Result<u64, String>;
}

async fn read_bounded_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> Result<String, BridgeError> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| BridgeError::Transient(format!("failed reading {label} response body: {e}")))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(BridgeError::ResponseTooLarge(format!(
                "{label} response body exceeds max size of {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf).map_err(|e| {
        BridgeError::Transient(format!("{label} response body is not valid UTF-8: {e}"))
    })
}

struct HttpRoomSource {
    client: Client,
    cfg: OabsbRoomArgs,
    secret: String,
}

impl RoomSource for HttpRoomSource {
    async fn fetch_meta(&mut self) -> Result<RoomMeta, BridgeError> {
        let url = build_meta_url(&self.cfg);
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&self.secret)
            .send()
            .await
            .map_err(|e| {
                BridgeError::Transient(format!("GET /room/{} failed: {e}", self.cfg.room))
            })?;
        let status = resp.status();
        if status == StatusCode::GONE {
            return Err(BridgeError::Terminal(format!(
                "room {} was deleted ({status})",
                self.cfg.room
            )));
        }
        if is_terminal_status(status) {
            return Err(BridgeError::Terminal(format!("/room returned {status}")));
        }
        if !status.is_success() {
            return Err(BridgeError::Transient(format!("/room returned {status}")));
        }
        let text = read_bounded_body(resp, MAX_META_BYTES, "/room").await?;
        parse_room_meta(&text).map_err(BridgeError::Transient)
    }

    async fn fetch(
        &mut self,
        after: u64,
        epoch: Option<u64>,
        limit: usize,
    ) -> Result<FetchPage, BridgeError> {
        let url = build_fetch_url(&self.cfg, after, epoch, limit);
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&self.secret)
            .send()
            .await
            .map_err(|e| {
                BridgeError::Transient(format!("GET /chat/{}/fetch failed: {e}", self.cfg.room))
            })?;
        let status = resp.status();
        if status == StatusCode::GONE {
            return Err(BridgeError::Terminal(format!(
                "room {} was deleted ({status})",
                self.cfg.room
            )));
        }
        if is_terminal_status(status) {
            // Never log raw server error bodies to prevent leaking tokens or message content.
            return Err(BridgeError::Terminal(format!("/fetch returned {status}")));
        }
        if !status.is_success() {
            return Err(BridgeError::Transient(format!("/fetch returned {status}")));
        }
        let text = read_bounded_body(resp, MAX_RESPONSE_BYTES, "/fetch").await?;
        parse_fetch_page(&text).map_err(BridgeError::Transient)
    }
}

struct InProcessCardSender {
    addr: String,
    token: String,
}

impl CardSender for InProcessCardSender {
    async fn send(&mut self, payload: &Payload) -> Result<u64, String> {
        crate::send(&self.addr, &self.token, payload).await
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PageOutcome {
    pub sent: usize,
    pub skipped: usize,
    pub dry_run_printed: usize,
    pub reset_applied: bool,
    pub bootstrapped_latest: bool,
}

/// Fetches a page, adaptively halving `limit` down to 1 if `/fetch` exceeds `MAX_RESPONSE_BYTES`.
/// The reduced limit is written back through `limit` so subsequent polls stay sticky in-process.
async fn fetch_with_adaptive_limit<R: RoomSource>(
    source: &mut R,
    after: u64,
    epoch: Option<u64>,
    limit: &mut usize,
) -> Result<FetchPage, BridgeError> {
    *limit = (*limit).max(1);
    loop {
        let current = *limit;
        match source.fetch(after, epoch, current).await {
            Ok(page) => return Ok(page),
            Err(BridgeError::ResponseTooLarge(msg)) if current > 1 => {
                let next_limit = (current / 2).max(1);
                eprintln!(
                    "oabsb-room: {msg}; halving page limit ({current} -> {next_limit}) and retrying"
                );
                *limit = next_limit;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Processes a single fetched page against the bridge-owned `(epoch, cursor)` state.
///
/// Invariants:
/// - Messages are sorted ascending by `id` before delivery.
/// - Delivery is at-least-once: in-memory `state` is never mutated until `save_atomic()` succeeds.
/// - Fails closed if a previously observed `epoch` disappears from the server response.
/// - In `--dry-run`, never sends and never mutates or persists `state`.
pub async fn process_page<S: CardSender>(
    cfg: &OabsbRoomArgs,
    state: &mut BridgeState,
    state_path: &Path,
    mut page: FetchPage,
    sender: &mut S,
) -> Result<PageOutcome, BridgeError> {
    let mut outcome = PageOutcome::default();

    // Fail closed if /fetch omits epoch (never synthesize a fallback e0 session id).
    let Some(next_epoch) = page.epoch else {
        return Err(BridgeError::Transient(
            "server response omitted epoch; state not advanced".into(),
        ));
    };

    // Fail closed if /fetch omits cursor while mention/from filtering is active.
    let has_filter = cfg.mention.iter().any(|m| {
        let t = m.trim();
        !t.strip_prefix('@').unwrap_or(t).trim().is_empty()
    }) || cfg.from.iter().any(|f| !f.trim().is_empty());
    if has_filter && page.cursor.is_none() {
        return Err(BridgeError::Transient(
            "server response omitted cursor while filtering is active; state not advanced".into(),
        ));
    }

    let epoch_changed = matches!(state.epoch, Some(prev) if prev != next_epoch);
    let is_reset = page.reset || epoch_changed;
    let base_cursor = if is_reset { 0 } else { state.cursor };

    if is_reset {
        eprintln!(
            "oabsb-room: room sequence reset (epoch {:?} -> {next_epoch}, cursor {} -> 0)",
            state.epoch, state.cursor
        );
    }

    page.messages.sort_by_key(|m| m.id);
    let mut current_cursor = base_cursor;

    for msg in &page.messages {
        if msg.id <= current_cursor {
            outcome.skipped += 1;
            continue;
        }
        let sid = session_id(&cfg.room, next_epoch, msg.id);
        let payload = build_payload(cfg, next_epoch, msg).map_err(|e| {
            BridgeError::Transient(format!(
                "failed to build card for {sid}: {e}; state not advanced"
            ))
        })?;
        if cfg.dry_run {
            let url_part = payload
                .url
                .as_deref()
                .map(|u| format!(" url={u}"))
                .unwrap_or_default();
            println!("dry-run: session={sid} title={:?}{url_part}", payload.title);
            current_cursor = msg.id;
            outcome.dry_run_printed += 1;
            continue;
        }

        sender.send(&payload).await.map_err(|e| {
            BridgeError::Transient(format!("send failed for {sid}: {e}; state not advanced"))
        })?;

        let next = BridgeState {
            version: STATE_VERSION,
            epoch: Some(next_epoch),
            cursor: msg.id,
        };
        next.save_atomic(state_path).map_err(|e| {
            BridgeError::Transient(format!(
                "sent {sid} but failed to persist state: {e}; in-memory state unchanged"
            ))
        })?;
        *state = next;
        current_cursor = msg.id;
        outcome.sent += 1;
    }

    if !cfg.dry_run {
        let scanned = page.cursor.unwrap_or(current_cursor).max(current_cursor);
        if is_reset || Some(next_epoch) != state.epoch || scanned > state.cursor {
            let next = BridgeState {
                version: STATE_VERSION,
                epoch: Some(next_epoch),
                cursor: scanned,
            };
            next.save_atomic(state_path).map_err(|e| {
                BridgeError::Transient(format!(
                    "failed to persist cursor advance: {e}; in-memory state unchanged"
                ))
            })?;
            *state = next;
            if is_reset {
                outcome.reset_applied = true;
            }
        }
    }

    Ok(outcome)
}

/// Executes one bootstrap or fetch-and-deliver cycle using injectable `RoomSource` and `CardSender`.
///
/// When `is_fresh_state && cfg.start_at == StartAt::Latest`, snapshots `(epoch, latest)` via
/// `GET /room/<room>` (instant, no long-poll wait, no backlog download) instead of calling
/// `/fetch`. In `--dry-run`, commits the snapshot in memory only so subsequent rounds print
/// would-be cards for newly arriving mentions without persisting anything.
pub async fn run_once<R: RoomSource, S: CardSender>(
    cfg: &OabsbRoomArgs,
    state: &mut BridgeState,
    state_path: &Path,
    is_fresh_state: bool,
    adaptive_limit: &mut usize,
    source: &mut R,
    sender: &mut S,
) -> Result<PageOutcome, BridgeError> {
    if is_fresh_state && cfg.start_at == StartAt::Latest {
        let meta = source.fetch_meta().await?;
        let next = BridgeState {
            version: STATE_VERSION,
            epoch: Some(meta.epoch),
            cursor: meta.latest,
        };
        if cfg.dry_run {
            println!(
                "dry-run: snapshot state in memory at epoch={:?} cursor={}",
                next.epoch, next.cursor
            );
            *state = next;
        } else {
            next.save_atomic(state_path).map_err(|e| {
                BridgeError::Transient(format!(
                    "failed to persist initial latest cursor: {e}; in-memory state unchanged"
                ))
            })?;
            *state = next;
        }
        return Ok(PageOutcome {
            bootstrapped_latest: true,
            ..Default::default()
        });
    }

    let page = fetch_with_adaptive_limit(source, state.cursor, state.epoch, adaptive_limit).await?;
    process_page(cfg, state, state_path, page, sender).await
}

fn build_http_client(timeout_secs: u64, ca_cert: Option<&Path>) -> Result<Client, String> {
    let mut builder = Client::builder().timeout(Duration::from_secs(timeout_secs));
    if let Some(path) = ca_cert {
        let pem = fs::read(path)
            .map_err(|e| format!("failed to read CA cert {}: {e}", path.display()))?;
        let certs = Certificate::from_pem_bundle(&pem)
            .map_err(|e| format!("failed to parse PEM CA cert(s) in {}: {e}", path.display()))?;
        if certs.is_empty() {
            return Err(format!(
                "no valid PEM certificates found in {}",
                path.display()
            ));
        }
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }
    builder
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))
}

pub async fn run(cfg: &OabsbRoomArgs, addr: &str, token_file: Option<&Path>) -> Result<(), String> {
    validate_args(cfg)?;
    let mut cfg = cfg.clone();
    cfg.room = cfg.room.trim().to_string();

    if cfg.base.trim().starts_with("http://") && !is_loopback_http(&cfg.base) {
        eprintln!(
            "oabsb-room: WARNING: --base uses cleartext http:// for a non-loopback host; Room bearer token will be sent unencrypted"
        );
    }

    let secret_path = match &cfg.secret_file {
        Some(p) => p.clone(),
        None => default_secret_file(&cfg.room)?,
    };
    let secret = load_secret(&secret_path)?;

    let state_path = match &cfg.state_file {
        Some(p) => p.clone(),
        None => default_state_file(&cfg.room)?,
    };
    let (mut state, state_existed) = BridgeState::load_with_status(&state_path)?;
    let mut is_fresh_state = !state_existed;

    let token = if cfg.dry_run {
        String::new()
    } else {
        let tf = match token_file {
            Some(p) => p.to_path_buf(),
            None => crate::default_token_file()?,
        };
        crate::read_token(&tf)?
    };

    let client = build_http_client(cfg.wait.saturating_add(15), cfg.ca_cert.as_deref())?;
    let mut source = HttpRoomSource {
        client,
        cfg: cfg.clone(),
        secret,
    };
    let mut sender = InProcessCardSender {
        addr: addr.to_string(),
        token,
    };

    let base_backoff = cfg.interval;
    let mut backoff_secs = base_backoff;
    let mut adaptive_limit = cfg.limit.max(1);
    loop {
        match run_once(
            &cfg,
            &mut state,
            &state_path,
            is_fresh_state,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        {
            Ok(_) => {
                is_fresh_state = false;
                backoff_secs = base_backoff;
            }
            Err(BridgeError::Terminal(e)) => {
                return Err(e);
            }
            Err(BridgeError::Transient(e) | BridgeError::ResponseTooLarge(e)) => {
                if cfg.once {
                    return Err(e);
                }
                eprintln!("oabsb-room: {e} (retrying in {backoff_secs}s)");
                tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                backoff_secs = backoff_secs.saturating_mul(2).min(MAX_BACKOFF_SECS);
                continue;
            }
        }
        if cfg.once {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(cfg.interval)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use tempfile::tempdir;

    fn sample_cfg() -> OabsbRoomArgs {
        OabsbRoomArgs {
            base: "https://p1sb.tailnet.ts.net".into(),
            room: "oab-coord".into(),
            mention: vec!["pahud".into()],
            from: vec![],
            secret_file: Some(PathBuf::from("/tmp/oab-coord.secret")),
            ca_cert: None,
            backlink_base: Some("https://room.example.ts.net".into()),
            state_file: None,
            start_at: StartAt::Latest,
            wait: 25,
            interval: 1,
            limit: 100,
            once: false,
            dry_run: false,
        }
    }

    struct FakeSource {
        metas: VecDeque<Result<RoomMeta, BridgeError>>,
        pages: VecDeque<Result<FetchPage, BridgeError>>,
        meta_calls: usize,
        fetch_calls: Vec<(u64, Option<u64>, usize)>,
        max_page_limit: Option<usize>,
    }

    impl FakeSource {
        fn with_pages(pages: impl IntoIterator<Item = Result<FetchPage, BridgeError>>) -> Self {
            Self {
                metas: VecDeque::new(),
                pages: pages.into_iter().collect(),
                meta_calls: 0,
                fetch_calls: vec![],
                max_page_limit: None,
            }
        }
    }

    impl RoomSource for FakeSource {
        async fn fetch_meta(&mut self) -> Result<RoomMeta, BridgeError> {
            self.meta_calls += 1;
            self.metas
                .pop_front()
                .expect("unexpected extra fetch_meta call")
        }

        async fn fetch(
            &mut self,
            after: u64,
            epoch: Option<u64>,
            limit: usize,
        ) -> Result<FetchPage, BridgeError> {
            self.fetch_calls.push((after, epoch, limit));
            if let Some(max_ok) = self.max_page_limit {
                if limit > max_ok {
                    return Err(BridgeError::ResponseTooLarge(
                        "/fetch response body exceeds max size of 2097152 bytes".into(),
                    ));
                }
            }
            self.pages.pop_front().expect("unexpected extra fetch call")
        }
    }

    struct FakeSender {
        results: VecDeque<Result<u64, String>>,
        sent: Vec<Payload>,
    }

    impl CardSender for FakeSender {
        async fn send(&mut self, payload: &Payload) -> Result<u64, String> {
            self.sent.push(Payload {
                title: payload.title.clone(),
                body: payload.body.clone(),
                state: payload.state,
                sender: payload.sender.clone(),
                app: payload.app.clone(),
                session: payload.session.clone(),
                url: payload.url.clone(),
                ..Default::default()
            });
            self.results.pop_front().unwrap_or(Ok(1))
        }
    }

    #[test]
    fn session_id_is_unique_across_rooms_and_epochs() {
        let r1_e1 = session_id("oab-coord", 1, 1);
        let r2_e1 = session_id("agy-muse", 1, 1);
        let r1_e2 = session_id("oab-coord", 2, 1);
        assert_eq!(r1_e1, "room/oab-coord/e1#1");
        assert_eq!(r2_e1, "room/agy-muse/e1#1");
        assert_eq!(r1_e2, "room/oab-coord/e2#1");
        assert_ne!(r1_e1, r2_e1);
        assert_ne!(r1_e1, r1_e2);
        assert_ne!(r2_e1, r1_e2);
    }

    #[test]
    fn default_state_file_avoids_name_collisions() {
        let p_dot = default_state_file("a.b").unwrap();
        let p_underscore = default_state_file("a_b").unwrap();
        let p_dash = default_state_file("a-b").unwrap();
        let p_pct = default_state_file("a%2Eb").unwrap();
        assert_ne!(p_dot, p_underscore);
        assert_ne!(p_dot, p_dash);
        assert_ne!(p_underscore, p_dash);
        assert_ne!(p_dot, p_pct);
        assert_eq!(
            p_dot.file_name().unwrap().to_str().unwrap(),
            "oabsb-room-a%2Eb.state.json"
        );
        assert_eq!(
            p_underscore.file_name().unwrap().to_str().unwrap(),
            "oabsb-room-a_b.state.json"
        );
        assert_eq!(
            p_dash.file_name().unwrap().to_str().unwrap(),
            "oabsb-room-a-b.state.json"
        );
    }

    #[test]
    fn terminal_status_classification() {
        assert!(is_terminal_status(StatusCode::MOVED_PERMANENTLY));
        assert!(is_terminal_status(StatusCode::FOUND));
        assert!(is_terminal_status(StatusCode::TEMPORARY_REDIRECT));
        assert!(is_terminal_status(StatusCode::PERMANENT_REDIRECT));
        assert!(is_terminal_status(StatusCode::BAD_REQUEST));
        assert!(is_terminal_status(StatusCode::UNAUTHORIZED));
        assert!(is_terminal_status(StatusCode::FORBIDDEN));
        assert!(is_terminal_status(StatusCode::NOT_FOUND));
        assert!(is_terminal_status(StatusCode::GONE));
        assert!(!is_terminal_status(StatusCode::REQUEST_TIMEOUT));
        assert!(!is_terminal_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(!is_terminal_status(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(!is_terminal_status(StatusCode::SERVICE_UNAVAILABLE));
    }

    #[test]
    fn format_summary_strips_body_and_sanitizes_fields() {
        let raw = r#"{"id":42,"from":"ttmuse\n\t@owner","type":"question","body":"SUPER_SECRET_TOKEN_XYZ full private message body","ts":"2026-12-20T16:00:00Z"}"#;
        let msg: RoomMessage = serde_json::from_str(raw).unwrap();
        let summary = format_summary("oab-coord\r\nroom", &msg);
        assert_eq!(summary, "Room mention in oab-coord room from ttmuse @owner");
        assert!(!summary.contains("SUPER_SECRET_TOKEN_XYZ"));
        assert!(!summary.contains("private message body"));
    }

    #[test]
    fn build_payload_sets_required_fields_and_excludes_body() {
        let cfg = sample_cfg();
        let raw = r#"{"id":99,"from":"alice","body":"confidential sk-123456","ts":"2026-12-20T16:00:00Z"}"#;
        let msg: RoomMessage = serde_json::from_str(raw).unwrap();
        let payload = build_payload(&cfg, 3, &msg).unwrap();
        assert_eq!(payload.state, Some(AgentState::YourTurn));
        assert_eq!(payload.sender.as_deref(), Some("oabsb-room"));
        assert_eq!(payload.app.as_deref(), Some("OABSB Room"));
        assert_eq!(payload.session.as_deref(), Some("room/oab-coord/e3#99"));
        assert_eq!(payload.title, "Room mention in oab-coord from alice");
        assert_eq!(
            payload.url.as_deref(),
            Some("https://room.example.ts.net/rooms/oab-coord#msg-99")
        );
        assert!(payload.body.is_none());
    }

    #[test]
    fn build_backlink_percent_encodes_room_and_rejects_non_http() {
        assert_eq!(
            build_backlink("https://room.ts.net/", "agy-muse", 7).unwrap(),
            "https://room.ts.net/rooms/agy-muse#msg-7"
        );
        assert_eq!(
            build_backlink("https://room.ts.net/", "a/b?c#d eé", 7).unwrap(),
            "https://room.ts.net/rooms/a%2Fb%3Fc%23d%20e%C3%A9#msg-7"
        );
        assert_eq!(
            build_backlink("https://room.ts.net/r/{room}?m={id}", "x/y z", 7).unwrap(),
            "https://room.ts.net/r/x%2Fy%20z?m=7"
        );
        assert!(build_backlink("javascript:alert(1)", "agy-muse", 7).is_err());
        assert!(build_backlink("https://", "agy-muse", 7).is_err());
    }

    #[test]
    fn build_meta_and_fetch_urls_encode_params_and_strip_at_prefix() {
        let mut cfg = sample_cfg();
        cfg.base = "https://p1sb.tailnet.ts.net/".into();
        cfg.from = vec!["tt muse".into()];
        cfg.mention = vec!["@pahud".into(), " ".into()];
        assert_eq!(
            build_meta_url(&cfg),
            "https://p1sb.tailnet.ts.net/room/oab-coord"
        );
        let url = build_fetch_url(&cfg, 42, Some(3), 50);
        assert_eq!(
            url,
            "https://p1sb.tailnet.ts.net/chat/oab-coord/fetch?after=42&limit=50&wait=25&epoch=3&from=tt%20muse&mention=pahud"
        );
    }

    #[test]
    fn validate_args_checks_url_and_numeric_knobs() {
        assert!(validate_args(&sample_cfg()).is_ok());

        let mut bad = sample_cfg();
        bad.wait = 0;
        assert!(validate_args(&bad).is_err());

        let mut bad = sample_cfg();
        bad.wait = 31;
        assert!(validate_args(&bad).is_err());

        let mut bad = sample_cfg();
        bad.interval = 0;
        assert!(validate_args(&bad).is_err());

        let mut bad = sample_cfg();
        bad.limit = 0;
        assert!(validate_args(&bad).is_err());

        let mut bad = sample_cfg();
        bad.limit = 501;
        assert!(validate_args(&bad).is_err());

        let mut bad = sample_cfg();
        bad.base = "ftp://p1sb.tailnet.ts.net".into();
        assert!(validate_args(&bad).is_err());

        let mut bad = sample_cfg();
        bad.base = "https://".into();
        assert!(validate_args(&bad).is_err());

        let mut bad = sample_cfg();
        bad.room = "../evil".into();
        assert!(validate_args(&bad).is_err());

        let mut bad = sample_cfg();
        bad.mention = vec![" @ ".into()];
        assert!(validate_args(&bad).is_err());
    }

    #[test]
    fn loopback_http_detection() {
        assert!(is_loopback_http("http://127.0.0.1:8080"));
        assert!(is_loopback_http("http://localhost:8080/x"));
        assert!(is_loopback_http("http://[::1]:8080"));
        assert!(!is_loopback_http("http://p1sb.tailnet.ts.net"));
        assert!(!is_loopback_http("https://p1sb.tailnet.ts.net"));
    }

    #[test]
    fn state_load_validates_version_and_size_and_persists_atomically() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state/oabsb-room.state.json");

        let (initial, existed) = BridgeState::load_with_status(&path).unwrap();
        assert_eq!(initial, BridgeState::default());
        assert!(!existed);

        let state = BridgeState {
            version: STATE_VERSION,
            epoch: Some(7),
            cursor: 105,
        };
        state.save_atomic(&path).unwrap();

        let (reloaded, existed) = BridgeState::load_with_status(&path).unwrap();
        assert!(existed);
        assert_eq!(reloaded, state);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["oabsb-room.state.json"]);

        fs::write(&path, r#"{"version":99,"epoch":1,"cursor":1}"#).unwrap();
        assert!(BridgeState::load(&path).is_err());

        fs::write(&path, "x".repeat(MAX_STATE_BYTES as usize + 1)).unwrap();
        assert!(BridgeState::load(&path).is_err());
    }

    #[tokio::test]
    async fn run_once_start_at_latest_snapshots_meta_and_delivers_live_mention() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bridge.state.json");
        let cfg = sample_cfg();
        assert_eq!(cfg.start_at, StartAt::Latest);

        let mut state = BridgeState::default();
        let mut source = FakeSource {
            metas: VecDeque::from([Ok(RoomMeta {
                latest: 0,
                epoch: 1,
            })]),
            pages: VecDeque::from([Ok(FetchPage {
                messages: vec![RoomMessage {
                    id: 1,
                    from: "alice".into(),
                    ts: "".into(),
                }],
                latest: Some(1),
                epoch: Some(1),
                reset: false,
                cursor: Some(1),
            })]),
            meta_calls: 0,
            fetch_calls: vec![],
            max_page_limit: None,
        };
        let mut sender = FakeSender {
            results: VecDeque::from([Ok(77)]),
            sent: vec![],
        };

        // Round 1: instant GET /room/<room> snapshot (no /fetch long-poll wait).
        let mut adaptive_limit = cfg.limit;
        let out = run_once(
            &cfg,
            &mut state,
            &path,
            true,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap();
        assert!(out.bootstrapped_latest);
        assert_eq!(source.meta_calls, 1);
        assert!(source.fetch_calls.is_empty());
        assert!(sender.sent.is_empty());
        assert_eq!(state.epoch, Some(1));
        assert_eq!(state.cursor, 0);
        assert_eq!(BridgeState::load(&path).unwrap(), state);

        // Round 2: live mention arriving right after snapshot is delivered (not swallowed).
        let out2 = run_once(
            &cfg,
            &mut state,
            &path,
            false,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap();
        assert_eq!(out2.sent, 1);
        assert_eq!(sender.sent.len(), 1);
        assert_eq!(
            sender.sent[0].session.as_deref(),
            Some("room/oab-coord/e1#1")
        );
        assert_eq!(source.fetch_calls, vec![(0, Some(1), 100)]);
        assert_eq!(state.cursor, 1);
    }

    #[tokio::test]
    async fn run_once_dry_run_bootstrap_keeps_memory_snapshot_and_prints_next_round() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bridge.state.json");
        let mut cfg = sample_cfg();
        cfg.dry_run = true;

        let mut state = BridgeState::default();
        let mut source = FakeSource {
            metas: VecDeque::from([Ok(RoomMeta {
                latest: 10,
                epoch: 2,
            })]),
            pages: VecDeque::from([Ok(FetchPage {
                messages: vec![RoomMessage {
                    id: 11,
                    from: "alice".into(),
                    ts: "".into(),
                }],
                latest: Some(11),
                epoch: Some(2),
                reset: false,
                cursor: Some(11),
            })]),
            meta_calls: 0,
            fetch_calls: vec![],
            max_page_limit: None,
        };
        let mut sender = FakeSender {
            results: VecDeque::new(),
            sent: vec![],
        };

        let mut adaptive_limit = cfg.limit;
        let out = run_once(
            &cfg,
            &mut state,
            &path,
            true,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap();
        assert!(out.bootstrapped_latest);
        assert!(!path.exists());
        assert_eq!(state.epoch, Some(2));
        assert_eq!(state.cursor, 10);

        let out2 = run_once(
            &cfg,
            &mut state,
            &path,
            false,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap();
        assert_eq!(out2.dry_run_printed, 1);
        assert_eq!(out2.sent, 0);
        assert!(sender.sent.is_empty());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn run_once_adaptively_halves_limit_on_oversized_response() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bridge.state.json");
        let cfg = sample_cfg(); // limit = 100
        let mut state = BridgeState {
            version: STATE_VERSION,
            epoch: Some(1),
            cursor: 0,
        };

        // Simulate 32 x 64 KiB messages exceeding 2 MiB: any limit > 31 fails ResponseTooLarge.
        let mut source = FakeSource::with_pages([
            Ok(FetchPage {
                messages: vec![RoomMessage {
                    id: 1,
                    from: "alice".into(),
                    ts: "".into(),
                }],
                latest: Some(32),
                epoch: Some(1),
                reset: false,
                cursor: Some(25),
            }),
            Ok(FetchPage {
                messages: vec![RoomMessage {
                    id: 26,
                    from: "bob".into(),
                    ts: "".into(),
                }],
                latest: Some(32),
                epoch: Some(1),
                reset: false,
                cursor: Some(32),
            }),
        ]);
        source.max_page_limit = Some(31);

        let mut sender = FakeSender {
            results: VecDeque::from([Ok(1), Ok(2)]),
            sent: vec![],
        };

        let mut adaptive_limit = cfg.limit;
        let out = run_once(
            &cfg,
            &mut state,
            &path,
            false,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap();
        assert_eq!(out.sent, 1);
        assert_eq!(adaptive_limit, 25);
        assert_eq!(
            source.fetch_calls,
            vec![(0, Some(1), 100), (0, Some(1), 50), (0, Some(1), 25)]
        );
        assert_eq!(state.cursor, 25);
        assert_eq!(BridgeState::load(&path).unwrap().cursor, 25);

        // Second consecutive poll must start at the learned limit (25), not 100.
        let out2 = run_once(
            &cfg,
            &mut state,
            &path,
            false,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap();
        assert_eq!(out2.sent, 1);
        assert_eq!(adaptive_limit, 25);
        assert_eq!(
            source.fetch_calls,
            vec![
                (0, Some(1), 100),
                (0, Some(1), 50),
                (0, Some(1), 25),
                (25, Some(1), 25),
            ]
        );
        assert_eq!(state.cursor, 32);
        assert_eq!(BridgeState::load(&path).unwrap().cursor, 32);
    }

    #[tokio::test]
    async fn run_once_start_at_beginning_replays_backlog() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bridge.state.json");
        let mut cfg = sample_cfg();
        cfg.start_at = StartAt::Beginning;

        let mut state = BridgeState::default();
        let mut source = FakeSource::with_pages([Ok(FetchPage {
            messages: vec![
                RoomMessage {
                    id: 1,
                    from: "old1".into(),
                    ts: "".into(),
                },
                RoomMessage {
                    id: 2,
                    from: "old2".into(),
                    ts: "".into(),
                },
            ],
            latest: Some(2),
            epoch: Some(1),
            reset: false,
            cursor: Some(2),
        })]);
        let mut sender = FakeSender {
            results: VecDeque::from([Ok(1), Ok(2)]),
            sent: vec![],
        };

        let mut adaptive_limit = cfg.limit;
        let out = run_once(
            &cfg,
            &mut state,
            &path,
            true,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap();
        assert!(!out.bootstrapped_latest);
        assert_eq!(out.sent, 2);
        assert_eq!(
            sender.sent[0].session.as_deref(),
            Some("room/oab-coord/e1#1")
        );
        assert_eq!(
            sender.sent[1].session.as_deref(),
            Some("room/oab-coord/e1#2")
        );
        assert_eq!(state.cursor, 2);
    }

    #[tokio::test]
    async fn run_once_send_failure_retries_and_advances_only_on_success() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bridge.state.json");
        let cfg = sample_cfg();
        let mut state = BridgeState {
            version: STATE_VERSION,
            epoch: Some(1),
            cursor: 10,
        };

        let msg = RoomMessage {
            id: 11,
            from: "ttmuse".into(),
            ts: "2026-12-22T00:00:00Z".into(),
        };
        let mut source = FakeSource::with_pages([
            Ok(FetchPage {
                messages: vec![msg.clone()],
                latest: Some(15),
                epoch: Some(1),
                reset: false,
                cursor: Some(15),
            }),
            Ok(FetchPage {
                messages: vec![msg],
                latest: Some(15),
                epoch: Some(1),
                reset: false,
                cursor: Some(15),
            }),
        ]);
        let mut sender = FakeSender {
            results: VecDeque::from([Err("nearpushd down".into()), Ok(42)]),
            sent: vec![],
        };

        let mut adaptive_limit = cfg.limit;
        let err = run_once(
            &cfg,
            &mut state,
            &path,
            false,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("state not advanced"));
        assert_eq!(state.cursor, 10);
        assert_eq!(BridgeState::load(&path).unwrap().cursor, 0);

        let ok = run_once(
            &cfg,
            &mut state,
            &path,
            false,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap();
        assert_eq!(ok.sent, 1);
        assert_eq!(
            source.fetch_calls,
            vec![(10, Some(1), 100), (10, Some(1), 100)]
        );
        assert_eq!(sender.sent.len(), 2);
        assert_eq!(state.cursor, 15);
        assert_eq!(BridgeState::load(&path).unwrap().cursor, 15);
    }

    #[tokio::test]
    async fn run_once_delivers_unseen_lower_id_when_page_is_unsorted() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bridge.state.json");
        let cfg = sample_cfg();
        let mut state = BridgeState {
            version: STATE_VERSION,
            epoch: Some(1),
            cursor: 5,
        };

        let mut source = FakeSource::with_pages([Ok(FetchPage {
            messages: vec![
                RoomMessage {
                    id: 12,
                    from: "b".into(),
                    ts: "".into(),
                },
                RoomMessage {
                    id: 10,
                    from: "a".into(),
                    ts: "".into(),
                },
            ],
            latest: Some(12),
            epoch: Some(1),
            reset: false,
            cursor: Some(12),
        })]);
        let mut sender = FakeSender {
            results: VecDeque::from([Err("transient".into())]),
            sent: vec![],
        };

        let mut adaptive_limit = cfg.limit;
        assert!(
            run_once(
                &cfg,
                &mut state,
                &path,
                false,
                &mut adaptive_limit,
                &mut source,
                &mut sender
            )
            .await
            .is_err()
        );
        assert_eq!(sender.sent.len(), 1);
        assert_eq!(
            sender.sent[0].session.as_deref(),
            Some("room/oab-coord/e1#10")
        );
        assert_eq!(state.cursor, 5);
    }

    #[tokio::test]
    async fn run_once_epoch_change_resets_cursor_and_uses_distinct_session_id() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bridge.state.json");
        let cfg = sample_cfg();
        let mut state = BridgeState {
            version: STATE_VERSION,
            epoch: Some(1),
            cursor: 50,
        };

        let mut source = FakeSource::with_pages([Ok(FetchPage {
            messages: vec![RoomMessage {
                id: 1,
                from: "alice".into(),
                ts: "".into(),
            }],
            latest: Some(1),
            epoch: Some(2),
            reset: false,
            cursor: Some(1),
        })]);
        let mut sender = FakeSender {
            results: VecDeque::from([Ok(100)]),
            sent: vec![],
        };

        let mut adaptive_limit = cfg.limit;
        let out = run_once(
            &cfg,
            &mut state,
            &path,
            false,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap();
        assert_eq!(out.sent, 1);
        assert!(out.reset_applied);
        assert_eq!(
            sender.sent[0].session.as_deref(),
            Some("room/oab-coord/e2#1")
        );
        assert_ne!(
            sender.sent[0].session.as_deref(),
            Some(session_id("oab-coord", 1, 1).as_str())
        );
        assert_eq!(state.epoch, Some(2));
        assert_eq!(state.cursor, 1);
        assert_eq!(BridgeState::load(&path).unwrap(), state);
    }

    #[tokio::test]
    async fn run_once_fails_closed_when_epoch_disappears() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bridge.state.json");
        let cfg = sample_cfg();
        let mut state = BridgeState {
            version: STATE_VERSION,
            epoch: Some(1),
            cursor: 10,
        };
        let mut source = FakeSource::with_pages([Ok(FetchPage {
            messages: vec![RoomMessage {
                id: 11,
                from: "alice".into(),
                ts: "".into(),
            }],
            latest: Some(11),
            epoch: None,
            reset: false,
            cursor: Some(11),
        })]);
        let mut sender = FakeSender {
            results: VecDeque::new(),
            sent: vec![],
        };

        let mut adaptive_limit = cfg.limit;
        let err = run_once(
            &cfg,
            &mut state,
            &path,
            false,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("omitted epoch"));
        assert!(sender.sent.is_empty());
        assert_eq!(state.cursor, 10);
    }

    #[tokio::test]
    async fn run_once_persistence_failure_does_not_poison_memory_state() {
        let dir = tempdir().unwrap();
        let bad_path = dir.path().join("is_a_dir");
        fs::create_dir(&bad_path).unwrap();

        let cfg = sample_cfg();
        let mut state = BridgeState {
            version: STATE_VERSION,
            epoch: Some(1),
            cursor: 10,
        };
        let mut source = FakeSource::with_pages([Ok(FetchPage {
            messages: vec![RoomMessage {
                id: 11,
                from: "alice".into(),
                ts: "".into(),
            }],
            latest: Some(11),
            epoch: Some(1),
            reset: false,
            cursor: Some(11),
        })]);
        let mut sender = FakeSender {
            results: VecDeque::from([Ok(1)]),
            sent: vec![],
        };

        let mut adaptive_limit = cfg.limit;
        let err = run_once(
            &cfg,
            &mut state,
            &bad_path,
            false,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("in-memory state unchanged"));
        assert_eq!(state.cursor, 10);
        assert_eq!(state.epoch, Some(1));
    }

    #[tokio::test]
    async fn run_once_dry_run_does_not_send_or_advance_cursor() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bridge.state.json");
        let mut cfg = sample_cfg();
        cfg.dry_run = true;
        let mut state = BridgeState {
            version: STATE_VERSION,
            epoch: Some(1),
            cursor: 10,
        };
        let mut source = FakeSource::with_pages([Ok(FetchPage {
            messages: vec![RoomMessage {
                id: 11,
                from: "alice".into(),
                ts: "".into(),
            }],
            latest: Some(20),
            epoch: Some(1),
            reset: false,
            cursor: Some(20),
        })]);
        let mut sender = FakeSender {
            results: VecDeque::new(),
            sent: vec![],
        };

        let mut adaptive_limit = cfg.limit;
        let out = run_once(
            &cfg,
            &mut state,
            &path,
            false,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap();
        assert_eq!(out.dry_run_printed, 1);
        assert_eq!(out.sent, 0);
        assert!(sender.sent.is_empty());
        assert_eq!(state.cursor, 10);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn run_once_backlink_error_and_malformed_json_do_not_advance_cursor() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bridge.state.json");
        let mut cfg = sample_cfg();
        cfg.backlink_base = Some("javascript:alert(1)".into());
        let mut state = BridgeState {
            version: STATE_VERSION,
            epoch: Some(1),
            cursor: 10,
        };
        let mut source = FakeSource::with_pages([Ok(FetchPage {
            messages: vec![RoomMessage {
                id: 11,
                from: "alice".into(),
                ts: "".into(),
            }],
            latest: Some(11),
            epoch: Some(1),
            reset: false,
            cursor: Some(11),
        })]);
        let mut sender = FakeSender {
            results: VecDeque::new(),
            sent: vec![],
        };

        let mut adaptive_limit = cfg.limit;
        let err = run_once(
            &cfg,
            &mut state,
            &path,
            false,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("state not advanced"));
        assert!(sender.sent.is_empty());
        assert_eq!(state.cursor, 10);

        assert!(parse_fetch_page("{not valid json").is_err());
        assert!(parse_room_meta("{not valid json").is_err());
        assert_eq!(state.cursor, 10);
    }

    #[tokio::test]
    async fn run_once_rejects_missing_cursor_when_filtered() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bridge.state.json");
        let cfg = sample_cfg(); // mention = ["pahud"]
        let mut state = BridgeState {
            version: STATE_VERSION,
            epoch: Some(1),
            cursor: 10,
        };
        let mut source = FakeSource::with_pages([Ok(FetchPage {
            messages: vec![RoomMessage {
                id: 11,
                from: "alice".into(),
                ts: "".into(),
            }],
            latest: Some(11),
            epoch: Some(1),
            reset: false,
            cursor: None,
        })]);
        let mut sender = FakeSender {
            results: VecDeque::new(),
            sent: vec![],
        };

        let mut adaptive_limit = cfg.limit;
        let err = run_once(
            &cfg,
            &mut state,
            &path,
            false,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("omitted cursor"));
        assert!(sender.sent.is_empty());
        assert_eq!(state.epoch, Some(1));
        assert_eq!(state.cursor, 10);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn run_once_rejects_missing_epoch_on_fresh_state() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bridge.state.json");
        let mut cfg = sample_cfg();
        cfg.start_at = StartAt::Beginning;
        let mut state = BridgeState::default();
        assert!(state.epoch.is_none());

        let mut source = FakeSource::with_pages([Ok(FetchPage {
            messages: vec![RoomMessage {
                id: 1,
                from: "alice".into(),
                ts: "".into(),
            }],
            latest: Some(1),
            epoch: None,
            reset: false,
            cursor: Some(1),
        })]);
        let mut sender = FakeSender {
            results: VecDeque::new(),
            sent: vec![],
        };

        let mut adaptive_limit = cfg.limit;
        let err = run_once(
            &cfg,
            &mut state,
            &path,
            true,
            &mut adaptive_limit,
            &mut source,
            &mut sender,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("omitted epoch"));
        assert!(sender.sent.is_empty());
        assert_eq!(state, BridgeState::default());
        assert!(!path.exists());
    }
}
