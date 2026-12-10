use anyhow::Result;
use regex_syntax::hir::{Class, Hir, HirKind};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::sync::atomic::{AtomicBool, Ordering};

use super::Storage;

const STATE_KEY: &str = "grep_code_trigram_ready";
const CANDIDATE_LIMIT: usize = 256;
const MAX_EXPRESSION_BYTES: usize = 16_384;
const BACKFILL_BATCH: i64 = 128;

const CREATE_INDEX: &str = "
CREATE VIRTUAL TABLE IF NOT EXISTS grep_code_trigrams USING fts5(
    body, tokenize='trigram case_sensitive 1', detail=none,
    content='', contentless_delete=1
);
CREATE TABLE IF NOT EXISTS grep_code_trigram_fallback (
    file_id INTEGER PRIMARY KEY,
    pending INTEGER NOT NULL
);
CREATE TRIGGER IF NOT EXISTS grep_code_trigram_insert AFTER INSERT ON file_contents BEGIN
    DELETE FROM grep_code_trigrams WHERE rowid = NEW.file_id;
    INSERT OR REPLACE INTO grep_code_trigram_fallback VALUES (NEW.file_id, 1);
END;
CREATE TRIGGER IF NOT EXISTS grep_code_trigram_update AFTER UPDATE ON file_contents BEGIN
    DELETE FROM grep_code_trigrams WHERE rowid IN (OLD.file_id, NEW.file_id);
    DELETE FROM grep_code_trigram_fallback WHERE file_id = OLD.file_id;
    INSERT OR REPLACE INTO grep_code_trigram_fallback VALUES (NEW.file_id, 1);
END;
CREATE TRIGGER IF NOT EXISTS grep_code_trigram_delete AFTER DELETE ON file_contents BEGIN
    DELETE FROM grep_code_trigrams WHERE rowid = OLD.file_id;
    DELETE FROM grep_code_trigram_fallback WHERE file_id = OLD.file_id;
END;";

fn ready(conn: &Connection) -> Result<bool> {
    let value = conn
        .prepare_cached("SELECT value FROM index_state WHERE key = ?1")?
        .query_row([STATE_KEY], |row| row.get::<_, String>(0))
        .optional()?;
    Ok(value.as_deref() == Some("1"))
}

pub(super) fn ready_for_writes(conn: &Connection) -> bool {
    ready(conn).unwrap_or(false)
}

/// Record the indexable content after file_contents triggers invalidate the old row.
/// A file that cannot be represented in FTS remains on the ordinary search path.
pub(super) fn store(conn: &Connection, file_id: i64, blob: Option<&[u8]>) -> Result<()> {
    let text = blob
        .and_then(|blob| Storage::decode_zstd_safe(blob).ok())
        .and_then(|bytes| super::text_without_bom(bytes).ok())
        .filter(|text| !text.contains('\0'));
    if let Some(text) = text {
        conn.prepare_cached("INSERT INTO grep_code_trigrams(rowid, body) VALUES (?1, ?2)")?
            .execute(params![file_id, super::normalize_grep_line_endings(text)])?;
        conn.prepare_cached("DELETE FROM grep_code_trigram_fallback WHERE file_id = ?1")?
            .execute([file_id])?;
    } else {
        conn.prepare_cached("INSERT OR REPLACE INTO grep_code_trigram_fallback VALUES (?1, 0)")?
            .execute([file_id])?;
    }
    Ok(())
}

