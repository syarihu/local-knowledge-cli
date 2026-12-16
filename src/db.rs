use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::path::Path;

use crate::keywords;
use crate::similarity;
use crate::util::now_iso;

const ENTRY_COLS: &str = "id, title, content, category, source, source_file, file_hash, status, uid, superseded_by, supersedes, created_at, updated_at, project";
const ENTRY_COLS_E: &str = "e.id, e.title, e.content, e.category, e.source, e.source_file, e.file_hash, e.status, e.uid, e.superseded_by, e.supersedes, e.created_at, e.updated_at, e.project";

pub const VALID_STATUSES: &[&str] = &["active", "deprecated", "proposed", "accepted", "superseded"];

/// One keyword in the form it is stored in: NFC, lowercased, trimmed.
///
/// NFC as well as case, because the same word typed two ways is one keyword to
/// everybody except a byte comparison — and `export` names a file after it, where a
/// decomposed spelling would either collide with the composed one or be pushed into a
/// disambiguated name for no reason a user could see.
pub fn normalize_keyword(kw: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    // Lowercase first, compose second: lowercasing can break composition. `H` with a
    // combining macron below lowercases to `h` + the mark, which is no longer NFC —
    // composing afterwards lands it on `ẖ`, the same value the precomposed spelling
    // normalizes to.
    kw.trim().to_lowercase().nfc().collect()
}

/// Keywords as they are stored: normalized, blank-free, and deduplicated.
///
/// Every insert path goes through this. Search normalizes the needle the same way, so
/// a keyword stored differently could never be found; and the table has no unique
/// constraint, so `auth, AUTH` in one edit would otherwise become two rows for one
/// keyword.
pub fn normalize_keywords<I, S>(kws: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen = std::collections::HashSet::new();
    kws.into_iter()
        .map(|k| normalize_keyword(k.as_ref()))
        .filter(|k| !k.is_empty())
        .filter(|k| seen.insert(k.clone()))
        .collect()
}

pub fn is_valid_status(s: &str) -> bool {
    VALID_STATUSES.contains(&s)
}

/// How a user-supplied `--project` value matches `entries.project`.
///
/// The two forms are deliberately asymmetric. A full slug matches exactly, so
/// `hoge/app` never picks up `fuga/app` — the reason the key carries an owner at
/// all. A bare name matches on the last segment, which finds the slug and also any
/// bare value recorded where no remote was known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectFilter {
    Exact(String),
    BareName(String),
}

impl ProjectFilter {
    /// Build from a user-supplied value, normalizing it the way a recorded key is.
    /// `.` means the current directory's project — see [`ProjectFilter::parse_for`]
    /// when the request targets a project other than the process's own directory.
    pub fn parse(value: &str) -> Option<Self> {
        Self::parse_for(value, None)
    }

    /// [`ProjectFilter::parse`] with an explicit root for `.`. The MCP server serves
    /// several registered projects from one process, so resolving `.` against its
    /// working directory would filter by the wrong repo entirely.
    pub fn parse_for(value: &str, root: Option<&std::path::Path>) -> Option<Self> {
        let key = if value.trim() == "." {
            match root {
                Some(root) => crate::util::project_key_for(root)?,
                None => crate::util::current_project_key()?,
            }
        } else {
            crate::util::normalize_project_key(value)?
        };
        Some(if key.contains('/') {
            ProjectFilter::Exact(key)
        } else {
            ProjectFilter::BareName(key)
        })
    }

    /// The value compared against, for messages and for the SQL parameter.
    pub fn key(&self) -> &str {
        match self {
            ProjectFilter::Exact(k) | ProjectFilter::BareName(k) => k,
        }
    }

    /// Whether a stored project matches. Kept in step with the SQL in
    /// `append_filters` — `test_project_filter_sql_and_rust_agree` pins them together,
    /// since `search` filters in SQL (it must, to keep `LIMIT` meaningful) while
    /// `list` filters in Rust.
    pub fn matches(&self, project: Option<&str>) -> bool {
        let Some(project) = project else {
            return false;
        };
        match self {
            ProjectFilter::Exact(k) => project == k,
            // The LAST segment, not everything after the first `/`: a deeper
            // namespace (`group/sub/repo`) must still answer to `repo`.
            ProjectFilter::BareName(k) => project.rsplit('/').next() == Some(k.as_str()),
        }
    }
}

/// Limits user-scope reads to entries recorded against the current repo owner.
///
/// User-scope entries are shared by every project, so a search in one owner's repo
/// would otherwise surface entries recorded against another owner's repos. The owner
/// is the FIRST segment of a project key (`group/sub/repo` -> `group`). Entries with
/// no project, or a bare repo name (no owner is known), stay visible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerFilter(String);

impl OwnerFilter {
    /// Build from the current project key; `None` when the key has no owner.
    pub fn for_project_key(key: &str) -> Option<Self> {
        let (owner, _) = key.split_once('/')?;
        (!owner.is_empty()).then(|| OwnerFilter(owner.to_string()))
    }

    /// The owner compared against, for the SQL parameter.
    pub fn owner(&self) -> &str {
        &self.0
    }

    /// Whether a stored project is visible. Kept in step with the SQL in
    /// `append_filters` — `test_owner_filter_sql_and_rust_agree` pins them together,
    /// since `search` filters in SQL (to keep `LIMIT` meaningful) while `list`
    /// filters in Rust. Owners compare ASCII case-insensitively (GitHub owners are
    /// case-insensitive).
    pub fn allows(&self, project: Option<&str>) -> bool {
        let Some(project) = project else {
            return true;
        };
        match project.split_once('/') {
            None => true,
            Some((owner, _)) => owner.eq_ignore_ascii_case(&self.0),
        }
    }
}

/// Search over-fetch margin: each query reads `limit + this` candidate rows so that
/// progressive id/title dedup can still fill `limit` after dropping duplicates, while
/// a bounded SQL `LIMIT` preserves SQLite's top-N optimization (no full sort of the
/// whole match set). Only pathological duplication beyond the margin could under-fill.
const SEARCH_DEDUP_MARGIN: usize = 64;

pub struct Entry {
    pub id: i64,
    pub title: String,
    pub content: String,
    pub category: String,
    pub source: String,
    pub source_file: Option<String>,
    pub file_hash: Option<String>,
    pub status: String,
    pub uid: String,
    pub superseded_by: Option<String>,
    pub supersedes: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// Project the entry was added from, as a git remote slug (`owner/repo`) or a
    /// directory name. `None` for entries added before the column existed.
    pub project: Option<String>,
    pub rank: Option<f64>,
}

pub struct DbStats {
    pub total: i64,
    pub shared: i64,
    pub local: i64,
    pub keywords: i64,
}

/// Current schema version. Increment when adding new migrations.
const SCHEMA_VERSION: i64 = 7;

pub fn init_db(db_path: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(db_path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;",
    )?;

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS schema_version (
            version INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS entries (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            title       TEXT NOT NULL,
            content     TEXT NOT NULL,
            category    TEXT NOT NULL DEFAULT '',
            source      TEXT NOT NULL DEFAULT 'local',
            source_file TEXT,
            file_hash   TEXT,
            status      TEXT NOT NULL DEFAULT 'active',
            uid         TEXT NOT NULL DEFAULT '',
            superseded_by TEXT,
            supersedes  TEXT,
            created_at  TEXT NOT NULL DEFAULT (datetime('now')),
            updated_at  TEXT NOT NULL DEFAULT (datetime('now')),
            project     TEXT
        );

        CREATE TABLE IF NOT EXISTS keywords (
            id       INTEGER PRIMARY KEY AUTOINCREMENT,
            entry_id INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
            keyword  TEXT NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_keywords_keyword ON keywords(keyword);
        CREATE INDEX IF NOT EXISTS idx_keywords_entry_id ON keywords(entry_id);
        CREATE INDEX IF NOT EXISTS idx_entries_category ON entries(category);
        CREATE INDEX IF NOT EXISTS idx_entries_source ON entries(source);
        CREATE INDEX IF NOT EXISTS idx_entries_source_file ON entries(source_file);
        CREATE INDEX IF NOT EXISTS idx_entries_source_status ON entries(source, status);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_entries_uid ON entries(uid) WHERE uid != '';
        CREATE INDEX IF NOT EXISTS idx_entries_project ON entries(project);

        CREATE VIRTUAL TABLE IF NOT EXISTS entries_fts USING fts5(
            title,
            content,
            content='entries',
            content_rowid='id',
            tokenize='trigram'
        );

        CREATE TRIGGER IF NOT EXISTS entries_ai AFTER INSERT ON entries BEGIN
            INSERT INTO entries_fts(rowid, title, content) VALUES (new.id, new.title, new.content);
        END;

        CREATE TRIGGER IF NOT EXISTS entries_ad AFTER DELETE ON entries BEGIN
            INSERT INTO entries_fts(entries_fts, rowid, title, content) VALUES('delete', old.id, old.title, old.content);
        END;

        CREATE TRIGGER IF NOT EXISTS entries_au AFTER UPDATE ON entries BEGIN
            INSERT INTO entries_fts(entries_fts, rowid, title, content) VALUES('delete', old.id, old.title, old.content);
            INSERT INTO entries_fts(rowid, title, content) VALUES (new.id, new.title, new.content);
        END;
        ",
    )?;

    // Set initial schema version for new databases
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM schema_version", [], |r| r.get(0))?;
    if count == 0 {
        conn.execute(
            "INSERT INTO schema_version (version) VALUES (?1)",
            params![SCHEMA_VERSION],
        )?;
    }

    Ok(conn)
}

pub fn open_db(db_path: &Path) -> Result<(Connection, bool), Box<dyn std::error::Error>> {
    if !db_path.exists() {
        return Err(format!(
            "Knowledge DB not found at {}. Run 'lk init' first.",
            db_path.display()
        )
        .into());
    }
    let conn = Connection::open(db_path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;",
    )?;
    let migrated = migrate(db_path, &conn)?;
    if migrated {
        // Keep only the 3 most recent backups
        if let Ok(removed) = cleanup_backups(db_path, 3)
            && removed > 0
        {
            eprintln!("Note: Removed {removed} old backup(s).");
        }
    }
    Ok((conn, migrated))
}

/// Get current schema version from DB (0 if table doesn't exist yet).
fn get_schema_version(conn: &Connection) -> i64 {
    // Check if schema_version table exists
    let has_table: bool = conn
        .query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);

    if !has_table {
        return 0;
    }

    conn.query_row("SELECT version FROM schema_version LIMIT 1", [], |r| {
        r.get(0)
    })
    .unwrap_or(0)
}

fn set_schema_version(conn: &Connection, version: i64) -> Result<(), Box<dyn std::error::Error>> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);")?;
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM schema_version", [], |r| r.get(0))?;
    if count == 0 {
        conn.execute(
            "INSERT INTO schema_version (version) VALUES (?1)",
            params![version],
        )?;
    } else {
        conn.execute("UPDATE schema_version SET version = ?1", params![version])?;
    }
    Ok(())
}

/// Create a backup of the DB file before migration.
pub fn backup_db(db_path: &Path) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
    let timestamp = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string())
        .replace(':', "-");
    let backup_name = format!("knowledge.db.bak.{timestamp}");
    let backup_path = db_path.with_file_name(backup_name);
    std::fs::copy(db_path, &backup_path)?;
    Ok(backup_path)
}

/// Remove old backup files, keeping only the most recent `keep` backups.
pub fn cleanup_backups(db_path: &Path, keep: usize) -> Result<usize, Box<dyn std::error::Error>> {
    let parent = db_path.parent().ok_or("no parent directory")?;
    let mut backups: Vec<std::path::PathBuf> = std::fs::read_dir(parent)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("knowledge.db.bak."))
        })
        .collect();

    if backups.len() <= keep {
        return Ok(0);
    }

    // Sort by filename (contains timestamp) descending — newest first
    backups.sort();
    backups.reverse();

    let mut removed = 0;
    for old in &backups[keep..] {
        std::fs::remove_file(old)?;
        removed += 1;
    }
    Ok(removed)
}

