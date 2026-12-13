use std::path::{Path, PathBuf};

use crate::cmd::sync::import_md_file;
use crate::db;
use crate::markdown;
use crate::util::{get_knowledge_dir, get_project_root, now_iso, open_db_with_migrate};

/// Characters a file name cannot carry, or cannot carry everywhere: the separators, and
/// the set Windows rejects. A `.knowledge/` directory travels with its repository, so a
/// name that only works here is a name that breaks for the next person to clone it.
const UNSAFE_NAME_CHARS: &[char] = &['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

/// Bidirectional controls are not `char::is_control`, and a file name that renders
/// differently from its bytes is a name nobody can act on.
const BIDI_CHARS: &[char] = &[
    '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}',
    '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
];

/// The base name for a group, as a single safe path segment (no `exported-` prefix,
/// no extension, no digest).
///
/// A group is a keyword, and keywords are written freely: `feature/auth` turned into
/// a path that no directory existed for (so `export` failed outright), and
/// `x/../../README` resolved outside the store and overwrote whatever was there.
/// Characters a file name cannot carry fold to `-`.
fn export_base_name(group: &str) -> String {
    let folded: String = group
        .chars()
        .map(|c| {
            if c.is_control() || UNSAFE_NAME_CHARS.contains(&c) || BIDI_CHARS.contains(&c) {
                '-'
            } else {
                c
            }
        })
        .collect();
    // A leading dot hides the file (and `.` / `..` are not names at all); Windows
    // drops trailing dots and spaces.
    let trimmed = folded.trim_matches(|c: char| c == '.' || c.is_whitespace());

    // File systems cap a path component at 255 bytes, and a keyword is free text: a
    // 300-character one failed the export with ENAMETOOLONG, the same way an
    // unflattened separator did. Cut on a character boundary, well inside the cap.
    const MAX_NAME_BYTES: usize = 120;
    let mut end = trimmed.len().min(MAX_NAME_BYTES);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let capped = trimmed[..end].trim_matches(|c: char| c == '.' || c == '-' || c.is_whitespace());
    if capped.is_empty() {
        "general".to_string()
    } else {
        capped.to_string()
    }
}

/// Length of the hex digest appended to disambiguate a name.
const DIGEST_HEX: usize = 16;

/// A digest of the keyword itself, so a name depends on nothing else.
fn group_digest(group: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(group.as_bytes())[..DIGEST_HEX / 2])
}

/// Whether a base name already looks like it carries a digest, in which case a plain
/// name would sit in the namespace of a disambiguated one. Case-insensitive: a file
/// system that ignores case would see `-ABCD…` and `-abcd…` as one name.
fn looks_disambiguated(base: &str) -> bool {
    base.rsplit_once('-').is_some_and(|(_, tail)| {
        tail.len() == DIGEST_HEX && tail.chars().all(|c| c.is_ascii_hexdigit())
    })
}

/// How a file system that ignores case and normalization would see a name. Two names
/// that agree here would land on one file, and the second write would take the first
/// group's entries with it.
///
/// Lowercase first, compose second — the order `db::normalize_keyword` uses, and for
/// the same reason: lowercasing can break composition, so composing first leaves a key
/// that is not NFC after all. Names reach here straight off the disk, where nothing
/// normalized them (see `test_the_key_composes_after_lowercasing`).
///
/// `to_lowercase` is not full case folding, so a directory carrying ext4's `casefold`
/// attribute would still see `ß` and `ss` as one name, and this key cannot tell. The
/// gap stays open knowingly: closing it means carrying a full case-folding table for a
/// directory flag almost nobody sets, and keywords are normalized on the way in, so
/// such a pair has to be deliberate. Case variants and the NFC/NFD spellings macOS
/// folds — everything ordinary use produces — are covered.
fn file_system_key(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    name.to_lowercase().nfc().collect()
}

/// The output file name for a group.
///
/// A pure function of the keyword: nothing about which other groups exist, or what
/// the store already holds, can change it. That matters twice over — a name that
/// depended on the current selection would drift between a full and a partial
/// `export`, and one that depended on the store would rename files as keywords come
/// and go, which `sync` reads as a delete plus an add.
///
/// The name carries a digest of the keyword unless the keyword is already exactly
/// what a file system would store: unchanged by flattening, already in the form
/// `file_system_key` produces, and not passing itself off as disambiguated. So
/// `feature/auth`, `AUTH`, and a decomposed `か\u{3099}` each get one, while `auth`
/// and `認証` keep the plain name they have always had.
fn export_file_name(group: &str) -> String {
    let base = export_base_name(group);
    let canonical = base == group && file_system_key(group) == group;
    if canonical && !looks_disambiguated(&base) {
        format!("exported-{base}.md")
    } else {
        format!("exported-{base}-{}.md", group_digest(group))
    }
}

/// The file name an explicit `--file` asks for, as a name the store can keep entries in.
///
/// A bare name gains the extension, because the alternative is silent data loss: `sync`
/// walks `*.md` only, and a file it never reads is a file it reports as *gone* — which
/// deletes the entries recorded against it. The two names `sync` skips by name are
/// refused for exactly the same reason. The extension has to be lowercase `md` for the
/// same test, so a name carrying any other one is refused rather than quietly extended
/// into `notes.txt.md`.
///
/// A name is refused rather than folded. `export_base_name` rewrites a keyword into
/// something a file system can hold, because a keyword is not a file name and the user
/// never asked for one — but `--file` *is* the name the user asked for, and silently
/// writing a different one is worse than saying no.
///
/// Every refusal here is about the flag alone, so it lands before the store is opened and
/// whether or not the selection turns out to be empty: a name the export could never have
/// honoured should say so on the run that passed it, not on the later run that happens to
/// have something to write.
fn explicit_file_name(name: &str) -> Result<String, Box<dyn std::error::Error>> {
    let name = name.trim();
    if name.is_empty() {
        return Err("--file needs a name".into());
    }
    let filename = match Path::new(name).extension().and_then(|e| e.to_str()) {
        Some("md") => name.to_string(),
        Some(other) => {
            return Err(format!(
                "--file {name:?} ends in .{other}, but `lk sync` only reads .md files — \
                 an entry exported into one would be deleted on the next sync. Use a .md name."
            )
            .into());
        }
        None => format!("{name}.md"),
    };
    if let Some(bad) = filename
        .chars()
        .find(|c| c.is_control() || BIDI_CHARS.contains(c))
    {
        return Err(format!(
            "--file {name:?} contains {bad:?}, which a file name cannot carry — a file that \
             renders differently from its bytes is one nobody can act on."
        )
        .into());
    }
    // `/` is caught by the segment check below, but the rest of the set is legal here and
    // rejected on Windows, and `.knowledge/` travels with its repository.
    if let Some(bad) = filename
        .chars()
        .find(|c| *c != '/' && UNSAFE_NAME_CHARS.contains(c))
    {
        return Err(format!(
            "--file {name:?} contains {bad:?}, which some file systems reject. The store \
             travels with the repository, so the name has to work everywhere."
        )
        .into());
    }
    // A path component caps at 255 bytes. Left to the write, this surfaced as a raw
    // `File name too long (os error 63)`.
    const MAX_NAME_BYTES: usize = 255;
    if filename.len() > MAX_NAME_BYTES {
        return Err(format!(
            "--file {filename:?} is {} bytes; a file name cannot exceed {MAX_NAME_BYTES}.",
            filename.len()
        )
        .into());
    }
    // One segment, so `--file` names a file and `--dir` names the directory. Checked
    // here as well as in `check_destination`, which sees it too late to blame the flag.
    if Path::new(&filename).components().count() != 1 {
        return Err(format!(
            "--file {filename:?} is not a plain file name — it names one file in the export \
             directory. Use --dir to choose the directory."
        )
        .into());
    }
    if matches!(
        Path::new(&filename).file_name().and_then(|n| n.to_str()),
        Some("README.md") | Some("lk-instructions.md")
    ) {
        return Err(format!(
            "--file {filename:?} is a name `lk sync` skips, so entries exported into it \
             would be deleted on the next sync. Choose another name."
        )
        .into());
    }
    // Win32 resolves these to devices before it ever reaches the file system, so `CON.md`
    // is not a file there and never can be. Only `--file` can produce one: a
    // keyword-derived name always carries the `exported-` prefix, which is what has kept
    // a keyword called `con` harmless.
    const DEVICE_NAMES: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    // Matched the way Win32 resolves one, which is not the way this file system reads a
    // name: any extension still names the device (`NUL.txt` is the null device), and
    // trailing dots and spaces come off the component first, so `CON .md` is `CON` there
    // too.
    let device_key = filename
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches([' ', '.']);
    if DEVICE_NAMES
        .iter()
        .any(|d| device_key.eq_ignore_ascii_case(d))
    {
        return Err(format!(
            "--file {filename:?} is a reserved device name on Windows, where it names a \
             device rather than a file. The store travels with the repository, so the name \
             has to work everywhere. Choose another name."
        )
        .into());
    }
    Ok(filename)
}

