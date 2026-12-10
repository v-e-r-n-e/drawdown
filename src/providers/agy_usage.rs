//! Token usage for Antigravity, read from the CLI's own local conversation records.
//!
//! `agy` keeps each conversation as a SQLite file under
//! `<home>/.gemini/antigravity-cli/conversations/`. Every model response is a row in `steps`,
//! and that row's `metadata` column (a protobuf message) carries the time of the response and
//! the token counts the service reported for it. drawdown reads those counts and the model's
//! name. It does not read message text, and it never opens the sign-in token kept nearby.
//!
//! The protobuf schema is not published, so the fields are read by number. If a future `agy`
//! renumbers them, turns stop parsing and the account simply shows no usage.

use crate::config::{data_dir, expand_tilde, home_dir};
use crate::model::{AccountConfig, UsageSummary};
use crate::providers::claude::{summarize_turns, TurnRecord};
use chrono::{TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CACHE_VERSION: u32 = 1;

/// Parsed turns per conversation file, so a file is only read again after it changes.
#[derive(Default, Serialize, Deserialize)]
struct UsageCache {
    version: u32,
    /// Model number to model id, learned from the conversations themselves.
    models: BTreeMap<u64, String>,
    files: BTreeMap<String, FileEntry>,
}

#[derive(Serialize, Deserialize)]
struct FileEntry {
    mtime: i64,
    size: u64,
    turns: Vec<CachedTurn>,
}

/// (unix seconds, model number, input, output, cache read, thinking)
pub(crate) type CachedTurn = (i64, u64, u64, u64, u64, u64);

pub fn conversations_dir(account: &AccountConfig) -> PathBuf {
    let home = account
        .profile_dir
        .as_deref()
        .map(expand_tilde)
        .unwrap_or_else(home_dir);
    home.join(".gemini")
        .join("antigravity-cli")
        .join("conversations")
}

/// Rolls up the last 30 days of Antigravity turns for this account, through the usage ledger
/// unless it is turned off or cannot be opened. Blocking: run it off the async runtime.
pub fn scan(account: &AccountConfig) -> UsageSummary {
    let dir = conversations_dir(account);
    if let Some(usage) = crate::ledger::root_usage(crate::model::Provider::Agy, &dir) {
        return usage;
    }
    scan_direct(account)
}

/// The scan without the ledger: every changed conversation is read again, with a small file
/// cache of its own (`<data dir>/agy_usage/<account>.json`).
pub(crate) fn scan_direct(account: &AccountConfig) -> UsageSummary {
    let dir = conversations_dir(account);
    if !dir.is_dir() {
        return UsageSummary::default();
    }
    let cache_path = data_dir()
        .join("agy_usage")
        .join(format!("{}.json", account.id));
    let turns = scan_dir(&dir, &cache_path);
    let mut summary = summarize_turns(&turns);
    summary.source = Some(dir.display().to_string());
    summary
}

fn scan_dir(dir: &Path, cache_path: &Path) -> Vec<TurnRecord> {
    let mut cache: UsageCache = fs::read(cache_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(|c: &UsageCache| c.version == CACHE_VERSION)
        .unwrap_or_default();
    cache.version = CACHE_VERSION;

    let cutoff = unix_secs(SystemTime::now() - Duration::from_secs(31 * 86_400));
    let mut kept: BTreeMap<String, FileEntry> = BTreeMap::new();
    let mut dirty = false;

    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("db") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()).map(String::from) else {
            continue;
        };
        // A conversation still being written keeps its newest rows in the write-ahead log, so
        // that file counts towards "has this changed" when it holds any. An empty one is
        // touched by every reader that opens the conversation, this one included.
        let (mut mtime, mut size) = stamp(&path).unwrap_or((0, 0));
        if let Some((wal_mtime, wal_size)) = stamp(&path.with_extension("db-wal")) {
            if wal_size > 0 {
                mtime = mtime.max(wal_mtime);
                size += wal_size;
            }
        }
        if mtime < cutoff {
            continue;
        }
        match cache.files.remove(&name) {
            Some(e) if e.mtime == mtime && e.size == size => {
                kept.insert(name, e);
            }
            _ => {
                dirty = true;
                if let Some(turns) = read_conversation(&path, mtime, &mut cache.models) {
                    kept.insert(name, FileEntry { mtime, size, turns });
                }
            }
        }
    }
    dirty |= !cache.files.is_empty();
    cache.files = kept;

    if dirty {
        if let Some(parent) = cache_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(&cache) {
            let tmp = cache_path.with_extension("json.tmp");
            if fs::write(&tmp, bytes).is_ok() {
                let _ = fs::rename(&tmp, cache_path);
            }
        }
    }

    let mut out = Vec::new();
    for entry in cache.files.values() {
        for &(ts, model, input, output, cache_read, reasoning) in &entry.turns {
            let Some(ts) = Utc.timestamp_opt(ts, 0).single() else {
                continue;
            };
            out.push(TurnRecord {
                ts,
                model: cache
                    .models
                    .get(&model)
                    .cloned()
                    .unwrap_or_else(|| format!("antigravity-model-{model}")),
                input,
                output,
                cache_read,
                cache_write: 0,
                reasoning,
                cache_write_1h: 0,
            });
        }
    }
    out
}

