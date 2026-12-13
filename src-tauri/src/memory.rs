//! Local memory (RAG): Markdown notes in app data dir + SQLite FTS5 + local embeddings via fastembed.
//! Facts, habits and short conversation episodes are written as notes, indexed in chunks, and only the
//! relevant pieces are injected back into the prompt. No cloud embeddings, no API key needed for search.
use fastembed::{EmbeddingModel, TextEmbedding, TextInitOptions};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use tauri::{AppHandle, Manager};

const CHUNK_CHARS: usize = 600;
const CHUNK_OVERLAP: usize = 80;
const MAX_EPISODES: usize = 40;
const MAX_RECENT: usize = 40;
const MAX_FACTS: usize = 100;
const MAX_HABITS: usize = 50;
const MAX_ASSISTANT: usize = 60;
const MAX_IDEAS: usize = 60;
const MAX_FACT_CHARS: usize = 200;
const HABIT_EVERY: u32 = 8;
/// Spanish function words: matching these alone is not evidence of relevance.
const STOPWORDS: &[&str] = &[
    "de", "la", "que", "el", "en", "y", "a", "los", "se", "del", "las", "un", "por", "con", "no",
    "una", "su", "para", "es", "al", "lo", "como", "más", "pero", "sus", "le", "ya", "o", "este",
    "sí", "porque", "esta", "entre", "cuando", "muy", "sin", "sobre", "también", "me", "hasta",
    "hay", "donde", "quien", "desde", "todo", "nos", "durante", "todos", "uno", "les", "ni", "contra",
    "otros", "ese", "eso", "ante", "ellos", "e", "esto", "mí", "mi", "te", "yo", "tú", "él",
    "antes", "algunos", "qué", "cómo", "cuál", "cuáles", "dime", "dame", "necesito", "quiero",
    "tengo", "hay", "favor", "puedes", "recuerdas", "sabes",
];

#[derive(Serialize, Clone, Debug)]
pub struct MemoryHit {
    pub title: String,
    pub text: String,
    pub kind: String,
    pub score: f32,
}

#[derive(Deserialize, Default)]
struct LegacyStore {
    #[serde(default)]
    facts: Vec<String>,
    #[serde(default)]
    recent: Vec<String>,
    #[serde(default)]
    since_habits: u32,
}

struct NoteInfo {
    title: String,
    kind: String,
    body: String,
    importance: f32,
}

pub struct MemoryDb(pub Mutex<Connection>);

static EMBEDDER: OnceLock<Mutex<Option<TextEmbedding>>> = OnceLock::new();

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn memory_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?.join("memory");
    std::fs::create_dir_all(dir.join("notes")).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn db_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(memory_dir(app)?.join("memory.db"))
}

fn legacy_path(app: &AppHandle) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|d| d.join("memory.json"))
}

fn open_db_at(path: &std::path::Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| e.to_string())?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 3000;
         CREATE TABLE IF NOT EXISTS notes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            path TEXT NOT NULL UNIQUE,
            title TEXT NOT NULL,
            kind TEXT NOT NULL,
            tags TEXT NOT NULL,
            body TEXT NOT NULL,
            importance REAL NOT NULL DEFAULT 1.0,
            updated_ms INTEGER NOT NULL
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS notes_fts USING fts5(title, tags, body);
         CREATE TABLE IF NOT EXISTS chunks (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            note_id INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            text TEXT NOT NULL,
            embedding BLOB NOT NULL,
            hash TEXT NOT NULL,
            UNIQUE(note_id, ordinal)
         );
         CREATE TABLE IF NOT EXISTS recent_log (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            text TEXT NOT NULL,
            at_ms INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )
    .map_err(|e| e.to_string())?;
    Ok(conn)
}

fn with_db<T>(app: &AppHandle, f: impl FnOnce(&Connection) -> Result<T, String>) -> Result<T, String> {
    if let Some(state) = app.try_state::<MemoryDb>() {
        let conn = state.0.lock().unwrap_or_else(|e| e.into_inner());
        return f(&conn);
    }
    let conn = open_db_at(&db_path(app)?)?;
    f(&conn)
}

