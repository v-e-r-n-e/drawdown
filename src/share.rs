//! `drawdown share`: sends your personal records to a public record board (docs/sharing.md).
//!
//! What can be sent is fixed by the types below: `Payload` and `PayloadEntry` hold a handle, the
//! drawdown version and, per record, an event id, a number, two dates, a class, provider ids and a
//! count of turns. Event ids, classes and provider ids are copied from fixed lists, never from the
//! records, so no text from the ledger can reach the board. There is no field for a project, path,
//! email, account, session, model or machine.
//!
//! The command prints the exact bytes before it sends them and asks first. It sends with the
//! system `curl`, started directly with its arguments (no shell); the body and the token travel in
//! curl's configuration on its standard input, so neither shows in the process list.

use crate::config::{data_dir, load_config, save_config};
use crate::providers::resolve_binary;
use crate::records::{self, RecordEntry, RecordValue, Records, CLASSES, EVENTS, PROVIDERS};
use anyhow::{anyhow, bail, Result};
use chrono::{NaiveDate, Utc};
use clap::Args;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const CLIENT: &str = concat!("drawdown/", env!("CARGO_PKG_VERSION"));
const TOKEN_FILE: &str = "share_token.json";
const RESERVED: [&str; 4] = ["admin", "api", "drawdown", "anonymous"];
/// Shown in a dry run when no handle has been chosen.
const PLACEHOLDER_HANDLE: &str = "your-handle";
const MAX_SECONDS: u32 = 20;

#[derive(Args, Debug, Clone, Default)]
pub struct ShareArgs {
    /// Your name on the board: 3 to 24 lowercase letters, digits, - or _ (remembered)
    #[arg(long, value_name = "NAME")]
    pub handle: Option<String>,
    /// Send only this record; repeat for more (all of them by default)
    #[arg(long = "event", value_name = "ID")]
    pub events: Vec<String>,
    /// The board's address, such as https://board.example (remembered)
    #[arg(long, value_name = "URL")]
    pub board: Option<String>,
    /// Print exactly what would be sent, and send nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Send without asking (needed when not on a terminal)
    #[arg(long)]
    pub yes: bool,
    /// Remove your handle and every record under it from the board
    #[arg(long)]
    pub delete: bool,
}

/// What `drawdown share` remembers in config.json.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ShareSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_url: Option<String>,
}

/* ---------------------------------------------------------------- payload */

/// Everything `drawdown share` sends. Nothing else can be added to it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Payload {
    v: u32,
    handle: String,
    client: &'static str,
    entries: Vec<PayloadEntry>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PayloadEntry {
    event: &'static str,
    value: PayloadValue,
    start: Day,
    end: Day,
    class: Option<&'static str>,
    providers: Vec<&'static str>,
    turns: u64,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
#[serde(untagged)]
enum PayloadValue {
    Count(u64),
    Amount(f64),
}

/// A date, sent as YYYY-MM-DD.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Day(NaiveDate);

impl Serialize for Day {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.0.format("%Y-%m-%d").to_string())
    }
}