/// Build from the existing code blobs. The readiness marker becomes visible in
/// the same commit as the postings. Failed or interrupted work can be retried.
pub(super) fn configure(
    conn: &mut Connection,
    enabled: bool,
    stop: &AtomicBool,
) -> Result<Option<usize>> {
    let was_ready = ready(conn)?;
    if !enabled {
        if was_ready {
            let tx = conn.transaction()?;
            tx.execute_batch(
                "DROP TRIGGER IF EXISTS grep_code_trigram_insert;
                 DROP TRIGGER IF EXISTS grep_code_trigram_update;
                 DROP TRIGGER IF EXISTS grep_code_trigram_delete;
                 DROP TABLE IF EXISTS grep_code_trigram_fallback;
                 DROP TABLE IF EXISTS grep_code_trigrams;",
            )?;
            tx.execute("DELETE FROM index_state WHERE key = ?1", [STATE_KEY])?;
            tx.commit()?;
        }
        return Ok(None);
    }
    if stop.load(Ordering::Relaxed) {
        return Ok(None);
    }

    let tx = conn.transaction()?;
    tx.execute_batch(CREATE_INDEX)?;
    let sql = if was_ready {
        "SELECT fc.file_id, CASE WHEN fc.oversize = 0 THEN fc.content_blob END
         FROM grep_code_trigram_fallback AS fallback
         JOIN file_contents AS fc ON fc.file_id = fallback.file_id
         WHERE fallback.pending = 1 AND fc.file_id > ?1 ORDER BY fc.file_id LIMIT ?2"
    } else {
        "SELECT file_id, CASE WHEN oversize = 0 THEN content_blob END
         FROM file_contents WHERE file_id > ?1 ORDER BY file_id LIMIT ?2"
    };
    let mut last_id = i64::MIN;
    let mut count = 0;
    loop {
        let rows = tx
            .prepare_cached(sql)?
            .query_map(params![last_id, BACKFILL_BATCH], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.is_empty() {
            break;
        }
        for (file_id, blob) in rows {
            if stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
            store(&tx, file_id, blob.as_deref())?;
            last_id = file_id;
            count += 1;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO index_state(key, value) VALUES (?1, '1')",
        [STATE_KEY],
    )?;
    tx.commit()?;
    Ok(Some(count))
}

pub(super) struct CandidateFiles<'a> {
    pub ids: Vec<i64>,
    // Keep the postings and the subsequent file query on the same snapshot.
    _snapshot: Option<Transaction<'a>>,
}

pub(super) fn candidates<'a>(
    conn: &'a Connection,
    regex: &str,
) -> Result<Option<CandidateFiles<'a>>> {
    if !ready(conn)? {
        return Ok(None);
    }
    let Some(expression) = match_expression(regex) else {
        return Ok(None);
    };
    let snapshot = if conn.is_autocommit() {
        let tx = conn.unchecked_transaction()?;
        if !ready(&tx)? {
            return Ok(None);
        }
        Some(tx)
    } else {
        None
    };
    let ids = conn
        .prepare_cached(
            "SELECT rowid FROM grep_code_trigrams WHERE grep_code_trigrams MATCH ?1
             UNION ALL SELECT file_id FROM grep_code_trigram_fallback
             LIMIT ?2",
        )?
        .query_map(params![expression, CANDIDATE_LIMIT as i64 + 1], |row| {
            row.get(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((ids.len() <= CANDIDATE_LIMIT).then_some(CandidateFiles {
        ids,
        _snapshot: snapshot,
    }))
}

fn match_expression(regex: &str) -> Option<String> {
    if regex.len() > 4096 {
        return None;
    }
    let hir = regex_syntax::ParserBuilder::new()
        .multi_line(true)
        .build()
        .parse(regex)
        .ok()?;
    mandatory_trigrams(&hir)
}

// Each character in a fixed run is either literal, or one of a small number
// of alternatives. Enumerating all variants keeps Rust regex's Unicode case
// semantics without relying on the SQLite tokenizer to fold the same classes.
fn fixed_chars(hir: &Hir) -> Option<Vec<Vec<char>>> {
    match hir.kind() {
        HirKind::Literal(literal) => {
            let literal = std::str::from_utf8(&literal.0).ok()?;
            Some(literal.chars().map(|c| vec![c]).collect())
        }
        HirKind::Class(Class::Unicode(class)) => {
            let chars: Vec<char> = class
                .iter()
                .flat_map(|range| (range.start() as u32)..=(range.end() as u32))
                .filter_map(char::from_u32)
                .take(5)
                .collect();
            (1..=4).contains(&chars.len()).then_some(vec![chars])
        }
        HirKind::Capture(capture) => fixed_chars(&capture.sub),
        _ => None,
    }
}

fn all_of_run(run: &[Vec<char>]) -> Option<String> {
    let windows = run.windows(3);
    let step = windows.len().div_ceil(16).max(1);
    let pieces = windows.step_by(step).filter_map(|window| {
        if window.iter().any(|chars| chars.contains(&'\0')) {
            return None;
        }
        let mut phrases = Vec::new();
        for &a in &window[0] {
            for &b in &window[1] {
                for &c in &window[2] {
                    let gram: String = [a, b, c].into_iter().collect();
                    phrases.push(format!("\"{}\"", gram.replace('"', "\"\"")));
                }
            }
        }
        combine(phrases, " OR ")
    });
    combine(pieces, " AND ")
}

fn combine(parts: impl IntoIterator<Item = String>, operator: &str) -> Option<String> {
    let mut parts = parts.into_iter();
    let first = parts.next()?;
    let mut expression = format!("({first}");
    for part in parts {
        if expression.len() + operator.len() + part.len() >= MAX_EXPRESSION_BYTES {
            return None;
        }
        expression.push_str(operator);
        expression.push_str(&part);
    }
    expression.push(')');
    Some(expression)
}

fn mandatory_trigrams(hir: &Hir) -> Option<String> {
    if let Some(chars) = fixed_chars(hir) {
        return all_of_run(&chars);
    }
    match hir.kind() {
        HirKind::Concat(children) => {
            let mut run = Vec::new();
            let mut parts = Vec::new();
            for child in children {
                if let Some(chars) = fixed_chars(child) {
                    run.extend(chars);
                } else {
                    parts.extend(all_of_run(&run));
                    run.clear();
                    parts.extend(mandatory_trigrams(child));
                }
            }
            parts.extend(all_of_run(&run));
            combine(parts, " AND ")
        }
        HirKind::Alternation(children) => {
            let parts = children
                .iter()
                .map(mandatory_trigrams)
                .collect::<Option<Vec<_>>>()?;
            combine(parts, " OR ")
        }
        HirKind::Capture(capture) => mandatory_trigrams(&capture.sub),
        HirKind::Repetition(repetition) if repetition.min > 0 => {
            mandatory_trigrams(&repetition.sub)
        }
        _ => None,
    }
}