/// Called once from Tauri setup. Opens the persistent WAL connection, migrates legacy memory.json, and registers state.
pub fn init(app: &AppHandle) -> Result<(), String> {
    let dir = memory_dir(app)?;
    // Rust 2024: set_var is unsafe because other threads may read the environment concurrently.
    unsafe { std::env::set_var("FASTEMBED_CACHE_DIR", dir.join("model")) };
    let conn = open_db_at(&db_path(app)?)?;
    if let Some(path) = legacy_path(app) {
        if path.exists() {
            eprintln!("[memoria] migrando {:?}", path);
            if let Ok(text) = std::fs::read_to_string(&path) {
                match serde_json::from_str::<LegacyStore>(&text) {
                    Ok(old) => {
                        for fact in old.facts {
                            let _ = add_note_conn(&conn, &dir, "hecho", &fact, &fact, &["hecho"], 1.0);
                        }
                        for item in old.recent {
                            let _ = conn.execute("INSERT INTO recent_log (text, at_ms) VALUES (?1, ?2)", params![item, now_ms()]);
                        }
                        let _ = conn.execute(
                            "INSERT OR REPLACE INTO meta (key, value) VALUES ('since_habits', ?1)",
                            params![old.since_habits.to_string()],
                        );
                    }
                    Err(e) => eprintln!("[memoria] No pude leer memory.json: {e}"),
                }
            }
            if let Err(e) = std::fs::rename(&path, path.with_extension("json.bak")) {
                eprintln!("[memoria] No pude renombrar memory.json: {e}");
            }
        }
    }
    // Old habits were stored as plain facts: promote them to their own kind once.
    let _ = conn.execute_batch(
        "UPDATE notes SET kind='habito', tags='habito', importance=1.2
         WHERE kind='hecho' AND (lower(title) LIKE 'suele %' OR lower(title) LIKE '% suele %');
         DELETE FROM notes_fts WHERE rowid IN (SELECT id FROM notes WHERE kind='habito');
         INSERT INTO notes_fts (rowid, title, tags, body)
         SELECT id, title, 'habito', body FROM notes WHERE kind='habito';",
    );
    // One-shot cleanup of the near-duplicates accumulated before dedupe existed.
    let migrated: Option<String> = conn.query_row("SELECT value FROM meta WHERE key='dedupe_v1'", [], |r| r.get(0)).ok();
    if migrated.is_none() {
        let n = dedupe_conn(&conn);
        eprintln!("[memoria] deduplicación inicial: {n} notas repetidas eliminadas");
        let _ = conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('dedupe_v1', '1')", []);
    }
    // Drop old "coloquial" preferences from memory without fabricating a fake user note on fresh installs.
    let lang: Option<String> = conn.query_row("SELECT value FROM meta WHERE key='language_v1'", [], |r| r.get(0)).ok();
    if lang.is_none() {
        let mut stmt = conn.prepare("SELECT id, path FROM notes WHERE lower(body) LIKE '%coloquial%'").ok();
        if let Some(ref mut s) = stmt {
            let rows: Vec<(i64, String)> = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map(|rs| rs.flatten().collect()).unwrap_or_default();
            for (id, path) in rows { delete_note(&conn, id, &path); }
        }
        let _ = conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('language_v1', '1')", []);
    }
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM notes", [], |r| r.get(0)).unwrap_or(0);
    eprintln!("[memoria] lista: {count} notas, índice listo");
    app.manage(MemoryDb(Mutex::new(conn)));
    Ok(())
}

/// Preloads the local ONNX embedding model in the background so `/memoria buscar` and episode recall stay fast.
pub fn warmup(app: AppHandle) {
    let _ = app;
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let _ = embedder();
    });
}

fn embedder() -> &'static Mutex<Option<TextEmbedding>> {
    EMBEDDER.get_or_init(|| {
        Mutex::new(match TextEmbedding::try_new(TextInitOptions::new(EmbeddingModel::MultilingualE5Small)) {
            Ok(model) => {
                eprintln!("[memoria] embeddings locales listos (multilingual-e5-small)");
                Some(model)
            }
            Err(e) => {
                // Keep the keyword index usable when the model cannot be downloaded.
                eprintln!("[memoria] embeddings no disponibles, uso solo FTS5: {e}");
                None
            }
        })
    })
}

fn embed(text: &str, is_query: bool) -> Option<Vec<f32>> {
    let prefixed = if is_query { format!("query: {text}") } else { format!("passage: {text}") };
    // embed() needs &mut self; the mutex guard is the only mutable access point.
    let mut guard = embedder().lock().ok()?;
    let model = guard.as_mut()?;
    model.embed(vec![prefixed.as_str()], None).ok()?.into_iter().next()
}

/// Non-blocking variant for the chat hot path: uses the model only if already warm and unlocked.
fn embed_if_ready(text: &str, is_query: bool) -> Option<Vec<f32>> {
    let lock = EMBEDDER.get()?;
    let mut guard = lock.try_lock().ok()?;
    let model = guard.as_mut()?;
    let prefixed = if is_query { format!("query: {text}") } else { format!("passage: {text}") };
    model.embed(vec![prefixed.as_str()], None).ok()?.into_iter().next()
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || b.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 { 0.0 } else { dot / (na.sqrt() * nb.sqrt()) }
}