fn migrate(db_path: &Path, conn: &Connection) -> Result<bool, Box<dyn std::error::Error>> {
    let current_version = get_schema_version(conn);

    if current_version >= SCHEMA_VERSION {
        return Ok(false);
    }

    // For legacy DBs without schema_version table, detect version from schema
    let effective_version = if current_version == 0 {
        let schema: String = conn
            .prepare("SELECT sql FROM sqlite_master WHERE type='table' AND name='entries'")?
            .query_row([], |row| row.get(0))?;
        if schema.contains("project") {
            // Has every column, but the keyword normalization of migration 7 is not
            // visible in the schema, so let that migration decide.
            6
        } else if schema.contains("uid") {
            5 // Has uid but not project — needs migration 6
        } else if schema.contains("status") {
            4 // Has status but not uid — needs migration 5
        } else if schema.contains("source ") {
            1 // Has source but not status
        } else {
            0 // Original schema
        }
    } else {
        current_version
    };

    // Back up before migration
    let backup_path = backup_db(db_path)?;
    eprintln!("Note: DB backed up to {}", backup_path.display());

    let mut migrated = false;

    // Migration 1: Add source column (version 0 -> 1)
    if effective_version < 1 {
        conn.execute_batch(
            "ALTER TABLE entries ADD COLUMN source TEXT NOT NULL DEFAULT 'local';
             CREATE INDEX IF NOT EXISTS idx_entries_source ON entries(source);
             UPDATE entries SET source = 'shared', category = '' WHERE category = 'shared';
             UPDATE entries SET source = 'local', category = '' WHERE category = 'local';
             DELETE FROM entries WHERE source = 'shared';",
        )?;
        migrated = true;
    }

    // Migration 2: Add status and superseded_by columns (version 1 -> 2)
    if effective_version < 2 {
        conn.execute_batch(
            "ALTER TABLE entries ADD COLUMN status TEXT NOT NULL DEFAULT 'active';
             ALTER TABLE entries ADD COLUMN superseded_by INTEGER;",
        )?;
        migrated = true;
    }

    // Migration 3: Add schema_version table and busy_timeout (version 2 -> 3)
    // (schema_version table creation and busy_timeout are handled above)

    // Migration 4: Rebuild FTS with trigram tokenizer for CJK support (version 3 -> 4)
    if effective_version < 4 {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS entries_ai;
             DROP TRIGGER IF EXISTS entries_ad;
             DROP TRIGGER IF EXISTS entries_au;
             DROP TABLE IF EXISTS entries_fts;
             CREATE VIRTUAL TABLE entries_fts USING fts5(
                 title, content,
                 content='entries', content_rowid='id',
                 tokenize='trigram'
             );
             INSERT INTO entries_fts(rowid, title, content) SELECT id, title, content FROM entries;
             CREATE TRIGGER entries_ai AFTER INSERT ON entries BEGIN
                 INSERT INTO entries_fts(rowid, title, content) VALUES (new.id, new.title, new.content);
             END;
             CREATE TRIGGER entries_ad AFTER DELETE ON entries BEGIN
                 INSERT INTO entries_fts(entries_fts, rowid, title, content) VALUES('delete', old.id, old.title, old.content);
             END;
             CREATE TRIGGER entries_au AFTER UPDATE ON entries BEGIN
                 INSERT INTO entries_fts(entries_fts, rowid, title, content) VALUES('delete', old.id, old.title, old.content);
                 INSERT INTO entries_fts(rowid, title, content) VALUES (new.id, new.title, new.content);
             END;",
        )?;
        migrated = true;
    }

    // Migration 5: Add uid, supersedes columns; change superseded_by to TEXT (version 4 -> 5)
    if effective_version < 5 {
        // Step 1: Read existing superseded_by relationships (as integers)
        let mut supersede_pairs: Vec<(i64, i64)> = Vec::new();
        {
            let mut stmt = conn
                .prepare("SELECT id, superseded_by FROM entries WHERE superseded_by IS NOT NULL")?;
            let rows =
                stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
            for row in rows {
                supersede_pairs.push(row?);
            }
        }

        // Step 2: Drop FTS triggers (they reference the old table)
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS entries_ai;
             DROP TRIGGER IF EXISTS entries_ad;
             DROP TRIGGER IF EXISTS entries_au;",
        )?;

        // Step 3: Create new table with uid, supersedes, and TEXT superseded_by
        conn.execute_batch(
            "CREATE TABLE entries_new (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                title       TEXT NOT NULL,
                content     TEXT NOT NULL,
                category    TEXT NOT NULL DEFAULT '',
                source      TEXT NOT NULL DEFAULT 'local',
                source_file TEXT,
                file_hash   TEXT,
                status      TEXT NOT NULL DEFAULT 'active',
                uid         TEXT NOT NULL DEFAULT '',
                superseded_by TEXT,
                supersedes  TEXT,
                created_at  TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at  TEXT NOT NULL DEFAULT (datetime('now'))
            );",
        )?;

        // Step 4: Copy data (without superseded_by for now)
        conn.execute_batch(
            "INSERT INTO entries_new (id, title, content, category, source, source_file, file_hash, status, uid, created_at, updated_at)
             SELECT id, title, content, category, source, source_file, file_hash, status, '', created_at, updated_at
             FROM entries;",
        )?;

        // Step 5: Generate UIDs for all entries (with collision avoidance)
        let mut id_uid_map: HashMap<i64, String> = HashMap::new();
        {
            let mut used_uids: std::collections::HashSet<String> = std::collections::HashSet::new();
            let mut stmt = conn.prepare("SELECT id FROM entries_new")?;
            let ids: Vec<i64> = stmt.query_map([], |row| row.get(0))?.flatten().collect();
            for id in ids {
                let mut uid = generate_uid();
                while used_uids.contains(&uid) {
                    uid = generate_uid();
                }
                used_uids.insert(uid.clone());
                conn.execute(
                    "UPDATE entries_new SET uid = ?1 WHERE id = ?2",
                    params![uid, id],
                )?;
                id_uid_map.insert(id, uid);
            }
        }

        // Step 6: Convert superseded_by INTEGER -> UID TEXT
        for (entry_id, old_superseded_by_id) in &supersede_pairs {
            if let Some(uid) = id_uid_map.get(old_superseded_by_id) {
                conn.execute(
                    "UPDATE entries_new SET superseded_by = ?1 WHERE id = ?2",
                    params![uid, entry_id],
                )?;
            }
        }

        // Step 7: Swap tables (disable FK to avoid constraint errors during swap)
        conn.execute_batch(
            "PRAGMA foreign_keys=OFF;
             DROP TABLE entries;
             ALTER TABLE entries_new RENAME TO entries;
             PRAGMA foreign_keys=ON;",
        )?;

        // Step 8: Recreate indexes
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_keywords_keyword ON keywords(keyword);
             CREATE INDEX IF NOT EXISTS idx_keywords_entry_id ON keywords(entry_id);
             CREATE INDEX IF NOT EXISTS idx_entries_category ON entries(category);
             CREATE INDEX IF NOT EXISTS idx_entries_source ON entries(source);
             CREATE INDEX IF NOT EXISTS idx_entries_source_file ON entries(source_file);
             CREATE INDEX IF NOT EXISTS idx_entries_source_status ON entries(source, status);
             CREATE UNIQUE INDEX IF NOT EXISTS idx_entries_uid ON entries(uid) WHERE uid != '';",
        )?;

        // Step 9: Recreate FTS table and triggers
        conn.execute_batch(
            "DROP TABLE IF EXISTS entries_fts;
             CREATE VIRTUAL TABLE entries_fts USING fts5(
                 title, content,
                 content='entries', content_rowid='id',
                 tokenize='trigram'
             );
             INSERT INTO entries_fts(rowid, title, content) SELECT id, title, content FROM entries;
             CREATE TRIGGER entries_ai AFTER INSERT ON entries BEGIN
                 INSERT INTO entries_fts(rowid, title, content) VALUES (new.id, new.title, new.content);
             END;
             CREATE TRIGGER entries_ad AFTER DELETE ON entries BEGIN
                 INSERT INTO entries_fts(entries_fts, rowid, title, content) VALUES('delete', old.id, old.title, old.content);
             END;
             CREATE TRIGGER entries_au AFTER UPDATE ON entries BEGIN
                 INSERT INTO entries_fts(entries_fts, rowid, title, content) VALUES('delete', old.id, old.title, old.content);
                 INSERT INTO entries_fts(rowid, title, content) VALUES (new.id, new.title, new.content);
             END;",
        )?;

        migrated = true;
    }

    // Migration 6: Add project column (version 5 -> 6). Existing rows keep NULL —
    // the project an entry was added from can't be recovered after the fact.
    if effective_version < 6 {
        // Re-entrant on purpose: `migrate` is not one transaction, so a crash between
        // the ALTER and the version bump below would otherwise leave a DB that says
        // "version 5" but already has the column — and every later open would fail
        // for good with "duplicate column name: project".
        let has_project: bool = conn.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('entries') WHERE name = 'project'",
            [],
            |r| r.get(0),
        )?;
        if !has_project {
            conn.execute_batch("ALTER TABLE entries ADD COLUMN project TEXT;")?;
        }
        conn.execute_batch("CREATE INDEX IF NOT EXISTS idx_entries_project ON entries(project);")?;
        migrated = true;
    }

    // Migration 7: normalize stored keywords (version 6 -> 7). `lk edit --keywords`
    // used to store them verbatim, and keyword search lowercases the needle, so those
    // rows could never be found. SQLite's `lower()` is ASCII-only, so the folding has
    // to happen in Rust.
    if effective_version < 7 {
        let mut rows: Vec<(i64, String)> = Vec::new();
        {
            // `ORDER BY entry_id, id` is load-bearing, not tidiness: the rewrite below
            // re-inserts an entry's keywords in the order they are read, `get_keywords`
            // returns them in insertion order, and `export` names a file after the first
            // one. Reading in whatever order SQLite happens to return could therefore
            // rename a store's files — the churn this whole change exists to avoid.
            let mut stmt =
                conn.prepare("SELECT entry_id, keyword FROM keywords ORDER BY entry_id, id")?;
            let mapped = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            for row in mapped {
                rows.push(row?);
            }
        }
        let mut per_entry: HashMap<i64, Vec<String>> = HashMap::new();
        for (entry_id, keyword) in rows {
            per_entry.entry(entry_id).or_default().push(keyword);
        }
        // In one savepoint: this deletes an entry's keywords before re-inserting them,
        // so an interruption between the two would lose them outright — and the
        // version would still say 6, with nothing left to recover from.
        conn.execute_batch("SAVEPOINT migrate_keywords")?;
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            // Rewrite only the entries whose set actually changes, so an already-clean
            // DB is left alone.
            for (entry_id, keywords) in per_entry {
                let normalized = normalize_keywords(&keywords);
                if normalized == keywords {
                    continue;
                }
                conn.execute(
                    "DELETE FROM keywords WHERE entry_id = ?1",
                    params![entry_id],
                )?;
                for kw in normalized {
                    conn.execute(
                        "INSERT INTO keywords (entry_id, keyword) VALUES (?1, ?2)",
                        params![entry_id, kw],
                    )?;
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                conn.execute_batch("RELEASE migrate_keywords")?;
                // The version moved, so a migration ran — whether or not any row needed
                // rewriting. Reporting otherwise skips the backup cleanup and the notice
                // for a DB that was in fact migrated, leaving its backup behind forever.
                migrated = true;
            }
            Err(e) => {
                // `ROLLBACK TO` leaves the savepoint — and so the transaction it opened
                // — active. Releasing it is what ends the transaction, so the connection
                // this error is returned with is not left holding a write lock.
                conn.execute_batch("ROLLBACK TO migrate_keywords; RELEASE migrate_keywords;")
                    .ok();
                return Err(e);
            }
        }
    }

    set_schema_version(conn, SCHEMA_VERSION)?;
    Ok(migrated)
}

/// Generate a unique 12-character hex ID using SHA256 of timestamp + pid + counter.
pub fn generate_uid() -> String {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicU64, Ordering};
    static UID_COUNTER: AtomicU64 = AtomicU64::new(0);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let counter = UID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let input = format!("{}-{}-{}", now.as_nanos(), pid, counter);
    let hash = Sha256::digest(input.as_bytes());
    let uid = hex::encode(&hash[..6]); // 6 bytes = 12 hex chars
    // Guarantee at least one hex letter (a-f) so a UID is never all-digits and thus
    // never mistaken for a numeric entry id by id-or-uid resolution.
    if uid.bytes().any(|b| b.is_ascii_alphabetic()) {
        uid
    } else {
        format!("a{}", &uid[1..])
    }
}