/// Refuse a destination that is not a plain file inside `output_dir`.
///
/// The name is one segment by construction; checking it keeps that an invariant rather
/// than a comment, so a future change to the naming cannot quietly reintroduce a path.
/// A symlink is refused because `.knowledge/` travels with the repository — a link
/// committed as `exported-auth.md -> ../README.md` is a request to write outside the
/// store. (The store's *directory* being a symlink is the dotfiles case and stays
/// allowed.) The refusal is for the user's sake rather than for safety: the write
/// itself cannot follow a link.
fn check_destination(output_dir: &Path, filename: &str) -> Result<(), Box<dyn std::error::Error>> {
    if Path::new(filename).components().count() != 1 {
        return Err(format!("refusing to export to a non-file name: {filename:?}").into());
    }
    let filepath = output_dir.join(filename);
    match std::fs::symlink_metadata(&filepath) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "{} is a symlink; refusing to write through it. Remove it and export again.",
            filepath.display()
        )
        .into()),
        // A directory (or a fifo, a socket, a device) is refused here rather than left
        // to fail at the `rename`, which is too late to keep the export whole.
        Ok(meta) if !meta.is_file() => Err(format!(
            "{} is not a plain file; refusing to replace it. Move it and export again.",
            filepath.display()
        )
        .into()),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        // Anything else (a permission problem on the directory, say) would make the
        // check above vacuous, so it stops the export instead of passing silently.
        Err(e) => Err(format!("could not inspect {}: {e}", filepath.display()).into()),
    }
}

/// The `source_file` a group's file will answer to, derived before the file is written.
///
/// `export` needs the path early: the merge that keeps a file's existing entries has to
/// ask who already lives there, and asking after the write is too late. Canonicalizing
/// the *directory* and joining the name yields what canonicalizing the written file
/// would — `check_destination` has already refused a symlink at this name — so the stored
/// path stays relative and portable even when the store is reached through a symlink (the
/// dotfiles case). That is what keeps `export` and `sync` (which canonicalizes via
/// walkdir) agreeing on one `source_file`, and the md→DB round trip stable.
fn destination_rel_path(output_dir: &Path, root: &Path, filename: &str) -> String {
    let path = crate::util::canonicalize_or(output_dir).join(filename);
    path.strip_prefix(root)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| path.to_string_lossy().to_string())
}

/// Refuse a destination the store cannot vouch for.
///
/// The file may hold knowledge this export is not carrying: a file shared from another
/// machine and pulled in, or one written by hand. Until a `sync` reads it the markdown is
/// its only copy, and the write replaces the file whole — so an unrecognized destination
/// stops the export instead of taking the name over.
///
/// Recognized means matching *any* hash recorded for the path, not one canonical hash. No
/// recorded hash is the pulled-in file (nothing points at it yet). Two are the wreckage of
/// an export that rewrote a file without all of its entries, and the file matching one of
/// them means this run is about to repair it — insisting on a single hash would refuse
/// that repair, and `sync` cannot re-import a divergent file either without dropping the
/// entries it no longer lists.
fn check_destination_is_recognized(
    recorded: &std::collections::HashMap<String, Vec<String>>,
    rel_path: &str,
    filepath: &Path,
    what: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if !filepath.is_file() {
        return Ok(());
    }
    let on_disk = markdown::file_hash(filepath)?;
    if recorded
        .get(rel_path)
        .is_some_and(|hashes| hashes.contains(&on_disk))
    {
        return Ok(());
    }
    Err(format!(
        "{} already exists and is not the copy this store recorded, so exporting {what} \
         would replace knowledge that lives only in that file. Run `lk sync` to take it in \
         first, then export again.",
        filepath.display()
    )
    .into())
}

/// The name one attempt at a temp file uses.
///
/// Both parts earn their place. The nonce keeps a temp left behind by a kill or a power
/// cut off the one name a later run with the same pid is bound to retry. The attempt
/// index keeps sixteen retries sixteen names, for the clock too coarse to advance inside
/// the loop — or unreadable, and stuck at `unwrap_or(0)` — that hands them one nonce.
fn temp_file_name(pid: u32, nonce: u32, attempt: u32) -> String {
    format!(".lk-export-{pid}-{nonce:08x}-{attempt:x}.tmp")
}

