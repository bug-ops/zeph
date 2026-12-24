// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::str::Chars;

use globset::GlobMatcher;

/// Summary of a completed rollback operation.
#[derive(Debug)]
pub(crate) struct RollbackReport {
    pub restored_count: usize,
    pub deleted_count: usize,
}

/// Tracks whether a snapshotted path existed before capture.
#[derive(Debug)]
enum EntryKind {
    /// File existed; backup copy is at `backup_path`.
    Existing {
        backup_path: PathBuf,
        identity: FileIdentity,
    },
    /// File did not exist; rollback should delete it if present.
    New,
}

/// Tells one file from another, so that a path leading to a different file is noticed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl FileIdentity {
    #[cfg(unix)]
    fn of(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: meta.dev(),
            inode: meta.ino(),
        }
    }

    #[cfg(not(unix))]
    fn of(_meta: &std::fs::Metadata) -> Self {
        Self {}
    }
}

/// Open the backup at `path` only if it is still the regular file written at capture.
fn open_backup(path: &Path, identity: FileIdentity) -> std::io::Result<std::fs::File> {
    let unchanged = |meta: &std::fs::Metadata| meta.is_file() && FileIdentity::of(meta) == identity;
    let refused = || std::io::Error::other("backup is not the file written at capture");
    // Checked before opening so that a special file is never opened, and again on the handle.
    if !unchanged(&std::fs::symlink_metadata(path)?) {
        return Err(refused());
    }
    let file = std::fs::File::open(path)?;
    if !unchanged(&file.metadata()?) {
        return Err(refused());
    }
    Ok(file)
}

#[derive(Debug)]
struct SnapshotEntry {
    original: PathBuf,
    /// Directory that held `original` at capture, with links resolved.
    parent: PathBuf,
    kind: EntryKind,
}

impl SnapshotEntry {
    fn new(original: &Path, kind: EntryKind) -> Self {
        Self {
            original: original.to_path_buf(),
            parent: resolved_parent(original),
            kind,
        }
    }

    fn ensure_same_parent(&self) -> std::io::Result<()> {
        if resolved_parent(&self.original) == self.parent {
            Ok(())
        } else {
            Err(std::io::Error::other(
                "parent directory resolves elsewhere than at capture",
            ))
        }
    }

    /// Put the backup back by replacing the entry at `original`, never writing into it.
    fn restore(&self, backup: &Path, identity: FileIdentity) -> std::io::Result<()> {
        self.ensure_same_parent()?;
        let mut source = open_backup(backup, identity)?;
        let parent = parent_of(&self.original);
        std::fs::create_dir_all(parent)?;
        self.ensure_same_parent()?;
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        std::io::copy(&mut source, staged.as_file_mut())?;
        staged
            .as_file()
            .set_permissions(source.metadata()?.permissions())?;
        staged.persist(&self.original).map_err(|e| e.error)?;
        Ok(())
    }

    /// Delete what the command created at `original`, if anything.
    fn remove(&self) -> std::io::Result<()> {
        if self.original.symlink_metadata().is_err() {
            return Ok(());
        }
        self.ensure_same_parent()?;
        std::fs::remove_file(&self.original)
    }
}

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn resolved_parent(path: &Path) -> PathBuf {
    super::canonicalize_or_nearest_ancestor(parent_of(path))
}

/// File-level snapshot for transactional rollback.
///
/// Holds copies of files captured before a write command executes.
/// On success the snapshot is simply dropped (`TempDir` auto-cleans).
/// On failure call `rollback()` to restore originals.
pub(crate) struct TransactionSnapshot {
    // Kept for its Drop impl which deletes the temp directory on success path.
    #[expect(
        dead_code,
        reason = "This item is retained for a serialization, configuration, or alternate-build path."
    )]
    backup_dir: tempfile::TempDir,
    entries: Vec<SnapshotEntry>,
}

