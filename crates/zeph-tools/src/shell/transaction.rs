// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::io::{BufRead, BufReader, Read, Seek};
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

/// A rollback that left some entries as the command had them.
#[derive(Debug, thiserror::Error)]
#[error("{failed_count} snapshot entries could not be restored: {first}")]
pub(crate) struct RollbackError {
    /// What was undone all the same.
    pub report: RollbackReport,
    pub failed_count: usize,
    #[source]
    pub first: std::io::Error,
}

/// Owner and extended attributes of a captured file, which a copy of its content does not carry.
#[derive(Debug)]
struct FileAttributes {
    #[cfg(unix)]
    uid: u32,
    #[cfg(unix)]
    gid: u32,
    #[cfg(unix)]
    xattrs: Vec<(std::ffi::OsString, Vec<u8>)>,
}

#[cfg(unix)]
impl FileAttributes {
    fn of(path: &Path, meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            uid: meta.uid(),
            gid: meta.gid(),
            xattrs: read_xattrs(path),
        }
    }

    /// Whether `path`, described by `meta`, has the captured owner and extended attributes.
    fn matches(&self, path: &Path, meta: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        meta.uid() == self.uid && meta.gid() == self.gid && read_xattrs(path) == self.xattrs
    }

    /// Put owner, extended attributes and `permissions` on `file`, as far as this process may.
    ///
    /// Content outranks metadata: what cannot be set is logged and the restore goes on. A
    /// set-id bit is dropped when the matching id cannot be restored, and so are the group bits
    /// with the group, so that they never grant rights to another user or group.
    fn apply(
        &self,
        file: &std::fs::File,
        mut permissions: std::fs::Permissions,
        path: &Path,
    ) -> std::io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, fchown};
        use xattr::FileExt;

        // Group first: a file given away can no longer have its group changed.
        if let Err(e) = fchown(file, None, Some(self.gid)) {
            tracing::warn!(path = %path.display(), err = %e, "rollback: group not restored");
            permissions.set_mode(permissions.mode() & !0o2070);
        }
        if let Err(e) = fchown(file, Some(self.uid), None) {
            tracing::warn!(path = %path.display(), err = %e, "rollback: owner not restored");
            permissions.set_mode(permissions.mode() & !0o4000);
        }
        for (name, value) in &self.xattrs {
            // Some systems put attributes of their own on a new file and refuse to rewrite them.
            if file.get_xattr(name).ok().flatten().as_ref() == Some(value) {
                continue;
            }
            if let Err(e) = file.set_xattr(name, value) {
                tracing::warn!(
                    path = %path.display(),
                    attribute = %name.display(),
                    err = %e,
                    "rollback: extended attribute not restored"
                );
            }
        }
        // Last: a read-only mode blocks attribute writes, and a change of owner clears set-id bits.
        file.set_permissions(permissions)
    }
}

#[cfg(not(unix))]
impl FileAttributes {
    fn of(_path: &Path, _meta: &std::fs::Metadata) -> Self {
        Self {}
    }

    fn matches(&self, _path: &Path, _meta: &std::fs::Metadata) -> bool {
        true
    }

    fn apply(
        &self,
        file: &std::fs::File,
        permissions: std::fs::Permissions,
        _path: &Path,
    ) -> std::io::Result<()> {
        file.set_permissions(permissions)
    }
}

/// Extended attributes of `path`; those that cannot be read are logged and left out.
#[cfg(unix)]
fn read_xattrs(path: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    let names = match xattr::list(path) {
        Ok(names) => names,
        Err(e) => {
            tracing::debug!(path = %path.display(), err = %e, "extended attributes not listed");
            return Vec::new();
        }
    };
    let mut attributes: Vec<_> = names
        .filter_map(|name| match xattr::get(path, &name) {
            Ok(value) => value.map(|value| (name, value)),
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    attribute = %name.display(),
                    err = %e,
                    "transaction snapshot: extended attribute not read"
                );
                None
            }
        })
        .collect();
    attributes.sort_unstable();
    attributes
}

