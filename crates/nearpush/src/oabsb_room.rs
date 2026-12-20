//! `nearpush oabsb-room`: sender bridge from an OABSB Room to `nearpush send`.
//!
//! Runs `sbcli poll --mention <owner> --stdout --json` as a child process,
//! converts matching messages into privacy-safe `your_turn` cards (one-line
//! summary + optional operator-configured backlink only; message `body` is
//! discarded), deduplicates by Room message id (`room#<id>`), and persists
//! cursor/dedupe state atomically across restarts.
//!
//! Trust model: `nearpushd` never connects to the Room and never holds Room
//! credentials. Room secrets live in `--secret-file` (defaulting in `sbcli`
//! to `~/.config/openab-sb/<room>.secret`).

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Args;
use serde::{Deserialize, Serialize};

pub const SENDER_NAME: &str = "oabsb-room";
pub const APP_NAME: &str = "OABSB Room";
const MAX_LABEL_CHARS: usize = 48;
const MAX_SEEN_IDS: usize = 1000;
const STATE_VERSION: u32 = 1;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Args, Debug, Clone)]
pub struct OabsbRoomArgs {
    /// Switchboard base URL (required via --base or SB_BASE).
    #[arg(long, env = "SB_BASE")]
    pub base: String,

    /// OABSB chat room name.
    #[arg(short = 'r', long, env = "SB_ROOM")]
    pub room: String,

    /// Session name for sbcli watermark/inbox filenames.
    #[arg(short = 's', long, env = "SB_SESSION", default_value = "nearpush-bridge")]
    pub session: String,

    /// Mention target(s) passed to `sbcli poll --mention` (repeatable or comma-separated).
    #[arg(long, env = "OABSB_MENTION", value_delimiter = ',', required = true)]
    pub mention: Vec<String>,

    /// Optional sender allowlist passed to `sbcli poll --from` (repeatable or comma-separated).
    #[arg(long, env = "OABSB_FROM", value_delimiter = ',')]
    pub from: Vec<String>,

    /// Path to room secret file passed to `sbcli poll --secret-file`.
    /// Secrets are never accepted as CLI values to avoid exposing them in process args.
    #[arg(long, env = "SB_SECRET_FILE")]
    pub secret_file: Option<PathBuf>,

    /// Extra PEM CA certificate file passed to `sbcli poll --ca-cert`.
    #[arg(long, env = "SB_CA_CERT")]
    pub ca_cert: Option<PathBuf>,

    /// Optional http/https backlink base URL used to build `--url` on cards.
    /// Supports `{room}` and `{id}` placeholders; otherwise appends `/rooms/<room>#msg-<id>`.
    #[arg(long, env = "OABSB_BACKLINK_BASE")]
    pub backlink_base: Option<String>,

    /// Path to the `sbcli` executable.
    #[arg(long, env = "SBCLI_CMD", default_value = "sbcli")]
    pub sbcli_cmd: String,

    /// Path to the `nearpush` executable invoked to emit cards.
    #[arg(long, env = "NEARPUSH_CMD", default_value = "nearpush")]
    pub nearpush_cmd: String,

    /// Persisted dedupe/cursor state file path
    /// [default: ~/.local/state/nearpush/oabsb-room-<room>.state.json].
    #[arg(long, env = "OABSB_STATE_FILE")]
    pub state_file: Option<PathBuf>,

    /// Optional `sbcli poll --watermark` file path.
    #[arg(long, env = "SB_WATERMARK")]
    pub watermark: Option<PathBuf>,

    /// Optional `sbcli poll --inbox` JSONL file path.
    #[arg(long, env = "SB_INBOX")]
    pub inbox: Option<PathBuf>,

    /// Long-poll wait timeout in seconds passed to `sbcli poll --wait`.
    #[arg(long, env = "OABSB_WAIT", default_value_t = 25)]
    pub wait: u64,

    /// Sleep seconds between poll requests passed to `sbcli poll --interval`.
    #[arg(long, env = "OABSB_INTERVAL", default_value_t = 1)]
    pub interval: u64,

    /// Maximum number of messages per poll request passed to `sbcli poll --limit`.
    #[arg(long, env = "OABSB_LIMIT", default_value_t = 100)]
    pub limit: usize,