impl std::fmt::Debug for TransactionSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransactionSnapshot")
            .field("entry_count", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl TransactionSnapshot {
    /// Capture files at `paths`.
    ///
    /// Non-existent paths are recorded as "new" (rollback will delete them if created).
    /// If `max_bytes > 0` and the cumulative size of copied files exceeds `max_bytes`,
    /// an error is returned immediately.
    ///
    /// # Errors
    ///
    /// Returns `std::io::Error` if the temp directory, any file copy fails, or the
    /// snapshot size limit is exceeded.
    pub(crate) fn capture(paths: &[PathBuf], max_bytes: u64) -> Result<Self, std::io::Error> {
        let backup_dir = tempfile::TempDir::new()?;
        let mut entries = Vec::with_capacity(paths.len());
        let mut cumulative_bytes: u64 = 0;

        for (i, original) in paths.iter().enumerate() {
            // Not followed: links and special files are left out of the snapshot.
            match original.symlink_metadata() {
                Err(_) => {
                    // Path does not exist; record as "new" so rollback can delete it if created.
                    entries.push(SnapshotEntry::new(original, EntryKind::New));
                    continue;
                }
                // A directory is kept here so that the copy below reports it.
                Ok(meta) if !(meta.is_file() || meta.is_dir()) => {
                    tracing::debug!(
                        path = %original.display(),
                        "transaction snapshot: skipping non-regular file"
                    );
                    continue;
                }
                Ok(_) => {}
            }

            // Mirror the relative structure inside the backup dir using an index prefix
            // to avoid collisions from files with the same name in different directories.
            let backup_path = backup_dir
                .path()
                .join(format!("{i}_{}", file_name(original)));
            std::fs::copy(original, &backup_path)?;

            // Preserve permissions
            let meta = std::fs::metadata(original)?;
            std::fs::set_permissions(&backup_path, meta.permissions())?;

            let identity = FileIdentity::of(&std::fs::symlink_metadata(&backup_path)?);

            cumulative_bytes += meta.len();
            if max_bytes > 0 && cumulative_bytes > max_bytes {
                return Err(std::io::Error::other(format!(
                    "snapshot size {cumulative_bytes} exceeds limit {max_bytes}"
                )));
            }

            entries.push(SnapshotEntry::new(
                original,
                EntryKind::Existing {
                    backup_path,
                    identity,
                },
            ));
        }

        Ok(Self {
            backup_dir,
            entries,
        })
    }

    /// Number of files captured (existing + new).
    pub(crate) fn file_count(&self) -> usize {
        self.entries.len()
    }

    /// Total bytes stored in backup copies (new-file entries contribute 0).
    pub(crate) fn total_bytes(&self) -> u64 {
        self.entries
            .iter()
            .filter_map(|e| {
                if let EntryKind::Existing { backup_path, .. } = &e.kind {
                    std::fs::metadata(backup_path).map(|m| m.len()).ok()
                } else {
                    None
                }
            })
            .sum()
    }

    /// Restore all captured files to their original locations.
    ///
    /// All entries are attempted even if individual restores fail.
    /// Files that did not exist before the snapshot are deleted if they now exist.
    /// A restore replaces the target atomically. An entry whose parent directory resolves
    /// elsewhere than at capture, or whose backup is no longer the file written at capture, is
    /// skipped and counted as a failure.
    ///
    /// # Errors
    ///
    /// Returns the first `std::io::Error` encountered after attempting all restores.
    pub(crate) fn rollback(self) -> Result<RollbackReport, std::io::Error> {
        let mut restored_count = 0usize;
        let mut deleted_count = 0usize;
        let mut first_error: Option<std::io::Error> = None;

        for entry in &self.entries {
            let result = match &entry.kind {
                EntryKind::Existing {
                    backup_path,
                    identity,
                } => entry.restore(backup_path, *identity),
                EntryKind::New => entry.remove(),
            };
            match result {
                Ok(()) => match &entry.kind {
                    EntryKind::Existing { .. } => restored_count += 1,
                    EntryKind::New => {
                        if !entry.original.exists() {
                            deleted_count += 1;
                        }
                    }
                },
                Err(e) => {
                    tracing::warn!(
                        path = %entry.original.display(),
                        err = %e,
                        "rollback: failed to restore entry, continuing"
                    );
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
            }
        }

        // backup_dir is dropped here; TempDir auto-cleans.
        if let Some(e) = first_error {
            Err(e)
        } else {
            Ok(RollbackReport {
                restored_count,
                deleted_count,
            })
        }
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned())
}

// Shell write indicators: if the command contains any of these tokens we assume
// it may write to the filesystem and a snapshot should be taken.
// False positives are acceptable (cheap snapshot); false negatives are the risk.
const WRITE_INDICATORS: &[&str] = &[
    ">",
    ">>",
    "tee ",
    "mv ",
    "cp ",
    "rm ",
    "mkdir ",
    "touch ",
    "sed -i",
    "chmod ",
    "chown ",
    "git checkout",
    "cargo fmt",
    "patch ",
];

/// Returns true if `command` likely performs a write operation.
pub(crate) fn is_write_command(command: &str) -> bool {
    let lower = command.to_lowercase();
    WRITE_INDICATORS.iter().any(|ind| lower.contains(ind))
}

/// Extract file paths that are targets of shell redirections.
///
/// A target ends at whitespace or a shell operator and loses its quotes. Quoted text is scanned
/// too, so that a script passed to `sh -c` is covered; the extra matches this yields only cost
/// a snapshot entry.
pub(crate) fn extract_redirection_targets(command: &str) -> Vec<String> {
    let mut targets = Vec::new();
    scan_redirections(command, &mut targets);
    targets
}

fn scan_redirections(command: &str, targets: &mut Vec<String>) {
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '\'' | '"' => scan_redirections(&read_quoted(&mut chars, c), targets),
            '>' => {
                while chars.next_if(|&n| n == '>' || n == '|').is_some() {}
                let after_ampersand = chars.next_if_eq(&'&').is_some();
                while chars.next_if(|&n| n == ' ' || n == '\t').is_some() {}
                let target = read_word(&mut chars);
                // `>&2` and `>&-` duplicate or close a descriptor and name no file.
                let is_descriptor =
                    after_ampersand && target.bytes().all(|b| b.is_ascii_digit() || b == b'-');
                if !(target.is_empty() || target.starts_with('-') || is_descriptor) {
                    targets.push(target);
                }
            }
            _ => {}
        }
    }
}

