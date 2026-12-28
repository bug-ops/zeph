// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Seek};
use std::iter::Peekable;
use std::path::{Component, Path, PathBuf};
use std::str::Chars;

use globset::GlobMatcher;

use super::walk::{
    Directory, Origin, SimpleCommand, Word, expand_tilde, is_command_prefix, is_redirection_file,
    is_word_break, read_ansi_c, read_quoted, simple_commands,
};
use crate::file::{join_normalized, normalize_path};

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

    #[expect(
        clippy::unused_self,
        reason = "The signature matches the Unix implementation, which reads the attributes."
    )]
    fn matches(&self, _path: &Path, _meta: &std::fs::Metadata) -> bool {
        true
    }

    #[expect(
        clippy::unused_self,
        reason = "The signature matches the Unix implementation, which reads the attributes."
    )]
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
        if a.get(..len) != b.get(..len) {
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
    /// `max_bytes`, is left out of the snapshot and returned with the reason.
    ///
    /// # Errors
    ///
    /// Returns `std::io::Error` as [`Self::capture`] does, for `paths` only.
    pub(crate) fn capture_with_optional(
        paths: &[PathBuf],
        optional: &[PathBuf],
        max_bytes: u64,
    ) -> Result<(Self, Vec<(PathBuf, std::io::Error)>), std::io::Error> {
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
                left_out.push((original.clone(), e));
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
            '$' if chars.next_if_eq(&'$').is_some() => {}
            '$' if chars.next_if_eq(&'\'').is_some() => {
                scan_redirections(&read_ansi_c(&mut chars).0, targets);
            }
            '>' => {
                while chars.next_if(|&n| n == '>' || n == '|').is_some() {}
                let after_ampersand = chars.next_if_eq(&'&').is_some();
                while chars.next_if(|&n| n == ' ' || n == '\t').is_some() {}
                let target = read_word(&mut chars);
                if is_redirection_file(&target, after_ampersand) {
                    targets.push(target);
                }
            }
            _ => {}
        }
    }
}

fn read_word(chars: &mut Peekable<Chars<'_>>) -> String {
    let mut word = String::new();
    while let Some(c) = chars.next_if(|&c| !is_word_break(c)) {
        match c {
            '\\' => word.extend(chars.next()),
            '\'' | '"' => word.push_str(&read_quoted(chars, c)),
            '$' if chars.next_if_eq(&'$').is_some() => word.push_str("$$"),
            '$' if chars.next_if_eq(&'\'').is_some() => word.push_str(&read_ansi_c(chars).0),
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

/// A name that a command writes, as far as its text tells.
#[derive(Clone, Copy)]
struct Operand<'a> {
    name: &'a str,
    /// The shell expands it.
    expands: bool,
    /// It starts with an unquoted `~`.
    tilde: bool,
}

impl<'a> From<&'a Word> for Operand<'a> {
    fn from(word: &'a Word) -> Self {
        Self {
            name: &word.text,
            expands: word.expands,
            tilde: word.tilde,
        }
    }
}

/// The files that `sed` or `perl` edits in place: the operands that are not the program.
fn edited_files<'a>(name: &str, args: &'a [Word]) -> Vec<&'a Word> {
    // The rest of a cluster after one of these flags is its value, as in `-Mstrict`.
    let (takes_value, program_flags) = if name == "perl" {
        ("eEFImM", "eE")
    } else {
        ("efl", "ef")
    };
    let mut files = Vec::new();
    let mut program_given = false;
    let mut value_follows = false;
    for arg in args {
        let text = arg.text.as_str();
        if std::mem::take(&mut value_follows) {
            continue;
        }
        if text.starts_with("--expression") || text.starts_with("--file") {
            program_given = true;
            value_follows = !text.contains('=');
        } else if let Some(flags) = text.strip_prefix('-') {
            let first = flags
                .char_indices()
                .find(|(_, flag)| *flag == 'i' || takes_value.contains(*flag));
            if let Some((at, flag)) = first
                && !flags.starts_with('-')
                && program_flags.contains(flag)
            {
                program_given = true;
                value_follows = at + 1 == flags.len();
            }
        } else if !text.is_empty() {
            files.push(arg);
        }
    }
    if !program_given && !files.is_empty() {
        files.remove(0);
    }
    files
}