/// Tracks whether a snapshotted path existed before capture.
#[derive(Debug)]
enum EntryKind {
    /// File existed; backup copy is at `backup_path`.
    Existing {
        backup_path: PathBuf,
        identity: FileIdentity,
        attributes: FileAttributes,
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

/// Open `path` only if it is still the regular file that `identity` names.
fn open_same_file(path: &Path, identity: FileIdentity) -> std::io::Result<std::fs::File> {
    let unchanged = |meta: &std::fs::Metadata| meta.is_file() && FileIdentity::of(meta) == identity;
    let refused = || std::io::Error::other("file was replaced since it was recorded");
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

fn same_content(left: impl Read, right: impl Read) -> std::io::Result<bool> {
    let (mut left, mut right) = (BufReader::new(left), BufReader::new(right));
    loop {
        let (a, b) = (left.fill_buf()?, right.fill_buf()?);
        let len = a.len().min(b.len());
        if len == 0 {
            return Ok(a.is_empty() && b.is_empty());
        }
        if a[..len] != b[..len] {
            return Ok(false);
        }
        left.consume(len);
        right.consume(len);
    }
}

/// What a restore did to the file.
enum Restored {
    Rewritten,
    /// Content, permissions and attributes were as captured, so the file was left in place.
    Unchanged,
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

    /// Whether the file at `original` is still as captured. Links are not followed.
    fn is_as_captured(
        &self,
        backup: &mut std::fs::File,
        attributes: &FileAttributes,
    ) -> std::io::Result<bool> {
        let Ok(found) = self.original.symlink_metadata() else {
            return Ok(false);
        };
        let captured = backup.metadata()?;
        if !found.is_file() || found.len() != captured.len() {
            return Ok(false);
        }
        // A file that cannot be opened or read is restored like a changed one.
        let Ok(current) = open_same_file(&self.original, FileIdentity::of(&found)) else {
            return Ok(false);
        };
        let same = found.permissions() == captured.permissions()
            && attributes.matches(&self.original, &found)
            && same_content(current, &mut *backup).unwrap_or(false);
        backup.rewind()?;
        Ok(same)
    }

    /// Put the backup back by replacing the entry at `original`, never writing into it.
    ///
    /// A file still as captured is left alone. A replaced one is a new file: other hard links
    /// of the old one keep its content.
    fn restore(
        &self,
        backup: &Path,
        identity: FileIdentity,
        attributes: &FileAttributes,
    ) -> std::io::Result<Restored> {
        self.ensure_same_parent()?;
        let mut source = open_same_file(backup, identity)?;
        if self.is_as_captured(&mut source, attributes)? {
            return Ok(Restored::Unchanged);
        }
        let parent = parent_of(&self.original);
        std::fs::create_dir_all(parent)?;
        self.ensure_same_parent()?;
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        std::io::copy(&mut source, staged.as_file_mut())?;
        attributes.apply(
            staged.as_file(),
            source.metadata()?.permissions(),
            &self.original,
        )?;
        staged.persist(&self.original).map_err(|e| e.error)?;
        Ok(Restored::Rewritten)
    }

    /// Whether `original` differs from what was captured, as far as can be told.
    fn is_changed(&self) -> bool {
        match &self.kind {
            EntryKind::New => self.original.symlink_metadata().is_ok(),
            EntryKind::Existing {
                backup_path,
                identity,
                attributes,
            } => !open_same_file(backup_path, *identity)
                .and_then(|mut backup| self.is_as_captured(&mut backup, attributes))
                .unwrap_or(false),
        }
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
    /// Deleted, with the copies in it, when the snapshot is dropped.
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
        Self::capture_with_optional(paths, &[], max_bytes).map(|(snapshot, _)| snapshot)
    }

    /// [`Self::capture`] of `paths`, plus those of `optional` that can be had.
    ///
    /// An optional file that cannot be copied, or does not fit into what `paths` left of
    /// `max_bytes`, is left out of the snapshot and described in the returned list.
    ///
    /// # Errors
    ///
    /// Returns `std::io::Error` as [`Self::capture`] does, for `paths` only.
    pub(crate) fn capture_with_optional(
        paths: &[PathBuf],
        optional: &[PathBuf],
        max_bytes: u64,
    ) -> Result<(Self, Vec<String>), std::io::Error> {
        let mut snapshot = Self {
            backup_dir: tempfile::TempDir::new()?,
            entries: Vec::with_capacity(paths.len() + optional.len()),
        };
        let mut used_bytes = 0;
        for (i, original) in paths.iter().enumerate() {
            snapshot.add(i, original, max_bytes, &mut used_bytes)?;
        }
        let mut left_out = Vec::new();
        for (i, original) in optional.iter().enumerate() {
            if let Err(e) = snapshot.add(paths.len() + i, original, max_bytes, &mut used_bytes) {
                tracing::warn!(
                    path = %original.display(),
                    err = %e,
                    "transaction snapshot: file left out, rollback will not cover it"
                );
                left_out.push(format!("{}: {e}", original.display()));
            }
        }
        Ok((snapshot, left_out))
    }

    fn add(
        &mut self,
        index: usize,
        original: &Path,
        max_bytes: u64,
        used_bytes: &mut u64,
    ) -> std::io::Result<()> {
        // Not followed: links and special files are left out of the snapshot.
        let Ok(meta) = original.symlink_metadata() else {
            // Recorded as "new", so that rollback deletes it if the command creates it.
            self.entries
                .push(SnapshotEntry::new(original, EntryKind::New));
            return Ok(());
        };
        // A directory goes on, so that the copy below reports it.
        if !(meta.is_file() || meta.is_dir()) {
            tracing::debug!(
                path = %original.display(),
                "transaction snapshot: skipping non-regular file"
            );
            return Ok(());
        }
        let total = used_bytes.saturating_add(meta.len());
        if meta.is_file() && max_bytes > 0 && total > max_bytes {
            return Err(std::io::Error::other(format!(
                "snapshot size {total} exceeds limit {max_bytes}"
            )));
        }

        // The index keeps files of the same name in different directories apart.
        let backup_path = self
            .backup_dir
            .path()
            .join(format!("{index}_{}", file_name(original)));
        std::fs::copy(original, &backup_path)?;
        std::fs::set_permissions(&backup_path, meta.permissions())?;
        let identity = FileIdentity::of(&std::fs::symlink_metadata(&backup_path)?);
        *used_bytes = total;

        self.entries.push(SnapshotEntry::new(
            original,
            EntryKind::Existing {
                backup_path,
                identity,
                attributes: FileAttributes::of(original, &meta),
            },
        ));
        Ok(())
    }

    /// Forget the files that are still as captured and return the paths that are left.
    ///
    /// A snapshot kept for undo must not revert a later edit of a file the command only read.
    pub(crate) fn retain_changed(&mut self) -> Vec<PathBuf> {
        self.entries.retain(SnapshotEntry::is_changed);
        self.entries.iter().map(|e| e.original.clone()).collect()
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
    /// Returns [`RollbackError`], after attempting all entries, when any of them failed.
    pub(crate) fn rollback(self) -> Result<RollbackReport, RollbackError> {
        let mut restored_count = 0usize;
        let mut deleted_count = 0usize;
        let mut failed_count = 0usize;
        let mut first_error: Option<std::io::Error> = None;

        for entry in &self.entries {
            let result =
                match &entry.kind {
                    EntryKind::Existing {
                        backup_path,
                        identity,
                        attributes,
                    } => entry
                        .restore(backup_path, *identity, attributes)
                        .map(|restored| match restored {
                            Restored::Rewritten => restored_count += 1,
                            Restored::Unchanged => {}
                        }),
                    EntryKind::New => entry.remove().map(|()| {
                        if !entry.original.exists() {
                            deleted_count += 1;
                        }
                    }),
                };
            match result {
                Ok(()) => {}
                Err(e) => {
                    tracing::warn!(
                        path = %entry.original.display(),
                        err = %e,
                        "rollback: failed to restore entry, continuing"
                    );
                    failed_count += 1;
                    first_error.get_or_insert(e);
                }
            }
        }

        // backup_dir is dropped here; TempDir auto-cleans.
        let report = RollbackReport {
            restored_count,
            deleted_count,
        };
        match first_error {
            Some(first) => Err(RollbackError {
                report,
                failed_count,
                first,
            }),
            None => Ok(report),
        }
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned())
}

// Shell write indicators: if the command contains any of these tokens we assume
// it may write to the filesystem and a snapshot should be taken.
// A false positive costs more than a copy: a rollback writes every captured file back.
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
///
/// A command named by [`collect_written_words`] counts whether or not a keyword matches it, so
/// that the snapshot is never skipped for a file the parser would have captured.
pub(crate) fn is_write_command(command: &str) -> bool {
    let lower = command.to_lowercase();
    if WRITE_INDICATORS.iter().any(|ind| lower.contains(ind)) {
        return true;
    }
    let mut written = Vec::new();
    collect_written_words(command, &mut written);
    !written.is_empty()
}

/// Extract file paths that are targets of shell redirections.
///
/// A target ends at whitespace or a shell operator and loses its quotes. Quoted text is scanned
/// too, so that a script passed to `sh -c` is covered. A match that was only quoted text still
/// gets a snapshot entry, which a rollback writes back.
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

fn is_word_break(c: char) -> bool {
    c.is_whitespace() || ";|&<>()".contains(c)
}

fn read_word(chars: &mut Peekable<Chars<'_>>) -> String {
    let mut word = String::new();
    while let Some(c) = chars.next_if(|&c| !is_word_break(c)) {
        match c {
            '\\' => word.extend(chars.next()),
            '\'' | '"' => word.push_str(&read_quoted(chars, c)),
            _ => word.push(c),
        }
    }
    word
}

/// Commands that write every file named to them.
const WRITES_OPERANDS: &[&str] = &[
    "chmod", "chown", "mv", "patch", "rm", "shred", "tee", "touch", "truncate", "unlink",
];

/// Commands that write only their last operand, the destination.
const WRITES_DESTINATION: &[&str] = &["cp", "install", "ln"];

/// Shell keywords and wrappers that may stand before a command name, besides
/// [`super::TRANSPARENT_PREFIXES`].
const SHELL_PREFIXES: &[&str] = &[
    "!", "{", "do", "elif", "else", "eval", "if", "sudo", "then", "timeout", "until", "while",
];

/// Words of each simple command in `command`, unquoted; redirections are left out.
fn simple_commands(command: &str) -> Vec<Vec<String>> {
    let command = command.replace("\\\n", "").replace('`', ";");
    let mut commands = Vec::new();
    let mut words = Vec::new();
    let mut chars = command.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            ';' | '|' | '&' | '(' | ')' | '\n' => {
                chars.next();
                commands.push(std::mem::take(&mut words));
            }
            '<' | '>' => {
                while chars
                    .next_if(|&n| matches!(n, '<' | '>' | '&' | '|' | '-'))
                    .is_some()
                {}
                while chars.next_if(|&n| n == ' ' || n == '\t').is_some() {}
                read_word(&mut chars);
            }
            c if c.is_whitespace() => {
                chars.next();
            }
            _ => {
                let word = read_word(&mut chars);
                // `2>file`: the number belongs to the redirection.
                let is_descriptor = word.bytes().all(|b| b.is_ascii_digit())
                    && matches!(chars.peek(), Some('<' | '>'));
                if !is_descriptor {
                    words.push(word);
                }
            }
        }
    }
    commands.push(words);
    commands
}

fn is_command_prefix(word: &str) -> bool {
    super::TRANSPARENT_PREFIXES.contains(&super::cmd_basename(word))
        || SHELL_PREFIXES.contains(&word)
        || word.starts_with(|c: char| c == '-' || c.is_ascii_digit())
        || word.contains('=')
}

/// The files that the command `name` writes, as its arguments name them; none when it only
/// reads them.
fn written_operands<'a>(name: &str, args: &'a [String]) -> Vec<&'a str> {
    let mut operands = args
        .iter()
        .map(String::as_str)
        .filter(|arg| !arg.starts_with('-'));
    // The rest of a cluster after one of these flags is its value, as in `-Mstrict`.
    let takes_value = if name == "perl" { "eEFImM" } else { "efl" };
    let edits_in_place = |arg: &String| {
        arg.starts_with("--in-place")
            || arg.strip_prefix('-').is_some_and(|flags| {
                !flags.starts_with('-')
                    && flags
                        .chars()
                        .take_while(|flag| !takes_value.contains(*flag))
                        .any(|flag| flag == 'i')
            })
    };
    let has_target_directory = |arg: &String| arg == "-t" || arg.starts_with("--target-directory");
    match name {
        name if WRITES_OPERANDS.contains(&name) => operands.collect(),
        name if WRITES_DESTINATION.contains(&name) && !args.iter().any(has_target_directory) => {
            operands.next_back().into_iter().collect()
        }
        "sed" | "perl" if args.iter().any(edits_in_place) => operands.collect(),
        "git" if matches!(operands.next(), Some("checkout" | "restore" | "rm" | "mv")) => {
            operands.collect()
        }
        // `dd` names its files as `key=value` operands, and `if=` is only read.
        "dd" => operands.filter_map(|arg| arg.strip_prefix("of=")).collect(),
        _ => Vec::new(),
    }
}