fn decode_embedding(blob: &[u8]) -> Vec<f32> {
    blob.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

fn token_set(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2)
        .map(|w| w.to_lowercase())
        .filter(|w| !STOPWORDS.contains(&w.as_str()))
        .collect()
}

fn jaccard(a: &str, b: &str) -> f32 {
    let (a, b) = (token_set(a), token_set(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(&b).count() as f32;
    let union = a.union(&b).count() as f32;
    inter / union
}

/// Capitalized words after the first word of each sentence. Used to avoid merging
/// "vive en Perú" with "vive en Lima": the entity changed, so it is new information.
fn proper_nouns(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for sentence in text.split(|c: char| matches!(c, '.' | '!' | '?' | '\n')) {
        for (i, word) in sentence.split_whitespace().enumerate() {
            if i == 0 {
                continue;
            }
            let clean: String = word.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
            if clean.chars().count() >= 2 && clean.chars().next().is_some_and(|c| c.is_uppercase()) {
                out.insert(clean.to_lowercase());
            }
        }
    }
    out
}

/// True when `text` already exists within `kind`. Exact text is rejected first;
/// then a high token overlap; finally a semantic check with local embeddings.
fn is_duplicate(conn: &Connection, text: &str, kind: &str) -> bool {
    let n = norm(text);
    let Ok(mut stmt) = conn.prepare("SELECT title, body FROM notes WHERE kind = ?1") else { return false };
    let Ok(rows) = stmt.query_map(params![kind], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) else { return false };
    let mut has_candidate = false;
    for (title, body) in rows.flatten() {
        let other = if body.trim().is_empty() { title } else { body };
        if norm(&other) == n {
            return true;
        }
        let j = jaccard(text, &other);
        if j >= 0.85 {
            return true;
        }
        if j >= 0.25 {
            has_candidate = true;
        }
    }
    if !has_candidate {
        return false;
    }
    let Some(qv) = embed(text, false) else { return false };
    let threshold = if kind == "habito" { 0.94 } else { 0.95 };
    let Ok(mut stmt) = conn.prepare(
        "SELECT n.body, c.embedding FROM notes n JOIN chunks c ON c.note_id = n.id
         WHERE n.kind = ?1 AND c.ordinal = 0",
    ) else { return false };
    let Ok(rows) = stmt.query_map(params![kind], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))) else { return false };
    for (body, blob) in rows.flatten() {
        if jaccard(text, &body) < 0.25 || proper_nouns(text) != proper_nouns(&body) {
            continue;
        }
        if cosine(&qv, &decode_embedding(&blob)) >= threshold {
            return true;
        }
    }
    false
}

fn note_embedding(conn: &Connection, note_id: i64, body: &str) -> Vec<f32> {
    if let Ok(blob) = conn.query_row("SELECT embedding FROM chunks WHERE note_id=?1 AND ordinal=0", params![note_id], |r| r.get::<_, Vec<u8>>(0)) {
        let v = decode_embedding(&blob);
        if !v.is_empty() {
            return v;
        }
    }
    embed(body, false).unwrap_or_default()
}

fn delete_note(conn: &Connection, id: i64, path: &str) {
    let _ = std::fs::remove_file(path);
    let _ = conn.execute("DELETE FROM notes_fts WHERE rowid=?1", params![id]);
    let _ = conn.execute("DELETE FROM chunks WHERE note_id=?1", params![id]);
    let _ = conn.execute("DELETE FROM notes WHERE id=?1", params![id]);
}

/// Removes near-duplicate facts/habits, keeping the newest one. Never merges notes
/// whose proper nouns differ, so distinct people/places stay separate.
fn dedupe_conn(conn: &Connection) -> usize {
    let Ok(mut stmt) = conn.prepare("SELECT id, path, kind, body FROM notes WHERE kind != 'episodio' ORDER BY updated_ms DESC") else { return 0 };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))) else { return 0 };
    let rows: Vec<(i64, String, String, String)> = rows.flatten().collect();
    let mut kept: Vec<(String, String, Vec<f32>)> = Vec::new();
    let mut removed = 0usize;
    for (id, path, kind, body) in rows {
        let vec = note_embedding(conn, id, &body);
        let duplicate = kept.iter().any(|(other, other_kind, other_vec)| {
            if kind != *other_kind || proper_nouns(&body) != proper_nouns(other) {
                return false;
            }
            if jaccard(&body, other) >= 0.85 {
                return true;
            }
            if vec.is_empty() || other_vec.is_empty() || jaccard(&body, other) < 0.25 {
                return false;
            }
            let threshold = if kind == "habito" { 0.94 } else { 0.95 };
            cosine(&vec, other_vec) >= threshold
        });
        if duplicate {
            delete_note(conn, id, &path);
            removed += 1;
        } else {
            kept.push((body, kind, vec));
        }
    }
    removed
}