fn edits_in_place(name: &str, args: &[Word]) -> bool {
    let takes_value = if name == "perl" { "eEFImM" } else { "efl" };
    args.iter().any(|arg| {
        arg.text.starts_with("--in-place")
            || arg.text.strip_prefix('-').is_some_and(|flags| {
                !flags.starts_with('-')
                    && flags
                        .chars()
                        .take_while(|flag| !takes_value.contains(*flag))
                        .any(|flag| flag == 'i')
            })
    })
}

/// The files that `chmod` or `chown` changes: the operands after the mode or the owner.
fn changed_modes<'a>(name: &str, args: &'a [Word]) -> impl Iterator<Item = &'a Word> {
    let by_reference = args.iter().any(|a| a.text.starts_with("--reference"));
    // A mode such as `-x` looks like an option, so every operand is a file then.
    let dash_mode = name == "chmod"
        && args.iter().any(|a| {
            a.text
                .strip_prefix('-')
                .is_some_and(|mode| mode.starts_with(['r', 'w', 'x', 'X', 's', 't']))
        });
    args.iter()
        .filter(|a| !a.text.starts_with('-'))
        .skip(usize::from(!(by_reference || dash_mode)))
}

/// The operands of `args`, without the values of the options in `takes_value`.
fn operands_without_values<'a>(
    args: &'a [Word],
    takes_value: &'a [&str],
) -> impl Iterator<Item = &'a Word> {
    let mut is_value = false;
    args.iter().filter(move |arg| {
        if std::mem::take(&mut is_value) {
            return false;
        }
        is_value = takes_value.contains(&arg.text.as_str());
        !arg.text.starts_with('-')
    })
}

/// What `git checkout` with `args`, which start at the subcommand, may write.
fn checkout_files(args: &[Word]) -> Vec<&Word> {
    if let Some(at) = args.iter().position(|a| a.text == "--") {
        return args.iter().skip(at + 1).collect();
    }
    // Without `--` only the first operand, or what `-b` creates from, names a branch as likely
    // as a file.
    let creates = args
        .iter()
        .any(|a| matches!(a.text.as_str(), "-b" | "-B" | "--orphan"));
    args.iter()
        .filter(|a| !a.text.starts_with('-'))
        .skip(1)
        .enumerate()
        .filter(|(at, w)| !((creates || *at == 0) && w.expands && w.text.contains('$')))
        .map(|(_, w)| w)
        .collect()
}

/// The files that the command `name` writes, as its arguments name them; none when it only
/// reads them.
fn written_operands<'a>(name: &str, args: &'a [Word]) -> Vec<Operand<'a>> {
    let mut operands = args.iter().filter(|arg| !arg.text.starts_with('-'));
    let words: Vec<&Word> = match name {
        "chmod" | "chown" => changed_modes(name, args).collect(),
        "touch" => {
            operands_without_values(args, &["-d", "-r", "-t", "--date", "--reference"]).collect()
        }
        "truncate" => {
            operands_without_values(args, &["-r", "-s", "--reference", "--size"]).collect()
        }
        "shred" => operands_without_values(args, &["-n", "-s", "--iterations", "--size"]).collect(),
        name if WRITES_OPERANDS.contains(&name) => operands.collect(),
        name if WRITES_DESTINATION.contains(&name) && !args.iter().any(names_target_directory) => {
            operands.next_back().into_iter().collect()
        }
        "sed" | "perl" if edits_in_place(name, args) => edited_files(name, args),
        "git" => match operands.next().map(|w| w.text.as_str()) {
            Some("checkout") => checkout_files(args),
            Some("restore") => operands_without_values(args, &["-s", "--source"])
                .skip(1)
                .collect(),
            Some("rm" | "mv") => operands.collect(),
            _ => Vec::new(),
        },
        // `dd` names its files as `key=value` operands, and `if=` is only read.
        "dd" => {
            return operands
                .filter_map(|word| {
                    let name = word.text.strip_prefix("of=")?;
                    Some(Operand {
                        name,
                        expands: word.expands,
                        tilde: name.starts_with('~') && word.quoted.is_empty(),
                    })
                })
                .collect();
        }
        _ => Vec::new(),
    };
    words.into_iter().map(Operand::from).collect()
}

fn names_target_directory(arg: &Word) -> bool {
    arg.text == "-t" || arg.text.starts_with("--target-directory")
}

/// The command name of `words` and its arguments.
fn command_and_arguments(words: &[Word]) -> Option<(&Word, &[Word])> {
    let at = words
        .iter()
        .position(|word| !is_command_prefix(&word.text))?;
    words.get(at..)?.split_first()
}