/// Create a file in `dir` that nobody else holds, at `mode` before the umask narrows it.
///
/// `create_new` in a loop, so this never opens something that already exists. See
/// `temp_file_name` for what makes the attempts distinct.
///
/// Separate from `write_atomically` so the mode a file is *created* with can be asserted
/// on its own — that is the part protecting content while it is being written, and a
/// test of the final mode passes whether or not it is right.
fn create_temp_file(
    dir: &Path,
    mode: Option<u32>,
) -> Result<(PathBuf, std::fs::File), Box<dyn std::error::Error>> {
    for attempt in 0..16 {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let candidate = dir.join(temp_file_name(std::process::id(), nonce, attempt));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Let the kernel apply umask to this, exactly as a plain create would.
            opts.mode(mode.unwrap_or(0o666));
        }
        #[cfg(not(unix))]
        let _ = mode;
        match opts.open(&candidate) {
            Ok(f) => return Ok((candidate, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err("could not create a temporary file to export into".into())
}

/// Write `contents` to `path` by creating a fresh file beside it and renaming over it.
///
/// Not `std::fs::write`: that follows a symlink and truncates a hard link's shared
/// inode, either of which was enough to damage a file outside the store (see
/// `check_destination` for how one gets there), and it leaves a half-written file if it
/// fails midway. A rename replaces the directory entry itself, atomically, and cannot be
/// raced into following a link.
///
/// An `owner_only` file is 0600 from the moment it exists, not tightened after the
/// rename: a mode fixed up afterwards leaves private knowledge readable while it is
/// being written, and readable for good if the process dies in between. Otherwise the
/// file is created with the mode of the one it replaces, or `0666` for a new one — as
/// `std::fs::write` would, so the caller's umask still applies. Restoring a replaced
/// mode is an explicit `set_permissions`, since umask must not narrow it.
///
/// Only the usual rwx bits survive a replacement: setuid/setgid/sticky are dropped, and
/// the file is a new inode, so ACLs and xattrs are not carried over either.
///
/// The parent directory is deliberately left unsynced. An export is regenerable from the
/// DB, so a rename lost to a power cut costs a re-run rather than data.
fn write_atomically(
    path: &Path,
    contents: &str,
    owner_only: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;

    let dir = path.parent().ok_or("output path has no parent directory")?;
    #[cfg(not(unix))]
    let _ = owner_only;
    #[cfg(unix)]
    let target_mode = {
        use std::os::unix::fs::PermissionsExt;
        if owner_only {
            Some(0o600)
        } else {
            std::fs::metadata(path)
                .ok()
                .map(|m| m.permissions().mode() & 0o777)
        }
    };

    #[cfg(unix)]
    let (temp_path, mut file) = create_temp_file(dir, target_mode)?;
    #[cfg(not(unix))]
    let (temp_path, mut file) = create_temp_file(dir, None)?;

    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        if let Some(mode) = target_mode {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(mode))?;
        }
        std::fs::rename(&temp_path, path)?;
        Ok(())
    })();
    if result.is_err() {
        std::fs::remove_file(&temp_path).ok();
    }
    result
}

pub fn cmd_export(
    dir: Option<PathBuf>,
    ids: Option<&str>,
    query: Option<&str>,
    file: Option<&str>,
    allow_secrets: bool,
    scope: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let scope = super::parse_scope(scope)?;
    // Validated before anything is opened or created, so a bad name costs nothing.
    let file = file.map(explicit_file_name).transpose()?;

    // Resolve the (connection, default output dir, root for rel-path, secret config)
    // per scope. Project keeps its historical root (the project root) so stored
    // source_file paths are unchanged; user scope derives its root from the
    // canonicalized knowledge dir (see `root` below).
    let (conn, default_dir, secret_detection) = match scope {
        super::Scope::Project => (
            open_db_with_migrate()?,
            get_knowledge_dir(),
            crate::config::Config::load(&get_knowledge_dir()).secret_detection,
        ),
        super::Scope::User => {
            if let Some(path) = crate::util::ensure_global_config_scaffold() {
                println!(
                    "Created {} (edit to customize user_knowledge_dir).",
                    path.display()
                );
            }
            (
                crate::util::open_or_create_user_db()?,
                crate::util::get_user_knowledge_dir(),
                crate::config::GlobalConfig::load().secret_detection,
            )
        }
    };

    // The managed store for this scope (project `.knowledge` or user `user_knowledge_dir`).
    let managed_dir = default_dir.clone();
    let output_dir = dir.unwrap_or(default_dir);
    // Only harden a directory we actually create — never clobber the permissions of
    // a pre-existing dir the user manages (e.g. a custom `user_knowledge_dir`).
    let dir_existed = output_dir.exists();
    std::fs::create_dir_all(&output_dir)?;

    // An export to a dir OTHER than the scope's managed store is a one-off DUMP, not a
    // managed export: `lk sync` only reads the managed dir (project `.knowledge/` or
    // user `user_knowledge_dir`), so if we flipped these entries to `shared` with a
    // source_file pointing at the custom dir, the next sync would treat those files as
    // "missing" and DELETE the entries (data loss). So dump-only: write the md but leave
    // entries `local`. When the dir equals the managed store (compared canonically), it's
    // a normal managed export.
    let dump_only = !crate::util::paths_equivalent(&output_dir, &managed_dir);
    if dump_only {
        let hint = match scope {
            super::Scope::Project => {
                "export without `--dir` (into the project's .knowledge/) to manage a synced store."
            }
            super::Scope::User => {
                "set `user_knowledge_dir` in ~/.config/lk/config.toml to manage a synced store."
            }
        };
        eprintln!(
            "Warning: `--dir` is a one-off dump; entries stay local and are NOT synced. {hint}"
        );
    }

    let restrict_files = scope == super::Scope::User;
    let root = match scope {
        super::Scope::Project => get_project_root(),
        // Canonicalized parent so export and sync agree on the rel-path even through
        // a symlinked knowledge dir (keeps source_file relative + portable).
        super::Scope::User => {
            if dir_existed {
                // We won't clobber an existing dir's mode, but a group/world-readable
                // store leaks filenames even though the md files are 0600 — so warn.
                crate::util::warn_if_not_owner_only(&output_dir);
            } else {
                crate::util::restrict_to_owner(&output_dir, true);
            }
            crate::util::user_md_root(&output_dir)
        }
    };

    export_to_dir(
        &conn,
        &output_dir,
        &root,
        ids,
        query,
        file.as_deref(),
        allow_secrets,
        secret_detection,
        restrict_files,
        !dump_only,
    )
}