fn hash_text(text: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.as_bytes() {
        h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn chunk(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split("\n\n").map(str::trim).filter(|p| !p.is_empty()) {
        if para.chars().count() <= CHUNK_CHARS {
            out.push(para.to_string());
            continue;
        }
        let mut start = 0usize;
        while start < para.len() {
            let mut end = (start + CHUNK_CHARS * 3 / 4).min(para.len()); // ~450 chars, safe for multibyte
            while end < para.len() && !para.is_char_boundary(end) { end += 1; }
            out.push(para[start..end].to_string());
            let mut next = end.saturating_sub(CHUNK_OVERLAP);
            while next > start && !para.is_char_boundary(next) { next -= 1; }
            start = if next > start { next } else { end };
        }
    }
    out
}

fn content_words(query: &str) -> Vec<String> {
    query.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 2)
        .map(|w| w.to_lowercase())
        .filter(|w| !STOPWORDS.contains(&w.as_str()))
        .take(12)
        .collect()
}

fn norm(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_alphanumeric() || c.is_whitespace()).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

fn slug(s: &str) -> String {
    let raw: String = s.chars().map(|c| if c.is_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    let mut compact = raw;
    while compact.contains("--") { compact = compact.replace("--", "-"); }
    compact.trim_matches('-').chars().take(36).collect()
}

fn yaml_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', " ")
}

fn index_note_conn(conn: &Connection, path: &std::path::Path, title: &str, kind: &str, tags: &[&str], body: &str, importance: f32) -> Result<(), String> {
    let path_s = path.to_string_lossy().to_string();
    let tags_s = tags.join(",");
    conn.execute(
        "INSERT INTO notes (path, title, kind, tags, body, importance, updated_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(path) DO UPDATE SET title=excluded.title, kind=excluded.kind, tags=excluded.tags,
           body=excluded.body, importance=excluded.importance, updated_ms=excluded.updated_ms",
        params![path_s, title, kind, tags_s, body, importance, now_ms()],
    ).map_err(|e| e.to_string())?;
    let id: i64 = conn.query_row("SELECT id FROM notes WHERE path=?1", params![path_s], |r| r.get(0)).map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM notes_fts WHERE rowid=?1", params![id]).map_err(|e| e.to_string())?;
    conn.execute("INSERT INTO notes_fts (rowid, title, tags, body) VALUES (?1, ?2, ?3, ?4)", params![id, title, tags_s, body]).map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM chunks WHERE note_id=?1", params![id]).map_err(|e| e.to_string())?;
    for (i, part) in chunk(body).into_iter().enumerate() {
        let vec = embed(&part, false).unwrap_or_default();
        let bytes: Vec<u8> = vec.iter().flat_map(|f| f.to_le_bytes()).collect();
        conn.execute(
            "INSERT INTO chunks (note_id, ordinal, text, embedding, hash) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, i as i64, part, bytes, hash_text(&part)],
        ).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn add_note_conn(conn: &Connection, mem_dir: &std::path::Path, kind: &str, title: &str, body: &str, tags: &[&str], importance: f32) -> Result<(), String> {
    let notes_dir = mem_dir.join("notes");
    std::fs::create_dir_all(&notes_dir).map_err(|e| e.to_string())?;
    let file = notes_dir.join(format!("{}-{}-{}.md", kind, slug(title), chrono::Utc::now().timestamp_micros()));
    let front = format!(
        "---\ntitle: \"{}\"\nkind: {}\ntags: [{}]\nimportance: {}\nupdated: {}\n---\n\n",
        yaml_str(title), kind, tags.iter().map(|t| format!("\"{}\"", yaml_str(t))).collect::<Vec<_>>().join(", "), importance, now_ms()
    );
    std::fs::write(&file, format!("{front}{body}")).map_err(|e| e.to_string())?;
    index_note_conn(conn, &file, title, kind, tags, body, importance)?;
    if kind == "episodio" {
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM notes WHERE kind='episodio'", [], |r| r.get(0)).unwrap_or(0);
        if count > MAX_EPISODES as i64 {
            let excess = count - MAX_EPISODES as i64;
            let mut stmt = conn.prepare("SELECT id, path FROM notes WHERE kind='episodio' ORDER BY updated_ms ASC LIMIT ?1").ok();
            if let Some(ref mut s) = stmt {
                let rows: Vec<(i64, String)> = s.query_map(params![excess], |r| Ok((r.get(0)?, r.get(1)?))).map(|rs| rs.flatten().collect()).unwrap_or_default();
                for (id, path) in rows {
                    delete_note(conn, id, &path);
                }
            }
        }
    }
    Ok(())
}

fn load_kind_conn(conn: &Connection, kind: &str, limit: usize) -> Vec<String> {
    let mut stmt = conn.prepare("SELECT body FROM notes WHERE kind=?1 ORDER BY updated_ms DESC LIMIT ?2").ok();
    match stmt.as_mut() {
        Some(s) => s.query_map(params![kind, limit as i64], |r| r.get::<_, String>(0)).map(|rs| rs.flatten().collect()).unwrap_or_default(),
        None => Vec::new(),
    }
}

fn load_kind(app: &AppHandle, kind: &str, limit: usize) -> Vec<String> {
    with_db(app, |conn| Ok(load_kind_conn(conn, kind, limit))).unwrap_or_default()
}

/// Facts learned about the user. Habits, assistant traits, and ideas have their own kinds.
pub fn load(app: &AppHandle) -> Vec<String> {
    load_kind(app, "hecho", MAX_FACTS)
}

pub fn load_habits(app: &AppHandle) -> Vec<String> {
    load_kind(app, "habito", MAX_HABITS)
}

pub fn load_assistant(app: &AppHandle) -> Vec<String> {
    load_kind(app, "asistente", MAX_ASSISTANT)
}

pub fn load_ideas(app: &AppHandle) -> Vec<String> {
    load_kind(app, "idea", MAX_IDEAS)
}

/// Manual cleanup exposed as `/memoria limpiar`.
pub fn dedupe(app: &AppHandle) -> Result<usize, String> {
    with_db(app, |conn| Ok(dedupe_conn(conn)))
}

/// Stable "known since" anchor: the first note timestamp is stored once in meta, so later
/// note edits or deletions never move the relationship clock backwards.
pub fn known_since_ms(app: &AppHandle) -> Option<i64> {
    with_db(app, |conn| {
        if let Ok(v) = conn.query_row("SELECT value FROM meta WHERE key='known_since'", [], |r| r.get::<_, String>(0)) {
            if let Ok(ms) = v.parse::<i64>() { return Ok(Some(ms)); }
        }
        let Some(ms) = conn.query_row("SELECT MIN(updated_ms) FROM notes", [], |r| r.get::<_, Option<i64>>(0)).ok().flatten() else {
            return Ok(None);
        };
        let _ = conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('known_since', ?1)", params![ms.to_string()]);
        Ok(Some(ms))
    }).ok().flatten()
}

pub fn add_kind(app: &AppHandle, kind: &str, fact: &str) -> Result<bool, String> {
    let fact: String = fact.trim().chars().take(MAX_FACT_CHARS).collect();
    if fact.chars().count() < 4 { return Ok(false); }
    let kind = match kind {
        "habito" | "asistente" | "idea" | "hecho" => kind,
        _ => "hecho",
    };
    let importance = match kind {
        "habito" => 1.2,
        "asistente" | "idea" => 1.1,
        _ => 1.0,
    };
    let dir = memory_dir(app)?;
    with_db(app, |conn| {
        if is_duplicate(conn, &fact, kind) { return Ok(false); }
        add_note_conn(conn, &dir, kind, &fact, &fact, &[kind], importance)?;
        Ok(true)
    })
}

pub fn forget(app: &AppHandle, query: &str) -> Result<usize, String> {
    let q = norm(query);
    if q.is_empty() { return Ok(0); }
    with_db(app, |conn| {
        let mut stmt = conn.prepare("SELECT id, path, title, body FROM notes WHERE kind != 'episodio'").map_err(|e| e.to_string())?;
        let matches: Vec<(i64, String)> = stmt.query_map([], |r| {
            let id: i64 = r.get(0)?;
            let path: String = r.get(1)?;
            let title: String = r.get(2)?;
            let body: String = r.get(3)?;
            Ok(if norm(&title).contains(&q) || norm(&body).contains(&q) { Some((id, path)) } else { None })
        }).map_err(|e| e.to_string())?.flatten().flatten().collect();
        let n = matches.len();
        for (id, path) in matches {
            delete_note(conn, id, &path);
        }
        Ok(n)
    })
}

/// Short summary of an exchange, stored as an episode linked by date to the facts it touched.
pub fn episode(app: &AppHandle, user: &str, answer: &str) {
    let Ok(dir) = memory_dir(app) else { return };
    let day = chrono::Local::now().format("%Y-%m-%d").to_string();
    let title = format!("Episodio {day}: {}", user.chars().take(48).collect::<String>());
    let body = format!("Usuario: {}\n\nOpenNotch: {}", user.chars().take(600).collect::<String>(), answer.chars().take(800).collect::<String>());
    let _ = with_db(app, |conn| add_note_conn(conn, &dir, "episodio", &title, &body, &["episodio", &day], 0.4));
}

pub fn recent(app: &AppHandle) -> Vec<String> {
    with_db(app, |conn| {
        let mut stmt = conn.prepare("SELECT text FROM recent_log ORDER BY id DESC LIMIT ?1").ok();
        Ok(match stmt.as_mut() {
            Some(s) => s.query_map(params![MAX_RECENT as i64], |r| r.get::<_, String>(0)).map(|rs| rs.flatten().collect::<Vec<_>>().into_iter().rev().collect()).unwrap_or_default(),
            None => Vec::new(),
        })
    }).unwrap_or_default()
}

/// Logs a request; returns true every HABIT_EVERY requests so `learn()` looks for patterns.
pub fn log_request(app: &AppHandle, text: &str) -> bool {
    with_db(app, |conn| {
        let _ = conn.execute("INSERT INTO recent_log (text, at_ms) VALUES (?1, ?2)", params![text.trim().chars().take(160).collect::<String>(), now_ms()]);
        let _ = conn.execute("DELETE FROM recent_log WHERE id NOT IN (SELECT id FROM recent_log ORDER BY id DESC LIMIT ?1)", params![MAX_RECENT as i64]);
        let counter: i64 = conn.query_row("SELECT value FROM meta WHERE key='since_habits'", [], |r| r.get::<_, String>(0))
            .ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        let next = counter + 1;
        let due = next >= HABIT_EVERY as i64;
        let _ = conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('since_habits', ?1)", params![(if due { 0 } else { next }).to_string()]);
        Ok(due)
    }).unwrap_or(false)
}

/// Hybrid retrieval on an existing connection.
/// `episodes_only`: used by `prompt_block` to pull only relevant past episodes without duplicating injected facts.
/// `non_blocking`: skip loading ONNX if not yet warm in RAM (so prompt construction never stalls).
fn search_conn(conn: &Connection, query: &str, limit: usize, episodes_only: bool, non_blocking: bool) -> Vec<MemoryHit> {
    let mut notes: HashMap<i64, NoteInfo> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id, title, kind, body, importance FROM notes") {
        if let Ok(rows) = stmt.query_map([], |r| Ok((
            r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
            r.get::<_, String>(3)?, r.get::<_, f32>(4)?,
        ))) {
            for row in rows.flatten() {
                notes.insert(row.0, NoteInfo { title: row.1, kind: row.2, body: row.3, importance: row.4 });
            }
        }
    }
    if notes.is_empty() { return Vec::new(); }

    let mut scores: HashMap<i64, (f32, f32, String)> = HashMap::new(); // id -> (lex, sem, best chunk)
    let words = content_words(query);
    if !words.is_empty() {
        let fts = words.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(" OR ");
        if let Ok(mut stmt) = conn.prepare("SELECT rowid, bm25(notes_fts) FROM notes_fts WHERE notes_fts MATCH ?1 ORDER BY bm25(notes_fts) LIMIT 40") {
            if let Ok(rows) = stmt.query_map(params![fts], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)? as f32))) {
                for row in rows.flatten() {
                    if notes.contains_key(&row.0) {
                        scores.entry(row.0).or_insert(((-row.1).max(0.0), 0.0, String::new())).0 = (-row.1).max(0.0);
                    }
                }
            }
        }
    }

    let qvec = if non_blocking { embed_if_ready(query, true) } else { embed(query, true) };
    if let Some(qv) = qvec {
        if let Ok(mut stmt) = conn.prepare("SELECT note_id, text, embedding FROM chunks") {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Vec<u8>>(2)?))) {
                for row in rows.flatten() {
                    if !notes.contains_key(&row.0) { continue; }
                    let sim = cosine(&qv, &decode_embedding(&row.2));
                    let entry = scores.entry(row.0).or_insert((0.0, 0.0, String::new()));
                    if sim > entry.1 {
                        entry.1 = sim;
                        entry.2 = row.1;
                    }
                }
            }
        }
    }

    // `multilingual-e5-small` gives ~0.8 cosine to unrelated Spanish text: score each hit by
    // how far it rises above THIS query's baseline across all stored chunks.
    let sems: Vec<f32> = scores.values().map(|v| v.1).filter(|s| *s > 0.0).collect();
    let has_sem = !sems.is_empty();
    let mean = sems.iter().sum::<f32>() / sems.len().max(1) as f32;
    let variance = sems.iter().map(|s| (s - mean) * (s - mean)).sum::<f32>() / sems.len().max(1) as f32;
    let sd = variance.sqrt().max(0.01);
    let max_lex = scores.values().map(|v| v.0).fold(0.0f32, f32::max).max(f32::EPSILON);
    let mut ranked: Vec<MemoryHit> = scores.into_iter().filter_map(|(id, (lex, sem, snippet))| {
        let n = notes.get(&id)?;
        if episodes_only && n.kind != "episodio" { return None; }
        let semantic = if sems.len() >= 3 { (((sem - mean) / sd) / 3.0).clamp(0.0, 1.0) } else if sem >= 0.85 { ((sem - 0.80) / 0.20).clamp(0.0, 1.0) } else { 0.0 };
        let l = lex / max_lex;
        let imp = n.importance.clamp(0.0, 2.0) / 2.0;
        let score = if episodes_only {
            if has_sem {
                // Require a genuine signal so unrelated past chats are never injected into the prompt.
                if lex <= 0.0 && semantic < 0.45 { return None; }
                let s = 0.60 * semantic + 0.40 * l;
                if s < 0.42 { return None; }
                s
            } else {
                // FTS5-only fallback (offline or before ONNX finishes warming up)
                if lex <= 0.0 || l < 0.50 { return None; }
                l
            }
        } else {
            // Episodes are raw past turns; keep them below curated facts/habits/ideas in general search.
            let kind_weight = if n.kind == "episodio" { 0.35 } else { 1.0 };
            let raw = if has_sem { 0.55 * semantic + 0.35 * l + 0.10 * imp } else { 0.85 * l + 0.15 * imp };
            let s = kind_weight * raw;
            if s < 0.20 { return None; }
            s
        };
        let text = if snippet.is_empty() { n.body.chars().take(500).collect() } else { snippet };
        Some(MemoryHit { title: n.title.clone(), text, kind: n.kind.clone(), score })
    }).collect();
    ranked.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    if let Some(top) = ranked.first().map(|h| h.score) {
        ranked.retain(|h| h.score >= top * 0.55);
    }
    ranked.truncate(limit);
    ranked
}