/// The operands that one simple command writes.
fn written_words(words: &[Word]) -> Vec<Operand<'_>> {
    let Some((command, arguments)) = command_and_arguments(words) else {
        return Vec::new();
    };
    written_operands(super::cmd_basename(&command.text), arguments)
}

/// Commands and keywords that change nothing inside a directory named to them.
const READERS: &[&str] = &[
    ".",
    "awk",
    "builtin",
    "column",
    "join",
    "jq",
    "paste",
    "source",
    "tr",
    "yq",
    "[",
    "[[",
    "basename",
    "case",
    "cat",
    "cd",
    "cmp",
    "cut",
    "declare",
    "df",
    "diff",
    "dirname",
    "du",
    "echo",
    "egrep",
    "export",
    "false",
    "fgrep",
    "file",
    "for",
    "grep",
    "head",
    "less",
    "local",
    "ls",
    "md5sum",
    "mkdir",
    "more",
    "popd",
    "printf",
    "pushd",
    "readlink",
    "readonly",
    "realpath",
    "rg",
    "sed",
    "select",
    "sha256sum",
    "shasum",
    "sort",
    "stat",
    "tail",
    "test",
    "tree",
    "true",
    "type",
    "uniq",
    "wc",
    "which",
];

/// [`accounts_for_directories`] for the arguments of `git`.
fn git_accounts_for_directories(arguments: &[Word]) -> bool {
    let mut rest = arguments.iter().map(|a| a.text.as_str());
    let subcommand = loop {
        match rest.next() {
            // These take a value, which is not the subcommand.
            Some("-c" | "-C") => {
                rest.next();
            }
            Some(option) if option.starts_with('-') => {}
            other => break other,
        }
    };
    match subcommand {
        Some(
            "add" | "blame" | "branch" | "commit" | "describe" | "diff" | "fetch" | "grep" | "log"
            | "ls-files" | "push" | "rev-list" | "rev-parse" | "show" | "status",
        ) => true,
        // What these write is read only when no option value stands before the subcommand.
        Some("checkout" | "restore" | "rm" | "mv") => {
            let seen = arguments.iter().find(|a| !a.text.starts_with('-'));
            seen.map(|a| a.text.as_str()) == subcommand
        }
        _ => false,
    }
}

/// Whether a directory named by `words` is left as it is, or is reported by what the command is
/// known to write. Any other command may change what the directory holds.
fn accounts_for_directories(words: &[Word]) -> bool {
    let Some((command, arguments)) = command_and_arguments(words) else {
        return true;
    };
    match super::cmd_basename(&command.text) {
        name if WRITES_DESTINATION.contains(&name) => !arguments.iter().any(names_target_directory),
        name if READERS.contains(&name) || WRITES_OPERANDS.contains(&name) => true,
        "dd" => true,
        "find" => !arguments.iter().any(|a| {
            ["-delete", "-exec", "-ok", "-fprint", "-fls"]
                .iter()
                .any(|action| a.text.starts_with(action))
        }),
        "git" => git_accounts_for_directories(arguments),
        _ => false,
    }
}

/// Collect the words that `command` gives to a command which writes them.
fn collect_written_words(command: &str, found: &mut Vec<String>) {
    for command in simple_commands(command, Path::new(""), None).commands {
        let written = written_words(&command.words);
        found.extend(written.iter().map(|operand| operand.name.to_owned()));
    }
}

/// Why a rollback cannot cover a path that the command writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Gap {
    UnknownDirectory,
    /// Resolving the names of the command would exceed [`MAX_RESOLVED_BYTES`].
    TooManyNames,
    OutsideAllowedPaths,
    /// What the command writes in a directory is not named by its text.
    Directory,
    /// A glob, a variable or a substitution, or a `~` of an unknown home.
    Expanded,
    /// A `..` that may lead elsewhere than the text reads; see [`resolve_parents`].
    UnresolvedParent,
    /// A link is captured neither as itself nor as the file it leads to.
    SymbolicLink,
}

impl std::fmt::Display for Gap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::UnknownDirectory => "its directory cannot be determined",
            Self::TooManyNames => "the command names too many files",
            Self::OutsideAllowedPaths => "it is outside the allowed paths",
            Self::Directory => "it is a directory",
            Self::Expanded => "the shell expands it",
            Self::UnresolvedParent => "`..` does not follow a plain directory",
            Self::SymbolicLink => "it is a symbolic link",
        })
    }
}