    /// Run a single `sbcli poll --once` iteration and exit.
    #[arg(long)]
    pub once: bool,

    /// Log planned `nearpush send` actions without sending or advancing state.
    #[arg(long)]
    pub dry_run: bool,
}

/// Subset of the `openab-sb` `Message` JSON payload.
///
/// The `body` field is intentionally omitted so message contents are dropped
/// during deserialization and can never leak into cards, logs, or Web Push.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RoomMessage {
    pub id: u64,
    pub from: String,
    #[serde(default)]
    pub ts: String,
}

/// Restart-safe deduplication and cursor state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BridgeState {
    pub version: u32,
    /// Highest Room message id already forwarded to `nearpush send`.
    pub last_id: u64,
    /// Highest message id evicted from `seen_ids` when bounded capacity is hit.
    #[serde(default)]
    pub watermark_floor: u64,
    /// Recent forwarded message ids (bounded to `MAX_SEEN_IDS`).
    #[serde(default)]
    pub seen_ids: BTreeSet<u64>,
}

impl Default for BridgeState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            last_id: 0,
            watermark_floor: 0,
            seen_ids: BTreeSet::new(),
        }
    }
}

impl BridgeState {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("cannot read state file {}: {e}", path.display())),
        };
        let state: Self = serde_json::from_str(&raw)
            .map_err(|e| format!("invalid state file {}: {e}", path.display()))?;
        if state.version != STATE_VERSION {
            return Err(format!(
                "unsupported state file version {} in {}",
                state.version,
                path.display()
            ));
        }
        Ok(state)
    }

    pub fn should_skip(&self, id: u64) -> bool {
        id <= self.watermark_floor || self.seen_ids.contains(&id)
    }

    pub fn record(&mut self, id: u64) {
        if id > self.last_id {
            self.last_id = id;
        }
        if id > self.watermark_floor {
            self.seen_ids.insert(id);
            while self.seen_ids.len() > MAX_SEEN_IDS {
                if let Some(evicted) = self.seen_ids.pop_first() {
                    if evicted > self.watermark_floor {
                        self.watermark_floor = evicted;
                    }
                }
            }
        }
    }

    /// Persist state atomically via sibling temp file + fsync + rename.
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
            return Err(format!("cannot write temp state file {}: {e}", tmp_path.display()));
        }

        if let Err(e) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "cannot replace state file {} with {}: {e}",
                path.display(),
                tmp_path.display()
            ));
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
    let safe_room: String = room
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok(base
        .join("nearpush")
        .join(format!("oabsb-room-{safe_room}.state.json")))
}

fn sanitize_label(input: &str, fallback: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    trimmed.chars().take(MAX_LABEL_CHARS).collect()
}

pub fn session_id(msg_id: u64) -> String {
    format!("room#{msg_id}")
}

/// Privacy-safe one-line summary. Never includes Room message body text.
pub fn format_summary(room: &str, msg: &RoomMessage) -> String {
    let room_label = sanitize_label(room, "room");
    let sender_label = sanitize_label(&msg.from, "unknown");
    format!("Room mention in {room_label} from {sender_label}")
}

/// Build an operator-configured backlink URL for a Room message id.
/// Never accepts URLs or fragments from message content.
pub fn build_backlink(base: &str, room: &str, msg_id: u64) -> Result<String, String> {
    let trimmed = base.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err("backlink base URL must start with http:// or https://".into());
    }
    let url = if trimmed.contains("{room}") || trimmed.contains("{id}") {
        trimmed
            .replace("{room}", room)
            .replace("{id}", &msg_id.to_string())
    } else {
        format!("{}/rooms/{room}#msg-{msg_id}", trimmed.trim_end_matches('/'))
    };
    Ok(url)
}