fn unix_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn stamp(path: &Path) -> Option<(i64, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((unix_secs(meta.modified().ok()?), meta.len()))
}

fn open_readonly(path: &Path) -> Option<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if let Ok(conn) = Connection::open_with_flags(path, flags) {
        let _ = conn.busy_timeout(Duration::from_millis(400));
        if conn
            .query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })
            .is_ok()
        {
            return Some(conn);
        }
    }
    // The log's index could not be opened (a read-only folder, say). Read the main file alone;
    // the few newest rows may be missed until `agy` folds its log back in.
    let escaped = path
        .to_string_lossy()
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    Connection::open_with_flags(
        format!("file:{escaped}?immutable=1"),
        flags | OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()
}

/// One conversation as the usage ledger stores it.
pub(crate) struct LedgerConversation {
    pub turns: Vec<CachedTurn>,
    /// Model numbers named for the first time by this conversation
    pub learned: Vec<(u64, String)>,
    /// The folder the conversation ran in, when agy recorded one
    pub workspace: Option<String>,
}

/// Reads one conversation for the usage ledger: its turns, any model names not in `known`, and
/// its workspace folder. None when the file cannot be opened, so it is tried again next time.
pub(crate) fn read_for_ledger(
    path: &Path,
    file_mtime: i64,
    known: &BTreeMap<u64, String>,
) -> Option<LedgerConversation> {
    let conn = open_readonly(path)?;
    let mut models = known.clone();
    let turns = read_steps(&conn, file_mtime, &mut models)?;
    let learned = models
        .into_iter()
        .filter(|(number, _)| !known.contains_key(number))
        .collect();
    Some(LedgerConversation {
        turns,
        learned,
        workspace: read_workspace(&conn),
    })
}

/// The conversation's workspace: a `file://` address in the trajectory record (field 7, or
/// field 1 of its first field 1). Only that address is read from the record.
fn read_workspace(conn: &Connection) -> Option<String> {
    let blob: Vec<u8> = conn
        .query_row(
            "SELECT data FROM trajectory_metadata_blob WHERE id = 'main'",
            [],
            |r| r.get(0),
        )
        .ok()?;
    let top = pb_fields(&blob)?;
    let uri = bytes_field(&top, 7).or_else(|| {
        let first = bytes_field(&top, 1)?;
        bytes_field(&pb_fields(first)?, 1)
    })?;
    workspace_path(std::str::from_utf8(uri).ok()?)
}