/// Files a command may write, as far as its text tells.
///
/// A path is written when a redirection or a command writes it, and only mentioned otherwise.
pub(crate) struct AffectedPaths {
    /// Path-like words and redirection targets other than directories; a snapshot without one of
    /// them has failed.
    pub named: Vec<PathBuf>,
    /// Bare file names that the command writes; each is captured if it can be.
    pub bare: Vec<PathBuf>,
    /// Every written path, as resolved and not normalized.
    pub written: Vec<PathBuf>,
    /// Written names, as they stand in the command, that stand for no known path.
    pub uncovered: Vec<(String, Gap)>,
    /// A part of the command was not read.
    pub skipped_script: bool,
}

/// Bytes of resolved paths that the relative names of one command may stand for, in all.
const MAX_RESOLVED_BYTES: usize = 4 << 20;

/// Resolves the names of a command against the directories it may run in.
struct Targets<'a> {
    cwd: &'a Path,
    home: Option<&'a Path>,
    scope: &'a [GlobMatcher],
    bytes_left: usize,
}

impl Targets<'_> {
    /// Every in-scope path that `name` may stand for.
    ///
    /// The scope matches a path below `cwd` by its path from there, and any other by its
    /// absolute path. A `..` is kept, as only the file system tells where it leads.
    fn resolve(&mut self, written: &Path, directory: &Directory) -> Result<Vec<PathBuf>, Gap> {
        if written.as_os_str().is_empty() {
            return Ok(Vec::new());
        }
        let scope = self.scope;
        let in_scope = |path: &Path| scope.is_empty() || scope.iter().any(|m| m.is_match(path));
        // A pattern such as `sub/**` is about what a directory holds, not about its own name.
        let covers = |name: &Path, path: &Path| {
            in_scope(name) || (path.is_dir() && in_scope(&name.join("_")))
        };
        let climbs = written.components().any(|c| c == Component::ParentDir);
        // Nor can it exclude a `..` that may lead elsewhere than the text reads.
        let unresolved = |path: &Path| climbs && resolve_parents(path).is_none();
        if written.is_absolute() {
            let matched = scope.is_empty()
                || unresolved(written)
                || (!climbs && covers(written, written))
                || covers(&normalize_path(written), written);
            return Ok(matched.then(|| written.to_path_buf()).into_iter().collect());
        }
        // The scope cannot exclude this name: a pattern such as `sub/**` depends on the directory.
        let Directory::Known(directories) = directory else {
            return Err(Gap::UnknownDirectory);
        };
        let mut found = Vec::new();
        for directory in directories.iter() {
            let path = directory.join(written);
            let matched = scope.is_empty()
                || unresolved(&path)
                || (!climbs && &**directory == self.cwd && covers(written, &path))
                || covers(
                    join_normalized(directory, written).trim_prefix(self.cwd),
                    &path,
                );
            if !matched {
                continue;
            }
            self.bytes_left = self
                .bytes_left
                .checked_sub(path.as_os_str().len())
                .ok_or(Gap::TooManyNames)?;
            found.push(path);
        }
        Ok(found)
    }

    /// Every in-scope path that a written operand may stand for, or why its text does not tell.
    fn written(
        &mut self,
        operand: Operand<'_>,
        directory: &Directory,
    ) -> Result<Vec<PathBuf>, Gap> {
        let name = operand.name;
        if operand.expands {
            // Nothing under `/dev` but shared memory is restored, whatever the rest of the name is.
            let device = name.starts_with("/dev/") && !name.starts_with("/dev/shm/");
            return if device {
                Ok(Vec::new())
            } else {
                Err(Gap::Expanded)
            };
        }
        if operand.tilde {
            let path = expand_tilde(name, self.home).ok_or(Gap::Expanded)?;
            return self.resolve(&path, directory);
        }
        self.resolve(Path::new(name), directory)
    }

    /// Paths of a name that is only mentioned: none when they cannot be had.
    fn mentioned(&mut self, name: &str, directory: &Directory) -> Vec<PathBuf> {
        self.resolve(Path::new(name), directory)
            .unwrap_or_else(|gap| {
                tracing::debug!(name, %gap, "transaction snapshot: not captured");
                Vec::new()
            })
    }
}