/// Hybrid retrieval: FTS5 keywords + cosine over locally embedded chunks. Everything stays on this machine.
pub fn search(app: &AppHandle, query: &str, limit: usize) -> Vec<MemoryHit> {
    with_db(app, |conn| Ok(search_conn(conn, query, limit, false, false))).unwrap_or_default()
}

/// Fragment injected into the system prompt: all durable user facts, habits, ideas, and assistant traits/opinions,
/// plus up to 2 relevant past conversation episodes when the user's message strongly matches them.
pub fn prompt_block(app: &AppHandle, query: &str) -> String {
    with_db(app, |conn| {
        let habits = load_kind_conn(conn, "habito", MAX_HABITS);
        let facts = load_kind_conn(conn, "hecho", MAX_FACTS);
        let ideas = load_kind_conn(conn, "idea", MAX_IDEAS);
        let own = load_kind_conn(conn, "asistente", MAX_ASSISTANT);
        let episodes = if !content_words(query).is_empty() {
            search_conn(conn, query, 2, true, true)
        } else {
            Vec::new()
        };
        if habits.is_empty() && facts.is_empty() && ideas.is_empty() && own.is_empty() && episodes.is_empty() {
            return Ok(String::new());
        }
        let mut out = String::from(" Persistent local memory (use it naturally, never list or quote these notes):\n");
        for h in habits { out.push_str(&format!("- User habit: {h}\n")); }
        for f in facts { out.push_str(&format!("- Fact about user: {f}\n")); }
        for i in ideas { out.push_str(&format!("- Idea/project: {i}\n")); }
        for a in own { out.push_str(&format!("- Your own taste/opinion/continuity: {a}\n")); }
        for e in episodes {
            let short: String = e.text.replace('\n', " ").chars().take(280).collect();
            out.push_str(&format!("- Relevant past exchange ({}): {short}\n", e.title));
        }
        Ok(out)
    }).unwrap_or_default()
}