/// Collect the words that `command` gives to a command which writes them.
fn collect_written_words(command: &str, found: &mut Vec<String>) {
    for words in simple_commands(command) {
        let Some(at) = words.iter().position(|word| !is_command_prefix(word)) else {
            continue;
        };
        let (name, args) = (&words[at], &words[at + 1..]);
        // Only quotes and escapes put a break into a word, so the recursion input shrinks.
        if name.contains(is_word_break) {
            collect_written_words(name, found);
        } else if matches!(super::cmd_basename(name), "sh" | "bash" | "zsh" | "dash") {
            for script in args.iter().filter(|arg| arg.contains(is_word_break)) {
                collect_written_words(script, found);
            }
        } else {
            found.extend(
                written_operands(super::cmd_basename(name), args)
                    .into_iter()
                    .map(str::to_owned),
            );
        }
    }
}

/// Words that name a regular file under `cwd` which `command` writes.
///
/// Commands name files bare (`rm f.txt`, `tee f.txt`), which `extract_paths()` does not take
/// for a path. A file that a command only reads is not taken: a rollback would undo what
/// someone else wrote to it in the meantime.
fn written_file_words(command: &str, cwd: &Path) -> Vec<String> {
    let mut words = Vec::new();
    collect_written_words(command, &mut words);
    words.retain(|word| {
        cwd.join(word)
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file())
    });
    words
}