/// The paths of an [`AffectedPaths`] while they are collected.
#[derive(Default)]
struct Found {
    named: BTreeSet<PathBuf>,
    bare: BTreeSet<PathBuf>,
    written: BTreeSet<PathBuf>,
    uncovered: BTreeSet<(String, Gap)>,
}

impl Found {
    /// A redirection cannot write to a directory, so such a target is a false match.
    fn add_redirected(&mut self, paths: &[PathBuf]) {
        let files = paths.iter().filter(|path| !path.is_dir());
        self.named.extend(files.cloned());
    }

    fn add_bare(&mut self, paths: &[PathBuf]) {
        let is_file = |path: &&PathBuf| path.symlink_metadata().is_ok_and(|meta| meta.is_file());
        self.bare.extend(paths.iter().filter(is_file).cloned());
    }

    fn add_written(&mut self, command: &SimpleCommand, targets: &mut Targets<'_>) {
        if command.origin == Origin::Data {
            return;
        }
        for redirection in command.redirections.iter().filter(|r| r.writes) {
            let operand = Operand::from(&redirection.target);
            match targets.written(operand, &command.directory) {
                Ok(paths) => {
                    self.add_redirected(&paths);
                    self.written.extend(paths);
                }
                Err(gap) => {
                    self.uncovered.insert((operand.name.to_owned(), gap));
                }
            }
        }
        for operand in written_words(&command.words) {
            match targets.written(operand, &command.directory) {
                Ok(paths) => {
                    // A link to a directory is left to the link check.
                    let is_directory =
                        |path: &PathBuf| path.symlink_metadata().is_ok_and(|meta| meta.is_dir());
                    let (directories, files): (Vec<_>, Vec<_>) =
                        paths.into_iter().partition(is_directory);
                    if !directories.is_empty() {
                        self.uncovered
                            .insert((operand.name.to_owned(), Gap::Directory));
                    }
                    self.add_bare(&files);
                    self.written.extend(files);
                }
                Err(gap) => {
                    self.uncovered.insert((operand.name.to_owned(), gap));
                }
            }
        }
    }

    /// Path-like words, the redirections inside quoted text, and what a here-document that is
    /// only data or a command in a guessed directory seems to write: captured when they can be.
    ///
    /// A directory named to a command that may change it is uncovered.
    fn add_mentioned(&mut self, command: &SimpleCommand, targets: &mut Targets<'_>) {
        let directory = command.guess.as_ref().unwrap_or(&command.directory);
        if command.origin == Origin::Data || command.guess.is_some() {
            for redirection in command.redirections.iter().filter(|r| r.writes) {
                let paths = targets.mentioned(&redirection.target.text, directory);
                self.add_redirected(&paths);
            }
            for operand in written_words(&command.words) {
                let paths = targets.mentioned(operand.name, directory);
                self.add_bare(&paths);
            }
        }
        let accounted = command.origin == Origin::Data || accounts_for_directories(&command.words);
        let redirected = command.redirections.iter().map(|r| &r.target);
        let mut previous = "";
        let words = command.words.iter().map(|word| {
            // `tar -C dir` and `find .` name a directory without making it look like a path.
            let bare_directory =
                !accounted && (matches!(previous, "-C" | "--directory") || word.text == ".");
            previous = &word.text;
            (word, accounted, bare_directory)
        });
        // A redirection cannot write to a directory.
        for (word, accounted, bare_directory) in
            words.chain(redirected.clone().map(|word| (word, true, false)))
        {
            let token = word.text.trim_end_matches([';', '&', '|']);
            let home = targets.home.filter(|_| word.tilde);
            let under_home = expand_tilde(token, home);
            if under_home.is_some() || bare_directory || super::is_path_like(token) {
                let paths = match under_home {
                    Some(path) => targets.mentioned(&path.to_string_lossy(), directory),
                    None => targets.mentioned(token, directory),
                };
                let (directories, files): (Vec<_>, Vec<_>) =
                    paths.into_iter().partition(|path| path.is_dir());
                if !accounted && !directories.is_empty() {
                    self.uncovered.insert((token.to_owned(), Gap::Directory));
                }
                self.named.extend(files);
            }
        }
        let quoted = command
            .words
            .iter()
            .chain(redirected)
            .flat_map(|word| &word.quoted)
            .flat_map(|text| extract_redirection_targets(text));
        for target in quoted {
            let paths = targets.mentioned(&target, directory);
            self.add_redirected(&paths);
        }
    }
}