#[tauri::command]
pub fn memory_list(app: AppHandle) -> Vec<String> {
    load(&app)
}

#[tauri::command]
pub fn memory_habits(app: AppHandle) -> Vec<String> {
    load_habits(&app)
}

#[tauri::command]
pub fn memory_assistant(app: AppHandle) -> Vec<String> {
    load_assistant(&app)
}

#[tauri::command]
pub fn memory_ideas(app: AppHandle) -> Vec<String> {
    load_ideas(&app)
}

#[tauri::command]
pub async fn memory_dedupe(app: AppHandle) -> Result<usize, String> {
    tauri::async_runtime::spawn_blocking(move || dedupe(&app))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn memory_search(app: AppHandle, query: String, limit: Option<usize>) -> Result<Vec<MemoryHit>, String> {
    tauri::async_runtime::spawn_blocking(move || search(&app, &query, limit.unwrap_or(6)))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn memory_clear(app: AppHandle) -> Result<(), String> {
    with_db(&app, |conn| {
        if let Ok(mut stmt) = conn.prepare("SELECT path FROM notes") {
            let paths: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(0)).map(|rs| rs.flatten().collect()).unwrap_or_default();
            for p in paths { let _ = std::fs::remove_file(p); }
        }
        conn.execute_batch("DELETE FROM notes; DELETE FROM notes_fts; DELETE FROM chunks; DELETE FROM recent_log; DELETE FROM meta;").map_err(|e| e.to_string())?;
        Ok(())
    })?;
    if let Some(p) = legacy_path(&app) { let _ = std::fs::remove_file(p); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_ignores_case_and_punctuation() {
        assert_eq!(norm("  Le gusta el  CAFÉ, sin azúcar. "), norm("le gusta el café sin azúcar"));
    }

    #[test]
    fn chunking_keeps_paragraphs_and_splits_long_text() {
        let short = chunk("Uno.\n\nDos.");
        assert_eq!(short.len(), 2);
        let long = "á".repeat(2000);
        let parts = chunk(&long);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| p.chars().count() <= CHUNK_CHARS));
    }

    #[test]
    fn cosine_is_one_for_identical_vectors() {
        let v = vec![1.0, 2.0, 3.0];
        assert!((cosine(&v, &v) - 1.0).abs() < 1e-6);
        assert_eq!(cosine(&[], &v), 0.0);
    }

    #[test]
    fn stopwords_do_not_count_as_content() {
        assert_eq!(content_words("¿Qué me dices del café?"), vec!["dices", "café"]);
        assert_eq!(content_words("dame la hora, por favor"), vec!["hora"]);
    }

    #[test]
    fn hashes_are_stable() {
        assert_eq!(hash_text("hola"), hash_text("hola"));
        assert_ne!(hash_text("hola"), hash_text("adios"));
    }

    #[test]
    fn jaccard_catches_reworded_duplicates_but_not_distinct_facts() {
        assert!(jaccard(
            "El usuario prefiere respuestas cortas",
            "Al usuario le gustan las respuestas breves",
        ) > 0.25);
        assert!(jaccard(
            "El usuario es ingeniero de sistemas",
            "Al usuario le gusta el dubstep",
        ) < 0.25);
        assert_eq!(jaccard("solo palabras", "nada en común"), 0.0);
    }

    #[test]
    fn proper_nouns_keep_distinct_entities_separate() {
        assert_ne!(
            proper_nouns("Suele consultar el clima de Nazca"),
            proper_nouns("Suele consultar el clima de Nueva York"),
        );
        assert_eq!(
            proper_nouns("Suele pedir disculpas de forma frecuente"),
            proper_nouns("Suele pedir disculpas de forma reiterada"),
        );
    }

    #[test]
    fn episodes_only_search_returns_matching_episode_and_dedupe_keeps_kinds_separate() {
        let dir = std::env::temp_dir().join(format!("opennotch_mem_test_{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        std::fs::create_dir_all(&dir).unwrap();
        let conn = open_db_at(&dir.join("memory.db")).unwrap();
        add_note_conn(&conn, &dir, "hecho", "Le gusta el café negro", "Le gusta el café negro", &["hecho"], 1.0).unwrap();
        add_note_conn(&conn, &dir, "asistente", "Le gusta el café negro", "Le gusta el café negro", &["asistente"], 1.1).unwrap();
        add_note_conn(
            &conn,
            &dir,
            "episodio",
            "Episodio 2026-11-24: proyecto Rust",
            "Usuario: Tengo una idea para un sintetizador en Rust\n\nOpenNotch: Suena bien para un prototipo rápido.",
            &["episodio"],
            0.4,
        )
        .unwrap();

        assert_eq!(dedupe_conn(&conn), 0);
        let hits = search_conn(&conn, "sintetizador Rust", 2, true, true);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, "episodio");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