#[allow(clippy::too_many_arguments)]
fn export_to_dir(
    conn: &rusqlite::Connection,
    output_dir: &std::path::Path,
    root: &std::path::Path,
    ids: Option<&str>,
    query: Option<&str>,
    file: Option<&str>,
    allow_secrets: bool,
    secret_detection: bool,
    restrict_files: bool,
    flip_to_shared: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Canonical rel-path root: the stored source_file is computed from the canonicalized
    // written file, so the root it's stripped against must be canonical too (else a
    // symlinked project/knowledge path yields an unstable absolute source_file). Matches
    // what sync derives from walkdir, keeping the md→DB round-trip stable.
    let canonical_root = crate::util::canonicalize_or(root);
    let root = canonical_root.as_path();

    let entries = if let Some(ids_str) = ids {
        // Export specific entries by ID
        let mut selected = Vec::new();
        for id_str in ids_str.split(',') {
            let id: i64 = id_str
                .trim()
                .parse()
                .map_err(|_| format!("Invalid ID: {}", id_str.trim()))?;
            match db::get_entry(conn, id)? {
                Some(entry) => {
                    if entry.source != "local" {
                        eprintln!("Warning: Entry #{id} is already shared, skipping.");
                    } else {
                        selected.push(entry);
                    }
                }
                None => {
                    return Err(format!("Entry #{id} not found").into());
                }
            }
        }
        selected
    } else if let Some(q) = query {
        // Export entries matching a search query

        db::search_entries(
            conn,
            q,
            false,
            None,
            Some("local"),
            None,
            None,
            None,
            None,
            None,
            100,
        )?
    } else {
        // Export all local entries
        db::list_entries_by_source(conn, "local")?
    };

    if entries.is_empty() {
        println!("No local entries to export.");
        return Ok(());
    }

    // Secret detection before export
    if !allow_secrets && secret_detection {
        let mut all_matches = Vec::new();
        for entry in &entries {
            let text = format!("{}\n{}", entry.title, entry.content);
            let matches = crate::secrets::check_for_secrets(&text);
            for m in matches {
                all_matches.push((entry.id, entry.title.clone(), m));
            }
        }
        if !all_matches.is_empty() {
            eprintln!("Potential secrets detected in entries to export:");
            for (id, title, m) in &all_matches {
                eprintln!(
                    "  Entry #{id} \"{title}\": {} ({})",
                    m.pattern_name, m.matched
                );
            }
            eprintln!("\nUse --allow-secrets to override this check.");
            return Err("secret_detected".into());
        }
    }

    // Group by first keyword — use BTreeMap for stable alphabetical order
    let mut groups: std::collections::BTreeMap<String, Vec<db::Entry>> =
        std::collections::BTreeMap::new();
    if let Some(filename) = file {
        // An explicit name was chosen for this export, not for one of its keywords, so
        // the selection is one file. Splitting it by first keyword would leave every
        // group after the first with nowhere to go. The heading takes the name's stem,
        // which is the one thing here that describes the file rather than a keyword.
        let stem = filename.strip_suffix(".md").unwrap_or(filename).to_string();
        groups.insert(stem, entries);
    } else {
        for entry in entries {
            let kws = db::get_keywords(conn, entry.id)?;
            let group = kws
                .first()
                .cloned()
                .unwrap_or_else(|| "general".to_string());
            groups.entry(group).or_default().push(entry);
        }
    }

    // Where a group's file lives. `--file` names it outright; otherwise the first
    // keyword does, the way it always has.
    let destination_name =
        |group: &str| -> String { file.map_or_else(|| export_file_name(group), str::to_string) };

    // How to name what is being written when a destination is refused. Under `--file`
    // there is no keyword behind the name, and telling the user to rename one sends them
    // looking for something that does not exist.
    let describe = |group: &str| -> String {
        match file {
            Some(name) => format!("--file {name:?}"),
            None => format!("keyword {group:?}"),
        }
    };

    // Every destination is checked before the first one is written: refusing half-way
    // through leaves the earlier groups written and flipped to `shared` while the command
    // reports failure, and that mixed state is worse than either outcome.
    //
    // Between the selected groups a name is a pure function of the keyword, so the only
    // clash left is a digest collision (2^-64) — reported rather than silently taking one
    // group's file for another's. Keys compare under `file_system_key`; see the note
    // there for the folding it does not do.
    // Empty for a dump-only export: nothing records a `source_file` under a custom dir, so
    // neither the clash check nor the recognized-destination check has anything to say
    // there — and a dump must stay repeatable, which a check with no records to match
    // against would forbid on the second run.
    let recorded = if flip_to_shared {
        db::get_shared_file_hashes(conn)?
    } else {
        std::collections::HashMap::new()
    };
    {
        // The store's existing files can clash too. A pre-v7 export left
        // `exported-AUTH.md` owning its entries and migration 7 lowercased that keyword
        // without renaming the file, so an `auth` export now plans the same directory
        // entry on a file system that ignores case — and replacing it makes the next
        // `sync` see the old path as gone and delete every entry it owned. Only a name
        // that *differs* is refused: re-exporting a group over its own file is ordinary.
        let mut owned: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for rel_path in recorded.keys() {
            let path = root.join(rel_path);
            // Only files sitting directly in this directory can collide; a same-named
            // file in a subdirectory of the store is a different directory entry.
            if !path
                .parent()
                .is_some_and(|parent| crate::util::paths_equivalent(parent, output_dir))
            {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                owned.insert(file_system_key(name), name.to_string());
            }
        }

        let mut by_key: std::collections::HashMap<String, &str> = std::collections::HashMap::new();
        for group in groups.keys() {
            let filename = destination_name(group);
            check_destination(output_dir, &filename)?;
            let key = file_system_key(&filename);
            if let Some(first) = by_key.insert(key.clone(), group) {
                return Err(format!(
                    "keywords {first:?} and {group:?} would export to the same file. \
                     Rename one of them."
                )
                .into());
            }
            if let Some(existing) = owned.get(&key).filter(|name| *name != &filename) {
                // The name came from the flag, so repeating how it was arrived at only
                // gets in the way; without `--file` the keyword behind it is the thing
                // the user has to act on.
                return Err(match file {
                    // Quoted: a keyword and a `--file` name may both carry spaces, and an
                    // unquoted name leaves the reader guessing where it ends.
                    Some(_) => format!(
                        "--file {filename:?} is the same file as {existing:?} to this file \
                         system, and {existing:?} already holds shared entries. Choose \
                         another name (or rename that file) and export again."
                    ),
                    None => format!(
                        "keyword {group:?} would export to {filename:?}, which this file \
                         system sees as the same file as {existing:?} — and that file \
                         already holds shared entries. Rename it (or the keyword) and \
                         export again."
                    ),
                }
                .into());
            }

            if flip_to_shared {
                check_destination_is_recognized(
                    &recorded,
                    &destination_rel_path(output_dir, root, &filename),
                    &output_dir.join(&filename),
                    &describe(group),
                )?;
            }
        }
    }

    let mut total = 0;
    for (group_name, group_entries) in &groups {
        let filename = destination_name(group_name);
        // Checked in the preflight above too. Repeated here because a link appearing in
        // between would otherwise be replaced by a regular file — the target is safe
        // either way, since a rename cannot write through a link, but a link the user
        // put there deliberately should not vanish silently.
        check_destination(output_dir, &filename)?;
        let filepath = output_dir.join(&filename);
        let rel_path = destination_rel_path(output_dir, root, &filename);
        // Both checks above ran in the preflight too, and both run again here for the same
        // reason: this is the last moment before the file is replaced, and the preflight
        // may be several groups old by now. It shortens the window in which a file that
        // arrived (a `git pull`, an editor saving) is taken over, though it cannot close
        // it — `export` holds no lock over the store.
        if flip_to_shared {
            check_destination_is_recognized(
                &recorded,
                &rel_path,
                &filepath,
                &describe(group_name),
            )?;
        }

        // The entries this file already holds. A group is built from `local` entries, but
        // the file it is written to also answers for the entries an earlier run shared
        // *here* — and for a shared entry the markdown is not a copy, it is where the entry
        // lives (`sync` deletes the rows a file no longer lists). Rebuilding the file from
        // the group alone drops their lines, and the deletion follows the next time the
        // file changes. So they are read back and written out with the group.
        //
        // Found by path, not by keyword: the path is what `sync` deletes by, so an entry
        // whose keywords have since moved on still belongs to this file. The id filter is
        // for a future where a shared entry can also be selected — today the selection is
        // `local` only, which makes the two sets disjoint.
        let selected_ids: std::collections::HashSet<i64> =
            group_entries.iter().map(|e| e.id).collect();
        let already_here: Vec<db::Entry> = if flip_to_shared {
            db::list_entries_by_source_file(conn, &rel_path)?
                .into_iter()
                .filter(|e| e.source == "shared" && !selected_ids.contains(&e.id))
                .collect()
        } else {
            Vec::new()
        };

        // Sort entries within each group by title for stable output. The merged-in ones
        // sort among the rest: where a line sits must not depend on which run wrote it.
        let mut sorted_entries: Vec<&db::Entry> =
            group_entries.iter().chain(already_here.iter()).collect();
        sorted_entries.sort_by_key(|e| e.title.to_lowercase());

        let mut all_kws: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for entry in &sorted_entries {
            let kws = db::get_keywords(conn, entry.id)?;
            all_kws.extend(kws);
        }

        // The group keyword heads the list, the rest follow sorted. A re-imported entry's
        // keywords are seeded from this list (`extract_entry_metadata`), so its head
        // becomes the entry's first keyword — and that names the file. Sorted alone, the
        // name moved on every edit-and-`sync`. A group with no keyword at all (the
        // `general` fallback) is left out rather than injected, so the round trip cannot
        // invent a keyword either.
        let mut ordered: Vec<String> = Vec::with_capacity(all_kws.len());
        if all_kws.contains(group_name) {
            ordered.push(group_name.clone());
        }
        ordered.extend(all_kws.iter().filter(|kw| *kw != group_name).cloned());

        let mut lines = Vec::new();
        lines.push("---".to_string());
        lines.push(format!("keywords: [{}]", ordered.join(", ")));
        lines.push("category: exported".to_string());
        lines.push("---\n".to_string());
        lines.push(format!("# Exported: {group_name}\n"));

        for entry in &sorted_entries {
            let kws = db::get_keywords(conn, entry.id)?;
            lines.push(format!("## Entry: {}", entry.title));
            lines.push(format!("keywords: [{}]", kws.join(", ")));
            if !entry.uid.is_empty() {
                lines.push(format!("uid: {}", entry.uid));
            }
            if entry.status != "active" {
                lines.push(format!("status: {}", entry.status));
            }
            // Carried through md so a `sync` (which deletes and re-inserts the
            // file's entries) doesn't drop the recorded project.
            if let Some(ref project) = entry.project {
                lines.push(format!("project: {project}"));
            }
            if let Some(ref sb) = entry.superseded_by {
                lines.push(format!("superseded_by: {sb}"));
            }
            if let Some(ref ss) = entry.supersedes {
                lines.push(format!("supersedes: [{ss}]"));
            }
            lines.push(String::new());
            lines.push(entry.content.clone());
            lines.push(String::new());
        }

        // `restrict_files` is passed down rather than applied afterwards, so the file is
        // never briefly readable while private knowledge is being written into it.
        write_atomically(&filepath, &lines.join("\n"), restrict_files)?;
        // User-scope md can hold private knowledge — keep it owner-only even if the
        // containing dir is loosened. (Git tracks only the exec bit, so 0600 vs 0644
        // causes no diff churn for a dotfiles-tracked store.)
        if restrict_files {
            crate::util::restrict_to_owner(&filepath, false);
        }

        // Flip entries to `shared` and record their source_file/hash — but ONLY for a
        // managed store. A dump-only export (user-scope `--dir`) leaves entries `local`
        // so a later `sync --scope user` (which never sees this dir) can't delete them.
        if flip_to_shared {
            let fhash = markdown::file_hash(&filepath)?;
            let now = now_iso();
            // Derived from the file now that it exists, rather than reusing the path built
            // before the write. The two agree — a link at this name was refused — but the
            // stored `source_file` has to be the one `sync` will derive from walkdir, and
            // this is that one by construction; the pre-write path is only ever a
            // prediction of it.
            let rel_path = std::fs::canonicalize(&filepath)
                .map(|canonical| {
                    canonical
                        .strip_prefix(root)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| canonical.to_string_lossy().to_string())
                })
                .unwrap_or(rel_path);
            // Every entry in the file flips together, or none of them does. Half of them
            // left `local` is a state the store cannot recover from: the next export
            // rebuilds this file from the `local` ones alone, and `sync` then deletes the
            // `shared` rows still pointing at it — so the entries that did flip are lost.
            conn.execute_batch("SAVEPOINT export_flip")?;
            let flipped = (|| -> Result<(), Box<dyn std::error::Error>> {
                for entry in group_entries {
                    db::update_entry_to_shared(conn, entry.id, &rel_path, &fhash, &now)?;
                }
                // The merged-in entries are already shared under this path; what moved is
                // the hash of the file they answer to. Inside the savepoint for the same
                // reason it covers the flip: the group stamped with the new hash while the
                // merged-in ones keep the old one is precisely the split state this
                // rewrite exists to end, and it is the state `sync` can no longer read
                // past.
                for entry in &already_here {
                    db::set_entry_file(conn, entry.id, &rel_path, &fhash)?;
                }
                Ok(())
            })();
            match flipped {
                Ok(()) => conn.execute_batch("RELEASE export_flip")?,
                Err(e) => {
                    conn.execute_batch("ROLLBACK TO export_flip; RELEASE export_flip;")
                        .ok();
                    return Err(e);
                }
            }
        }

        total += group_entries.len();
        println!(
            "  Exported {} entries to {}",
            group_entries.len(),
            filepath.display()
        );
        if !already_here.is_empty() {
            println!(
                "    (rewrote {} already shared in that file)",
                already_here.len()
            );
        }
    }

    println!("\nExported {total} entries total.");
    Ok(())
}