/// Collect the paths that `command` may write when run in `cwd`, filtered through `scope`.
///
/// A `cd` in the command is followed; `home` is where a bare `cd` leads. If `scope` is empty,
/// all extracted paths are eligible. Commands name files bare (`rm f.txt`, `tee f.txt`), which
/// does not make them path-like; such a name is taken only when the command writes it and it is
/// a regular file, because a rollback would undo what someone else wrote to a file that is only
/// read. A directory is never captured: one that a command writes is uncovered, and one that is
/// only named, or that a redirection seems to target, is left out, as capturing it would fail the
/// whole snapshot.
pub(crate) fn affected_paths(
    command: &str,
    cwd: &Path,
    home: Option<&Path>,
    scope: &[GlobMatcher],
) -> AffectedPaths {
    let mut targets = Targets {
        cwd,
        home,
        scope,
        bytes_left: MAX_RESOLVED_BYTES,
    };
    let walked = simple_commands(command, cwd, home);
    let mut found = Found::default();
    // Written names first, so that mentioned ones cannot use up what they need.
    for command in &walked.commands {
        found.add_written(command, &mut targets);
    }
    for command in &walked.commands {
        found.add_mentioned(command, &mut targets);
    }
    AffectedPaths {
        named: found.named.into_iter().collect(),
        bare: found.bare.into_iter().collect(),
        written: found.written.into_iter().collect(),
        uncovered: found.uncovered.into_iter().collect(),
        skipped_script: walked.skipped_script,
    }
}