#[allow(clippy::too_many_arguments)]
/// Convenience wrapper over [`add_entry_full`] with default uid/status/supersede
/// fields. Only used by the unit tests now that production paths pass an explicit
/// status through `add_entry_full`.
#[cfg(test)]
pub fn add_entry(
    conn: &Connection,
    title: &str,
    content: &str,
    kws: &[String],
    category: &str,
    source: &str,
    source_file: Option<&str>,
    file_hash: Option<&str>,
) -> Result<i64, Box<dyn std::error::Error>> {
    add_entry_full(
        conn,
        title,
        content,
        kws,
        category,
        source,
        source_file,
        file_hash,
        None,
        None,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn add_entry_full(
    conn: &Connection,
    title: &str,
    content: &str,
    kws: &[String],
    category: &str,
    source: &str,
    source_file: Option<&str>,
    file_hash: Option<&str>,
    uid: Option<&str>,
    status: Option<&str>,
    superseded_by: Option<&str>,
    supersedes: Option<&str>,
    project: Option<&str>,
) -> Result<i64, Box<dyn std::error::Error>> {
    let now = now_iso();
    let uid = uid
        .filter(|u| !u.trim().is_empty())
        .map(String::from)
        .unwrap_or_else(generate_uid);
    let status = status.unwrap_or("active");

    // Auto-extract keywords if none provided
    let auto_kws;
    let final_kws = if kws.is_empty() {
        auto_kws = keywords::extract_keywords(title, content);
        &auto_kws
    } else {
        kws
    };

    conn.execute(
        "INSERT INTO entries (title, content, category, source, source_file, file_hash, uid, status, superseded_by, supersedes, created_at, updated_at, project) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![title, content, category, source, source_file, file_hash, uid, status, superseded_by, supersedes, now, now, project],
    )?;
    let entry_id = conn.last_insert_rowid();

    for kw in normalize_keywords(final_kws) {
        conn.execute(
            "INSERT INTO keywords (entry_id, keyword) VALUES (?1, ?2)",
            params![entry_id, kw],
        )?;
    }

    Ok(entry_id)
}

pub fn get_entry_by_uid(
    conn: &Connection,
    uid: &str,
) -> Result<Option<Entry>, Box<dyn std::error::Error>> {
    let sql = format!("SELECT {ENTRY_COLS} FROM entries WHERE uid = ?1");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(params![uid], row_to_entry)?;
    match rows.next() {
        Some(Ok(entry)) => Ok(Some(entry)),
        _ => Ok(None),
    }
}

/// The `ORDER BY` key that puts the caller's project first, or an empty string when
/// there is no project to prefer.
///
/// This belongs in SQL rather than in a sort of the rows that came back: `LIMIT`
/// and the title dedup both discard candidates on the way out, so a preference
/// applied afterwards can only reorder the survivors. Placed after `rank`, it never
/// reorders hits the query could actually tell apart.
fn prefer_project_key(
    params: &mut Vec<Box<dyn rusqlite::types::ToSql>>,
    prefer_project: Option<&str>,
) -> String {
    match prefer_project {
        Some(here) => {
            let idx = params.len() + 1;
            params.push(Box::new(here.to_string()));
            format!("CASE WHEN e.project = ?{idx} THEN 0 ELSE 1 END, ")
        }
        None => String::new(),
    }
}

/// Append the optional `WHERE` fragments shared by the search paths and the
/// ambiguity lookup, keeping one definition of what each filter means.
#[allow(clippy::too_many_arguments)]
fn append_filters(
    sql: &mut String,
    params: &mut Vec<Box<dyn rusqlite::types::ToSql>>,
    category: Option<&str>,
    source: Option<&str>,
    status: Option<&str>,
    since: Option<&str>,
    project: Option<&ProjectFilter>,
    owner: Option<&OwnerFilter>,
) {
    if let Some(cat) = category {
        let idx = params.len() + 1;
        sql.push_str(&format!(" AND e.category = ?{idx}"));
        params.push(Box::new(cat.to_string()));
    }
    if let Some(src) = source {
        let idx = params.len() + 1;
        sql.push_str(&format!(" AND e.source = ?{idx}"));
        params.push(Box::new(src.to_string()));
    }
    if let Some(st) = status {
        let idx = params.len() + 1;
        sql.push_str(&format!(" AND e.status = ?{idx}"));
        params.push(Box::new(st.to_string()));
    }
    if let Some(s) = since {
        let idx = params.len() + 1;
        sql.push_str(&format!(" AND e.updated_at >= ?{idx}"));
        params.push(Box::new(s.to_string()));
    }
    if let Some(pf) = project {
        let idx = params.len() + 1;
        match pf {
            ProjectFilter::Exact(_) => sql.push_str(&format!(" AND e.project = ?{idx}")),
            // Last segment of `e.project`: `rtrim` strips every trailing
            // non-slash character, leaving the prefix through the last `/`, which
            // `replace` then removes. A value with no `/` comes back whole (SQLite
            // returns X unchanged for an empty search string), so one expression
            // covers a slug, a deeper namespace, and a bare value alike.
            ProjectFilter::BareName(_) => sql.push_str(&format!(
                " AND replace(e.project, rtrim(e.project, replace(e.project, '/', '')), '') = ?{idx}"
            )),
        }
        params.push(Box::new(pf.key().to_string()));
    }
    if let Some(of) = owner {
        let idx = params.len() + 1;
        // `LIKE` is avoided on purpose: an owner may contain `_`, which is a wildcard.
        // `lower()` only folds ASCII in SQLite, matching `eq_ignore_ascii_case`.
        sql.push_str(&format!(
            " AND (e.project IS NULL OR instr(e.project, '/') = 0 \
             OR lower(substr(e.project, 1, instr(e.project, '/') - 1)) = lower(?{idx}))"
        ));
        params.push(Box::new(of.owner().to_string()));
    }
}

#[allow(clippy::too_many_arguments)]
pub fn search_entries(
    conn: &Connection,
    query: &str,
    keyword_only: bool,
    category: Option<&str>,
    source: Option<&str>,
    status: Option<&str>,
    since: Option<&str>,
    project: Option<&ProjectFilter>,
    // Hides entries recorded against another owner; see [`OwnerFilter`].
    owner: Option<&OwnerFilter>,
    // The caller's current project: among rows the query ranked equally, those
    // recorded against it sort first. Part of each `ORDER BY` (see
    // `prefer_project_key`), so it survives `LIMIT` and the title dedup.
    prefer_project: Option<&str>,
    limit: usize,
) -> Result<Vec<Entry>, Box<dyn std::error::Error>> {
    // Each scope must return at most `limit` rows (callers merge then truncate), so a
    // zero limit short-circuits before any query.
    if limit == 0 {
        return Ok(Vec::new());
    }
    // A pasted Japanese sentence would otherwise reach FTS as one unmatchable phrase.
    let expanded = crate::keywords::query_terms(query);
    let query = expanded.as_str();
    // An all-separator/whitespace query tokenizes to zero content words; the keyword and
    // LIKE paths would then build invalid SQL (`WHERE ()`), so return early rather than
    // error.
    if split_query_words(query).is_empty() {
        return Ok(Vec::new());
    }
    // Read a bounded over-fetch so dedup can still fill `limit` after dropping dupes,
    // while keeping SQLite's top-N optimization (a fixed LIMIT, not a full sort).
    // saturating_add + checked i64 conversion guard a pathologically large `limit`
    // against overflow / wrapping into a negative SQL LIMIT.
    let fetch_limit: i64 =
        i64::try_from(limit.saturating_add(SEARCH_DEDUP_MARGIN)).unwrap_or(i64::MAX);
    let mut results = Vec::new();

    if keyword_only {
        let words = split_query_words(query);
        let mut sql = format!(
            "SELECT DISTINCT {ENTRY_COLS_E} \
             FROM entries e JOIN keywords k ON e.id = k.entry_id WHERE ("
        );
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        for (i, word) in words.iter().enumerate() {
            if i > 0 {
                sql.push_str(" OR ");
            }
            let idx = i + 1;
            sql.push_str(&format!("k.keyword LIKE ?{idx}"));
            param_values.push(Box::new(format!("%{}%", normalize_keyword(word))));
        }
        sql.push(')');

        append_filters(
            &mut sql,
            &mut param_values,
            category,
            source,
            status,
            since,
            project,
            owner,
        );
        let prefer = prefer_project_key(&mut param_values, prefer_project);
        sql.push_str(&format!(" ORDER BY {prefer}e.updated_at DESC LIMIT ?"));
        param_values.push(Box::new(fetch_limit));

        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|b| b.as_ref()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_ref.as_slice(), row_to_entry)?;
        // Dedup by title and stop at `limit` (SELECT DISTINCT already removes id-dupes),
        // so duplicate titles don't crowd out unique candidates within fetch_limit.
        let mut seen_titles: std::collections::HashSet<String> = std::collections::HashSet::new();
        for row in rows {
            let entry = row?;
            if seen_titles.insert(entry.title.to_lowercase()) {
                results.push(entry);
                if results.len() >= limit {
                    break;
                }
            }
        }
    } else {
        // FTS search — sanitize query to prevent FTS5 syntax injection
        let sanitized = sanitize_fts_query(query);

        let fts_sql_base = format!(
            "SELECT {ENTRY_COLS_E}, fts.rank \
             FROM entries_fts fts JOIN entries e ON fts.rowid = e.id WHERE entries_fts MATCH ?1"
        );
        let mut fts_sql = fts_sql_base;
        let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(sanitized)];

        append_filters(
            &mut fts_sql,
            &mut param_values,
            category,
            source,
            status,
            since,
            project,
            owner,
        );
        // Bounded over-fetch: `fetch_limit` keeps SQLite's top-N optimization, and the
        // Rust-side dedup + early break below collects `limit` UNIQUE (id+title) rows,
        // so title-duplicates among the top matches don't crowd out unique candidates.
        let prefer = prefer_project_key(&mut param_values, prefer_project);
        fts_sql.push_str(&format!(
            " ORDER BY rank, {prefer}e.updated_at DESC LIMIT ?"
        ));
        param_values.push(Box::new(fetch_limit));

        let params_ref: Vec<&dyn rusqlite::types::ToSql> =
            param_values.iter().map(|b| b.as_ref()).collect();

        // Dedup by id AND title as rows arrive across all three paths (FTS, keyword,
        // LIKE), so a title-duplicate never consumes a result slot. Doing this up front
        // (instead of a final retain after truncation) keeps the supplement gates below
        // honest — otherwise an OR-FTS pass that fills `limit` with a title-dup would
        // leave the final list short with no top-up.
        let mut seen_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();
        let mut seen_titles: std::collections::HashSet<String> = std::collections::HashSet::new();

        match conn.prepare(&fts_sql) {
            Ok(mut stmt) => match stmt.query_map(params_ref.as_slice(), row_to_entry_with_rank) {
                Ok(rows) => {
                    for entry in rows.flatten() {
                        if !seen_ids.contains(&entry.id)
                            && seen_titles.insert(entry.title.to_lowercase())
                        {
                            seen_ids.insert(entry.id);
                            results.push(entry);
                            if results.len() >= limit {
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    eprintln!("Warning: FTS query failed: {e}");
                }
            },
            Err(e) => {
                eprintln!("Warning: FTS prepare failed (index may be corrupted): {e}");
            }
        }

        // Supplement with the unranked paths if needed. Keyword and LIKE hits both
        // carry `rank = None`, so with a project to prefer they have to be judged as
        // one pool: deduping them per query would let whichever ran first claim the
        // slots — and the titles — no matter which project they came from. With
        // nothing to prefer there is nothing to reorder, so the old short-circuit
        // stands and the LIKE scan is skipped when keyword hits already fill `limit`.
        if results.len() < limit {
            let words = split_query_words(query);

            let fill =
                |rows: Vec<Entry>,
                 results: &mut Vec<Entry>,
                 seen_ids: &mut std::collections::HashSet<i64>,
                 seen_titles: &mut std::collections::HashSet<String>| {
                    for entry in rows {
                        if !seen_ids.contains(&entry.id)
                            && seen_titles.insert(entry.title.to_lowercase())
                        {
                            seen_ids.insert(entry.id);
                            results.push(entry);
                            if results.len() >= limit {
                                break;
                            }
                        }
                    }
                };

            let keyword_rows = {
                let mut kw_sql = format!(
                    "SELECT DISTINCT {ENTRY_COLS_E} \
                     FROM entries e JOIN keywords k ON e.id = k.entry_id WHERE ("
                );
                let mut kw_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
                for (i, word) in words.iter().enumerate() {
                    if i > 0 {
                        kw_sql.push_str(" OR ");
                    }
                    let idx = i + 1;
                    kw_sql.push_str(&format!("k.keyword LIKE ?{idx}"));
                    kw_params.push(Box::new(format!("%{}%", normalize_keyword(word))));
                }
                kw_sql.push(')');

                append_filters(
                    &mut kw_sql,
                    &mut kw_params,
                    category,
                    source,
                    status,
                    since,
                    project,
                    owner,
                );
                // Bounded over-fetch; the rows are deduped and cut to `limit` below.
                let prefer = prefer_project_key(&mut kw_params, prefer_project);
                kw_sql.push_str(&format!(" ORDER BY {prefer}e.updated_at DESC LIMIT ?"));
                kw_params.push(Box::new(fetch_limit));

                let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                    kw_params.iter().map(|b| b.as_ref()).collect();
                let mut stmt = conn.prepare(&kw_sql)?;
                let rows = stmt.query_map(params_ref.as_slice(), row_to_entry)?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                out
            };

            // LIKE covers short queries (a 2-char CJK word) that trigram FTS cannot
            // match, and content that no keyword names. It is a `%word%` scan, so it
            // runs only when it can change the answer.
            let like_rows = || -> Result<Vec<Entry>, Box<dyn std::error::Error>> {
                let mut like_sql = format!("SELECT {ENTRY_COLS} FROM entries e WHERE (");
                let mut like_params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
                for (i, word) in words.iter().enumerate() {
                    if i > 0 {
                        like_sql.push_str(" OR ");
                    }
                    let idx = i * 2 + 1;
                    like_sql.push_str(&format!(
                        "e.title LIKE ?{idx} OR e.content LIKE ?{}",
                        idx + 1
                    ));
                    let pattern = format!("%{word}%");
                    like_params.push(Box::new(pattern.clone()));
                    like_params.push(Box::new(pattern));
                }
                like_sql.push(')');

                append_filters(
                    &mut like_sql,
                    &mut like_params,
                    category,
                    source,
                    status,
                    since,
                    project,
                    owner,
                );
                let prefer = prefer_project_key(&mut like_params, prefer_project);
                like_sql.push_str(&format!(" ORDER BY {prefer}e.updated_at DESC LIMIT ?"));
                like_params.push(Box::new(fetch_limit));

                let params_ref: Vec<&dyn rusqlite::types::ToSql> =
                    like_params.iter().map(|b| b.as_ref()).collect();
                let mut stmt = conn.prepare(&like_sql)?;
                let rows = stmt.query_map(params_ref.as_slice(), row_to_entry)?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                Ok(out)
            };

            match prefer_project {
                Some(here) => {
                    let mut pool = keyword_rows;
                    pool.extend(like_rows()?);
                    // One order over the whole pool. The sort is stable, so rows the
                    // preference cannot separate keep their arrival order: keyword
                    // hits, then LIKE hits, exactly as before.
                    let mine = |e: &Entry| e.project.as_deref() == Some(here);
                    pool.sort_by(|a, b| {
                        mine(b)
                            .cmp(&mine(a))
                            .then_with(|| b.updated_at.cmp(&a.updated_at))
                    });
                    fill(pool, &mut results, &mut seen_ids, &mut seen_titles);
                }
                None => {
                    fill(keyword_rows, &mut results, &mut seen_ids, &mut seen_titles);
                    if results.len() < limit {
                        fill(like_rows()?, &mut results, &mut seen_ids, &mut seen_titles);
                    }
                }
            }
        }
    }

    // Both branches dedup by title as rows arrive and stop at `limit`, so `results` is
    // already title-unique and within the limit — and, because the preference is part
    // of each query's `ORDER BY`, the rows that reach the dedup are the preferred ones.
    Ok(results)
}

/// The distinct recorded projects a filter matches, capped at `limit`.
///
/// Asked of the store rather than of a page of results: a `--limit 1` search would
/// otherwise never notice that a bare name spans two owners, which is exactly the
/// case the warning exists for.
///
/// A bare name compares a suffix, which `idx_entries_project` cannot seek, so this
/// scans the index — deliberately: it runs only for a bare `--project` on a
/// human-readable command, over a store of a few hundred rows. An expression index
/// on the same last-segment expression is the fix if a base ever grows enough for
/// it to matter.
pub fn distinct_projects_for(
    conn: &Connection,
    filter: &ProjectFilter,
    limit: usize,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut sql =
        "SELECT DISTINCT e.project FROM entries e WHERE e.project IS NOT NULL".to_string();
    let mut params: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    append_filters(
        &mut sql,
        &mut params,
        None,
        None,
        None,
        None,
        Some(filter),
        None,
    );
    sql.push_str(" ORDER BY e.project LIMIT ?");
    params.push(Box::new(i64::try_from(limit).unwrap_or(i64::MAX)));

    let params_ref: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p.as_ref()).collect();
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_ref.as_slice(), |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn get_entry(conn: &Connection, id: i64) -> Result<Option<Entry>, Box<dyn std::error::Error>> {
    let sql = format!("SELECT {ENTRY_COLS} FROM entries WHERE id = ?1");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(params![id], row_to_entry)?;
    match rows.next() {
        Some(Ok(entry)) => Ok(Some(entry)),
        _ => Ok(None),
    }
}

pub fn get_keywords(
    conn: &Connection,
    entry_id: i64,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    // ORDER BY id keeps a deterministic (insertion) order so derived output —
    // e.g. the first-keyword group used for `exported-<group>.md` filenames — is stable
    // rather than dependent on SQLite's row return order.
    let mut stmt = conn.prepare("SELECT keyword FROM keywords WHERE entry_id = ?1 ORDER BY id")?;
    let rows = stmt.query_map(params![entry_id], |row| row.get::<_, String>(0))?;
    let mut kws = Vec::new();
    for row in rows {
        kws.push(row?);
    }
    Ok(kws)
}

pub fn delete_entry(conn: &Connection, id: i64) -> Result<(), Box<dyn std::error::Error>> {
    conn.execute("DELETE FROM entries WHERE id = ?1", params![id])?;
    Ok(())
}

pub fn delete_entries_by_category(
    conn: &Connection,
    category: &str,
) -> Result<usize, Box<dyn std::error::Error>> {
    let count = conn.execute("DELETE FROM entries WHERE category = ?1", params![category])?;
    Ok(count)
}

pub fn purge_by_source(
    conn: &Connection,
    source: &str,
) -> Result<usize, Box<dyn std::error::Error>> {
    let count = conn.execute("DELETE FROM entries WHERE source = ?1", params![source])?;
    Ok(count)
}

pub fn update_entry(
    conn: &Connection,
    id: i64,
    title: Option<&str>,
    content: Option<&str>,
    keywords: Option<&[String]>,
    now: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(t) = title {
        conn.execute(
            "UPDATE entries SET title = ?1, updated_at = ?2 WHERE id = ?3",
            params![t, now, id],
        )?;
    }
    if let Some(c) = content {
        conn.execute(
            "UPDATE entries SET content = ?1, updated_at = ?2 WHERE id = ?3",
            params![c, now, id],
        )?;
    }
    if let Some(kws) = keywords {
        conn.execute_batch("SAVEPOINT update_keywords")?;
        match (|| -> Result<(), Box<dyn std::error::Error>> {
            conn.execute("DELETE FROM keywords WHERE entry_id = ?1", params![id])?;
            for kw in &normalize_keywords(kws) {
                conn.execute(
                    "INSERT INTO keywords (entry_id, keyword) VALUES (?1, ?2)",
                    params![id, kw],
                )?;
            }
            conn.execute(
                "UPDATE entries SET updated_at = ?1 WHERE id = ?2",
                params![now, id],
            )?;
            Ok(())
        })() {
            Ok(()) => conn.execute_batch("RELEASE update_keywords")?,
            Err(e) => {
                // Released for the reason migration 7's rollback spells out.
                conn.execute_batch("ROLLBACK TO update_keywords; RELEASE update_keywords;")
                    .ok();
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Replace an entry's keyword set WITHOUT touching updated_at. This is for
/// metadata-only maintenance (`lk keywords --regen`) — bumping updated_at there
/// would falsely mark entries as freshly reviewed for staleness checks.
pub fn replace_keywords(
    conn: &Connection,
    entry_id: i64,
    kws: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let unique_kws = normalize_keywords(kws);
    conn.execute_batch("SAVEPOINT replace_keywords")?;
    match (|| -> Result<(), Box<dyn std::error::Error>> {
        conn.execute(
            "DELETE FROM keywords WHERE entry_id = ?1",
            params![entry_id],
        )?;
        for kw in &unique_kws {
            conn.execute(
                "INSERT INTO keywords (entry_id, keyword) VALUES (?1, ?2)",
                params![entry_id, kw],
            )?;
        }
        Ok(())
    })() {
        Ok(()) => {
            conn.execute_batch("RELEASE replace_keywords")?;
            Ok(())
        }
        Err(e) => {
            // ROLLBACK TO leaves the savepoint active; release it so repeated
            // errors don't accumulate nested savepoints on the connection.
            conn.execute_batch("ROLLBACK TO replace_keywords").ok();
            conn.execute_batch("RELEASE replace_keywords").ok();
            Err(e)
        }
    }
}

/// Set (or clear, with `None`) the project an entry is attributed to. Used by
/// `lk edit --project` to fill in entries added before the column existed.
///
/// Deliberately leaves `updated_at` alone, unlike the other writes `lk edit` makes.
/// Recording where an entry came from says nothing about whether what it says is
/// still true, and `updated_at` is what staleness is measured from — so bumping it
/// would report a whole backfilled DB as freshly reviewed and reset the very signal
/// that tells the user which entries to re-check. `lk edit --project ... --touch`
/// still bumps it for anyone who does want to say "and I confirmed this one".
///
/// `IS NOT` rather than a plain match so setting the value an entry already has costs
/// nothing: `entries_au` fires on an update to *any* column, so even this one-column
/// write would otherwise delete and re-insert the row's trigram-tokenized FTS entry.
/// A first backfill still changes every row it touches — this is for the second run.
pub fn update_entry_project(
    conn: &Connection,
    id: i64,
    project: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    conn.execute(
        // `IS NOT` and not `<>`: the value being replaced is usually NULL, which `<>`
        // never matches, so the guard would skip exactly the rows a backfill is for.
        "UPDATE entries SET project = ?1 WHERE id = ?2 AND project IS NOT ?1",
        params![project, id],
    )?;
    Ok(())
}

pub fn update_entry_status(
    conn: &Connection,
    id: i64,
    status: &str,
    superseded_by: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let now = now_iso();
    conn.execute(
        "UPDATE entries SET status = ?1, superseded_by = ?2, updated_at = ?3 WHERE id = ?4",
        params![status, superseded_by, now, id],
    )?;
    Ok(())
}

pub fn update_entry_supersedes(
    conn: &Connection,
    id: i64,
    supersedes: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let now = now_iso();
    conn.execute(
        "UPDATE entries SET supersedes = ?1, updated_at = ?2 WHERE id = ?3",
        params![supersedes, now, id],
    )?;
    Ok(())
}

pub fn append_supersedes(existing: Option<&str>, new_uid: &str) -> String {
    let new_uid = new_uid.trim();
    let mut parts: Vec<String> = existing
        .unwrap_or("")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !new_uid.is_empty() && !parts.contains(&new_uid.to_string()) {
        parts.push(new_uid.to_string());
    }
    parts.join(",")
}

pub fn list_entries(
    conn: &Connection,
    category: Option<&str>,
) -> Result<Vec<Entry>, Box<dyn std::error::Error>> {
    let sql = if category.is_some() {
        format!("SELECT {ENTRY_COLS} FROM entries WHERE category = ?1 ORDER BY updated_at DESC")
    } else {
        format!("SELECT {ENTRY_COLS} FROM entries ORDER BY updated_at DESC")
    };

    let mut stmt = conn.prepare(&sql)?;
    let rows = if let Some(cat) = category {
        stmt.query_map(params![cat], row_to_entry)?
    } else {
        stmt.query_map([], row_to_entry)?
    };

    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

pub fn list_entries_by_source(
    conn: &Connection,
    source: &str,
) -> Result<Vec<Entry>, Box<dyn std::error::Error>> {
    let sql =
        format!("SELECT {ENTRY_COLS} FROM entries WHERE source = ?1 ORDER BY updated_at DESC");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![source], row_to_entry)?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

pub fn list_entries_by_source_file(
    conn: &Connection,
    source_file: &str,
) -> Result<Vec<Entry>, Box<dyn std::error::Error>> {
    let sql = format!("SELECT {ENTRY_COLS} FROM entries WHERE source_file = ?1 ORDER BY id ASC");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![source_file], row_to_entry)?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

/// Every distinct `file_hash` recorded against each shared markdown file.
///
/// A `Vec` rather than one hash per file because more than one is a *detectable* fault
/// rather than a thing to average over. Each writer stamps one hash across a whole file
/// (`export` flips a group together, `sync` deletes and re-imports a file as a unit), so
/// two hashes under one path mean some entries were left pointing at a version of the
/// file that no longer lists them. Collapsing them — what a `HashMap<_, String>` did, by
/// letting the last row win — made that state compare equal to the file on disk and pass
/// as unchanged. Callers decide what to do with a divergent path; none of them may treat
/// it as a plain change, because re-importing the file drops the entries it no longer
/// lists (see `sync_knowledge_dir`).
pub fn get_shared_file_hashes(
    conn: &Connection,
) -> Result<HashMap<String, Vec<String>>, Box<dyn std::error::Error>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT source_file, file_hash FROM entries WHERE source = 'shared' AND source_file IS NOT NULL ORDER BY source_file, file_hash",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let (file, hash) = row?;
        map.entry(file).or_default().push(hash);
    }
    Ok(map)
}

/// Point one already-shared entry at a file and hash, leaving `updated_at` alone.
///
/// Separate from `update_entry_to_shared` because this is the *file* changing, not the
/// entry: it is being written into a new copy of the file it already belonged to,
/// unedited, so its `updated_at` must not move (that field orders search results and
/// drives staleness).
///
/// By id, not by `source_file`: a row that appeared under the path while the file was
/// being written was not in what was written, and stamping it anyway would make the file
/// and its entries agree on paper. Divergence is the one signal that a file stopped
/// carrying an entry (see `get_shared_file_hashes`), so it must be left to show.
pub fn set_entry_file(
    conn: &Connection,
    id: i64,
    source_file: &str,
    file_hash: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    conn.execute(
        "UPDATE entries SET source_file = ?1, file_hash = ?2 WHERE id = ?3",
        params![source_file, file_hash, id],
    )?;
    Ok(())
}

pub fn delete_entries_by_source_file(
    conn: &Connection,
    source_file: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    conn.execute(
        "DELETE FROM entries WHERE source_file = ?1",
        params![source_file],
    )?;
    Ok(())
}

pub fn update_entry_to_shared(
    conn: &Connection,
    id: i64,
    source_file: &str,
    file_hash: &str,
    updated_at: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    conn.execute(
        "UPDATE entries SET source = 'shared', source_file = ?1, file_hash = ?2, updated_at = ?3 WHERE id = ?4",
        params![source_file, file_hash, updated_at, id],
    )?;
    Ok(())
}

/// Return an entry to being purely local: no owning file, no hash.
///
/// The inverse of `update_entry_to_shared`, for the entry whose file stopped listing it.
/// Deleting it would be wrong — the row is the last copy — and leaving it pointing at a
/// file that does not carry it is the divergent state `get_shared_file_hashes` reports.
/// Local is simply what it now is: knowledge held in this database and nowhere else, which
/// the next `export` shares again. `updated_at` stays put: the entry was not edited.
pub fn detach_entry_from_file(
    conn: &Connection,
    id: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    conn.execute(
        "UPDATE entries SET source = 'local', source_file = NULL, file_hash = NULL WHERE id = ?1",
        params![id],
    )?;
    Ok(())
}

pub fn keyword_counts(conn: &Connection) -> Result<Vec<(String, i64)>, Box<dyn std::error::Error>> {
    let mut stmt = conn.prepare(
        "SELECT keyword, COUNT(*) as count FROM keywords GROUP BY keyword ORDER BY count DESC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut result = Vec::new();
    for row in rows {
        result.push(row?);
    }
    Ok(result)
}

/// Public accessor for schema version (for stats --verbose).
pub fn get_schema_version_public(conn: &Connection) -> i64 {
    get_schema_version(conn)
}

/// One row of [`project_counts`]: the project (`None` when unattributed) and how
/// many entries carry it.
pub type ProjectCount = (Option<String>, i64);

/// Entry counts grouped by the project they were recorded against, most first.
/// Entries with no project are returned under `None`, so "unattributed" is visible
/// rather than missing — it is usually the largest group in an existing store.
pub fn project_counts(conn: &Connection) -> Result<Vec<ProjectCount>, Box<dyn std::error::Error>> {
    let mut stmt = conn.prepare(
        "SELECT project, COUNT(*) AS n FROM entries GROUP BY project ORDER BY n DESC, project ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn get_stats(conn: &Connection) -> Result<DbStats, Box<dyn std::error::Error>> {
    let total: i64 = conn.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get(0))?;
    let shared: i64 = conn.query_row(
        "SELECT COUNT(*) FROM entries WHERE source = 'shared'",
        [],
        |r| r.get(0),
    )?;
    let local: i64 = conn.query_row(
        "SELECT COUNT(*) FROM entries WHERE source = 'local'",
        [],
        |r| r.get(0),
    )?;
    let keywords: i64 =
        conn.query_row("SELECT COUNT(DISTINCT keyword) FROM keywords", [], |r| {
            r.get(0)
        })?;
    Ok(DbStats {
        total,
        shared,
        local,
        keywords,
    })
}

/// How many similar entries to report at most.
const SIMILAR_LIMIT: usize = 3;

/// A candidate duplicate, with the scores and verdict that selected it.
pub struct SimilarEntry {
    pub entry: Entry,
    pub title_sim: f64,
    pub kw_sim: f64,
    pub tier: similarity::Tier,
    pub reason: similarity::Reason,
}

/// Find entries similar enough to the incoming one to be worth reporting.
///
/// Returns at most [`SIMILAR_LIMIT`] hits, strongest first, each tagged with a
/// [`similarity::Tier`]. Callers must branch on the tier: only
/// [`similarity::Tier::Block`] means "refuse the add" — a `Warn` hit is advisory
/// and the add should proceed. An empty result means no similarity at all.
///
/// # Why this does not use the FTS index
///
/// It used to `MATCH` the raw title against `entries_fts`, which was wrong three
/// times over: the index is built with the `trigram` tokenizer over *both* title
/// and content, so any title whose fragments appeared anywhere in another
/// entry's body scored as a match; `rank` (bm25) over trigrams is not comparable
/// across documents, so no portable threshold could be drawn from it; and the
/// raw title was interpolated as an FTS query expression, so a title containing
/// `"` or `:` raised a syntax error that was silently swallowed. Scoring titles
/// directly in Rust removes all three, and leaves `search_entries`' use of the
/// same index untouched.
///
/// Candidates are scanned as `(id, title, source)` only — never `content` — and
/// full rows are loaded for the few survivors, so the cost is one small scan per
/// add rather than one full-table read.
pub fn find_similar_entries(
    conn: &Connection,
    title: &str,
    kws: &[String],
    category: &str,
) -> Result<Vec<SimilarEntry>, Box<dyn std::error::Error>> {
    let mut scored = score_candidates(conn, title, kws, category)?;
    scored.retain(|c| c.tier != similarity::Tier::None);

    // Blocking hits first so they can never be truncated away, then by the
    // stronger of the two signals, then by id to keep the order deterministic.
    scored.sort_by(|a, b| {
        b.tier
            .cmp(&a.tier)
            .then(
                b.title_sim
                    .max(b.kw_sim)
                    .partial_cmp(&a.title_sim.max(a.kw_sim))
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(a.id.cmp(&b.id))
    });
    scored.truncate(SIMILAR_LIMIT);

    let mut results = Vec::with_capacity(scored.len());
    for c in scored {
        if let Some(entry) = get_entry(conn, c.id)? {
            results.push(SimilarEntry {
                entry,
                title_sim: c.title_sim,
                kw_sim: c.kw_sim,
                tier: c.tier,
                reason: c.reason,
            });
        }
    }
    Ok(results)
}

/// One scored candidate, before tier filtering. Kept separate from
/// [`SimilarEntry`] so scoring never has to load entry bodies, and so the replay
/// harness can see sub-threshold scores (how much headroom the thresholds have)
/// without a second implementation of the scoring rules.
struct ScoredCandidate {
    id: i64,
    title_sim: f64,
    kw_sim: f64,
    tier: similarity::Tier,
    reason: similarity::Reason,
}

/// Score every entry in the base against the incoming one.
fn score_candidates(
    conn: &Connection,
    title: &str,
    kws: &[String],
    category: &str,
) -> Result<Vec<ScoredCandidate>, Box<dyn std::error::Error>> {
    let n: usize =
        conn.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get::<_, i64>(0))? as usize;
    if n == 0 {
        return Ok(Vec::new());
    }

    // Document frequency per keyword, grouped on LOWER so the keywords table's
    // stored casing never matters.
    let mut df: HashMap<String, usize> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT LOWER(keyword), COUNT(DISTINCT entry_id) FROM keywords GROUP BY LOWER(keyword)",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
        })?;
        // Propagate row errors rather than skipping the row. Every column read
        // here is NOT NULL, so a failure means the DB itself is unwell — and a
        // dropped row is invisible yet changes the verdict: a missing document
        // frequency reads as df = 0, i.e. the rarest possible keyword.
        for row in rows {
            let (kw, count) = row?;
            df.insert(kw, count);
        }
    }

    let mut cand_kws: HashMap<i64, Vec<String>> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT entry_id, LOWER(keyword) FROM keywords")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (id, kw) = row?;
            cand_kws.entry(id).or_default().push(kw);
        }
    }

    let normalized_new = similarity::norm(title);
    let no_kws: Vec<String> = Vec::new();
    let mut scored = Vec::new();
    let mut stmt = conn.prepare("SELECT id, title, source FROM entries")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    // Likewise: a skipped candidate is a duplicate that silently never gets
    // compared, so the add would be accepted as new.
    for row in rows {
        let (id, cand_title, source) = row?;
        let title_sim = similarity::title_sim(title, &cand_title);
        let exact = normalized_new == similarity::norm(&cand_title);
        let mut kw_sim = similarity::kw_sim(kws, cand_kws.get(&id).unwrap_or(&no_kws), &df, n);
        // Markdown-imported entries share one keyword set per source file, so
        // their keyword agreement is structural rather than topical.
        if source == "shared" {
            kw_sim *= similarity::SHARED_KW_DAMPING;
        }
        scored.push(ScoredCandidate {
            id,
            title_sim,
            kw_sim,
            tier: similarity::classify(title_sim, kw_sim, exact, category),
            reason: similarity::reason(title_sim, kw_sim, exact),
        });
    }
    Ok(scored)
}

/// Sanitize a user query for FTS5 MATCH.
/// Wraps each word in double quotes to treat it as a literal phrase token,
/// preventing FTS5 operators (OR, NOT, NEAR, *, etc.) from being interpreted.
/// Split a query into words by whitespace, hyphens, underscores, and CamelCase boundaries.
/// This ensures queries like "auth-API", "feature_name", and "AuthAPI" are split into
/// individual tokens for better search coverage.
/// When a segment splits at CamelCase boundaries, the original compound spelling is also
/// included alongside the individual parts (mirroring `score_identifier` in `keywords.rs`),
/// so the precise compound can match while preserving the parts as fallbacks.
fn split_query_words(query: &str) -> Vec<&str> {
    let mut words = Vec::new();
    for segment in query.split(|c: char| c.is_whitespace() || c == '-' || c == '_') {
        if segment.is_empty() {
            continue;
        }
        // Split CamelCase: find boundaries where lowercase->uppercase transition occurs
        let bytes = segment.as_bytes();
        let mut start = 0;
        let mut parts = Vec::new();
        for i in 1..bytes.len() {
            let prev = bytes[i - 1] as char;
            let curr = bytes[i] as char;
            // Split at lowercase->uppercase boundary (e.g., "auth" | "API")
            // Also split at uppercase->uppercase+lowercase boundary (e.g., "API" | "Key")
            let split_here = (prev.is_lowercase() && curr.is_uppercase())
                || (i + 1 < bytes.len()
                    && prev.is_uppercase()
                    && curr.is_uppercase()
                    && (bytes[i + 1] as char).is_lowercase());
            if split_here {
                let part = &segment[start..i];
                if !part.is_empty() {
                    parts.push(part);
                }
                start = i;
            }
        }
        let rest = &segment[start..];
        if !rest.is_empty() {
            parts.push(rest);
        }
        if parts.len() > 1 {
            words.push(segment);
        }
        words.extend(parts);
    }
    words
}

fn sanitize_fts_query(query: &str) -> String {
    let words: Vec<String> = split_query_words(query)
        .into_iter()
        .map(|w| {
            // Escape any embedded double quotes
            let escaped = w.replace('"', "\"\"");
            format!("\"{escaped}\"")
        })
        .collect();
    if words.is_empty() {
        "\"\"".to_string()
    } else {
        // Join with OR, not the FTS5 default (implicit AND). A raw multi-word query
        // (e.g. a whole user question pasted in) would otherwise require *every* term
        // to be present and match almost nothing, dropping the ranked FTS results and
        // leaving only the unranked keyword/LIKE fallbacks. With OR, any term matching
        // surfaces the entry and bm25 still ranks entries that hit more/rarer terms
        // highest, so common stopwords are naturally down-weighted.
        words.join(" OR ")
    }
}

fn row_to_entry(row: &rusqlite::Row) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: row.get(0)?,
        title: row.get(1)?,
        content: row.get(2)?,
        category: row.get(3)?,
        source: row.get(4)?,
        source_file: row.get(5)?,
        file_hash: row.get(6)?,
        status: row.get(7)?,
        uid: row.get(8)?,
        superseded_by: row.get(9)?,
        supersedes: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        project: row.get(13)?,
        rank: None,
    })
}