/// Read up to the closing `quote`, or to the end when there is none.
fn read_quoted(chars: &mut Peekable<Chars<'_>>, quote: char) -> String {
    let mut text = String::new();
    while let Some(c) = chars.next() {
        if c == quote {
            break;
        }
        if c == '\\'
            && quote == '"'
            && let Some(escaped) = chars.next_if(|&n| matches!(n, '"' | '\\' | '$' | '`'))
        {
            text.push(escaped);
        } else {
            text.push(c);
        }
    }
    text
}

fn read_word(chars: &mut Peekable<Chars<'_>>) -> String {
    let mut word = String::new();
    while let Some(c) = chars.next_if(|&c| !c.is_whitespace() && !";|&<>()".contains(c)) {
        match c {
            '\\' => word.extend(chars.next()),
            '\'' | '"' => word.push_str(&read_quoted(chars, c)),
            _ => word.push(c),
        }
    }
    word
}

/// Combine `extract_paths()` and `extract_redirection_targets()`, deduplicate,
/// then filter through `scope` glob matchers.
///
/// If `scope` is empty, all extracted paths are eligible. A redirection cannot write to a
/// directory, so such a target under `cwd` is a false match and is left out: capturing it would
/// fail the whole snapshot.
pub(crate) fn affected_paths(command: &str, cwd: &Path, scope: &[GlobMatcher]) -> Vec<PathBuf> {
    let mut raw: Vec<String> = super::extract_paths(command);
    raw.extend(
        extract_redirection_targets(command)
            .into_iter()
            .filter(|target| !cwd.join(target).is_dir()),
    );
    raw.sort_unstable();
    raw.dedup();

    raw.into_iter()
        .map(PathBuf::from)
        .filter(|p| scope.is_empty() || scope.iter().any(|m| m.is_match(p)))
        .collect()
}

/// Build `GlobMatcher` list from pattern strings.
///
/// Patterns that fail to compile are silently skipped with a warning.
pub(crate) fn build_scope_matchers(patterns: &[String]) -> Vec<GlobMatcher> {
    patterns
        .iter()
        .filter_map(|pat| {
            globset::Glob::new(pat)
                .map(|g| g.compile_matcher())
                .map_err(
                    |e| tracing::warn!(pattern = %pat, err = %e, "invalid transaction_scope glob"),
                )
                .ok()
        })
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn backup_path(snapshot: &TransactionSnapshot) -> &Path {
        match &snapshot.entries[0].kind {
            EntryKind::Existing { backup_path, .. } => backup_path,
            EntryKind::New => unreachable!("the captured file exists"),
        }
    }

    #[test]
    fn rollback_uses_only_the_file_written_at_capture() {
        type Replace = fn(&Path, &Path) -> std::io::Result<()>;
        let replacements: [Replace; 2] = [
            |other, backup| std::os::unix::fs::symlink(other, backup),
            |other, backup| std::fs::hard_link(other, backup),
        ];
        for replace in replacements {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("f.txt");
            let other = dir.path().join("other.txt");
            std::fs::write(&file, b"original").unwrap();
            std::fs::write(&other, b"other").unwrap();
            let snapshot = TransactionSnapshot::capture(std::slice::from_ref(&file), 0).unwrap();

            std::fs::write(&file, b"changed").unwrap();
            let backup = backup_path(&snapshot).to_path_buf();
            std::fs::remove_file(&backup).unwrap();
            replace(&other, &backup).unwrap();
            snapshot.rollback().unwrap_err();

            assert_eq!(std::fs::read_to_string(&file).unwrap(), "changed");
        }
    }
}