/// `path` without its `..`, if the kernel is bound to resolve it to the same file.
///
/// That holds when a directory, not a link to one, stands before each `..`.
pub(crate) fn resolve_parents(path: &Path) -> Option<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            if !resolved.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                return None;
            }
            resolved.pop();
        } else {
            resolved.push(component);
        }
    }
    Some(resolved)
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
        match snapshot.entries.first().map(|entry| &entry.kind) {
            Some(EntryKind::Existing { backup_path, .. }) => backup_path,
            _ => unreachable!("the captured file exists"),
        }
    }

    /// Command, scope, expected `named` and expected `bare`.
    type Case<'a> = (&'a str, &'a [GlobMatcher], &'a [PathBuf], &'a [PathBuf]);

    #[test]
    fn names_are_resolved_against_the_directory_after_cd() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("f"), b"").unwrap();
        let scope = |pattern: &str| build_scope_matchers(&[pattern.to_owned()]);
        let cases: &[Case<'_>] = &[
            ("cd ./sub && rm f", &[], &[], &[sub.join("f")]),
            ("cd sub && echo > g", &[], &[sub.join("g")], &[]),
            ("cd sub && rm f", &scope("sub/**"), &[], &[sub.join("f")]),
            ("cd sub && rm f", &scope("f"), &[], &[]),
            (
                "cd /other && echo > g",
                &scope("/other/*"),
                &["/other/g".into()],
                &[],
            ),
        ];
        for (command, scope, named, bare) in cases {
            let affected = affected_paths(command, &root, None, scope);
            assert_eq!(affected.named, *named, "{command}");
            assert_eq!(affected.bare, *bare, "{command}");
            assert_eq!(affected.uncovered, [], "{command}");
        }
    }

    #[test]
    fn relative_names_in_an_unknown_directory_are_uncovered() {
        let scope = build_scope_matchers(&["sub/**".to_owned()]);
        let affected = affected_paths(
            "cd \"$X\" && rm f && echo > ./g 2>/dev/null",
            Path::new("/w"),
            None,
            &scope,
        );
        assert_eq!(
            affected.uncovered,
            [
                ("./g".to_owned(), Gap::UnknownDirectory),
                ("f".to_owned(), Gap::UnknownDirectory)
            ]
        );
        assert!(affected.named.is_empty() && affected.bare.is_empty());
    }

    #[test]
    fn only_what_is_written_counts_as_written() {
        let command = "cat /etc/hosts ./a >f 2>/dev/null && rm ../g";

        let affected = affected_paths(command, Path::new("/w"), None, &[]);

        assert_eq!(
            affected.written,
            [
                PathBuf::from("/dev/null"),
                PathBuf::from("/w/../g"),
                PathBuf::from("/w/f")
            ]
        );
    }

    #[test]
    fn a_parent_component_is_resolved_only_after_a_plain_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::os::unix::fs::symlink(root.join("sub"), root.join("link")).unwrap();

        assert_eq!(
            resolve_parents(&root.join("sub/../f")),
            Some(root.join("f"))
        );
        assert_eq!(resolve_parents(&root.join("link/../f")), None);
        assert_eq!(resolve_parents(&root.join("missing/../f")), None);
    }

    #[test]
    fn a_parent_component_above_a_linked_run_directory_is_not_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("sub/x")).unwrap();
        std::os::unix::fs::symlink(root.join("sub"), root.join("run")).unwrap();

        assert_eq!(resolve_parents(&root.join("run/x/../../f")), None);
    }

    /// A 4 KB directory name followed by many commands.
    fn long_directory_commands(commands: &str) -> String {
        format!("cd /{}; {commands}", "a".repeat(4000))
    }

    #[test]
    fn written_names_past_the_resolved_limit_are_uncovered() {
        let commands: String = (0..2000).map(|i| i.to_string() + "; rm ./f").collect();
        let command = long_directory_commands(&commands);

        let affected = affected_paths(&command, Path::new("/w"), None, &[]);

        let bytes: usize = affected.written.iter().map(|p| p.as_os_str().len()).sum();
        assert!(bytes <= MAX_RESOLVED_BYTES, "{bytes}");
        assert!(
            affected
                .uncovered
                .iter()
                .any(|(_, gap)| *gap == Gap::TooManyNames),
            "{:?}",
            affected.uncovered
        );
    }

    #[test]
    fn mentioned_names_do_not_use_up_what_written_ones_need() {
        let mentioned = "cat ./a; ".repeat(2000);
        let command = long_directory_commands(&format!("{mentioned}rm ./f"));

        let affected = affected_paths(&command, Path::new("/w"), None, &[]);

        assert!(affected.written.iter().any(|path| path.ends_with("f")));
        assert_eq!(affected.uncovered, []);
    }

    #[test]
    fn here_document_data_is_captured_but_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("f"), b"x").unwrap();
        let command = "cat >n <<'EOF'\nrm f\necho > /elsewhere\nEOF";

        let affected = affected_paths(command, &root, None, &[]);

        assert_eq!(affected.written, [root.join("n")]);
        assert_eq!(affected.bare, [root.join("f")]);
        assert!(affected.named.contains(&PathBuf::from("/elsewhere")));
    }

    #[test]
    fn a_script_nested_too_deeply_is_reported_as_skipped() {
        let command = format!("{}rm f{}", "$(".repeat(40), ")".repeat(40));
        assert!(affected_paths(&command, Path::new("/w"), None, &[]).skipped_script);
        assert!(!affected_paths("$(rm f)", Path::new("/w"), None, &[]).skipped_script);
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
            ("sed -i s/x/y/ a", &["a"]),
            ("sed -i '' s/x/y/ a", &["a"]),
            ("sed -i -e s/x/y/ -e s/y/z/ a b", &["a", "b"]),
            ("sed -i.bak -f prog.sed a", &["a"]),
            ("sed --in-place --expression=s/x/y/ a", &["a"]),
            ("perl -pi -e s/x/y/ a", &["a"]),
            ("perl -i -pe s/x/y/ a", &["a"]),
            ("chmod 600 a", &["a"]),
            ("chmod -R u+x a", &["a"]),
            ("chmod -x a", &["a"]),
            ("chown -R me:us a", &["a"]),
            ("chmod --reference=r a", &["a"]),
            ("git checkout main -- a", &["a"]),
            ("git checkout \"$REF\"", &[]),
            ("git checkout -b \"feature/$ISSUE\"", &[]),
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

    /// #7529: a `$'...'` string is read with its escapes, in quoted text and in a target.
    #[test]
    fn ansi_c_quotes_in_redirections_are_read_as_bash_does() {
        for (command, expected) in [(r"$'\'' >f'x'", "fx"), ("echo x >$'g'", "g")] {
            assert_eq!(
                extract_redirection_targets(command),
                [expected],
                "{command:?}"
            );
        }
    }

    /// #7534: an unquoted `~` leads home in a mentioned path too, a quoted one is literal.
    #[test]
    fn a_mentioned_tilde_path_leads_home_unless_quoted() {
        let command = "mytool ~/f '~/g' \"~/h\" ~nobody/i";

        let affected = affected_paths(command, Path::new("/w"), Some(Path::new("/h")), &[]);

        assert_eq!(affected.named, [PathBuf::from("/h/f")]);
        assert_eq!(affected.uncovered, []);
    }
}