/// `file:///home/u/my%20project` to `/home/u/my project`. Anything that is not a local file
/// address gives None.
fn workspace_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    let path = String::from_utf8(out).ok()?;
    let path = path.trim_end_matches('/');
    path.starts_with('/').then(|| path.to_string())
}

fn read_conversation(
    path: &Path,
    file_mtime: i64,
    models: &mut BTreeMap<u64, String>,
) -> Option<Vec<CachedTurn>> {
    let conn = open_readonly(path)?;
    read_steps(&conn, file_mtime, models)
}

fn read_steps(
    conn: &Connection,
    file_mtime: i64,
    models: &mut BTreeMap<u64, String>,
) -> Option<Vec<CachedTurn>> {
    let mut turns = Vec::new();
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut unknown: HashSet<u64> = HashSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT metadata FROM steps WHERE metadata IS NOT NULL ORDER BY idx")
            .ok()?;
        let mut rows = stmt.query([]).ok()?;
        while let Ok(Some(row)) = rows.next() {
            let Ok(blob) = row.get_ref(0).and_then(|v| Ok(v.as_blob()?.to_vec())) else {
                continue;
            };
            let Some(step) = parse_step_metadata(&blob) else {
                continue;
            };
            if let Some(id) = step.response_id {
                // One response can be recorded on more than one step.
                if !seen.insert(id) {
                    continue;
                }
            }
            if !models.contains_key(&step.model) {
                unknown.insert(step.model);
            }
            turns.push((
                step.ts.unwrap_or(file_mtime),
                step.model,
                step.input,
                step.output,
                step.cache_read,
                step.reasoning,
            ));
        }
    }
    if !unknown.is_empty() {
        learn_model_names(conn, &mut unknown, models);
    }
    Some(turns)
}

/// The step only records the model as a number. The generation records name it, but they also
/// hold the whole prompt and are large, so they are read only for a number not seen before.
fn learn_model_names(
    conn: &Connection,
    unknown: &mut HashSet<u64>,
    models: &mut BTreeMap<u64, String>,
) {
    let Ok(mut stmt) = conn.prepare("SELECT data FROM gen_metadata ORDER BY idx") else {
        return;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return;
    };
    while let Ok(Some(row)) = rows.next() {
        if unknown.is_empty() {
            break;
        }
        let Ok(blob) = row.get_ref(0).and_then(|v| Ok(v.as_blob()?.to_vec())) else {
            continue;
        };
        if let Some((number, name)) = parse_generation_model(&blob) {
            if unknown.remove(&number) {
                models.insert(number, name);
            }
        }
    }
}

struct StepUsage {
    ts: Option<i64>,
    model: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    reasoning: u64,
    response_id: Option<Vec<u8>>,
}

/// Step metadata: field 1 is the time (seconds in its field 1); field 9 is the usage record,
/// whose fields are 1 model number, 2 fresh input, 3 output, 5 cached input, 7 response id and
/// 9 thinking (a part of 3).
fn parse_step_metadata(blob: &[u8]) -> Option<StepUsage> {
    let top = pb_fields(blob)?;
    let usage = pb_fields(bytes_field(&top, 9)?)?;
    let ts = bytes_field(&top, 1)
        .and_then(pb_fields)
        .and_then(|t| varint_field(&t, 1))
        .map(|v| v as i64)
        .filter(|v| *v > 0);
    let input = varint_field(&usage, 2).unwrap_or(0);
    let output = varint_field(&usage, 3).unwrap_or(0);
    let cache_read = varint_field(&usage, 5).unwrap_or(0);
    if input == 0 && output == 0 && cache_read == 0 {
        return None;
    }
    Some(StepUsage {
        ts,
        model: varint_field(&usage, 1).unwrap_or(0),
        input,
        output,
        cache_read,
        reasoning: varint_field(&usage, 9).unwrap_or(0).min(output),
        response_id: bytes_field(&usage, 7).map(|b| b.to_vec()),
    })
}