fn fixed<'a>(list: &'a [&'static str], s: &str) -> Option<&'static str> {
    list.iter().copied().find(|x| *x == s)
}

fn payload_entry(e: &RecordEntry) -> Option<PayloadEntry> {
    let event = EVENTS.iter().map(|x| x.id).find(|id| *id == e.event)?;
    let value = match e.value {
        RecordValue::Count(n) if n > 0 => PayloadValue::Count(n),
        RecordValue::Amount(v) if v.is_finite() && v > 0.0 => PayloadValue::Amount(v),
        _ => return None,
    };
    let date = |s: &str| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().map(Day);
    let class = match &e.class {
        Some(c) => Some(fixed(&CLASSES, c)?),
        None => None,
    };
    if (event == "return_month") != class.is_some() {
        return None;
    }
    let mut providers: Vec<&'static str> = e.providers.iter().filter_map(|p| fixed(&PROVIDERS, p)).collect();
    providers.sort();
    providers.dedup();
    if providers.is_empty() {
        return None;
    }
    Some(PayloadEntry {
        event,
        value,
        start: date(&e.start)?,
        end: date(&e.end)?,
        class,
        providers,
        turns: e.turns,
    })
}

/// The payload for these records: every record, or the events asked for. Fails on an event id
/// drawdown does not know; an event with no record yet is left out and named in the second value.
pub fn build_payload(r: &Records, handle: &str, only: &[String]) -> Result<(Payload, Vec<&'static str>)> {
    for id in only {
        if records::event(id).is_none() {
            let ids: Vec<&str> = EVENTS.iter().map(|e| e.id).collect();
            bail!("drawdown has no record called \"{}\". The records are: {}.", printable(id, 40), ids.join(", "));
        }
    }
    let wanted = |id: &str| only.is_empty() || only.iter().any(|o| o == id);
    let entries: Vec<PayloadEntry> = r
        .entries
        .iter()
        .filter(|e| wanted(&e.event))
        .filter_map(payload_entry)
        .collect();
    let missing = EVENTS
        .iter()
        .map(|e| e.id)
        .filter(|id| !only.is_empty() && wanted(id) && !entries.iter().any(|x| x.event == *id))
        .collect();
    Ok((Payload { v: 1, handle: handle.to_string(), client: CLIENT, entries }, missing))
}

/// The exact bytes sent.
pub fn body(p: &Payload) -> String {
    serde_json::to_string_pretty(p).unwrap_or_default()
}

/* ------------------------------------------------------------- checks */

pub fn check_handle(h: &str) -> Result<()> {
    let ok_chars = h.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-');
    let first_ok = h.bytes().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if !(3..=24).contains(&h.len()) || !ok_chars || !first_ok {
        bail!(
            "\"{}\" cannot be a handle: use 3 to 24 lowercase letters, digits, - or _, starting with a letter or digit.",
            printable(h, 40)
        );
    }
    if RESERVED.contains(&h) {
        bail!("\"{h}\" is kept by the board for itself; choose another handle with --handle.");
    }
    Ok(())
}

/// The board's address without a trailing slash. Only https, or http to this machine.
pub fn check_board(url: &str) -> Result<String> {
    let url = url.trim().trim_end_matches('/');
    let bad = || {
        anyhow!(
            "\"{}\" is not a board address drawdown will send to: use https://host (or http://127.0.0.1:PORT for a board on this machine), with no user name, query or spaces.",
            printable(url, 80)
        )
    };
    let (scheme, rest) = url.split_once("://").ok_or_else(bad)?;
    let host_port = rest.split('/').next().unwrap_or("");
    let allowed_chars = |c: char| c.is_ascii_alphanumeric() || "-._~/:[]%".contains(c);
    if host_port.is_empty() || !rest.chars().all(allowed_chars) {
        return Err(bad());
    }
    let host = if host_port.starts_with('[') {
        host_port.split(']').next().map(|h| format!("{h}]")).unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or("").to_string()
    };
    match scheme {
        "https" => Ok(url.to_string()),
        "http" if is_loopback(&host) => Ok(url.to_string()),
        "http" => bail!(
            "drawdown sends records only over https, except to a board on this machine; use https://{}.",
            printable(rest, 80)
        ),
        _ => Err(bad()),
    }
}

fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// Board text made safe to print: no control characters, at most `max` characters.
fn printable(s: &str, max: usize) -> String {
    let mut out: String = s.chars().filter(|c| !c.is_control()).take(max).collect();
    if s.chars().filter(|c| !c.is_control()).count() > max {
        out.push('…');
    }
    out
}

/* ------------------------------------------------------------ the token */

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TokenFile {
    #[serde(default)]
    tokens: Vec<StoredToken>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredToken {
    board: String,
    handle: String,
    token: String,
    claimed_at: String,
}

pub fn token_path() -> PathBuf {
    data_dir().join(TOKEN_FILE)
}

/// Tokens are URL-safe text; anything else is refused rather than stored or sent.
fn valid_token(t: &str) -> bool {
    (16..=256).contains(&t.len()) && t.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.~".contains(&c))
}

fn read_tokens(path: &Path) -> TokenFile {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn load_token(path: &Path, board: &str, handle: &str) -> Option<String> {
    read_tokens(path)
        .tokens
        .into_iter()
        .find(|t| t.board == board && t.handle == handle && valid_token(&t.token))
        .map(|t| t.token)
}

/// Writes the token file readable by its owner only.
fn write_tokens(path: &Path, file: &TokenFile) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(file)?)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn store_token(path: &Path, board: &str, handle: &str, token: &str) -> Result<()> {
    let mut file = read_tokens(path);
    file.tokens.retain(|t| !(t.board == board && t.handle == handle));
    file.tokens.push(StoredToken {
        board: board.to_string(),
        handle: handle.to_string(),
        token: token.to_string(),
        claimed_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    });
    write_tokens(path, &file)
}

fn forget_token(path: &Path, board: &str, handle: &str) -> Result<()> {
    let mut file = read_tokens(path);
    let before = file.tokens.len();
    file.tokens.retain(|t| !(t.board == board && t.handle == handle));
    if file.tokens.len() != before {
        write_tokens(path, &file)?;
    }
    Ok(())
}

/* ----------------------------------------------------------------- curl */

/// One request to the board.
pub struct Request<'a> {
    pub method: &'static str,
    pub url: String,
    pub token: Option<&'a str>,
    pub body: Option<&'a str>,
}

/// The board's answer: HTTP status and body.
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub body: String,
}

/// A request that went wrong before the board answered, as the sentence to show.
#[derive(Debug, PartialEq)]
pub struct Failure(pub String);

/// A value for curl's configuration format: in double quotes, with \\ \" \n \r \t escaped.
fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// curl's configuration for one request, given on its standard input.
pub fn curl_config(req: &Request) -> String {
    let mut lines = vec![
        "silent".to_string(),
        "show-error".to_string(),
        format!("max-time = {MAX_SECONDS}"),
        "connect-timeout = 10".to_string(),
        "proto = \"=https,http\"".to_string(),
        "max-filesize = 1048576".to_string(),
        format!("request = {}", quoted(req.method)),
        format!("url = {}", quoted(&req.url)),
        format!("user-agent = {}", quoted(CLIENT)),
        "header = \"Accept: application/json\"".to_string(),
        format!("write-out = {}", quoted("\n%{http_code}")),
    ];
    if let Some(host) = req.url.split("://").nth(1).and_then(|r| r.split(['/', ':']).next()) {
        if is_loopback(host) || req.url.contains("://[::1]") {
            // A proxy could not reach this machine's own ports anyway.
            lines.push("noproxy = \"*\"".to_string());
        }
    }
    if let Some(t) = req.token {
        lines.push(format!("header = {}", quoted(&format!("Authorization: Bearer {t}"))));
    }
    if let Some(b) = req.body {
        lines.push("header = \"Content-Type: application/json\"".to_string());
        lines.push(format!("data-binary = {}", quoted(b)));
    }
    lines.join("\n") + "\n"
}