pub fn build_sbcli_args(cfg: &OabsbRoomArgs) -> Vec<String> {
    let mut args = vec![
        "poll".into(),
        "--base".into(),
        cfg.base.clone(),
        "--room".into(),
        cfg.room.clone(),
        "--session".into(),
        cfg.session.clone(),
        "--wait".into(),
        cfg.wait.to_string(),
        "--interval".into(),
        cfg.interval.to_string(),
        "--limit".into(),
        cfg.limit.to_string(),
        "--stdout".into(),
        "--json".into(),
    ];
    for m in &cfg.mention {
        let m = m.trim();
        if !m.is_empty() {
            args.push("--mention".into());
            args.push(m.into());
        }
    }
    for f in &cfg.from {
        let f = f.trim();
        if !f.is_empty() {
            args.push("--from".into());
            args.push(f.into());
        }
    }
    if let Some(p) = &cfg.secret_file {
        args.push("--secret-file".into());
        args.push(p.to_string_lossy().into_owned());
    }
    if let Some(p) = &cfg.ca_cert {
        args.push("--ca-cert".into());
        args.push(p.to_string_lossy().into_owned());
    }
    if let Some(p) = &cfg.watermark {
        args.push("--watermark".into());
        args.push(p.to_string_lossy().into_owned());
    }
    if let Some(p) = &cfg.inbox {
        args.push("--inbox".into());
        args.push(p.to_string_lossy().into_owned());
    }
    if cfg.once {
        args.push("--once".into());
    }
    args
}

pub fn build_nearpush_args(
    cfg: &OabsbRoomArgs,
    addr: &str,
    token_file: Option<&Path>,
    msg: &RoomMessage,
) -> Result<Vec<String>, String> {
    let mut args = vec![
        "--addr".into(),
        addr.into(),
    ];
    if let Some(p) = token_file {
        args.push("--token-file".into());
        args.push(p.to_string_lossy().into_owned());
    }
    args.extend([
        "send".into(),
        "--state".into(),
        "your_turn".into(),
        "--sender".into(),
        SENDER_NAME.into(),
        "--app".into(),
        APP_NAME.into(),
        "--session".into(),
        session_id(msg.id),
        "--title".into(),
        format_summary(&cfg.room, msg),
    ]);
    if let Some(base) = cfg.backlink_base.as_deref() {
        if !base.trim().is_empty() {
            args.push("--url".into());
            args.push(build_backlink(base, &cfg.room, msg.id)?);
        }
    }
    Ok(args)
}

#[derive(Debug, PartialEq, Eq)]
enum LineAction {
    Blank,
    Duplicate(u64),
    Emit(RoomMessage, Vec<String>),
}

fn plan_line(
    cfg: &OabsbRoomArgs,
    addr: &str,
    token_file: Option<&Path>,
    state: &BridgeState,
    line: &str,
) -> Result<LineAction, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(LineAction::Blank);
    }
    let msg: RoomMessage =
        serde_json::from_str(trimmed).map_err(|e| format!("invalid Room JSON line: {e}"))?;
    if state.should_skip(msg.id) {
        return Ok(LineAction::Duplicate(msg.id));
    }
    let args = build_nearpush_args(cfg, addr, token_file, &msg)?;
    Ok(LineAction::Emit(msg, args))
}

fn validate_args(cfg: &OabsbRoomArgs) -> Result<(), String> {
    if cfg.base.trim().is_empty() {
        return Err("--base (or SB_BASE) must not be empty".into());
    }
    if cfg.room.trim().is_empty() {
        return Err("--room (or SB_ROOM) must not be empty".into());
    }
    if cfg.mention.iter().all(|m| m.trim().is_empty()) {
        return Err("at least one non-empty --mention target is required".into());
    }
    if let Some(base) = cfg.backlink_base.as_deref() {
        if !base.trim().is_empty() {
            let _ = build_backlink(base, &cfg.room, 0)?;
        }
    }
    Ok(())
}