/// Generation record: field 1 holds the model number (3) and its id (19), e.g. `gemini-4-neon`.
fn parse_generation_model(blob: &[u8]) -> Option<(u64, String)> {
    let top = pb_fields(blob)?;
    let gen = pb_fields(bytes_field(&top, 1)?)?;
    let number = varint_field(&gen, 3)?;
    let name = [19, 21]
        .iter()
        .filter_map(|f| bytes_field(&gen, *f))
        .filter_map(|b| std::str::from_utf8(b).ok())
        .map(str::trim)
        .find(|s| !s.is_empty() && s.len() <= 80)?;
    Some((number, name.to_string()))
}

enum Wire<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn varint_field(fields: &[(u64, Wire<'_>)], number: u64) -> Option<u64> {
    fields.iter().find_map(|(f, w)| match w {
        Wire::Varint(v) if *f == number => Some(*v),
        _ => None,
    })
}

fn bytes_field<'a>(fields: &[(u64, Wire<'a>)], number: u64) -> Option<&'a [u8]> {
    fields.iter().find_map(|(f, w)| match w {
        Wire::Bytes(b) if *f == number => Some(*b),
        _ => None,
    })
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *buf.get(*pos)?;
        *pos += 1;
        if shift < 64 {
            value |= u64::from(byte & 0x7f) << shift;
        }
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