pub fn cmd_import(path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    let conn = open_db_with_migrate()?;
    let root = get_project_root();
    let count = import_md_file(&conn, path, &root)?;
    println!("Imported {count} entries from {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store laid out the way the project scope expects: a root, a `.knowledge/` inside
    /// it, and the DB in there. Returned whole because the TempDir must outlive the test.
    fn store() -> (tempfile::TempDir, rusqlite::Connection, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let kdir = dir.path().join(".knowledge");
        std::fs::create_dir_all(&kdir).unwrap();
        let conn = crate::db::init_db(&kdir.join("knowledge.db")).unwrap();
        (dir, conn, kdir)
    }

    fn add_local(conn: &rusqlite::Connection, title: &str, keyword: &str) {
        crate::db::add_entry(
            conn,
            title,
            "body",
            &[keyword.to_string()],
            "",
            "local",
            None,
            None,
        )
        .unwrap();
    }

    fn export(conn: &rusqlite::Connection, kdir: &Path, root: &Path) -> Result<(), String> {
        export_to_dir(conn, kdir, root, None, None, None, true, false, false, true)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn test_re_export_keeps_the_entries_the_file_already_holds() {
        let (dir, conn, kdir) = store();
        let root = dir.path();

        add_local(&conn, "First entry", "auth");
        export(&conn, &kdir, root).unwrap();
        add_local(&conn, "Second entry", "auth");
        export(&conn, &kdir, root).unwrap();

        // The second export rebuilds the file from its own group, but the file is also the
        // only home of what the first export shared into it.
        let path = kdir.join("exported-auth.md");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("## Entry: First entry"), "{text}");
        assert!(text.contains("## Entry: Second entry"), "{text}");

        // One hash for the file, and it is the file's own — the divergence that used to
        // let the store pass as clean while an entry was already stranded.
        let recorded = crate::db::get_shared_file_hashes(&conn).unwrap();
        let hashes = recorded
            .get(".knowledge/exported-auth.md")
            .expect("the path is recorded");
        assert_eq!(hashes.len(), 1, "{hashes:?}");
        assert_eq!(hashes[0], markdown::file_hash(&path).unwrap());

        let stats = crate::cmd::sync::sync_knowledge_dir(&conn, &kdir, root).unwrap();
        assert_eq!(stats.unchanged, 1);
        assert_eq!(
            (stats.added, stats.updated, stats.removed, stats.restored),
            (0, 0, 0, 0)
        );
    }

    #[test]
    fn test_a_dump_only_export_may_write_the_same_dir_again() {
        let (dir, conn, _kdir) = store();
        let root = dir.path();
        let dump = root.join("outside");
        std::fs::create_dir_all(&dump).unwrap();
        add_local(&conn, "Dumped", "auth");

        // A dump leaves its entries `local`, so nothing ever records a `source_file` under
        // this dir — which is why the recognized-destination check is gated on the flip.
        // Ungated it would read the first dump's own output as a file no row vouches for
        // and refuse every run after the first.
        for _ in 0..2 {
            export_to_dir(
                &conn, &dump, root, None, None, None, true, false, false, false,
            )
            .unwrap();
        }
        let text = std::fs::read_to_string(dump.join("exported-auth.md")).unwrap();
        assert!(text.contains("## Entry: Dumped"), "{text}");
        assert_eq!(
            crate::db::list_entries_by_source(&conn, "local")
                .unwrap()
                .len(),
            1,
            "a dump must not flip its entries to shared"
        );
    }

    #[test]
    fn test_export_refuses_a_destination_the_store_has_not_read() {
        let (dir, conn, kdir) = store();
        let root = dir.path();

        // A file pulled in with the repository: knowledge that exists only here until a
        // sync reads it.
        let path = kdir.join("exported-auth.md");
        let pulled = "---\nkeywords: [auth]\ncategory: exported\n---\n\n# Exported: auth\n\n\
                      ## Entry: Teammate knowledge\nkeywords: [auth]\n\nonly this file holds it\n";
        std::fs::write(&path, pulled).unwrap();

        add_local(&conn, "Mine", "auth");
        let err = export(&conn, &kdir, root).unwrap_err();
        assert!(err.contains("lk sync"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            pulled,
            "the refused export must not have touched the file"
        );

        // Taking it in is all the refusal asks for; then both belong to the file.
        crate::cmd::sync::sync_knowledge_dir(&conn, &kdir, root).unwrap();
        export(&conn, &kdir, root).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("Teammate knowledge"), "{text}");
        assert!(text.contains("## Entry: Mine"), "{text}");
    }

    #[test]
    fn test_export_repairs_a_file_whose_entries_disagree_on_the_hash() {
        let (dir, conn, kdir) = store();
        let root = dir.path();
        let rel = ".knowledge/exported-auth.md";

        // The wreckage an older lk left: the file lists Second, while First still answers
        // to the path with the hash of the version that carried it.
        let path = kdir.join("exported-auth.md");
        std::fs::write(
            &path,
            "---\nkeywords: [auth]\ncategory: exported\n---\n\n# Exported: auth\n\n\
             ## Entry: Second entry\nkeywords: [auth]\n\nsecond body\n",
        )
        .unwrap();
        let fresh = markdown::file_hash(&path).unwrap();
        let kws = ["auth".to_string()];
        crate::db::add_entry(
            &conn,
            "First entry",
            "first body",
            &kws,
            "",
            "shared",
            Some(rel),
            Some("stale-hash"),
        )
        .unwrap();
        crate::db::add_entry(
            &conn,
            "Second entry",
            "second body",
            &kws,
            "",
            "shared",
            Some(rel),
            Some(&fresh),
        )
        .unwrap();

        // A local entry in the same group is what brings the export here at all; the merge
        // then picks up both of the file's own entries.
        add_local(&conn, "Third entry", "auth");
        export(&conn, &kdir, root).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        for title in ["First entry", "Second entry", "Third entry"] {
            assert!(text.contains(&format!("## Entry: {title}")), "{text}");
        }
        let recorded = crate::db::get_shared_file_hashes(&conn).unwrap();
        assert_eq!(recorded.get(rel).map(|h| h.len()), Some(1));
    }

    #[test]
    fn test_export_file_name_leaves_canonical_keywords_alone() {
        // The common case must keep the name it has always had: `sync` matches entries
        // by their stored `source_file`, so a gratuitous rename would look like the old
        // file was deleted and a new one added.
        assert_eq!(export_file_name("features"), "exported-features.md");
        assert_eq!(export_file_name("認証"), "exported-認証.md");
        assert_eq!(export_file_name("feature-auth"), "exported-feature-auth.md");
    }

    #[test]
    fn test_export_file_name_cannot_escape_the_output_directory() {
        // `x/../../README` used to resolve outside the store and overwrite the file it
        // landed on. Whatever the keyword, the result is one path segment with no
        // control or bidirectional characters left in it.
        let bidi = [
            '\u{061C}', '\u{200E}', '\u{200F}', '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}',
            '\u{202E}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
        ];
        let mut groups: Vec<String> = [
            "x/../../README",
            "../escape",
            "/etc/passwd",
            "a\\b",
            "..",
            ".",
            "",
            "  ",
            ".hidden",
            "tab\there",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        groups.extend(bidi.iter().map(|c| format!("left{c}right")));

        for group in &groups {
            let name = export_file_name(group);
            assert_eq!(
                Path::new(&name).components().count(),
                1,
                "{group:?} produced {name:?}"
            );
            assert!(!name.contains('/') && !name.contains('\\'), "{name:?}");
            assert!(
                !name.chars().any(|c| c.is_control() || bidi.contains(&c)),
                "{group:?} produced {name:?}"
            );
        }
    }

    #[test]
    fn test_export_file_name_stays_within_the_component_limit() {
        // A long keyword used to fail the export with ENAMETOOLONG — the same failure
        // mode as an unflattened separator, from equally ordinary input.
        for group in [
            "a".repeat(300),
            "認".repeat(100), // 300 bytes in UTF-8
            format!("{}/{}", "x".repeat(200), "y".repeat(200)),
        ] {
            let name = export_file_name(&group);
            assert!(
                name.len() <= 255,
                "{} bytes for a {}-byte keyword: {name}",
                name.len(),
                group.len()
            );
            assert!(
                name.starts_with("exported-") && name.ends_with(".md"),
                "{name}"
            );
        }
        assert_ne!(
            export_file_name(&"z".repeat(300)),
            export_file_name(&format!("{}{}", "z".repeat(300), "-tail"))
        );
    }

    #[test]
    fn test_no_two_keywords_share_a_file() {
        // The point of the digest: exporting one keyword must never take another's
        // entries with it. These are the pairs that collide on a plain string
        // comparison, after flattening, or only once a file system folds case and
        // normalization.
        let groups = [
            "feature/auth",
            "feature-auth",
            "feature:auth",
            "|/</////",
            ":/\\:////",
            "auth",
            "AUTH",
            "が",         // U+304C
            "か\u{3099}", // the same text, decomposed
            // Passing itself off as disambiguated, in both cases — a file system that
            // ignores case would see one name.
            "foo-2c26b46b68ffc68f",
            "foo-2C26B46B68FFC68F",
            "foo/",
            "foo",
            "FOO",
        ];
        let mut keys: Vec<String> = groups
            .iter()
            .map(|g| file_system_key(&export_file_name(g)))
            .collect();
        let total = keys.len();
        keys.sort();
        keys.dedup();
        assert_eq!(
            keys.len(),
            total,
            "two keywords share a file: {:?}",
            groups
                .iter()
                .map(|g| (g, export_file_name(g)))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_names_do_not_depend_on_which_other_keywords_exist() {
        // A name is a pure function of its keyword. Anything else drifts between a
        // full and a partial export, and renames files as keywords come and go — which
        // `sync` reads as a delete plus an add.
        assert_eq!(export_file_name("foo"), "exported-foo.md");
        assert_eq!(
            export_file_name("feature/auth"),
            export_file_name("feature/auth")
        );
        // `FOO` existing cannot change what `foo` is called, and vice versa.
        assert_eq!(export_file_name("foo"), "exported-foo.md");
        assert!(export_file_name("FOO").starts_with("exported-FOO-"));
    }

    #[test]
    fn test_the_key_composes_after_lowercasing() {
        // `H` with a combining macron below has no precomposed uppercase form, so it
        // survives NFC as two characters and only lowercasing brings it to the single
        // `ẖ` a keyword normalizes to. Composing first leaves the two spellings as two
        // keys, and a file system that folds case and normalization gives them one file.
        assert_eq!(
            file_system_key("exported-H\u{0331}.md"),
            file_system_key("exported-\u{1E96}.md"),
            "the two spellings are one file name"
        );
    }

    #[test]
    fn test_full_case_folding_is_a_known_gap() {
        // Pinned as a limitation, not a guarantee: `to_lowercase` is not full case
        // folding, so `ß` and `ss` are two names here even though a directory with
        // ext4's `casefold` attribute would see one — and the duplicate check in
        // `cmd_export` uses this same key, so it does not catch the pair either.
        // Closing it means carrying a case-folding table for a flag almost nobody
        // sets. If this assertion ever fails because the key learned to fold, the
        // gap is closed and the comments above should go.
        assert_ne!(
            file_system_key(&export_file_name("ß")),
            file_system_key(&export_file_name("ss")),
            "the key does not full-case-fold; see the note in `file_system_key`"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_a_frozen_clock_still_gives_every_attempt_its_own_name() {
        // The retries are only retries if they try different names. A clock that cannot
        // be read leaves the nonce at 0 for all sixteen, and one stale temp file from a
        // killed run then fails every export this process attempts.
        let names: std::collections::HashSet<String> = (0..16)
            .map(|attempt| temp_file_name(4242, 0, attempt))
            .collect();
        assert_eq!(
            names.len(),
            16,
            "sixteen attempts, sixteen names: {names:?}"
        );
    }

    #[test]
    fn test_an_owner_only_temp_file_is_private_before_anything_is_written() {
        // The mode has to be right at creation. Asserting the final mode instead passes
        // even if the file is created world-readable and tightened just before the
        // rename — which leaves the contents readable for the whole write.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode_of = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        let (private, _f) = create_temp_file(dir.path(), Some(0o600)).unwrap();
        assert_eq!(
            mode_of(&private),
            0o600,
            "a user-scope temp must be private from the moment it exists"
        );

        // Without a mode, whatever a plain create would have produced under this umask.
        let probe = dir.path().join("probe");
        std::fs::write(&probe, "").unwrap();
        let (plain, _f2) = create_temp_file(dir.path(), None).unwrap();
        assert_eq!(
            mode_of(&plain),
            mode_of(&probe),
            "a project-scope temp should follow the umask"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_an_owner_only_write_starts_out_owner_only() {
        // The mode has to be right at creation, not fixed up after the rename: with the
        // flag ignored the file would be created `0666 & !umask` — 0644 under the usual
        // 022 — and stay readable until the caller tightened it, which is too late for
        // anything already written into it.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode_of = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        let private = dir.path().join("private.md");
        write_atomically(&private, "secret", true).unwrap();
        assert_eq!(mode_of(&private), 0o600, "user-scope md must be owner-only");
        assert_eq!(std::fs::read_to_string(&private).unwrap(), "secret");

        // Without the flag: whatever a plain write would have produced here, so the
        // umask still decides and this holds wherever the suite runs.
        let probe = dir.path().join("probe");
        std::fs::write(&probe, "").unwrap();
        let plain = dir.path().join("plain.md");
        write_atomically(&plain, "public", false).unwrap();
        assert_eq!(
            mode_of(&plain),
            mode_of(&probe),
            "a project-scope export should get the mode a plain write would"
        );
    }

    fn export_to_file(
        conn: &rusqlite::Connection,
        kdir: &Path,
        root: &Path,
        file: &str,
    ) -> Result<(), String> {
        let name = explicit_file_name(file).map_err(|e| e.to_string())?;
        export_to_dir(
            conn,
            kdir,
            root,
            None,
            None,
            Some(&name),
            true,
            false,
            false,
            true,
        )
        .map_err(|e| e.to_string())
    }

    #[test]
    fn test_file_writes_the_whole_selection_under_the_chosen_name() {
        let (dir, conn, kdir) = store();
        let root = dir.path();

        // Two keywords, one file: the name was chosen for the export, not for a keyword,
        // so the split that names files after first keywords does not apply.
        add_local(&conn, "Bump the version", "formula");
        add_local(&conn, "Tag the release", "gh-release");
        export_to_file(&conn, &kdir, root, "release").unwrap();

        let path = kdir.join("release.md");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# Exported: release"), "{text}");
        assert!(text.contains("## Entry: Bump the version"), "{text}");
        assert!(text.contains("## Entry: Tag the release"), "{text}");
        assert!(!kdir.join("exported-formula.md").exists());

        // The entries answer to the chosen path, so `sync` finds them where they are —
        // which is the whole point: renaming afterwards is what used to break the store.
        let shared = db::list_entries_by_source(&conn, "shared").unwrap();
        assert_eq!(shared.len(), 2);
        for entry in &shared {
            assert_eq!(entry.source_file.as_deref(), Some(".knowledge/release.md"));
        }

        // And the round trip settles: sync reads the file back as unchanged.
        let stats = crate::cmd::sync::sync_knowledge_dir(&conn, &kdir, root).unwrap();
        assert_eq!(stats.unchanged, 1);
        assert_eq!((stats.added, stats.updated, stats.removed), (0, 0, 0));
    }

    #[test]
    fn test_file_refuses_a_name_sync_would_never_read() {
        // Each of these would export happily and then lose the entries on the next sync:
        // `sync` walks `*.md` and skips those two names, and a path it does not find is a
        // path it deletes by.
        for name in ["notes.txt", "README.md", "lk-instructions.md", "  "] {
            assert!(
                explicit_file_name(name).is_err(),
                "--file {name:?} should have been refused"
            );
        }
        // A bare name is the ordinary way to ask, and gains the extension.
        assert_eq!(explicit_file_name("release").unwrap(), "release.md");
        assert_eq!(explicit_file_name(" release.md ").unwrap(), "release.md");
    }

    #[test]
    fn test_file_cannot_reach_outside_the_store() {
        let (dir, conn, kdir) = store();
        let root = dir.path();
        add_local(&conn, "Release steps", "formula");

        let err = export_to_file(&conn, &kdir, root, "../escaped").unwrap_err();
        assert!(err.contains("not a plain file name"), "{err}");
        assert!(!root.join("escaped.md").exists());

        // Refused for the flag alone, so an export with nothing to write still says why
        // rather than reporting an empty selection and forgetting the bad name.
        for name in ["../escaped", "sub/dir/notes.md", "./notes.md"] {
            assert!(
                explicit_file_name(name).is_err(),
                "--file {name:?} should have been refused"
            );
        }
    }

    #[test]
    fn test_file_will_not_take_over_a_file_the_store_does_not_know() {
        let (dir, conn, kdir) = store();
        let root = dir.path();

        // A hand-written or pulled-in file is the only copy of what it holds. `--file`
        // lets the user aim at any name, so the check that already guards the generated
        // names has to hold here too.
        std::fs::write(kdir.join("release.md"), "# hand written\n").unwrap();
        add_local(&conn, "Release steps", "formula");

        let err = export_to_file(&conn, &kdir, root, "release.md").unwrap_err();
        assert!(err.contains("lk sync"), "{err}");
        // Named by the flag that chose it, and quoted — a `--file` name may carry spaces.
        assert!(err.contains(r#"exporting --file "release.md""#), "{err}");
        assert_eq!(
            std::fs::read_to_string(kdir.join("release.md")).unwrap(),
            "# hand written\n"
        );
    }

    fn dump_to_file(
        conn: &rusqlite::Connection,
        dir: &Path,
        root: &Path,
        file: &str,
    ) -> Result<(), String> {
        let name = explicit_file_name(file).map_err(|e| e.to_string())?;
        export_to_dir(
            conn,
            dir,
            root,
            None,
            None,
            Some(&name),
            true,
            false,
            false,
            false,
        )
        .map_err(|e| e.to_string())
    }

    #[test]
    fn test_file_refuses_a_name_a_file_system_cannot_hold() {
        // `--file` skips `export_base_name`, which folds these away for a keyword. A
        // keyword is not a file name and its owner never asked for one, so folding is
        // right there; an explicit name is what the user asked for, so it is refused
        // rather than quietly turned into something else.
        for name in [
            "with\nnewline",     // a control character
            "left\u{202E}right", // a bidi override: renders unlike its bytes
            "a:b",               // rejected on Windows, and the store travels
            "a|b",
            "a*b",
        ] {
            assert!(
                explicit_file_name(name).is_err(),
                "--file {name:?} should have been refused"
            );
        }

        // Long enough to fail the write with a raw `File name too long` before.
        let long = "z".repeat(300);
        let err = explicit_file_name(&long).unwrap_err().to_string();
        assert!(err.contains("cannot exceed"), "{err}");

        // The extension test is exact: `sync` matches lowercase `md`.
        assert!(explicit_file_name("notes.MD").is_err());
    }

    #[test]
    fn test_file_refuses_a_windows_device_name() {
        // Win32 resolves these to devices before the file system sees them, extension and
        // all, so `CON.md` is not a file there — whatever this machine happens to allow.
        // Win32 drops trailing dots and spaces from the component and matches before the
        // first dot, so all of these name a device there whatever this machine allows.
        for name in [
            "CON",
            "nul",
            "Com1",
            "LPT9.md",
            "aux",
            "CON .md",
            "NUL.txt.md",
        ] {
            assert!(
                explicit_file_name(name).is_err(),
                "--file {name:?} should have been refused"
            );
        }
        // Only a whole name is a device. Anything built around one is an ordinary file,
        // which is why the `exported-` prefix has always kept the keyword path safe.
        for name in ["console", "con-notes", "exported-con", "nullable"] {
            assert!(
                explicit_file_name(name).is_ok(),
                "--file {name:?} should have been allowed"
            );
        }
    }

    #[test]
    fn test_a_file_clash_with_an_owned_name_does_not_blame_a_keyword() {
        let (dir, conn, kdir) = store();
        let root = dir.path();

        add_local(&conn, "First entry", "auth");
        export_to_file(&conn, &kdir, root, "release").unwrap();

        // A file system that ignores case sees `Release.md` as the file the store already
        // owns. The refusal is right; blaming a keyword is not, since `--file` named it.
        add_local(&conn, "Second entry", "auth");
        let err = export_to_file(&conn, &kdir, root, "Release").unwrap_err();
        assert!(
            err.contains(r#"--file "Release.md" is the same file as "release.md""#),
            "{err}"
        );
        assert!(!err.contains("keyword"), "{err}");
    }

    #[test]
    fn test_file_keeps_the_entries_the_destination_already_holds() {
        let (dir, conn, kdir) = store();
        let root = dir.path();

        // The same merge the keyword-named files get: for a shared entry the markdown is
        // not a copy, it is where the entry lives, so a second export into the same file
        // must not drop the lines the first one put there.
        add_local(&conn, "First entry", "auth");
        export_to_file(&conn, &kdir, root, "release").unwrap();
        add_local(&conn, "Second entry", "deploy");
        export_to_file(&conn, &kdir, root, "release").unwrap();

        let text = std::fs::read_to_string(kdir.join("release.md")).unwrap();
        assert!(text.contains("## Entry: First entry"), "{text}");
        assert!(text.contains("## Entry: Second entry"), "{text}");
        assert_eq!(
            db::list_entries_by_source(&conn, "shared").unwrap().len(),
            2
        );

        let stats = crate::cmd::sync::sync_knowledge_dir(&conn, &kdir, root).unwrap();
        assert_eq!(stats.unchanged, 1);
    }

    #[test]
    fn test_file_names_a_dump_only_export_too() {
        let (dir, conn, kdir) = store();
        let root = dir.path();
        let dump = dir.path().join("elsewhere");
        std::fs::create_dir_all(&dump).unwrap();
        let _ = kdir;

        // A dump records no `source_file`, so the entry stays local and the run has to
        // stay repeatable — the name must not change either of those.
        add_local(&conn, "Dumped", "auth");
        for _ in 0..2 {
            dump_to_file(&conn, &dump, root, "notes").unwrap();
        }
        let text = std::fs::read_to_string(dump.join("notes.md")).unwrap();
        assert!(text.contains("## Entry: Dumped"), "{text}");
        assert_eq!(db::list_entries_by_source(&conn, "local").unwrap().len(), 1);
        assert!(db::get_shared_file_hashes(&conn).unwrap().is_empty());
    }
}