/// Build Entry from a row with rank at column index 14
fn row_to_entry_with_rank(row: &rusqlite::Row) -> rusqlite::Result<Entry> {
    let raw_rank: f64 = row.get(14)?;
    let score = 1.0 / (1.0 + raw_rank.abs());
    Ok(Entry {
        id: row.get(0)?,
        title: row.get(1)?,
        content: row.get(2)?,
        category: row.get(3)?,
        source: row.get(4)?,
        source_file: row.get(5)?,
        file_hash: row.get(6)?,
        status: row.get(7)?,
        uid: row.get(8)?,
        superseded_by: row.get(9)?,
        supersedes: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        project: row.get(13)?,
        rank: Some(score),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    fn setup_test_db() -> (Connection, NamedTempFile) {
        let tmp = NamedTempFile::new().unwrap();
        let conn = init_db(tmp.path()).unwrap();
        (conn, tmp)
    }

    #[test]
    fn test_init_db_creates_tables() {
        let (conn, _tmp) = setup_test_db();
        // Verify entries table exists
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='entries'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        // Verify schema_version table exists
        let sv_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sv_count, 1);

        // Verify schema version is set
        let version: i64 = conn
            .query_row("SELECT version FROM schema_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn test_busy_timeout_is_set() {
        let (conn, _tmp) = setup_test_db();
        let timeout: i64 = conn
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(timeout, 5000);
    }

    #[test]
    fn test_add_and_get_entry() {
        let (conn, _tmp) = setup_test_db();
        let kws = vec!["rust".to_string(), "test".to_string()];
        let id = add_entry(
            &conn,
            "Test",
            "Content here",
            &kws,
            "arch",
            "local",
            None,
            None,
        )
        .unwrap();
        assert!(id > 0);

        let entry = get_entry(&conn, id).unwrap().unwrap();
        assert_eq!(entry.title, "Test");
        assert_eq!(entry.content, "Content here");
        assert_eq!(entry.category, "arch");
        assert_eq!(entry.source, "local");
        assert_eq!(entry.status, "active");
    }

    #[test]
    fn test_replace_keywords_dedupes_case_variants() {
        let (conn, _tmp) = setup_test_db();
        let id = add_entry(
            &conn,
            "T",
            "C",
            &["old".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        replace_keywords(
            &conn,
            id,
            &["Alpha".to_string(), "alpha".to_string(), "beta".to_string()],
        )
        .unwrap();
        let retrieved = get_keywords(&conn, id).unwrap();
        assert_eq!(retrieved, vec!["alpha".to_string(), "beta".to_string()]);
    }

    #[test]
    fn test_get_keywords() {
        let (conn, _tmp) = setup_test_db();
        let kws = vec!["alpha".to_string(), "Beta".to_string()];
        let id = add_entry(&conn, "T", "C", &kws, "", "local", None, None).unwrap();
        let retrieved = get_keywords(&conn, id).unwrap();
        // Keywords are lowercased on insert
        assert!(retrieved.contains(&"alpha".to_string()));
        assert!(retrieved.contains(&"beta".to_string()));
    }

    #[test]
    fn test_delete_entry() {
        let (conn, _tmp) = setup_test_db();
        let id = add_entry(&conn, "Del", "To delete", &[], "", "local", None, None).unwrap();
        delete_entry(&conn, id).unwrap();
        assert!(get_entry(&conn, id).unwrap().is_none());
    }

    #[test]
    fn test_fts_search() {
        let (conn, _tmp) = setup_test_db();
        add_entry(
            &conn,
            "OAuth Login",
            "OAuth 2.0 PKCE flow for authentication",
            &["oauth".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        add_entry(
            &conn,
            "Database Schema",
            "SQLite with FTS5",
            &["database".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();

        let results = search_entries(
            &conn, "OAuth", false, None, None, None, None, None, None, None, 10,
        )
        .unwrap();
        assert!(!results.is_empty());
        assert_eq!(results[0].title, "OAuth Login");
    }

    #[test]
    fn test_fts_multiword_query_is_or_not_and() {
        // A raw multi-word query (like a pasted user question) must not require ALL
        // terms via FTS5's implicit AND. With OR semantics, an entry matching some of
        // the terms still surfaces, and bm25 ranks the best match first.
        let (conn, _tmp) = setup_test_db();
        add_entry(
            &conn,
            "Token refresh flow",
            "How the auth middleware refreshes the access token",
            &["auth".to_string(), "token".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        add_entry(
            &conn,
            "Logging config",
            "Structured logging and log levels",
            &["logging".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();

        // No single entry contains every word, but the first entry matches several.
        // Under the old AND semantics this returned 0 ranked FTS hits.
        let results = search_entries(
            &conn,
            "how does the auth middleware refresh a token",
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            10,
        )
        .unwrap();
        assert!(
            !results.is_empty(),
            "OR query should match an entry sharing some terms"
        );
        assert_eq!(
            results[0].title, "Token refresh flow",
            "the entry matching more/rarer terms should rank first"
        );
        // rank=Some proves this came from the ranked FTS (OR) path, not an unranked
        // keyword/LIKE fallback — i.e. it's a genuine OR-semantics regression guard.
        assert!(
            results[0].rank.is_some(),
            "top hit must come from the FTS path (ranked), not a fallback"
        );
    }

    #[test]
    fn test_fts_japanese_space_separated_keywords_or_matched() {
        // Japanese has no word boundaries, so OR only helps once the query is split
        // into *space-separated* keywords (which the instructions tell the model to
        // do). Each 3+ char keyword is trigram-matched; OR surfaces entries hitting
        // any of them. A raw no-space phrase would stay a single strict-phrase token.
        let (conn, _tmp) = setup_test_db();
        add_entry(
            &conn,
            "トークン更新フロー",
            "認証トークンの更新フローの説明",
            &["auth".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        add_entry(
            &conn,
            "スキーマ定義",
            "データベースのスキーマ定義",
            &["schema".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();

        // Space-separated keywords spanning both entries: OR matches both. Under the
        // old AND semantics, no single entry contains both terms → 0 ranked hits.
        let results = search_entries(
            &conn,
            "トークン スキーマ",
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            10,
        )
        .unwrap();
        let titles: Vec<&str> = results.iter().map(|e| e.title.as_str()).collect();
        assert!(
            titles.contains(&"トークン更新フロー"),
            "OR should surface the トークン entry: {titles:?}"
        );
        assert!(
            titles.contains(&"スキーマ定義"),
            "OR should surface the スキーマ entry: {titles:?}"
        );
        // Both 3+ char keywords match via the ranked FTS (OR) path, not the LIKE
        // fallback — guards against the test silently passing through a fallback.
        assert!(
            results.iter().all(|e| e.rank.is_some()),
            "Japanese keyword matches should come from the FTS path"
        );
    }

    #[test]
    fn test_search_dedups_titles_and_fills_limit() {
        // Several entries share a title; two have unique titles. All match the query.
        // A duplicate title must not consume a result slot and crowd out unique
        // candidates: the bounded over-fetch (limit + margin) plus progressive id/title
        // dedup must still fill `limit` with distinct titles. (Regression: a tight SQL
        // LIMIT applied before dedup could return fewer than `limit` rows.)
        let (conn, _tmp) = setup_test_db();
        // Identical content → equal bm25 rank, so ordering falls to updated_at DESC.
        for _ in 0..3 {
            add_entry(&conn, "Dup", "needle term", &[], "", "local", None, None).unwrap();
        }
        add_entry(
            &conn,
            "Unique A",
            "needle term",
            &[],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        add_entry(
            &conn,
            "Unique B",
            "needle term",
            &[],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        // Force the duplicate-title rows to sort first. A pre-fix tight `LIMIT 3` would
        // then fetch three "Dup" rows and collapse to one; the fix reads past them and
        // fills the limit with distinct titles.
        conn.execute(
            "UPDATE entries SET updated_at = '2099-01-09T00:00:00' WHERE title = 'Dup'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE entries SET updated_at = '2099-01-08T00:00:00' WHERE title = 'Unique A'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE entries SET updated_at = '2099-01-07T00:00:00' WHERE title = 'Unique B'",
            [],
        )
        .unwrap();

        let results = search_entries(
            &conn, "needle", false, None, None, None, None, None, None, None, 3,
        )
        .unwrap();
        assert_eq!(
            results.len(),
            3,
            "should fill the limit with distinct-title entries, not stop short on dups"
        );
        let titles: std::collections::HashSet<String> =
            results.iter().map(|e| e.title.to_lowercase()).collect();
        assert_eq!(titles.len(), 3, "titles must be unique: {titles:?}");
    }

    #[test]
    fn test_search_limit_zero_returns_empty() {
        // A scope must never return more than `limit` rows; limit=0 → no rows.
        let (conn, _tmp) = setup_test_db();
        add_entry(
            &conn,
            "Anything",
            "needle term",
            &[],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        assert!(
            search_entries(
                &conn, "needle", false, None, None, None, None, None, None, None, 0
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn test_search_separator_only_query_is_empty_not_error() {
        // An all-separator query tokenizes to zero words; it must return empty rather
        // than build invalid SQL (`WHERE ()`) — on both the FTS and keyword_only paths.
        let (conn, _tmp) = setup_test_db();
        add_entry(
            &conn,
            "Anything",
            "needle term",
            &[],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        assert!(
            search_entries(
                &conn,
                "  --  __ ",
                false,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                5
            )
            .unwrap()
            .is_empty()
        );
        assert!(
            search_entries(
                &conn,
                "  --  __ ",
                true,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                5
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn test_keyword_search() {
        let (conn, _tmp) = setup_test_db();
        add_entry(
            &conn,
            "A",
            "content",
            &["mykey".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();

        let results = search_entries(
            &conn, "mykey", true, None, None, None, None, None, None, None, 10,
        )
        .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "A");
    }

    #[test]
    fn test_search_status_filter_all_paths() {
        // The status filter is threaded through append_filters, which is used by the
        // FTS, keyword-only, and LIKE-fallback query paths. Exercise each so a wrong
        // placeholder number or a missing filter on any path is caught.
        let (conn, _tmp) = setup_test_db();
        // Two entries sharing tokens but with different statuses. Japanese content
        // gives us a 2-char query that drops to the LIKE fallback.
        add_entry_full(
            &conn,
            "Plan OAuth 認証",
            "proposed OAuth 認証 work",
            &["oauth".to_string()],
            "plan",
            "local",
            None,
            None,
            None,
            Some("proposed"),
            None,
            None,
            None,
        )
        .unwrap();
        add_entry_full(
            &conn,
            "Done OAuth 認証",
            "accepted OAuth 認証 work",
            &["oauth".to_string()],
            "plan",
            "local",
            None,
            None,
            None,
            Some("accepted"),
            None,
            None,
            None,
        )
        .unwrap();

        // FTS path (3+ char English query)
        let r = search_entries(
            &conn,
            "OAuth",
            false,
            None,
            None,
            Some("proposed"),
            None,
            None,
            None,
            None,
            10,
        )
        .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].title, "Plan OAuth 認証");

        // keyword-only path
        let r = search_entries(
            &conn,
            "oauth",
            true,
            None,
            None,
            Some("accepted"),
            None,
            None,
            None,
            None,
            10,
        )
        .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].title, "Done OAuth 認証");

        // LIKE fallback path (2-char CJK query that trigram FTS cannot match)
        let r = search_entries(
            &conn,
            "認証",
            false,
            None,
            None,
            Some("proposed"),
            None,
            None,
            None,
            None,
            10,
        )
        .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].title, "Plan OAuth 認証");

        // No status filter returns both
        let r = search_entries(
            &conn, "OAuth", false, None, None, None, None, None, None, None, 10,
        )
        .unwrap();
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn test_update_entry() {
        let (conn, _tmp) = setup_test_db();
        let id = add_entry(&conn, "Old", "old content", &[], "", "local", None, None).unwrap();
        let now = "2026-01-01T00:00:00".to_string();
        update_entry(
            &conn,
            id,
            Some("New Title"),
            Some("new content"),
            None,
            &now,
        )
        .unwrap();

        let entry = get_entry(&conn, id).unwrap().unwrap();
        assert_eq!(entry.title, "New Title");
        assert_eq!(entry.content, "new content");
    }

    #[test]
    fn test_update_entry_status() {
        let (conn, _tmp) = setup_test_db();
        let old_id = add_entry(&conn, "Old", "old", &[], "", "local", None, None).unwrap();
        let new_id = add_entry(&conn, "New", "new", &[], "", "local", None, None).unwrap();
        let new_entry = get_entry(&conn, new_id).unwrap().unwrap();
        update_entry_status(&conn, old_id, "deprecated", Some(&new_entry.uid)).unwrap();

        let entry = get_entry(&conn, old_id).unwrap().unwrap();
        assert_eq!(entry.status, "deprecated");
        assert_eq!(entry.superseded_by, Some(new_entry.uid));
    }

    #[test]
    fn test_fts_trigram_japanese() {
        let (conn, _tmp) = setup_test_db();
        add_entry(
            &conn,
            "認証フロー",
            "JWTトークンを使った認証フローの説明",
            &["auth".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        add_entry(
            &conn,
            "レート制限",
            "APIのレート制限は100リクエスト/分",
            &["rate-limit".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();

        // 3+ char Japanese query via trigram FTS
        let results = search_entries(
            &conn,
            "トークン",
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            10,
        )
        .unwrap();
        assert!(!results.is_empty(), "trigram should match 3+ char Japanese");
        assert_eq!(results[0].title, "認証フロー");

        // 2-char Japanese query falls back to LIKE
        let results = search_entries(
            &conn, "認証", false, None, None, None, None, None, None, None, 10,
        )
        .unwrap();
        assert!(
            !results.is_empty(),
            "LIKE fallback should match 2-char Japanese"
        );
        assert_eq!(results[0].title, "認証フロー");

        // Multi-word Japanese query
        let results = search_entries(
            &conn,
            "レート制限",
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            10,
        )
        .unwrap();
        assert!(!results.is_empty(), "should match multi-char Japanese");
    }

    fn kws(ks: &[&str]) -> Vec<String> {
        ks.iter().map(|s| s.to_string()).collect()
    }

    /// Add `count` filler entries so document frequencies are realistic: with a
    /// handful of entries almost every keyword is "rare" and nothing is generic.
    fn add_filler(conn: &Connection, count: usize) {
        for i in 0..count {
            add_entry(
                conn,
                &format!("Filler topic {i}"),
                "filler body",
                &kws(&["generic", &format!("filler_only_{i}")]),
                "",
                "local",
                None,
                None,
            )
            .unwrap();
        }
    }

    #[test]
    fn test_find_similar_entries() {
        let (conn, _tmp) = setup_test_db();
        add_entry(
            &conn,
            "OAuth Flow",
            "OAuth details",
            &kws(&["oauth"]),
            "",
            "local",
            None,
            None,
        )
        .unwrap();

        let similar = find_similar_entries(&conn, "OAuth Flow", &kws(&["oauth"]), "").unwrap();
        assert!(!similar.is_empty());
        assert_eq!(similar[0].tier, similarity::Tier::Block);
        assert_eq!(similar[0].reason, similarity::Reason::SameTitle);
    }

    /// The regression this whole change exists for: an entry on a brand-new topic
    /// that happens to share only high-frequency keywords must not be reported at
    /// all. Under the old "keyword IN (...)" rule this returned hits, and the add
    /// was refused.
    #[test]
    fn test_find_similar_entries_ignores_generic_keyword_overlap() {
        let (conn, _tmp) = setup_test_db();
        add_filler(&conn, 20);

        let similar = find_similar_entries(
            &conn,
            "Homebrew formula release automation",
            &kws(&["generic", "homebrew", "formula", "tap", "bottle"]),
            "",
        )
        .unwrap();

        assert!(
            similar.is_empty(),
            "sharing only a near-universal keyword must not flag anything, got {}",
            similar
                .iter()
                .map(|s| format!("{} ({:?}, k={:.2})", s.entry.title, s.tier, s.kw_sim))
                .collect::<Vec<_>>()
                .join("; ")
        );
    }

    #[test]
    fn test_find_similar_entries_blocks_formatting_only_title_differences() {
        let (conn, _tmp) = setup_test_db();
        add_filler(&conn, 20);
        add_entry(
            &conn,
            "OAuth Flow",
            "body",
            &kws(&["oauth"]),
            "",
            "local",
            None,
            None,
        )
        .unwrap();

        for variant in [
            "oauth flow",
            "OAuth  Flow",
            "OAuth-Flow",
            "ＯＡｕｔｈ　Ｆｌｏｗ",
        ] {
            let similar = find_similar_entries(&conn, variant, &kws(&["oauth"]), "").unwrap();
            assert_eq!(
                similar.first().map(|s| s.tier),
                Some(similarity::Tier::Block),
                "{variant:?} is the same title modulo formatting and must block"
            );
        }
    }

    /// `context` entries are append-only session logs: repeated titles and the
    /// shared `conversation-log` tag are the convention, not a mistake.
    #[test]
    fn test_find_similar_entries_never_blocks_context_entries() {
        let (conn, _tmp) = setup_test_db();
        add_filler(&conn, 20);
        add_entry(
            &conn,
            "作業ログ",
            "body",
            &kws(&["conversation-log", "dedupe"]),
            "context",
            "local",
            None,
            None,
        )
        .unwrap();

        let similar = find_similar_entries(
            &conn,
            "作業ログ",
            &kws(&["conversation-log", "dedupe"]),
            "context",
        )
        .unwrap();

        assert!(
            similar.iter().all(|s| s.tier != similarity::Tier::Block),
            "an identical-title context entry must warn, never block"
        );
        assert_eq!(
            similar.first().map(|s| s.tier),
            Some(similarity::Tier::Warn)
        );
    }

    /// Entries imported from one markdown file all carry that file's keyword set,
    /// so identical keywords across unrelated `shared` entries prove nothing.
    #[test]
    fn test_find_similar_entries_damps_shared_source_keyword_overlap() {
        let (conn, _tmp) = setup_test_db();
        add_filler(&conn, 20);
        let file_kws = kws(&["alpha", "beta", "gamma", "delta"]);
        add_entry(
            &conn,
            "Embedded Commands への新コマンド追加方法",
            "body",
            &file_kws,
            "exported",
            "shared",
            None,
            None,
        )
        .unwrap();

        // Same file-level keywords, entirely unrelated title.
        let similar =
            find_similar_entries(&conn, "Search Logging 機能", &file_kws, "exported").unwrap();

        assert!(
            similar.iter().all(|s| s.tier != similarity::Tier::Block),
            "file-level keyword collision must never block"
        );
    }

    /// The old implementation interpolated the raw title into an FTS `MATCH`
    /// expression, so these titles raised a syntax error that was swallowed by an
    /// `if let Ok(..)`, silently skipping a whole detection stage.
    #[test]
    fn test_find_similar_entries_handles_fts_metacharacters_in_title() {
        let (conn, _tmp) = setup_test_db();
        for title in [
            r#"ADR: "user-scope" store"#,
            "add: dedupe (NEAR/2) -* OR AND",
            r#"quote " and colon : together"#,
        ] {
            add_entry(
                &conn,
                title,
                "body",
                &kws(&["adr", "scope"]),
                "decisions",
                "local",
                None,
                None,
            )
            .unwrap();

            let similar =
                find_similar_entries(&conn, title, &kws(&["adr", "scope"]), "decisions").unwrap();
            assert_eq!(
                similar.first().map(|s| s.tier),
                Some(similarity::Tier::Block),
                "{title:?} must still be recognized as the same title"
            );
        }
    }

    #[test]
    fn test_stats() {
        let (conn, _tmp) = setup_test_db();
        add_entry(
            &conn,
            "A",
            "a",
            &["k1".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        add_entry(
            &conn,
            "B",
            "b",
            &["k2".to_string()],
            "",
            "shared",
            Some("f.md"),
            Some("hash"),
        )
        .unwrap();

        let stats = get_stats(&conn).unwrap();
        assert_eq!(stats.total, 2);
        assert_eq!(stats.local, 1);
        assert_eq!(stats.shared, 1);
        assert_eq!(stats.keywords, 2);
    }

    #[test]
    fn test_purge_by_source() {
        let (conn, _tmp) = setup_test_db();
        add_entry(&conn, "A", "a", &[], "", "local", None, None).unwrap();
        add_entry(&conn, "B", "b", &[], "", "local", None, None).unwrap();
        add_entry(&conn, "C", "c", &[], "", "shared", Some("f.md"), Some("h")).unwrap();

        let count = purge_by_source(&conn, "local").unwrap();
        assert_eq!(count, 2);
        let stats = get_stats(&conn).unwrap();
        assert_eq!(stats.total, 1);
    }

    #[test]
    fn test_migration_from_legacy_db() {
        // Create a DB with the original schema (no source, no status)
        let tmp = NamedTempFile::new().unwrap();
        let conn = Connection::open(tmp.path()).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
            .unwrap();
        conn.execute_batch(
            "CREATE TABLE entries (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                title TEXT NOT NULL,
                content TEXT NOT NULL,
                category TEXT NOT NULL DEFAULT '',
                source_file TEXT,
                file_hash TEXT,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            );
            CREATE TABLE keywords (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                entry_id INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
                keyword TEXT NOT NULL
            );
            CREATE VIRTUAL TABLE entries_fts USING fts5(title, content, content='entries', content_rowid='id');",
        ).unwrap();
        conn.execute(
            "INSERT INTO entries (title, content, category) VALUES ('Test', 'Content', 'local')",
            [],
        )
        .unwrap();
        drop(conn);

        // Open with migration
        let (conn, migrated) = open_db(tmp.path()).unwrap();
        assert!(migrated);

        // Verify new columns exist
        let entry: String = conn
            .query_row("SELECT status FROM entries LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(entry, "active");

        // Verify schema version was set
        assert_eq!(get_schema_version(&conn), SCHEMA_VERSION);
    }

    #[test]
    fn test_migration_v5_adds_project_column() {
        // A v5-shaped DB (uid/supersedes present, project absent) with no
        // schema_version row. The legacy detector must report 5 here — if it treats
        // "has uid" as current, migration 6 never runs and the column never appears.
        let tmp = NamedTempFile::new().unwrap();
        let conn = Connection::open(tmp.path()).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")
            .unwrap();
        conn.execute_batch(
            "CREATE TABLE entries (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                title TEXT NOT NULL,
                content TEXT NOT NULL,
                category TEXT NOT NULL DEFAULT '',
                source TEXT NOT NULL DEFAULT 'local',
                source_file TEXT,
                file_hash TEXT,
                status TEXT NOT NULL DEFAULT 'active',
                uid TEXT NOT NULL DEFAULT '',
                superseded_by TEXT,
                supersedes TEXT,
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            );
            CREATE TABLE keywords (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                entry_id INTEGER NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
                keyword TEXT NOT NULL
            );
            CREATE VIRTUAL TABLE entries_fts USING fts5(
                title, content, content='entries', content_rowid='id', tokenize='trigram'
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO entries (title, content, uid) VALUES ('Legacy', 'Body', 'a1b2c3d4e5f6')",
            [],
        )
        .unwrap();
        drop(conn);

        let (conn, migrated) = open_db(tmp.path()).unwrap();
        assert!(migrated, "a v5 DB must run migration 6");
        assert_eq!(get_schema_version(&conn), SCHEMA_VERSION);

        // The pre-existing row survives; its project is unknowable, so NULL.
        let legacy = get_entry(&conn, 1).unwrap().unwrap();
        assert_eq!(legacy.title, "Legacy");
        assert!(legacy.project.is_none());

        // And the new column is writable/readable end to end.
        let id = add_entry_full(
            &conn,
            "Fresh",
            "Body",
            &[],
            "",
            "local",
            None,
            None,
            None,
            None,
            None,
            None,
            Some("syarihu/local-knowledge-cli"),
        )
        .unwrap();
        assert_eq!(
            get_entry(&conn, id).unwrap().unwrap().project.as_deref(),
            Some("syarihu/local-knowledge-cli")
        );
        drop(conn);

        // Re-opening an already-migrated DB is a no-op.
        let (_conn, migrated_again) = open_db(tmp.path()).unwrap();
        assert!(!migrated_again, "a v6 DB must not migrate again");

        cleanup_backups(tmp.path(), 0).ok();
    }

    #[test]
    fn test_migration_7_keeps_each_entry_s_keyword_order() {
        // The rewrite deletes an entry's keywords and re-inserts them, and `get_keywords`
        // returns insertion order — which `export` reads as the group, and therefore the
        // file name. Reordering here would rename a store's files.
        //
        // `reverse_unordered_selects` is SQLite's own way of exposing this: it flips the
        // order of any query whose order is not pinned, which is exactly what an
        // unspecified order is allowed to do. So `migrate` runs on a connection with it
        // on, and this test fails without the `ORDER BY`.
        let tmp = NamedTempFile::new().unwrap();
        let conn = init_db(tmp.path()).unwrap();
        let id = add_entry(
            &conn,
            "T",
            "body",
            &[
                "zebra".to_string(),
                "apple".to_string(),
                "mango".to_string(),
            ],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        // Denormalize the middle one in place, so the migration has to rewrite the entry
        // without disturbing the order around it.
        conn.execute(
            "UPDATE keywords SET keyword = 'APPLE' WHERE entry_id = ?1 AND keyword = 'apple'",
            params![id],
        )
        .unwrap();
        conn.execute("UPDATE schema_version SET version = 6", [])
            .unwrap();
        drop(conn);

        let conn = Connection::open(tmp.path()).unwrap();
        conn.execute_batch("PRAGMA reverse_unordered_selects = ON")
            .unwrap();
        assert!(migrate(tmp.path(), &conn).unwrap(), "the version moved");
        assert_eq!(
            get_keywords(&conn, id).unwrap(),
            vec!["zebra", "apple", "mango"],
            "the first keyword names the exported file"
        );
        drop(conn);
        cleanup_backups(tmp.path(), 0).ok();
    }

    #[test]
    fn test_migration_7_reports_itself_even_with_nothing_to_rewrite() {
        // A v6 DB whose keywords are already normalized still gets its version moved to
        // 7, so it was migrated. Reporting otherwise skips the backup cleanup and the
        // notice — and the backup taken on the way in is then never trimmed.
        let tmp = NamedTempFile::new().unwrap();
        let conn = init_db(tmp.path()).unwrap();
        add_entry(
            &conn,
            "T",
            "body",
            &["already-normal".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        conn.execute("UPDATE schema_version SET version = 6", [])
            .unwrap();
        drop(conn);

        let (conn, migrated) = open_db(tmp.path()).unwrap();
        assert!(
            migrated,
            "the version moved from 6 to 7, so a migration ran"
        );
        assert_eq!(get_schema_version(&conn), 7);
        drop(conn);
        cleanup_backups(tmp.path(), 0).ok();
    }

    #[test]
    fn test_a_failed_keyword_rewrite_leaves_no_transaction_open() {
        // Unreleased, the savepoint's transaction stays open and the connection this
        // error is returned with still holds the write lock — so whatever touches the
        // database next waits on a migration that already failed.
        let tmp = NamedTempFile::new().unwrap();
        let conn = init_db(tmp.path()).unwrap();
        let id = add_entry(
            &conn,
            "T",
            "body",
            &["keep-me".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "INSERT INTO keywords (entry_id, keyword) VALUES (?1, 'MiXeD')",
            params![id],
        )
        .unwrap();
        conn.execute("UPDATE schema_version SET version = 6", [])
            .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER refuse_keywords BEFORE INSERT ON keywords
             BEGIN SELECT RAISE(ABORT, 'no inserts'); END;",
        )
        .unwrap();

        assert!(
            migrate(tmp.path(), &conn).is_err(),
            "the migration must fail"
        );
        assert!(
            conn.is_autocommit(),
            "a failed migration must not leave a transaction open"
        );

        conn.execute_batch("DROP TRIGGER refuse_keywords").unwrap();
        drop(conn);
        cleanup_backups(tmp.path(), 0).ok();
    }

    #[test]
    fn test_a_failed_keyword_update_leaves_no_transaction_open() {
        // The same omission on `lk edit --keywords`, the everyday path into it.
        let (conn, _tmp) = setup_test_db();
        let id = add_entry(
            &conn,
            "T",
            "body",
            &["keep-me".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TRIGGER refuse_keywords BEFORE INSERT ON keywords
             BEGIN SELECT RAISE(ABORT, 'no inserts'); END;",
        )
        .unwrap();

        assert!(
            update_entry(&conn, id, None, None, Some(&["fresh".to_string()]), "now").is_err(),
            "the update must fail"
        );
        assert!(
            conn.is_autocommit(),
            "a failed keyword update must not leave a transaction open"
        );
    }

    #[test]
    fn test_migration_7_rolls_back_a_failed_keyword_rewrite() {
        // The rewrite deletes an entry's keywords before re-inserting them. If the
        // insert fails, the delete has to go with it — otherwise the keywords are gone
        // and the version still says 6, with nothing left to recover from.
        let tmp = NamedTempFile::new().unwrap();
        let conn = init_db(tmp.path()).unwrap();
        let id = add_entry(
            &conn,
            "T",
            "body",
            &["keep-me".to_string(), "and-me".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        // Back to a pre-normalization state, with a keyword the migration must rewrite.
        conn.execute(
            "INSERT INTO keywords (entry_id, keyword) VALUES (?1, 'MiXeD')",
            params![id],
        )
        .unwrap();
        conn.execute("UPDATE schema_version SET version = 6", [])
            .unwrap();
        // ...and an insert that always fails, so the rewrite cannot complete.
        conn.execute_batch(
            "CREATE TRIGGER refuse_keywords BEFORE INSERT ON keywords
             BEGIN SELECT RAISE(ABORT, 'no inserts'); END;",
        )
        .unwrap();
        drop(conn);

        assert!(
            open_db(tmp.path()).is_err(),
            "the migration must fail rather than press on"
        );

        // Reopen past the trigger and check nothing was lost.
        let conn = Connection::open(tmp.path()).unwrap();
        conn.execute_batch("DROP TRIGGER refuse_keywords").unwrap();
        let mut kws: Vec<String> = conn
            .prepare("SELECT keyword FROM keywords WHERE entry_id = ?1")
            .unwrap()
            .query_map(params![id], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        kws.sort();
        assert_eq!(kws, vec!["MiXeD", "and-me", "keep-me"]);
        assert_eq!(
            get_schema_version(&conn),
            6,
            "the version must not advance past a rewrite that did not happen"
        );
        drop(conn);
        cleanup_backups(tmp.path(), 0).ok();
    }

    #[test]
    fn test_migration_6_survives_partial_application() {
        // Simulate a crash between migration 6's ALTER and the version bump: the
        // column exists while schema_version still says 5. Opening must recover
        // instead of failing forever with "duplicate column name: project".
        let tmp = NamedTempFile::new().unwrap();
        let conn = init_db(tmp.path()).unwrap();
        conn.execute("UPDATE schema_version SET version = 5", [])
            .unwrap();
        drop(conn);

        let (conn, migrated) = open_db(tmp.path()).unwrap();
        assert!(migrated, "the version bump must be re-applied");
        assert_eq!(get_schema_version(&conn), SCHEMA_VERSION);
        // The column is still usable — nothing was dropped or duplicated.
        let id = add_entry_full(
            &conn,
            "T",
            "B",
            &[],
            "",
            "local",
            None,
            None,
            None,
            None,
            None,
            None,
            Some("o/r"),
        )
        .unwrap();
        assert_eq!(
            get_entry(&conn, id).unwrap().unwrap().project.as_deref(),
            Some("o/r")
        );
        drop(conn);
        cleanup_backups(tmp.path(), 0).ok();
    }

    /// The projects used by the filter tests, one per matching shape.
    #[cfg(test)]
    fn seed_projects(conn: &Connection) {
        for project in [
            Some("hoge/app"),
            Some("fuga/app"),
            Some("app"),
            Some("syarihu/local-knowledge-cli"),
            // A GitLab-style subgroup: `repo` must still find it.
            Some("group/sub/repo"),
            None,
        ] {
            add_entry_full(
                conn,
                &format!("entry for {}", project.unwrap_or("none")),
                "shared body text",
                &[],
                "",
                "local",
                None,
                None,
                None,
                None,
                None,
                None,
                project,
            )
            .unwrap();
        }
    }

    /// `add_entry_full` stamps "now", and every row a test inserts lands in the same
    /// second — which lets `ORDER BY updated_at DESC` fall back to scan order and a
    /// ranking test pass for the wrong reason. Pin the timestamp instead.
    fn set_updated_at(conn: &Connection, id: i64, when: &str) {
        conn.execute(
            "UPDATE entries SET updated_at = ?1 WHERE id = ?2",
            params![when, id],
        )
        .unwrap();
    }

    #[test]
    fn test_prefer_project_survives_the_over_fetch_window() {
        // The preference is part of each query's ORDER BY, so it is not bounded by
        // the over-fetch window: bury the preferred entry under more newer rows than
        // the window holds and it still comes back with `limit = 1`.
        let (conn, _tmp) = setup_test_db();
        let preferred = add_entry_full(
            &conn,
            "buried preferred",
            "shared body text",
            &[],
            "",
            "local",
            None,
            None,
            None,
            None,
            None,
            None,
            Some("syarihu/here"),
        )
        .unwrap();
        // The oldest row, so `updated_at DESC` alone would hand it back last of all.
        set_updated_at(&conn, preferred, "2020-01-01T00:00:00");
        for i in 0..(SEARCH_DEDUP_MARGIN + 5) {
            add_entry_full(
                &conn,
                &format!("newer elsewhere {i}"),
                "shared body text",
                &[],
                "",
                "local",
                None,
                None,
                None,
                None,
                None,
                None,
                Some("syarihu/elsewhere"),
            )
            .unwrap();
        }

        let hits = search_entries(
            &conn,
            "shared",
            true,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("syarihu/here"),
            1,
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "buried preferred");
    }

    #[test]
    fn test_no_preference_keeps_keyword_hits_ahead_of_like_hits() {
        // With nothing to prefer, the unranked paths keep their old relationship:
        // keyword hits fill the slots first, and a LIKE-only hit follows. This is what
        // lets the LIKE scan be skipped entirely when keyword hits already fill
        // `limit` — `lk export --query` searches with no preference and limit 100.
        let (conn, _tmp) = setup_test_db();
        let like_only = add_entry_full(
            &conn,
            "reachable by content",
            "the 認証 flow lives here",
            &["zzz".to_string()],
            "",
            "local",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let by_keyword = add_entry_full(
            &conn,
            "reachable by keyword",
            "unrelated body",
            &["認証".to_string()],
            "",
            "local",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        // The keyword hit is the OLDER row, so its lead comes from the path order
        // rather than from `updated_at`.
        set_updated_at(&conn, by_keyword, "2020-01-01T00:00:00");
        set_updated_at(&conn, like_only, "2030-01-01T00:00:00");

        let hits = search_entries(
            &conn, "認証", false, None, None, None, None, None, None, None, 1,
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].id, by_keyword,
            "a keyword hit still comes before a LIKE-only hit when there is no preference"
        );
    }

    #[test]
    fn test_prefer_project_wins_across_the_unranked_paths() {
        // The keyword hit and the LIKE hit are both unranked, so they compete on equal
        // footing. The other project's row is reachable by keyword and is newer; the
        // preferred row is only reachable by content. Deduping per query would let the
        // keyword pass take the single slot before the LIKE pass ever ran.
        let (conn, _tmp) = setup_test_db();
        let preferred = add_entry_full(
            &conn,
            "unranked preferred",
            "the 認証 flow lives here",
            &["zzz".to_string()],
            "",
            "local",
            None,
            None,
            None,
            None,
            None,
            None,
            Some("syarihu/here"),
        )
        .unwrap();
        let newer = add_entry_full(
            &conn,
            "unranked elsewhere",
            "unrelated body",
            &["認証".to_string()],
            "",
            "local",
            None,
            None,
            None,
            None,
            None,
            None,
            Some("syarihu/elsewhere"),
        )
        .unwrap();
        set_updated_at(&conn, preferred, "2020-01-01T00:00:00");
        set_updated_at(&conn, newer, "2030-01-01T00:00:00");

        // Two CJK characters: too short for the trigram index, so this is the
        // keyword-vs-LIKE case rather than a ranked search.
        let hits = search_entries(
            &conn,
            "認証",
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            Some("syarihu/here"),
            1,
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].project.as_deref(),
            Some("syarihu/here"),
            "the preferred entry must win against a keyword hit from another project"
        );
    }

    #[test]
    fn test_prefer_project_wins_the_title_dedup() {
        // Two entries share a title, so only one survives the dedup. The preferred
        // one has to reach it first — deciding afterwards would be too late.
        let (conn, _tmp) = setup_test_db();
        let preferred = add_entry_full(
            &conn,
            "same title",
            "shared body text",
            &["zzz".to_string()],
            "",
            "local",
            None,
            None,
            None,
            None,
            None,
            None,
            Some("syarihu/here"),
        )
        .unwrap();
        let newer = add_entry_full(
            &conn,
            "same title",
            "shared body text",
            &["zzz".to_string()],
            "",
            "local",
            None,
            None,
            None,
            None,
            None,
            None,
            Some("syarihu/elsewhere"),
        )
        .unwrap();
        // The other project's copy is the newer one, so `updated_at DESC` alone would
        // let it win the dedup — only the preference can change that.
        set_updated_at(&conn, preferred, "2020-01-01T00:00:00");
        set_updated_at(&conn, newer, "2030-01-01T00:00:00");

        // All three query paths: keyword-only, ranked FTS, and the short-query LIKE
        // fallback. `zzz` is the only keyword on either entry, so a query of "dy"
        // cannot match through keywords and has to reach the LIKE path — with the
        // auto-extracted keywords an empty list would have produced, it would have
        // matched `%dy%` against "body" and quietly tested the keyword path twice.
        for (query, keyword_only) in [("zzz", true), ("shared", false), ("dy", false)] {
            let hits = search_entries(
                &conn,
                query,
                keyword_only,
                None,
                None,
                None,
                None,
                None,
                None,
                Some("syarihu/here"),
                1,
            )
            .unwrap();
            assert_eq!(hits.len(), 1, "query {query:?}");
            assert_eq!(
                hits[0].project.as_deref(),
                Some("syarihu/here"),
                "the preferred entry must survive the title dedup (query {query:?})"
            );
        }
    }

    #[test]
    fn test_project_filter_exact_never_crosses_owners() {
        // The whole reason the key carries an owner: `hoge/app` must not pick up
        // `fuga/app`, while a bare `app` deliberately finds both (and a bare record).
        let (conn, _tmp) = setup_test_db();
        seed_projects(&conn);

        let exact = ProjectFilter::Exact("hoge/app".to_string());
        let hits = search_entries(
            &conn,
            "shared",
            false,
            None,
            None,
            None,
            None,
            Some(&exact),
            None,
            None,
            10,
        )
        .unwrap();
        let got: Vec<Option<String>> = hits.into_iter().map(|e| e.project).collect();
        assert_eq!(got, vec![Some("hoge/app".to_string())]);

        let bare = ProjectFilter::BareName("app".to_string());
        let hits = search_entries(
            &conn,
            "shared",
            false,
            None,
            None,
            None,
            None,
            Some(&bare),
            None,
            None,
            10,
        )
        .unwrap();
        let mut got: Vec<String> = hits.into_iter().filter_map(|e| e.project).collect();
        got.sort();
        assert_eq!(got, vec!["app", "fuga/app", "hoge/app"]);
    }

    #[test]
    fn test_bare_name_matches_the_last_segment_of_a_deep_namespace() {
        // SQL/Rust agreement alone can't catch a shared misreading of the rule, so
        // pin the rule itself: `repo` finds `group/sub/repo`, `sub` does not.
        let (conn, _tmp) = setup_test_db();
        seed_projects(&conn);

        let hit = ProjectFilter::BareName("repo".to_string());
        assert!(hit.matches(Some("group/sub/repo")));
        let found = search_entries(
            &conn,
            "shared",
            false,
            None,
            None,
            None,
            None,
            Some(&hit),
            None,
            None,
            10,
        )
        .unwrap();
        assert_eq!(
            found
                .iter()
                .filter_map(|e| e.project.as_deref())
                .collect::<Vec<_>>(),
            vec!["group/sub/repo"]
        );

        let miss = ProjectFilter::BareName("sub".to_string());
        assert!(!miss.matches(Some("group/sub/repo")));
        let found = search_entries(
            &conn,
            "shared",
            false,
            None,
            None,
            None,
            None,
            Some(&miss),
            None,
            None,
            10,
        )
        .unwrap();
        assert!(found.is_empty(), "a middle segment is not the repo name");
    }

    #[test]
    fn test_project_filter_sql_and_rust_agree() {
        // `search` filters in SQL (it must, for LIMIT to mean anything) while `list`
        // filters in Rust with `matches`. If the two ever drift, one command silently
        // answers a different question than the other.
        let (conn, _tmp) = setup_test_db();
        seed_projects(&conn);
        let all = list_entries(&conn, None).unwrap();

        for filter in [
            ProjectFilter::Exact("hoge/app".to_string()),
            ProjectFilter::Exact("app".to_string()),
            ProjectFilter::Exact("syarihu/local-knowledge-cli".to_string()),
            ProjectFilter::BareName("app".to_string()),
            ProjectFilter::BareName("local-knowledge-cli".to_string()),
            ProjectFilter::BareName("repo".to_string()),
            ProjectFilter::BareName("sub".to_string()),
            ProjectFilter::Exact("group/sub/repo".to_string()),
            ProjectFilter::BareName("nothing".to_string()),
        ] {
            let mut via_sql: Vec<String> = search_entries(
                &conn,
                "shared",
                false,
                None,
                None,
                None,
                None,
                Some(&filter),
                None,
                None,
                10,
            )
            .unwrap()
            .into_iter()
            .map(|e| e.title)
            .collect();
            let mut via_rust: Vec<String> = all
                .iter()
                .filter(|e| filter.matches(e.project.as_deref()))
                .map(|e| e.title.clone())
                .collect();
            via_sql.sort();
            via_rust.sort();
            assert_eq!(via_sql, via_rust, "SQL and Rust disagree for {filter:?}");
        }
    }

    fn seed_owner_projects(conn: &Connection) {
        for project in [
            Some("example/foo"),
            Some("Example/bar"),
            Some("example2/foo"),
            Some("other/foo"),
            Some("foo"),
            Some("example/sub/repo"),
            Some("other/sub/repo"),
            None,
        ] {
            add_entry_full(
                conn,
                &format!("entry for {}", project.unwrap_or("none")),
                "shared body text",
                &[],
                "",
                "local",
                None,
                None,
                None,
                None,
                None,
                None,
                project,
            )
            .unwrap();
        }
    }

    #[test]
    fn test_owner_filter_for_project_key() {
        assert_eq!(
            OwnerFilter::for_project_key("example/foo"),
            Some(OwnerFilter("example".to_string()))
        );
        assert_eq!(
            OwnerFilter::for_project_key("group/sub/repo"),
            Some(OwnerFilter("group".to_string()))
        );
        assert_eq!(OwnerFilter::for_project_key("foo"), None);
        assert_eq!(OwnerFilter::for_project_key("/foo"), None);
    }

    #[test]
    fn test_owner_filter_sql_and_rust_agree() {
        // `search` filters in SQL, `list` in Rust with `allows`; they must not drift.
        let (conn, _tmp) = setup_test_db();
        seed_owner_projects(&conn);
        let all = list_entries(&conn, None).unwrap();

        for key in [
            "example/foo",
            "EXAMPLE/foo",
            "example2/foo",
            "other/foo",
            "nobody/foo",
            "example/sub/repo",
        ] {
            let filter = OwnerFilter::for_project_key(key).unwrap();
            let mut via_sql: Vec<String> = search_entries(
                &conn,
                "shared",
                false,
                None,
                None,
                None,
                None,
                None,
                Some(&filter),
                None,
                20,
            )
            .unwrap()
            .into_iter()
            .map(|e| e.title)
            .collect();
            let mut via_rust: Vec<String> = all
                .iter()
                .filter(|e| filter.allows(e.project.as_deref()))
                .map(|e| e.title.clone())
                .collect();
            via_sql.sort();
            via_rust.sort();
            assert_eq!(via_sql, via_rust, "SQL and Rust disagree for {key}");
        }
    }

    #[test]
    fn test_search_with_owner_filter_drops_other_owner() {
        let (conn, _tmp) = setup_test_db();
        seed_owner_projects(&conn);
        let filter = OwnerFilter::for_project_key("example/foo").unwrap();
        let mut titles: Vec<String> = search_entries(
            &conn,
            "entry",
            false,
            None,
            None,
            None,
            None,
            None,
            Some(&filter),
            None,
            20,
        )
        .unwrap()
        .into_iter()
        .map(|e| e.title)
        .collect();
        titles.sort();
        assert_eq!(
            titles,
            vec![
                "entry for Example/bar",
                "entry for example/foo",
                "entry for example/sub/repo",
                "entry for foo",
                "entry for none",
            ]
        );
    }

    #[test]
    fn test_search_owner_filter_applies_to_keyword_and_like_paths() {
        let (conn, _tmp) = setup_test_db();
        for project in ["example/foo", "other/foo", "foo"] {
            add_entry_full(
                &conn,
                &format!("note for {project}"),
                "body",
                &["zebra".to_string()],
                "",
                "local",
                None,
                None,
                None,
                None,
                None,
                None,
                Some(project),
            )
            .unwrap();
        }
        let filter = OwnerFilter::for_project_key("example/foo").unwrap();
        for keyword_only in [false, true] {
            let mut titles: Vec<String> = search_entries(
                &conn,
                "zebra",
                keyword_only,
                None,
                None,
                None,
                None,
                None,
                Some(&filter),
                None,
                20,
            )
            .unwrap()
            .into_iter()
            .map(|e| e.title)
            .collect();
            titles.sort();
            assert_eq!(titles, vec!["note for example/foo", "note for foo"]);
        }
        // `dy` is two characters (too short for trigram FTS), names no keyword, and
        // appears only in the content (`body`), so only the LIKE path can match it.
        let mut titles: Vec<String> = search_entries(
            &conn,
            "dy",
            false,
            None,
            None,
            None,
            None,
            None,
            Some(&filter),
            None,
            20,
        )
        .unwrap()
        .into_iter()
        .map(|e| e.title)
        .collect();
        titles.sort();
        assert_eq!(titles, vec!["note for example/foo", "note for foo"]);
    }

    #[test]
    fn test_project_filter_never_matches_an_unattributed_entry() {
        // A NULL project is "unknown", not "matches everything".
        let (conn, _tmp) = setup_test_db();
        seed_projects(&conn);
        for filter in [
            ProjectFilter::Exact("hoge/app".to_string()),
            ProjectFilter::BareName("app".to_string()),
        ] {
            assert!(!filter.matches(None), "{filter:?} must not match NULL");
            let hits = search_entries(
                &conn,
                "shared",
                false,
                None,
                None,
                None,
                None,
                Some(&filter),
                None,
                None,
                10,
            )
            .unwrap();
            assert!(hits.iter().all(|e| e.project.is_some()));
        }
    }

    #[test]
    fn test_keywords_are_stored_in_one_normal_form() {
        // The same word typed two ways is one keyword. Without this, an NFD spelling
        // is unfindable by its NFC needle, and `export` would name a separate file
        // after it.
        let composed = "が";
        let decomposed = "か\u{3099}";
        assert_ne!(composed, decomposed, "the fixture must differ bytewise");
        assert_eq!(normalize_keyword(decomposed), composed);
        // Lowercasing can break composition, so it has to happen before the compose
        // step: `H` + combining macron below and the precomposed `ẖ` are one keyword.
        assert_eq!(
            normalize_keyword("H\u{0331}"),
            normalize_keyword("\u{1E96}")
        );
        assert_eq!(normalize_keyword("H\u{0331}"), "\u{1E96}");
        assert_eq!(
            normalize_keywords([composed, decomposed, " が ", "GA"]),
            vec!["が", "ga"],
            "one row per keyword, whichever spelling arrived"
        );
    }

    #[test]
    fn test_edit_keywords_are_lowercased_and_deduped() {
        // Keyword search lowercases the needle, so an entry edited to hold `AUTH`
        // could never be found by `auth` — and the table has no unique constraint, so
        // case-variants in one edit used to become duplicate rows.
        let (conn, _tmp) = setup_test_db();
        let id = add_entry(
            &conn,
            "T",
            "body",
            &["initial".to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        update_entry(
            &conn,
            id,
            None,
            None,
            Some(&["AUTH".to_string(), "auth".to_string(), "Login".to_string()]),
            &now_iso(),
        )
        .unwrap();

        let mut kws = get_keywords(&conn, id).unwrap();
        kws.sort();
        assert_eq!(kws, vec!["auth", "login"]);
    }

    #[test]
    fn test_update_entry_project_sets_and_clears() {
        let (conn, _tmp) = setup_test_db();
        let id = add_entry(&conn, "T", "body", &[], "", "local", None, None).unwrap();
        assert!(get_entry(&conn, id).unwrap().unwrap().project.is_none());

        update_entry_project(&conn, id, Some("syarihu/repo")).unwrap();
        assert_eq!(
            get_entry(&conn, id).unwrap().unwrap().project.as_deref(),
            Some("syarihu/repo")
        );
        update_entry_project(&conn, id, None).unwrap();
        assert!(get_entry(&conn, id).unwrap().unwrap().project.is_none());
    }

    #[test]
    fn test_update_entry_project_repeats_are_no_ops() {
        // The write is guarded with `IS NOT`, so a re-run has to still land on the
        // requested value — including the NULL case, where a `<>` guard would skip the
        // row that most needs the write.
        let (conn, _tmp) = setup_test_db();
        let id = add_entry(&conn, "T", "body", &[], "", "local", None, None).unwrap();

        for _ in 0..2 {
            update_entry_project(&conn, id, Some("syarihu/repo")).unwrap();
            assert_eq!(
                get_entry(&conn, id).unwrap().unwrap().project.as_deref(),
                Some("syarihu/repo")
            );
        }
        for _ in 0..2 {
            update_entry_project(&conn, id, None).unwrap();
            assert!(get_entry(&conn, id).unwrap().unwrap().project.is_none());
        }
    }

    #[test]
    fn test_update_entry_project_keeps_updated_at() {
        // Backfilling attribution must not read as "reviewed today": staleness is
        // measured from `updated_at`, so a bulk `edit --project` pass would otherwise
        // mark every entry fresh and erase the signal it is there to give.
        let (conn, _tmp) = setup_test_db();
        let id = add_entry(&conn, "T", "body", &[], "", "local", None, None).unwrap();
        let old = "2020-01-02T03:04:05";
        conn.execute(
            "UPDATE entries SET updated_at = ?1 WHERE id = ?2",
            params![old, id],
        )
        .unwrap();

        update_entry_project(&conn, id, Some("syarihu/repo")).unwrap();
        assert_eq!(get_entry(&conn, id).unwrap().unwrap().updated_at, old);

        update_entry_project(&conn, id, None).unwrap();
        assert_eq!(get_entry(&conn, id).unwrap().unwrap().updated_at, old);
    }

    #[test]
    fn test_search_returns_project() {
        // The ranked FTS path reads `rank` by column index, so appending `project` to
        // ENTRY_COLS shifts it. A wrong index fails here (type error or bad score).
        let (conn, _tmp) = setup_test_db();
        add_entry_full(
            &conn,
            "Auth migration notes",
            "How the auth migration went",
            &["auth".to_string()],
            "",
            "local",
            None,
            None,
            None,
            None,
            None,
            None,
            Some("syarihu/other-repo"),
        )
        .unwrap();

        let r = search_entries(
            &conn,
            "migration",
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            5,
        )
        .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].project.as_deref(), Some("syarihu/other-repo"));
        assert!(
            r[0].rank.is_some(),
            "must come from the ranked FTS path, where the rank column index matters"
        );
    }

    #[test]
    fn test_backup_db() {
        let tmp = NamedTempFile::new().unwrap();
        let _conn = init_db(tmp.path()).unwrap();

        let backup_path = backup_db(tmp.path()).unwrap();
        assert!(backup_path.exists());
        // Clean up
        std::fs::remove_file(&backup_path).ok();
    }

    #[test]
    fn test_split_query_words_whitespace() {
        assert_eq!(split_query_words("auth API"), vec!["auth", "API"]);
    }

    #[test]
    fn test_split_query_words_hyphen() {
        assert_eq!(split_query_words("auth-API"), vec!["auth", "API"]);
    }

    #[test]
    fn test_split_query_words_underscore() {
        assert_eq!(split_query_words("auth_flow"), vec!["auth", "flow"]);
    }

    #[test]
    fn test_split_query_words_mixed_separators() {
        assert_eq!(
            split_query_words("auth-flow test"),
            vec!["auth", "flow", "test"]
        );
    }

    #[test]
    fn test_split_query_words_camel_case() {
        assert_eq!(split_query_words("AuthAPI"), vec!["AuthAPI", "Auth", "API"]);
        assert_eq!(
            split_query_words("authFlow"),
            vec!["authFlow", "auth", "Flow"]
        );
        assert_eq!(
            split_query_words("APIKeyManager"),
            vec!["APIKeyManager", "API", "Key", "Manager"]
        );
    }

    #[test]
    fn test_split_query_words_camel_case_with_separators() {
        assert_eq!(
            split_query_words("AuthFlow-apiKey"),
            vec!["AuthFlow", "Auth", "Flow", "apiKey", "api", "Key"]
        );
    }

    #[test]
    fn test_split_query_words_empty() {
        assert!(split_query_words("").is_empty());
        assert!(split_query_words("  - _ ").is_empty());
    }

    #[test]
    fn test_sanitize_fts_query_splits_hyphens() {
        assert_eq!(sanitize_fts_query("auth-API"), "\"auth\" OR \"API\"");
    }

    #[test]
    fn test_sanitize_fts_query_splits_underscores() {
        assert_eq!(sanitize_fts_query("auth_flow"), "\"auth\" OR \"flow\"");
    }

    #[test]
    fn test_sanitize_fts_query_splits_camel_case() {
        assert_eq!(
            sanitize_fts_query("AuthAPI"),
            "\"AuthAPI\" OR \"Auth\" OR \"API\""
        );
    }

    #[test]
    fn test_sanitize_fts_query_escapes_quotes_and_operators() {
        // Embedded double quotes are doubled inside the quoted token.
        assert_eq!(sanitize_fts_query("a\"b"), "\"a\"\"b\"");
        // FTS5 operator words are quoted, so they're treated as literal search terms
        // (not OR/NEAR/NOT operators) — only our own join inserts a real OR.
        assert_eq!(sanitize_fts_query("OR NEAR"), "\"OR\" OR \"NEAR\"");
        assert_eq!(sanitize_fts_query("a*"), "\"a*\"");
    }

    #[test]
    fn test_search_query_with_fts_operators_does_not_error() {
        // A query full of FTS5 metacharacters must not raise a syntax error; the
        // terms are quoted literals, so it simply finds nothing here.
        let (conn, _tmp) = setup_test_db();
        add_entry(
            &conn,
            "Plain",
            "plain content",
            &[],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
        let results = search_entries(
            &conn,
            "OR AND NOT * ( ) \"",
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            10,
        )
        .unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn test_search_finds_entry_with_hyphenated_query() {
        let (conn, _tmp) = setup_test_db();
        let kws = vec!["auth".to_string(), "api".to_string()];
        add_entry(
            &conn,
            "Auth API design",
            "Authentication API endpoint design",
            &kws,
            "arch",
            "local",
            None,
            None,
        )
        .unwrap();

        // Hyphenated query should still find the entry
        let results = search_entries(
            &conn, "auth-API", false, None, None, None, None, None, None, None, 10,
        )
        .unwrap();
        assert!(!results.is_empty(), "hyphenated query should find entry");
        assert!(results[0].title.contains("Auth"));
    }

    #[test]
    fn test_search_camel_case_query_matches_compound_entry() {
        let (conn, _tmp) = setup_test_db();
        add_entry(
            &conn,
            "AuthAPI client docs",
            "Details about using AuthAPI in frontend services",
            &["authapi".to_string()],
            "arch",
            "local",
            None,
            None,
        )
        .unwrap();

        add_entry(
            &conn,
            "Generic API Auth overview",
            "General authorization and API key configuration",
            &["auth".to_string(), "api".to_string()],
            "arch",
            "local",
            None,
            None,
        )
        .unwrap();

        let results = search_entries(
            &conn, "AuthAPI", false, None, None, None, None, None, None, None, 10,
        )
        .unwrap();
        assert!(!results.is_empty(), "CamelCase query should find entries");
        assert_eq!(
            results[0].title, "AuthAPI client docs",
            "compound entry should rank highest for CamelCase query"
        );
    }
}

/// Leave-one-out replay harness for calibrating duplicate detection.
///
/// Not a test of correctness — a measurement tool. It re-adds every entry of a
/// real knowledge base against the other N-1 and reports what duplicate
/// detection would have said, which is the only way to see the false-positive
/// rate on real vocabulary. Ignored by default because it needs a populated DB:
///
/// ```text
/// LK_REPLAY_DB=.knowledge/knowledge.db \
///   cargo test --bin lk replay_leave_one_out -- --ignored --nocapture
/// ```
///
/// The DB is copied to a temp file first and each entry is removed inside a
/// savepoint that is always rolled back, so the source file is never written to.
/// Without that removal every entry would match itself on the exact title.
#[cfg(test)]
mod replay {
    use super::*;

    #[test]
    #[ignore = "requires LK_REPLAY_DB pointing at a populated knowledge base"]
    fn replay_leave_one_out() {
        let Ok(src) = std::env::var("LK_REPLAY_DB") else {
            panic!("set LK_REPLAY_DB to a knowledge.db path");
        };
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::copy(&src, tmp.path()).unwrap();
        let conn = Connection::open(tmp.path()).unwrap();

        let mut rows = Vec::new();
        {
            let mut stmt = conn
                .prepare("SELECT id, title, category FROM entries ORDER BY id")
                .unwrap();
            let it = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .unwrap();
            // Not `flatten()`: a silently skipped entry would quietly shrink the
            // denominator and misreport the false-positive rate.
            for row in it {
                rows.push(row.unwrap());
            }
        }

        let total = rows.len();
        let mut blocked = 0usize;
        let mut warned = 0usize;
        let mut detail = Vec::new();

        for (id, title, category) in &rows {
            let kws = get_keywords(&conn, *id).unwrap_or_default();

            conn.execute_batch("SAVEPOINT replay").unwrap();
            conn.execute("DELETE FROM keywords WHERE entry_id = ?1", params![id])
                .unwrap();
            conn.execute("DELETE FROM entries WHERE id = ?1", params![id])
                .unwrap();

            let hits = find_similar_entries(&conn, title, &kws, category).unwrap();

            conn.execute_batch("ROLLBACK TO replay; RELEASE replay")
                .unwrap();

            let worst = hits
                .iter()
                .map(|h| h.tier)
                .max()
                .unwrap_or(similarity::Tier::None);
            match worst {
                similarity::Tier::Block => blocked += 1,
                similarity::Tier::Warn => warned += 1,
                similarity::Tier::None => {}
            }
            if worst != similarity::Tier::None {
                let names: Vec<String> = hits
                    .iter()
                    .map(|h| {
                        format!(
                            "#{} {:?} t={:.2} k={:.2} {}",
                            h.entry.id,
                            h.tier,
                            h.title_sim,
                            h.kw_sim,
                            h.reason.as_str()
                        )
                    })
                    .collect();
                detail.push(format!(
                    "  {worst:?} #{id} [{category}] {title}\n    -> {}",
                    names.join("\n    -> ")
                ));
            }
        }

        let pct = |v: usize| 100.0 * v as f64 / total.max(1) as f64;
        println!("\n=== leave-one-out replay ===");
        println!("entries: {total}");
        println!("BLOCK (add refused): {blocked}  ({:.0}%)", pct(blocked));
        println!("WARN  (add succeeds): {warned}  ({:.0}%)", pct(warned));
        println!(
            "clean (no report):    {}  ({:.0}%)",
            total - blocked - warned,
            pct(total - blocked - warned)
        );
        println!();
        for line in &detail {
            println!("{line}");
        }

        // Threshold headroom: the best score each entry achieves against the rest,
        // including sub-threshold ones. Shows whether the constants sit on a cliff
        // or in a gap — a grid search over thresholds reads straight off these.
        let mut best_title: Vec<f64> = Vec::new();
        let mut best_kw: Vec<f64> = Vec::new();
        for (id, title, category) in &rows {
            let kws = get_keywords(&conn, *id).unwrap_or_default();
            conn.execute_batch("SAVEPOINT hr").unwrap();
            conn.execute("DELETE FROM keywords WHERE entry_id = ?1", params![id])
                .unwrap();
            conn.execute("DELETE FROM entries WHERE id = ?1", params![id])
                .unwrap();
            let scored = score_candidates(&conn, title, &kws, category).unwrap();
            conn.execute_batch("ROLLBACK TO hr; RELEASE hr").unwrap();

            best_title.push(scored.iter().map(|c| c.title_sim).fold(0.0, f64::max));
            best_kw.push(scored.iter().map(|c| c.kw_sim).fold(0.0, f64::max));
        }
        best_title.sort_by(|a, b| b.partial_cmp(a).unwrap());
        best_kw.sort_by(|a, b| b.partial_cmp(a).unwrap());

        let count_at = |v: &[f64], t: f64| v.iter().filter(|x| **x >= t).count();
        println!("\n=== threshold headroom (best score per entry, descending) ===");
        println!(
            "title_sim: {}",
            best_title
                .iter()
                .take(8)
                .map(|v| format!("{v:.2}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        println!(
            "kw_sim:    {}",
            best_kw
                .iter()
                .take(8)
                .map(|v| format!("{v:.2}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        println!("\nentries that would be flagged at each threshold:");
        for t in [0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9] {
            println!(
                "  {t:.1}  title_sim: {:>3}   kw_sim: {:>3}",
                count_at(&best_title, t),
                count_at(&best_kw, t)
            );
        }
    }
}