/// Splits one protobuf message into its top-level fields without a schema. Fixed-width fields
/// are skipped; anything malformed gives `None`.
fn pb_fields(buf: &[u8]) -> Option<Vec<(u64, Wire<'_>)>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field = key >> 3;
        if field == 0 {
            return None;
        }
        match key & 7 {
            0 => out.push((field, Wire::Varint(read_varint(buf, &mut pos)?))),
            1 => pos = pos.checked_add(8).filter(|p| *p <= buf.len())?,
            5 => pos = pos.checked_add(4).filter(|p| *p <= buf.len())?,
            2 => {
                let len = usize::try_from(read_varint(buf, &mut pos)?).ok()?;
                let end = pos.checked_add(len)?;
                out.push((field, Wire::Bytes(buf.get(pos..end)?)));
                pos = end;
            }
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A conversation file with these steps (time, model, input, output, cached, thinking,
    /// response id) and one generation record naming `model`.
    pub(crate) fn write_conversation(path: &Path, steps: &[(u64, u64, u64, u64, u64, u64, &str)], model: (u64, &str)) {
        let _ = fs::remove_file(path);
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx integer primary key, metadata blob);
             CREATE TABLE gen_metadata (idx integer primary key, data blob);",
        )
        .unwrap();
        for (i, s) in steps.iter().enumerate() {
            let blob = step(s.0, s.1, s.2, s.3, s.4, s.5, s.6);
            conn.execute("INSERT INTO steps VALUES (?1, ?2)", (i as i64, blob)).unwrap();
        }
        let mut gen = Vec::new();
        num(3, model.0, &mut gen);
        bytes(19, model.1.as_bytes(), &mut gen);
        let mut top = Vec::new();
        bytes(1, &gen, &mut top);
        conn.execute("INSERT INTO gen_metadata VALUES (0, ?1)", (&top,)).unwrap();
    }

    fn varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                return;
            }
            out.push(b | 0x80);
        }
    }
    fn num(field: u64, v: u64, out: &mut Vec<u8>) {
        varint(field << 3, out);
        varint(v, out);
    }
    fn bytes(field: u64, v: &[u8], out: &mut Vec<u8>) {
        varint(field << 3 | 2, out);
        varint(v.len() as u64, out);
        out.extend_from_slice(v);
    }

    fn step(ts: u64, model: u64, input: u64, output: u64, cached: u64, thinking: u64, id: &str) -> Vec<u8> {
        let mut time = Vec::new();
        num(1, ts, &mut time);
        num(2, 539_721_000, &mut time);
        let mut usage = Vec::new();
        num(1, model, &mut usage);
        num(2, input, &mut usage);
        num(3, output, &mut usage);
        if cached > 0 {
            num(5, cached, &mut usage);
        }
        bytes(7, id.as_bytes(), &mut usage);
        num(9, thinking, &mut usage);
        let mut out = Vec::new();
        bytes(1, &time, &mut out);
        num(3, 2, &mut out);
        bytes(9, &usage, &mut out);
        num(11, model, &mut out);
        out
    }

    #[test]
    fn reads_token_counts_from_step_metadata() {
        let s = parse_step_metadata(&step(1_796_404_985, 1532, 4914, 10_005, 10_891, 8295, "r1")).unwrap();
        assert_eq!(s.ts, Some(1_796_404_985));
        assert_eq!((s.model, s.input, s.output, s.cache_read, s.reasoning), (1532, 4914, 10_005, 10_891, 8295));
        assert_eq!(s.response_id.as_deref(), Some(&b"r1"[..]));
    }

    #[test]
    fn steps_without_usage_are_skipped() {
        let mut out = Vec::new();
        num(3, 4, &mut out);
        bytes(12, b"cd0cdc4b", &mut out);
        assert!(parse_step_metadata(&out).is_none());
        assert!(parse_step_metadata(&[0xff, 0xff]).is_none());
    }

    #[test]
    fn scans_a_conversation_file_once_and_names_its_model() {
        let dir = std::env::temp_dir().join(format!("drawdown-agy-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now().timestamp() as u64;
        {
            let conn = Connection::open(dir.join("a.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE steps (idx integer primary key, metadata blob);
                 CREATE TABLE gen_metadata (idx integer primary key, data blob);",
            )
            .unwrap();
            let rows = [
                step(now - 60, 1532, 100, 20, 0, 5, "r1"),
                step(now - 50, 1532, 100, 20, 0, 5, "r1"),
                step(now - 40, 1532, 10, 30, 200, 0, "r2"),
            ];
            for (i, blob) in rows.iter().enumerate() {
                conn.execute("INSERT INTO steps VALUES (?1, ?2)", (i as i64, blob)).unwrap();
            }
            let mut gen = Vec::new();
            num(3, 1532, &mut gen);
            bytes(19, b"gemini-4-neon", &mut gen);
            let mut top = Vec::new();
            bytes(1, &gen, &mut top);
            conn.execute("INSERT INTO gen_metadata VALUES (0, ?1)", (&top,)).unwrap();
        }
        let cache = dir.join("cache.json");
        let turns = scan_dir(&dir, &cache);
        assert_eq!(turns.len(), 2, "the repeated response is counted once");
        assert!(turns.iter().all(|t| t.model == "gemini-4-neon"));
        assert_eq!(turns.iter().map(|t| t.input + t.output + t.cache_read).sum::<u64>(), 360);
        assert!(cache.exists());
        assert_eq!(scan_dir(&dir, &cache).len(), 2, "second pass comes from the cache");

        // The ledger reads the same turns, learns the model's name once, and finds no folder.
        let conv = read_for_ledger(&dir.join("a.db"), now as i64, &BTreeMap::new()).unwrap();
        assert_eq!(conv.turns.len(), 2);
        assert_eq!(conv.learned, vec![(1532, "gemini-4-neon".to_string())]);
        assert_eq!(conv.workspace, None);
        let known = BTreeMap::from([(1532, "gemini-4-neon".to_string())]);
        assert!(read_for_ledger(&dir.join("a.db"), now as i64, &known).unwrap().learned.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_uris_become_folder_paths() {
        assert_eq!(
            workspace_path("file:///home/u/my%20project/").as_deref(),
            Some("/home/u/my project")
        );
        assert_eq!(workspace_path("file:///home/u/a%2").as_deref(), Some("/home/u/a%2"));
        assert_eq!(workspace_path("https://example.com/x"), None);
    }
}