pub fn run(cfg: &OabsbRoomArgs, addr: &str, token_file: Option<&Path>) -> Result<(), String> {
    validate_args(cfg)?;
    let state_path = match &cfg.state_file {
        Some(p) => p.clone(),
        None => default_state_file(&cfg.room)?,
    };
    let mut state = BridgeState::load(&state_path)?;

    let sbcli_args = build_sbcli_args(cfg);
    let mut child = Command::new(&cfg.sbcli_cmd)
        .args(&sbcli_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("failed to start {}: {e}", cfg.sbcli_cmd))?;

    let stdout = child
        .stdout
        .take()
        .ok_or("failed to capture sbcli stdout")?;
    let reader = BufReader::new(stdout);

    for line_res in reader.lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(e) => {
                eprintln!("oabsb-room: error reading sbcli output: {e}");
                break;
            }
        };
        match plan_line(cfg, addr, token_file, &state, &line) {
            Ok(LineAction::Blank) => {}
            Ok(LineAction::Duplicate(id)) => {
                eprintln!("oabsb-room: skip duplicate {}", session_id(id));
            }
            Ok(LineAction::Emit(msg, args)) => {
                if cfg.dry_run {
                    println!(
                        "dry-run: {} {}",
                        cfg.nearpush_cmd,
                        args.join(" ")
                    );
                    continue;
                }
                let status = Command::new(&cfg.nearpush_cmd)
                    .args(&args)
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .status();
                match status {
                    Ok(s) if s.success() => {
                        state.record(msg.id);
                        if let Err(e) = state.save_atomic(&state_path) {
                            eprintln!(
                                "oabsb-room: sent {} but failed to persist state: {e}",
                                session_id(msg.id)
                            );
                        }
                    }
                    Ok(s) => {
                        eprintln!(
                            "oabsb-room: {} send failed for {} (exit {s}); state not advanced",
                            cfg.nearpush_cmd,
                            session_id(msg.id)
                        );
                    }
                    Err(e) => {
                        eprintln!(
                            "oabsb-room: failed to run {} for {}: {e}; state not advanced",
                            cfg.nearpush_cmd,
                            session_id(msg.id)
                        );
                    }
                }
            }
            Err(e) => {
                eprintln!("oabsb-room: skipping malformed line ({e})");
            }
        }
    }

    let exit = child
        .wait()
        .map_err(|e| format!("failed waiting for {}: {e}", cfg.sbcli_cmd))?;
    if !exit.success() {
        return Err(format!("{} exited with status {exit}", cfg.sbcli_cmd));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_cfg() -> OabsbRoomArgs {
        OabsbRoomArgs {
            base: "https://p1sb.tailnet.ts.net".into(),
            room: "oab-coord".into(),
            session: "nearpush-bridge".into(),
            mention: vec!["pahud".into()],
            from: vec![],
            secret_file: Some(PathBuf::from("/tmp/oab-coord.secret")),
            ca_cert: None,
            backlink_base: Some("https://room.example.ts.net".into()),
            sbcli_cmd: "sbcli".into(),
            nearpush_cmd: "nearpush".into(),
            state_file: None,
            watermark: None,
            inbox: None,
            wait: 25,
            interval: 1,
            limit: 100,
            once: false,
            dry_run: false,
        }
    }

    #[test]
    fn format_summary_strips_body_and_sanitizes_fields() {
        let raw = r#"{"id":42,"from":"ttmuse\n\t@owner","type":"question","body":"SUPER_SECRET_TOKEN_XYZ full private message body","ts":"2026-12-20T16:00:00Z"}"#;
        let msg: RoomMessage = serde_json::from_str(raw).unwrap();
        let summary = format_summary("oab-coord", &msg);
        assert_eq!(summary, "Room mention in oab-coord from ttmuse @owner");
        assert!(!summary.contains("SUPER_SECRET_TOKEN_XYZ"));
        assert!(!summary.contains("private message"));
        assert!(!summary.contains('\n'));
    }

    #[test]
    fn build_nearpush_args_sets_required_flags_and_excludes_body() {
        let cfg = sample_cfg();
        let raw = r#"{"id":99,"from":"alice","body":"confidential body sk-123456","ts":"2026-12-20T16:00:00Z"}"#;
        let msg: RoomMessage = serde_json::from_str(raw).unwrap();
        let args = build_nearpush_args(&cfg, "http://127.0.0.1:8787", Some(Path::new("/tok")), &msg).unwrap();

        assert_eq!(
            args,
            vec![
                "--addr",
                "http://127.0.0.1:8787",
                "--token-file",
                "/tok",
                "send",
                "--state",
                "your_turn",
                "--sender",
                "oabsb-room",
                "--app",
                "OABSB Room",
                "--session",
                "room#99",
                "--title",
                "Room mention in oab-coord from alice",
                "--url",
                "https://room.example.ts.net/rooms/oab-coord#msg-99",
            ]
        );
        assert!(!args.iter().any(|a| a == "--body"));
        assert!(!args.iter().any(|a| a.contains("confidential")));
        assert!(!args.iter().any(|a| a.contains("sk-123456")));
    }

    #[test]
    fn build_backlink_supports_templates_and_rejects_non_http() {
        assert_eq!(
            build_backlink("https://room.ts.net/", "agy-muse", 7).unwrap(),
            "https://room.ts.net/rooms/agy-muse#msg-7"
        );
        assert_eq!(
            build_backlink("https://room.ts.net/r/{room}?m={id}", "agy-muse", 7).unwrap(),
            "https://room.ts.net/r/agy-muse?m=7"
        );
        assert!(build_backlink("javascript:alert(1)", "agy-muse", 7).is_err());
    }

    #[test]
    fn build_sbcli_args_includes_mention_json_and_secret_file() {
        let mut cfg = sample_cfg();
        cfg.from = vec!["ttmuse".into()];
        cfg.once = true;
        let args = build_sbcli_args(&cfg);
        assert!(args.starts_with(&["poll".into()]));
        for pair in [
            ("--base", "https://p1sb.tailnet.ts.net"),
            ("--room", "oab-coord"),
            ("--session", "nearpush-bridge"),
            ("--mention", "pahud"),
            ("--from", "ttmuse"),
            ("--secret-file", "/tmp/oab-coord.secret"),
        ] {
            let pos = args.iter().position(|a| a == pair.0).expect(pair.0);
            assert_eq!(args[pos + 1], pair.1);
        }
        assert!(args.contains(&"--stdout".into()));
        assert!(args.contains(&"--json".into()));
        assert!(args.contains(&"--once".into()));
        assert!(!args.contains(&"--secret".into()));
    }

    #[test]
    fn dedupe_skips_seen_and_pruned_ids() {
        let mut state = BridgeState::default();
        assert!(!state.should_skip(1));
        state.record(10);
        assert!(state.should_skip(10));
        assert!(!state.should_skip(9));
        assert!(!state.should_skip(11));

        for id in 11..=(11 + MAX_SEEN_IDS as u64 + 5) {
            state.record(id);
        }
        assert!(state.seen_ids.len() <= MAX_SEEN_IDS);
        assert!(state.watermark_floor >= 10);
        assert!(state.should_skip(10));
        assert!(state.should_skip(state.watermark_floor));
        assert!(!state.should_skip(state.last_id + 1));
    }

    #[test]
    fn cursor_state_persists_atomically_across_reload() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state/oabsb-room.state.json");

        let empty = BridgeState::load(&path).unwrap();
        assert_eq!(empty, BridgeState::default());

        let mut state = BridgeState::default();
        state.record(101);
        state.record(105);
        state.save_atomic(&path).unwrap();

        let reloaded = BridgeState::load(&path).unwrap();
        assert_eq!(reloaded.last_id, 105);
        assert!(reloaded.should_skip(101));
        assert!(reloaded.should_skip(105));
        assert!(!reloaded.should_skip(106));
        assert_eq!(reloaded, state);

        // No leftover temp files.
        let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["oabsb-room.state.json"]);
    }

    #[test]
    fn plan_line_dedupes_and_ignores_body() {
        let cfg = sample_cfg();
        let mut state = BridgeState::default();
        state.record(50);

        let dup = r#"{"id":50,"from":"bob","body":"secret","ts":"2026-12-20T16:00:00Z"}"#;
        assert_eq!(
            plan_line(&cfg, "http://127.0.0.1:8787", None, &state, dup).unwrap(),
            LineAction::Duplicate(50)
        );

        let fresh = r#"{"id":51,"from":"bob","body":"SECRET_BODY_DO_NOT_LEAK","ts":"2026-12-20T16:01:00Z"}"#;
        match plan_line(&cfg, "http://127.0.0.1:8787", None, &state, fresh).unwrap() {
            LineAction::Emit(msg, args) => {
                assert_eq!(msg.id, 51);
                assert!(args.contains(&"room#51".into()));
                assert!(args.contains(&"your_turn".into()));
                assert!(args.contains(&"oabsb-room".into()));
                assert!(!args.iter().any(|a| a.contains("SECRET_BODY_DO_NOT_LEAK")));
            }
            other => panic!("expected Emit, got {other:?}"),
        }
        assert_eq!(
            plan_line(&cfg, "http://127.0.0.1:8787", None, &state, "   ").unwrap(),
            LineAction::Blank
        );
    }
}