pub const NO_CURL: &str =
    "drawdown sends records with the system curl, and none was found on PATH. Install curl, then run this again; nothing was sent.";

/// Sends one request with the curl at `curl`.
pub fn send(curl: Option<&Path>, req: &Request) -> std::result::Result<Answer, Failure> {
    let Some(curl) = curl else {
        return Err(Failure(NO_CURL.into()));
    };
    // -q first: ignore any ~/.curlrc. -K -: everything else, including the body and the token,
    // comes on standard input.
    let child = Command::new(curl)
        .args(["-q", "-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => return Err(Failure(format!("Could not start curl at {} ({e}); nothing was sent.", curl.display()))),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(curl_config(req).as_bytes());
    }
    let out = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => return Err(Failure(format!("curl stopped unexpectedly ({e}); the board may or may not have received anything."))),
    };
    // "curl: (7) Failed to connect to ..." becomes "Failed to connect to ...".
    let stderr = String::from_utf8_lossy(&out.stderr);
    let msg = stderr.trim().trim_start_matches("curl: ");
    let msg = match msg.strip_prefix('(').and_then(|m| m.split_once(") ")) {
        Some((code, rest)) if code.bytes().all(|c| c.is_ascii_digit()) => rest,
        _ => msg,
    };
    let err = printable(msg, 160);
    let host = req.url.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or("");
    match out.status.code() {
        Some(0) => {}
        Some(28) => {
            return Err(Failure(format!(
                "The board at {host} did not answer within {MAX_SECONDS} seconds, so it may or may not have received the request. Running the same command again is safe."
            )))
        }
        Some(52 | 55 | 56) => {
            return Err(Failure(format!(
                "The connection to {host} broke before the board answered ({err}), so it may or may not have received the request. Running the same command again is safe."
            )))
        }
        Some(5 | 6 | 7 | 35 | 51 | 53 | 54 | 58 | 59 | 60 | 77 | 83 | 90 | 91) => {
            return Err(Failure(format!(
                "Could not reach the board at {host} ({err}). Nothing was sent; check the address and your connection, then try again."
            )))
        }
        code => {
            return Err(Failure(format!(
                "curl failed{} ({err}); nothing is known to have been sent. Try again, and check the board address if it keeps failing.",
                code.map(|c| format!(" with exit code {c}")).unwrap_or_default()
            )))
        }
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let (body, code) = text.rsplit_once('\n').unwrap_or(("", text.as_str()));
    let status = code.trim().parse().unwrap_or(0);
    Ok(Answer { status, body: body.to_string() })
}

/* --------------------------------------------------------- the answers */

#[derive(Debug, Deserialize)]
struct SubmitAnswer {
    ok: bool,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    accepted: Vec<Accepted>,
    #[serde(default)]
    rejected: Vec<Rejected>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Accepted {
    pub event: String,
    #[serde(default)]
    pub value: Option<f64>,
    #[serde(default)]
    pub class: Option<String>,
    #[serde(default)]
    pub rank: Option<u64>,
    #[serde(default)]
    pub improved: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Rejected {
    pub event: String,
    #[serde(default)]
    pub reason: String,
}

/// The outcome of a submit, as `drawdown share --json` prints it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Sent {
    pub board: String,
    pub handle: String,
    /// True when this submit claimed the handle and its token was stored
    pub claimed: bool,
    pub accepted: Vec<Accepted>,
    pub rejected: Vec<Rejected>,
}

fn error_field(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v.get("error").and_then(Value::as_str).map(|s| printable(s, 120))
}

fn not_understood(board: &str, status: u16) -> String {
    format!(
        "The answer from {board} (HTTP {status}) is not one drawdown understands. Check that the address is a drawdown record board; it may or may not have stored the records."
    )
}

/// Reads the board's answer to a submit. Stores a new token before anything else is done with it.
pub fn read_submit(
    answer: &Answer,
    board: &str,
    handle: &str,
    sent_token: bool,
    tokens: &Path,
) -> std::result::Result<Sent, Failure> {
    match answer.status {
        200 | 201 => {}
        401 if !sent_token => {
            return Err(Failure(format!(
                "The handle {handle} is taken on this board, and this machine has no token for it. If it is yours, copy {TOKEN_FILE} from the machine that claimed it into {}; otherwise choose another handle with --handle.",
                data_dir().display()
            )))
        }
        401 | 403 => {
            return Err(Failure(format!(
                "The board did not accept the token stored for {handle} in {}. If the handle was removed from the board, delete that entry from the file and share again to claim it afresh; otherwise choose another handle with --handle.",
                tokens.display()
            )))
        }
        400 | 413 | 422 => {
            return Err(Failure(format!(
                "The board refused the records ({}), and stored nothing. This is a fault in drawdown or the board, not in your data; please report it with the output of --dry-run.",
                error_field(&answer.body).unwrap_or_else(|| format!("HTTP {}", answer.status))
            )))
        }
        429 => {
            return Err(Failure(
                "The board is limiting how often it accepts records from you and stored nothing this time. Try again later.".into(),
            ))
        }
        s @ 500..=599 => {
            return Err(Failure(format!(
                "The board had an error of its own (HTTP {s}) and may not have stored the records. Try again later; sending the same records twice is safe."
            )))
        }
        s => return Err(Failure(not_understood(board, s))),
    }
    let parsed: SubmitAnswer = serde_json::from_str(&answer.body).map_err(|_| Failure(not_understood(board, answer.status)))?;
    if !parsed.ok {
        return Err(Failure(not_understood(board, answer.status)));
    }
    let mut claimed = false;
    if let Some(t) = parsed.token.as_deref() {
        if !valid_token(t) {
            return Err(Failure(format!(
                "The board sent back a token drawdown will not store, so the handle {handle} may now be claimed without a way to prove it is yours. Check the board address; if it is right, report this to the board's operator."
            )));
        }
        if let Err(e) = store_token(tokens, board, handle, t) {
            return Err(Failure(format!(
                "The board accepted the records and sent the token that proves {handle} is yours, but drawdown could not save it to {} ({e}). Without it you cannot send again as {handle}; fix the folder's permissions and contact the board's operator.",
                tokens.display()
            )));
        }
        claimed = true;
    }
    let clean = |a: Accepted| Accepted {
        event: printable(&a.event, 40),
        class: a.class.map(|c| printable(&c, 20)),
        ..a
    };
    Ok(Sent {
        board: board.to_string(),
        handle: handle.to_string(),
        claimed,
        accepted: parsed.accepted.into_iter().map(clean).collect(),
        rejected: parsed
            .rejected
            .into_iter()
            .map(|r| Rejected { event: printable(&r.event, 40), reason: printable(&r.reason, 160) })
            .collect(),
    })
}

/// Reads the board's answer to a delete. Forgets the token when the handle is gone.
pub fn read_delete(answer: &Answer, board: &str, handle: &str, tokens: &Path) -> std::result::Result<String, Failure> {
    match answer.status {
        200 | 204 => {
            let _ = forget_token(tokens, board, handle);
            Ok(format!("Removed {handle} and every record under it from {board}, and its token from this machine."))
        }
        404 => {
            let _ = forget_token(tokens, board, handle);
            Ok(format!("{handle} is not on {board}, so there was nothing to remove. Its token is removed from this machine."))
        }
        401 | 403 => Err(Failure(format!(
            "The board did not accept the token stored for {handle} in {}, so nothing was removed. If you copied the file from another machine, check it is the right one.",
            tokens.display()
        ))),
        429 => Err(Failure("The board is limiting requests from you and removed nothing this time. Try again later.".into())),
        s @ 500..=599 => Err(Failure(format!("The board had an error of its own (HTTP {s}) and may not have removed {handle}. Try again later."))),
        s => Err(Failure(not_understood(board, s))),
    }
}

/* ------------------------------------------------------------ the command */

/// What the printed payload holds, in one sentence.
pub const CONTENTS: &str = "This holds your handle, the drawdown version and, for each record, its number, first and last day, class, the providers behind it and how many turns; no project, folder, path, email, account, session, model or machine name, and your token travels separately in a request header.";

fn no_board() -> String {
    "No public board is configured. Pass --board URL to send to one (it is remembered), or --dry-run to see what would be sent.".into()
}

fn ask(question: &str) -> bool {
    eprint!("{question} [y/N] ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

pub const NOT_A_TERMINAL: &str = "Not sending: drawdown can only ask before sending on a terminal. Run it again with --yes to send without asking, or with --dry-run to only print what would be sent.";
pub const NOT_A_TERMINAL_DELETE: &str = "Not removing anything: drawdown can only ask before removing a handle on a terminal. Run it again with --yes to remove it without asking.";

/// Whether drawdown may go ahead: asks on a terminal, refuses elsewhere without --yes.
fn confirmed(args: &ShareArgs, question: &str) -> Result<bool> {
    if args.yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        bail!("{}", if args.delete { NOT_A_TERMINAL_DELETE } else { NOT_A_TERMINAL });
    }
    Ok(ask(question))
}

pub fn run(config: Option<&Path>, args: ShareArgs, json: bool) -> Result<()> {
    let (mut cfg, cfg_path, _) = load_config(config)?;
    let saved = cfg.share.clone().unwrap_or_default();
    let handle = args.handle.clone().or(saved.handle.clone());
    if let Some(h) = &handle {
        check_handle(h)?;
    }
    let board = match args.board.as_deref().or(saved.board_url.as_deref()) {
        Some(b) => Some(check_board(b)?),
        None => None,
    };
    let tokens = token_path();

    if args.delete {
        let Some(handle) = handle else {
            bail!("Name the handle to remove with --handle NAME.");
        };
        let Some(board) = board else {
            bail!("{}", no_board());
        };
        let url = format!("{board}/api/handle/{handle}");
        let Some(token) = load_token(&tokens, &board, &handle) else {
            bail!(
                "There is no token for {handle} on {board} in {}, so drawdown cannot prove the handle is yours. Copy {TOKEN_FILE} from the machine that claimed it, then run this again.",
                tokens.display()
            );
        };
        if args.dry_run {
            println!("Would send DELETE {url} with the token stored for {handle}, and nothing else. Nothing was sent.");
            return Ok(());
        }
        let curl = resolve_binary("curl", None);
        if curl.is_none() {
            bail!("{NO_CURL}");
        }
        if !confirmed(&args, &format!("Remove {handle} and every record under it from {board}?"))? {
            println!("Nothing was removed.");
            return Ok(());
        }
        let answer = send(curl.as_deref(), &Request { method: "DELETE", url, token: Some(&token), body: None }).map_err(|f| anyhow!(f.0))?;
        let said = read_delete(&answer, &board, &handle, &tokens).map_err(|f| anyhow!(f.0))?;
        if cfg.share.as_ref().and_then(|s| s.handle.as_deref()) == Some(handle.as_str()) {
            cfg.share = Some(ShareSettings { handle: None, board_url: Some(board.clone()) });
            save_config(&cfg, &cfg_path)?;
        }
        if json {
            println!("{}", serde_json::json!({"removed": true, "board": board, "handle": handle, "message": said}));
        } else {
            println!("{said}");
        }
        return Ok(());
    }

    if handle.is_none() && !args.dry_run {
        bail!("Choose a handle with --handle NAME: 3 to 24 lowercase letters, digits, - or _, starting with a letter or digit. It is remembered for next time.");
    }
    if board.is_none() && !args.dry_run {
        bail!("{}", no_board());
    }
    let records = records::from_config(config)?;
    let shown_handle = handle.clone().unwrap_or_else(|| PLACEHOLDER_HANDLE.to_string());
    let (payload, missing) = build_payload(&records, &shown_handle, &args.events)?;
    let bytes = body(&payload);

    if json && args.dry_run {
        println!("{bytes}");
        return Ok(());
    }
    let destination = board.as_deref().map(|b| format!(" to {b}/api/submit")).unwrap_or_default();
    println!("{} would be sent{destination}, exactly these {} bytes:\n", plural(payload.entries.len(), "record"), bytes.len());
    println!("{bytes}\n");
    println!("{CONTENTS}");
    for id in &missing {
        println!("{id}: no record yet, so it is not included.");
    }
    if handle.is_none() {
        println!("No handle is chosen yet, so \"{PLACEHOLDER_HANDLE}\" stands in for it; choose one with --handle NAME.");
    }
    if args.dry_run {
        if board.is_none() {
            println!("No public board is configured yet; pass --board URL to choose one (it is remembered).");
        }
        println!("Dry run: nothing was sent.");
        return Ok(());
    }
    let (Some(handle), Some(board)) = (handle, board) else {
        unreachable!("checked above");
    };
    if payload.entries.is_empty() {
        bail!("There are no records to send yet; `drawdown records` shows what each one needs.");
    }
    let curl = resolve_binary("curl", None);
    if curl.is_none() {
        bail!("{NO_CURL}");
    }
    let token = load_token(&tokens, &board, &handle);
    let question = format!(
        "Send {} to {board} as {handle}?{}",
        plural(payload.entries.len(), "record"),
        if token.is_none() { " This claims the handle if it is free." } else { "" }
    );
    if !confirmed(&args, &question)? {
        println!("Nothing was sent.");
        return Ok(());
    }
    let req = Request { method: "POST", url: format!("{board}/api/submit"), token: token.as_deref(), body: Some(&bytes) };
    let answer = send(curl.as_deref(), &req).map_err(|f| anyhow!(f.0))?;
    let sent = read_submit(&answer, &board, &handle, token.is_some(), &tokens).map_err(|f| anyhow!(f.0))?;
    cfg.share = Some(ShareSettings { handle: Some(handle.clone()), board_url: Some(board.clone()) });
    save_config(&cfg, &cfg_path)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&sent)?);
    } else {
        print!("{}", render_sent(&sent, &tokens));
    }
    Ok(())
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

pub fn render_sent(s: &Sent, tokens: &Path) -> String {
    let mut out = format!("\nSent to {} as {}.\n", s.board, s.handle);
    if s.claimed {
        out.push_str(&format!(
            "The handle is now yours. Its token is saved in {}; keep that file, because it is the only proof the handle is yours.\n",
            tokens.display()
        ));
    }
    for a in &s.accepted {
        let ev = records::event(&a.event);
        let title = ev.map(|e| e.title).unwrap_or(a.event.as_str());
        let value = match (ev, a.value) {
            (Some(e), Some(v)) => {
                let rv = if v.fract() == 0.0 && v >= 0.0 && e.unit != "usd" && e.unit != "ratio" && e.unit != "percent" {
                    RecordValue::Count(v as u64)
                } else {
                    RecordValue::Amount(v)
                };
                records::value_text(e.unit, rv)
            }
            _ => String::new(),
        };
        let rank = a.rank.map(|r| format!("rank {r}")).unwrap_or_else(|| "unranked".into());
        let note = match a.improved {
            Some(false) => ", your earlier entry is as high or higher and stands",
            _ => "",
        };
        out.push_str(&format!("  {title:<44}{value:>26}   {rank}{note}\n"));
    }
    for r in &s.rejected {
        let title = records::event(&r.event).map(|e| e.title).unwrap_or(r.event.as_str());
        out.push_str(&format!("  {title:<44}not accepted: {}\n", r.reason));
    }
    out
}

/* ------------------------------------------------------------------ tests */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::records::{Absent, PeriodFigure, TodayFigure};
    use std::io::Read;
    use std::net::TcpListener;

    const SECRETS: [&str; 7] = [
        "/home/u/secret-project",
        "a@example.com",
        "Work laptop",
        "0d9c1e2f-session",
        "claude-sonnet-4-6",
        "machine-name",
        "Secret label",
    ];

    /// A records value with every field filled, and the private strings planted wherever text fits.
    fn full_records() -> Records {
        let period = |v| PeriodFigure { value: v, start: "2026-11-01".into(), end: "2026-11-01".into(), turns: 3 };
        let mut entries: Vec<RecordEntry> = EVENTS
            .iter()
            .map(|e| RecordEntry {
                event: e.id.into(),
                title: format!("{} {}", e.title, SECRETS.join(" ")),
                unit: e.unit.into(),
                value: if e.unit == "tokens" || e.unit == "turns" || e.unit == "days" {
                    RecordValue::Count(18_234_567)
                } else {
                    RecordValue::Amount(412.37)
                },
                start: "2026-11-14".into(),
                end: "2026-11-14".into(),
                class: (e.id == "return_month").then(|| "to-200".into()),
                providers: vec!["claude".into(), "codex".into(), SECRETS[1].into(), SECRETS[0].into()],
                turns: 5123,
                today: Some(TodayFigure { value: RecordValue::Count(7), turns: 2, rank: Some(4) }),
                best_30d: Some(period(RecordValue::Count(9))),
                current: Some(period(RecordValue::Count(5))),
            })
            .collect();
        // An entry with an event, class and provider drawdown does not know is dropped.
        entries.push(RecordEntry {
            event: SECRETS[3].into(),
            title: SECRETS[2].into(),
            unit: "tokens".into(),
            value: RecordValue::Count(1),
            start: "2026-11-14".into(),
            end: "2026-11-14".into(),
            class: Some(SECRETS[6].into()),
            providers: vec![SECRETS[4].into()],
            turns: 1,
            today: None,
            best_30d: None,
            current: None,
        });
        Records {
            version: 1,
            as_of: "2026-11-14T12:00:00Z".into(),
            today: "2026-11-14".into(),
            first_day: Some("2026-01-01".into()),
            entries,
            absent: vec![Absent { event: "quota_used".into(), reason: SECRETS.join(" ") }],
        }
    }

    fn keys(v: &Value) -> Vec<String> {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    }

    #[test]
    fn the_payload_holds_only_the_contracts_keys_and_none_of_the_private_text() {
        let (p, missing) = build_payload(&full_records(), "a-name", &[]).unwrap();
        assert!(missing.is_empty());
        let text = body(&p);
        for s in SECRETS {
            assert!(!text.contains(s), "{s} leaked into {text}");
        }
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(keys(&v), ["client", "entries", "handle", "v"]);
        assert_eq!(v["v"], 1);
        assert_eq!(v["handle"], "a-name");
        assert_eq!(v["client"], CLIENT);
        let entries = v["entries"].as_array().unwrap();
        assert_eq!(entries.len(), EVENTS.len(), "every known event, and not the unknown one");
        for e in entries {
            assert_eq!(keys(e), ["class", "end", "event", "providers", "start", "turns", "value"]);
            assert!(EVENTS.iter().any(|x| x.id == e["event"]));
            assert_eq!(e["providers"], serde_json::json!(["claude", "codex"]));
            assert_eq!(e["turns"], 5123);
            assert_eq!(e["start"], "2026-11-14");
            if e["event"] == "return_month" {
                assert_eq!(e["class"], "to-200");
            } else {
                assert!(e["class"].is_null());
            }
        }
        assert_eq!(entries[0]["value"], serde_json::json!(18234567));
        assert_eq!(entries[3]["value"], serde_json::json!(412.37));
    }

    #[test]
    fn the_payload_matches_the_contracts_example_byte_for_byte() {
        let mut r = full_records();
        r.entries.truncate(1);
        r.entries[0].providers = vec!["codex".into(), "claude".into()];
        let (p, _) = build_payload(&r, "a-name", &[]).unwrap();
        let expected = format!(
            "{{\n  \"v\": 1,\n  \"handle\": \"a-name\",\n  \"client\": \"{CLIENT}\",\n  \"entries\": [\n    {{\n      \"event\": \"output_day\",\n      \"value\": 18234567,\n      \"start\": \"2026-11-14\",\n      \"end\": \"2026-11-14\",\n      \"class\": null,\n      \"providers\": [\n        \"claude\",\n        \"codex\"\n      ],\n      \"turns\": 5123\n    }}\n  ]\n}}"
        );
        assert_eq!(body(&p), expected);
    }

    #[test]
    fn events_can_be_chosen_and_an_unknown_one_is_refused() {
        let mut r = full_records();
        r.entries.retain(|e| e.event != "quota_used");
        let only = vec!["output_day".to_string(), "quota_used".to_string()];
        let (p, missing) = build_payload(&r, "a-name", &only).unwrap();
        assert_eq!(p.entries.len(), 1);
        assert_eq!(missing, vec!["quota_used"]);
        let err = build_payload(&r, "a-name", &["fastest".to_string()]).unwrap_err().to_string();
        assert!(err.starts_with("drawdown has no record called \"fastest\""), "{err}");
    }

    #[test]
    fn handles_follow_the_boards_rule() {
        for ok in ["a-name", "abc", "x_1", "0day", "abcdefghijklmnopqrstuvwx"] {
            assert!(check_handle(ok).is_ok(), "{ok}");
        }
        for bad in ["ab", "-abc", "_abc", "ABC", "a name", "abcdefghijklmnopqrstuvwxy", "名前名前", "a@b.c", ""] {
            assert!(check_handle(bad).is_err(), "{bad}");
        }
        for reserved in RESERVED {
            assert!(check_handle(reserved).unwrap_err().to_string().contains("kept by the board"));
        }
    }

    #[test]
    fn boards_are_https_or_this_machine() {
        assert_eq!(check_board("https://board.example/").unwrap(), "https://board.example");
        assert_eq!(check_board("https://board.example:8443/records").unwrap(), "https://board.example:8443/records");
        assert_eq!(check_board("http://127.0.0.1:7762").unwrap(), "http://127.0.0.1:7762");
        assert_eq!(check_board("http://localhost:7762/").unwrap(), "http://localhost:7762");
        assert_eq!(check_board("http://[::1]:7762").unwrap(), "http://[::1]:7762");
        assert!(check_board("http://board.example").unwrap_err().to_string().contains("only over https"));
        for bad in [
            "board.example",
            "ftp://board.example",
            "https://user:pw@board.example",
            "https://board.example/?q=1",
            "https://board.example/a b",
            "https://board.example/\"\nurl = \"http://elsewhere",
            "file:///etc/passwd",
            "https://",
        ] {
            assert!(check_board(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn curl_gets_everything_on_stdin_with_the_body_quoted_exactly() {
        let body = "{\n  \"a\": \"x\\\\y\"\t\r\n}";
        let req = Request { method: "POST", url: "https://board.example/api/submit".into(), token: Some("tok_0123456789abcdef"), body: Some(body) };
        let cfg = curl_config(&req);
        assert!(cfg.contains("data-binary = \"{\\n  \\\"a\\\": \\\"x\\\\\\\\y\\\"\\t\\r\\n}\"\n"), "{cfg}");
        assert!(cfg.contains("header = \"Authorization: Bearer tok_0123456789abcdef\"\n"));
        assert!(cfg.contains("proto = \"=https,http\"\n"));
        assert!(!cfg.contains("location"), "redirects are never followed");
        assert!(!cfg.contains("noproxy"));
        let local = Request { method: "DELETE", url: "http://127.0.0.1:7763/api/handle/a-name".into(), token: None, body: None };
        let cfg = curl_config(&local);
        assert!(cfg.contains("noproxy = \"*\"\n"));
        assert!(!cfg.contains("Authorization"));
        assert!(!cfg.contains("data-binary"));
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("drawdown-share-{name}-{}-{}", std::process::id(), Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tokens_are_kept_per_board_and_handle_readable_by_the_owner_only() {
        let dir = temp("tokens");
        let path = dir.join(TOKEN_FILE);
        store_token(&path, "https://a.example", "a-name", "tok_aaaaaaaaaaaaaaaa").unwrap();
        store_token(&path, "https://b.example", "a-name", "tok_bbbbbbbbbbbbbbbb").unwrap();
        store_token(&path, "https://a.example", "a-name", "tok_cccccccccccccccc").unwrap();
        assert_eq!(load_token(&path, "https://a.example", "a-name").as_deref(), Some("tok_cccccccccccccccc"));
        assert_eq!(load_token(&path, "https://b.example", "a-name").as_deref(), Some("tok_bbbbbbbbbbbbbbbb"));
        assert_eq!(load_token(&path, "https://a.example", "other"), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        forget_token(&path, "https://a.example", "a-name").unwrap();
        assert_eq!(load_token(&path, "https://a.example", "a-name"), None);
        assert!(load_token(&path, "https://b.example", "a-name").is_some());
        assert!(!valid_token("short"));
        assert!(!valid_token("tok with spaces and more"));
        assert!(!valid_token("tok\"\nurl=http://x.example"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A stand-in board on 127.0.0.1:7763 that answers each request with the next canned answer
    /// and hands back what it was sent.
    fn stand_in(answers: Vec<(u16, String)>) -> Option<(std::thread::JoinHandle<Vec<String>>, String)> {
        let listener = TcpListener::bind("127.0.0.1:7763").ok()?;
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in answers {
                let Ok((mut s, _)) = listener.accept() else {
                    break;
                };
                s.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = s.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text[..end]
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                seen.push(String::from_utf8_lossy(&buf).into_owned());
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(reply.as_bytes());
            }
            seen
        });
        Some((handle, "http://127.0.0.1:7763".into()))
    }

    #[test]
    fn a_round_trip_with_a_stand_in_board_on_this_machine() {
        let Some(curl) = resolve_binary("curl", None) else {
            eprintln!("no curl here; the round trip is not tested");
            return;
        };
        let dir = temp("round-trip");
        let tokens = dir.join(TOKEN_FILE);
        let token = "tok_0123456789abcdefABCDEF";
        let answers = vec![
            (200, format!("{{\"ok\":true,\"handle\":\"a-name\",\"token\":\"{token}\",\"accepted\":[{{\"event\":\"output_day\",\"value\":18234567,\"rank\":3,\"improved\":true}}],\"rejected\":[{{\"event\":\"quota_used\",\"reason\":\"needs four windows\\u001b[31m\"}}]}}")),
            (200, "{\"ok\":true,\"handle\":\"a-name\",\"accepted\":[{\"event\":\"output_day\",\"value\":18234567,\"rank\":3,\"improved\":false}],\"rejected\":[]}".into()),
            (401, "{\"ok\":false,\"error\":\"handle_taken\"}".into()),
            (400, "{\"ok\":false,\"error\":\"entries[0].start\"}".into()),
            (503, "busy".into()),
            (200, "<html>not a board</html>".into()),
            (200, "{\"ok\":true}".into()),
        ];
        let Some((server, board)) = stand_in(answers) else {
            eprintln!("port 7763 is in use; the round trip is not tested");
            return;
        };
        let (p, _) = build_payload(&full_records(), "a-name", &["output_day".to_string()]).unwrap();
        let bytes = body(&p);
        let submit = |tok: Option<&str>| {
            send(Some(&curl), &Request { method: "POST", url: format!("{board}/api/submit"), token: tok, body: Some(&bytes) })
        };

        // First submit claims the handle: the token is stored, control characters are removed.
        let a = submit(None).unwrap();
        let sent = read_submit(&a, &board, "a-name", false, &tokens).unwrap();
        assert!(sent.claimed);
        assert_eq!(sent.accepted[0].rank, Some(3));
        assert_eq!(sent.rejected[0].reason, "needs four windows[31m");
        assert_eq!(load_token(&tokens, &board, "a-name").as_deref(), Some(token));
        let shown = render_sent(&sent, &tokens);
        assert!(shown.contains("18,234,567 tokens   rank 3\n"), "{shown}");

        // Then the stored token goes along; a lower value is reported as standing.
        let a = submit(Some(token)).unwrap();
        let sent = read_submit(&a, &board, "a-name", true, &tokens).unwrap();
        assert!(!sent.claimed);
        assert!(render_sent(&sent, &tokens).contains("your earlier entry is as high or higher and stands"));

        // Taken handle, no token here.
        let a = submit(None).unwrap();
        let e = read_submit(&a, &board, "b-name", false, &tokens).unwrap_err().0;
        assert!(e.starts_with("The handle b-name is taken on this board, and this machine has no token for it."), "{e}");
        // Bad body.
        let a = submit(Some(token)).unwrap();
        let e = read_submit(&a, &board, "a-name", true, &tokens).unwrap_err().0;
        assert!(e.starts_with("The board refused the records (entries[0].start)"), "{e}");
        // Server error.
        let a = submit(Some(token)).unwrap();
        assert!(read_submit(&a, &board, "a-name", true, &tokens).unwrap_err().0.contains("HTTP 503"));
        // Not a board.
        let a = submit(Some(token)).unwrap();
        assert!(read_submit(&a, &board, "a-name", true, &tokens).unwrap_err().0.contains("not one drawdown understands"));
        // Delete.
        let a = send(Some(&curl), &Request { method: "DELETE", url: format!("{board}/api/handle/a-name"), token: Some(token), body: None }).unwrap();
        assert!(read_delete(&a, &board, "a-name", &tokens).unwrap().starts_with("Removed a-name"));
        assert_eq!(load_token(&tokens, &board, "a-name"), None);

        let seen = server.join().unwrap();
        assert_eq!(seen.len(), 7);
        // The exact bytes printed are the bytes that arrived, and the token only in its header.
        assert!(seen[0].starts_with("POST /api/submit HTTP/1.1\r\n"));
        assert!(seen[0].ends_with(&format!("\r\n\r\n{bytes}")), "{}", seen[0]);
        assert!(!seen[0].contains("Authorization"));
        assert!(seen[1].contains(&format!("Authorization: Bearer {token}\r\n")));
        assert!(seen[6].starts_with("DELETE /api/handle/a-name HTTP/1.1\r\n"));

        // Nothing listening any more: unreachable.
        let e = submit(None).unwrap_err().0;
        assert!(e.starts_with("Could not reach the board at 127.0.0.1:7763"), "{e}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_curl_nothing_is_sent_and_the_sentence_says_so() {
        let req = Request { method: "POST", url: "https://board.example/api/submit".into(), token: None, body: Some("{}") };
        assert_eq!(send(None, &req).unwrap_err().0, NO_CURL);
    }

    #[test]
    fn the_token_is_refused_when_the_board_sends_back_something_odd() {
        let dir = temp("odd-token");
        let tokens = dir.join(TOKEN_FILE);
        let a = Answer { status: 200, body: "{\"ok\":true,\"token\":\"x\\ny\",\"accepted\":[],\"rejected\":[]}".into() };
        assert!(read_submit(&a, "https://b.example", "a-name", false, &tokens).unwrap_err().0.contains("will not store"));
        assert!(!tokens.exists());
        let a = Answer { status: 429, body: String::new() };
        assert!(read_submit(&a, "https://b.example", "a-name", true, &tokens).unwrap_err().0.contains("limiting"));
        let a = Answer { status: 401, body: "{\"ok\":false,\"error\":\"bad_token\"}".into() };
        assert!(read_submit(&a, "https://b.example", "a-name", true, &tokens).unwrap_err().0.starts_with("The board did not accept the token stored for a-name"));
        let a = Answer { status: 404, body: String::new() };
        assert!(read_delete(&a, "https://b.example", "a-name", &tokens).unwrap().starts_with("a-name is not on https://b.example"));
        let _ = fs::remove_dir_all(&dir);
    }
}