/// Files a command may write, as far as its text tells.
pub(crate) struct AffectedPaths {
    /// Path-like words and redirection targets; a snapshot without one of them has failed.
    pub named: Vec<PathBuf>,
    /// Bare file names that the command writes; each is captured if it can be.
    pub bare: Vec<PathBuf>,
}

/// Collect the paths that `command` may write, filtered through `scope` glob matchers.
///
/// If `scope` is empty, all extracted paths are eligible. A redirection cannot write to a
/// directory, so such a target under `cwd` is a false match and is left out: capturing it would
/// fail the whole snapshot.
pub(crate) fn affected_paths(command: &str, cwd: &Path, scope: &[GlobMatcher]) -> AffectedPaths {
    let in_scope = |mut raw: Vec<String>| {
        raw.sort_unstable();
        raw.dedup();
        raw.into_iter()
            .map(PathBuf::from)
            .filter(|p| scope.is_empty() || scope.iter().any(|m| m.is_match(p)))
            .collect()
    };
    let mut named = super::extract_paths(command);
    named.extend(
        extract_redirection_targets(command)
            .into_iter()
            .filter(|target| !cwd.join(target).is_dir()),
    );
    AffectedPaths {
        named: in_scope(named),
        bare: in_scope(written_file_words(command, cwd)),
    }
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
    fn bare_words_come_only_from_commands_that_write_them() {
        let cases: &[(&str, &[&str])] = &[
            ("rm -f a b", &["a", "b"]),
            ("echo x | tee -a a", &["a"]),
            ("(rm a)", &["a"]),
            ("if true; then mv a b; fi", &["a", "b"]),
            ("A=1 timeout 5s sudo rm a", &["a"]),
            ("sh -c 'rm a'; eval 'rm b'", &["a", "b"]),
            ("echo `rm a`", &["a"]),
            ("sed -i s/x/y/ a", &["s/x/y/", "a"]),
            ("perl -pi -e s/x/y/ a", &["s/x/y/", "a"]),
            ("perl -Mstrict -ne print a > out", &[]),
            ("perl -Ilib -ne print a", &[]),
            ("sed -n -fi.sed a", &[]),
            ("git checkout -- a", &["a"]),
            ("cp src dst 2>/dev/null", &["dst"]),
            ("tee out < in", &["out"]),
            ("cat a > out; grep -c x a; sed -n p a", &[]),
            ("cp -t dir a", &[]),
            ("git log a", &[]),
            ("echo rm a", &[]),
            ("dd if=a of=b bs=1M", &["b"]),
            ("sudo dd of=\"a b\" < c", &["a b"]),
            ("sh -c 'dd if=a of=b'", &["b"]),
            ("dd if=a", &[]),
        ];
        for (command, expected) in cases {
            let mut words = Vec::new();
            collect_written_words(command, &mut words);
            assert_eq!(words, *expected, "{command}");
        }
    }

    /// A group that cannot be restored must not leave its rights to another one.
    #[test]
    fn unrestored_group_loses_its_permission_bits() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        let file = std::fs::File::create(&path).unwrap();
        let attributes = FileAttributes {
            uid: file.metadata().unwrap().uid(),
            gid: 54_321,
            xattrs: Vec::new(),
        };

        attributes
            .apply(&file, std::fs::Permissions::from_mode(0o2674), &path)
            .unwrap();

        let meta = file.metadata().unwrap();
        // A privileged process can set any group, and then nothing is dropped.
        if meta.gid() != attributes.gid {
            assert_eq!(meta.mode() & 0o7777, 0o604);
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
