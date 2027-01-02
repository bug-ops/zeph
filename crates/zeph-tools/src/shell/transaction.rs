// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Seek};
use std::iter::Peekable;
use std::path::{Component, Path, PathBuf};
use std::str::Chars;

use globset::GlobMatcher;

use super::walk::{
    Directory, Origin, SimpleCommand, Word, expand_tilde, is_command_prefix, is_redirection_file,
    is_word_break, literal_path, read_ansi_c, read_quoted, simple_commands,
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
        let Ok(found) = self.original.symlink_metadata() else {
            return Ok(());
        };
        self.ensure_same_parent()?;
        if found.is_dir() {
            // Never recursive: what the snapshot did not capture is not its to delete.
            std::fs::remove_dir(&self.original)
        } else {
            std::fs::remove_file(&self.original)
        }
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

        // Deepest first, so that a directory the command made is empty when its turn comes.
        let mut entries: Vec<&SnapshotEntry> = self.entries.iter().collect();
        entries.sort_by_key(|entry| Reverse(entry.original.components().count()));
        for entry in entries {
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
/// A redirection counts when its target may be a file: a descriptor copy and a target under
/// `/dev` write none. A command named by [`collect_written_words`] counts whether or not a
/// keyword matches it, so that the snapshot is never skipped for a file the parser would have
/// captured.
pub(crate) fn is_write_command(command: &str) -> bool {
    let lower = command.to_lowercase();
    if WRITE_INDICATORS.iter().any(|ind| lower.contains(ind)) {
        return true;
    }
    let reaches_a_file =
        |target: &String| !super::is_device_path(&normalize_path(Path::new(target)));
    if extract_redirection_targets(command)
        .iter()
        .any(reaches_a_file)
    {
        return true;
    }
    let mut written = Vec::new();
    collect_written_words(command, &mut written);
    // `eval` joins its arguments into a redirection that the text does not show.
    !written.is_empty()
        || simple_commands(command, Path::new(""), None)
            .commands
            .iter()
            .filter(|command| command.origin == Origin::Run)
            .flat_map(|command| &command.redirections)
            .any(|r| r.writes && reaches_a_file(&r.target.text))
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
    // A side of a conflict is checked out of paths only, so no operand is a ref then.
    let sides = ["--ours", "--theirs", "-2", "-3"];
    let paths_only = args.iter().any(|a| sides.contains(&a.text.as_str()));
    // Without `--` only the first operand, or what `-b` creates from, names a branch as likely
    // as a file.
    let creates = args
        .iter()
        .any(|a| matches!(a.text.as_str(), "-b" | "-B" | "--orphan"));
    args.iter()
        .filter(|a| !a.text.starts_with('-'))
        .skip(1)
        .enumerate()
        .filter(|(at, w)| {
            paths_only || !((creates || *at == 0) && w.expands && w.text.contains('$'))
        })
        .map(|(_, w)| w)
        .collect()
}

/// What `git` with `arguments` writes, as the operands after its subcommand name it.
fn git_written_words(arguments: &[Word]) -> Vec<&Word> {
    let Some((subcommand, rest)) = git_subcommand(arguments) else {
        return Vec::new();
    };
    // From the subcommand on.
    let from = arguments.get(arguments.len().saturating_sub(rest.len() + 1)..);
    let from = from.unwrap_or_default();
    match subcommand {
        "checkout" => checkout_files(from),
        "restore" => operands_without_values(from, &["-s", "--source"])
            .skip(1)
            .collect(),
        "rm" | "mv" => rest.iter().filter(|a| !a.text.starts_with('-')).collect(),
        _ => Vec::new(),
    }
}

/// Where the operands that `words` write are resolved when they run in `directory`.
///
/// `git` reads them from where `-C` leads and, with `--work-tree`, from there or from the work
/// tree, depending on whether the former lies in the latter.
fn operand_directory(words: &[Word], directory: &Directory, home: Option<&Path>) -> Directory {
    let mut found = directory.clone();
    let Some((command, arguments)) = command_and_arguments(words) else {
        return found;
    };
    if super::cmd_basename(&command.text) != "git" {
        return found;
    }
    let Some((_, rest)) = git_subcommand(arguments) else {
        return found;
    };
    let after = |from: &Directory, to: Operand<'_>| {
        from.after_cd(literal_path(to.name, to.expands, to.tilde, home).as_deref())
    };
    let mut work_tree = None;
    let mut global = arguments
        .iter()
        .take(arguments.len().saturating_sub(rest.len() + 1));
    while let Some(option) = global.next() {
        match option.text.as_str() {
            "-C" => {
                let value = global.next().filter(|value| !value.text.is_empty());
                if let Some(value) = value {
                    found = after(&found, Operand::from(value));
                }
            }
            "--work-tree" => work_tree = global.next().map(Operand::from),
            text if GIT_VALUE_OPTIONS.contains(&text) => {
                global.next();
            }
            text => {
                if let Some(name) = text.strip_prefix("--work-tree=") {
                    work_tree = Some(Operand {
                        name,
                        expands: option.expands,
                        tilde: false,
                    });
                }
            }
        }
    }
    match work_tree {
        Some(tree) => found.union(&after(&found, tree)),
        None => found,
    }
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
        "git" => git_written_words(args),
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
    "ack",
    "ag",
    "alias",
    "basename",
    "break",
    "case",
    "cat",
    "cd",
    "cksum",
    "cloc",
    "cmp",
    "continue",
    "cut",
    "declare",
    "df",
    "diff",
    "dirname",
    "du",
    "echo",
    "egrep",
    "exa",
    "exit",
    "export",
    "eza",
    "false",
    "fgrep",
    "file",
    "for",
    "getopts",
    "grep",
    "head",
    "kill",
    "less",
    "let",
    "local",
    "ls",
    "lsd",
    "lsof",
    "mapfile",
    "md5",
    "md5sum",
    "mkdir",
    "more",
    "nl",
    "od",
    "popd",
    "printf",
    "pushd",
    "read",
    "readarray",
    "readlink",
    "readonly",
    "realpath",
    "return",
    "rg",
    "sed",
    "select",
    "set",
    "sha1sum",
    "sha256sum",
    "sha512sum",
    "shasum",
    "shift",
    "sleep",
    "sort",
    "stat",
    "tac",
    "tail",
    "test",
    "tokei",
    "tree",
    "true",
    "type",
    "uname",
    "uniq",
    "unset",
    "wait",
    "wc",
    "which",
];

/// The global options of `git` that take the next argument as their value.
const GIT_VALUE_OPTIONS: &[&str] = &[
    "-C",
    "-c",
    "--attr-source",
    "--config-env",
    "--git-dir",
    "--namespace",
    "--work-tree",
];

/// The subcommand of `git` with `arguments`, and the arguments that follow it.
fn git_subcommand(arguments: &[Word]) -> Option<(&str, &[Word])> {
    let mut rest = arguments.iter().enumerate();
    while let Some((at, argument)) = rest.next() {
        match argument.text.as_str() {
            option if GIT_VALUE_OPTIONS.contains(&option) => {
                rest.next();
            }
            option if option.starts_with('-') => {}
            subcommand => return Some((subcommand, arguments.get(at + 1..)?)),
        }
    }
    None
}

/// What follows `git clean`.
struct CleanArguments<'a> {
    /// It only lists what it would delete.
    dry_run: bool,
    pathspecs: Vec<&'a Word>,
}

/// Read `arguments` as the option parser of git does: the value of `-e` is no option, `--`
/// ends them, and the last of two opposite ones wins.
fn clean_arguments(arguments: &[Word]) -> CleanArguments<'_> {
    let mut found = CleanArguments {
        dry_run: false,
        pathspecs: Vec::new(),
    };
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        match argument.text.as_str() {
            "--" => found.pathspecs.extend(rest.by_ref()),
            "--dry-run" => found.dry_run = true,
            long if long.starts_with("--no-d") => found.dry_run = false,
            long if long.len() > 2 && "--exclude".starts_with(long) => {
                rest.next();
            }
            long if long.starts_with("--") => {}
            option if option.len() > 1 && option.starts_with('-') => {
                let mut flags = option.chars().skip(1);
                while let Some(flag) = flags.next() {
                    match flag {
                        'n' => found.dry_run = true,
                        // The rest of the cluster is the pattern, or else the next argument is.
                        'e' => {
                            if flags.next().is_none() {
                                rest.next();
                            }
                            break;
                        }
                        _ => {}
                    }
                }
            }
            _ => found.pathspecs.push(argument),
        }
    }
    found
}

/// [`accounts_for_directories`] for the arguments of `git`.
fn git_accounts_for_directories(arguments: &[Word]) -> bool {
    let found = git_subcommand(arguments);
    let subcommand = found.map(|(subcommand, _)| subcommand);
    if let Some(("clean", rest)) = found {
        return clean_arguments(rest).dry_run;
    }
    match subcommand {
        Some(
            "add" | "blame" | "branch" | "check-ignore" | "commit" | "describe" | "diff" | "fetch"
            | "grep" | "log" | "ls-files" | "ls-tree" | "push" | "rev-list" | "rev-parse"
            | "shortlog" | "show" | "status",
        ) => true,
        // A directory that a global option names stays reported, as not all that these do in
        // it is named by their operands.
        Some("checkout" | "restore" | "rm" | "mv") => {
            let seen = arguments.iter().find(|a| !a.text.starts_with('-'));
            seen.map(|a| a.text.as_str()) == subcommand
        }
        _ => false,
    }
}

/// Commands that `find` may run on what it finds without changing it.
const INERT_ACTIONS: &[&str] = &[
    "cat",
    "cksum",
    "egrep",
    "fgrep",
    "grep",
    "head",
    "ls",
    "md5",
    "md5sum",
    "od",
    "sha1sum",
    "sha256sum",
    "sha512sum",
    "shasum",
    "stat",
    "tail",
    "wc",
];

/// Whether an action of `find` with `arguments` may change a file.
fn find_may_change(arguments: &[Word]) -> bool {
    arguments.iter().enumerate().any(|(at, argument)| {
        let action = argument.text.as_str();
        if action.starts_with("-exec") || action.starts_with("-ok") {
            !arguments
                .get(at + 1)
                .is_some_and(|command| INERT_ACTIONS.contains(&super::cmd_basename(&command.text)))
        } else {
            ["-delete", "-fprint", "-fls"]
                .iter()
                .any(|writes| action.starts_with(writes))
        }
    })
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
        "find" => !find_may_change(arguments),
        "git" => git_accounts_for_directories(arguments),
        _ => false,
    }
}

/// Tools whose operands are targets and goals rather than paths.
const TARGET_RUNNERS: &[&str] = &["gmake", "gradle", "gradlew", "just", "make", "mvn", "ninja"];

/// Tools whose first operand names a subcommand, not a file.
const SUBCOMMAND_TOOLS: &[&str] = &[
    "bazel",
    "brew",
    "bun",
    "cargo",
    "deno",
    "docker",
    "dotnet",
    "flutter",
    "gh",
    "go",
    "hatch",
    "helm",
    "kubectl",
    "mix",
    "npm",
    "pip",
    "pip3",
    "pnpm",
    "podman",
    "poetry",
    "rustup",
    "swift",
    "terraform",
    "uv",
    "yarn",
    "zig",
];

fn is_operand(word: &Word) -> bool {
    !word.text.starts_with(['-', '+'])
}

/// The directories that `find` with `arguments` starts at, as it names them.
fn find_start_points(arguments: &[Word]) -> impl Iterator<Item = &Word> {
    arguments
        .iter()
        .skip_while(|a| matches!(a.text.as_str(), "-H" | "-L" | "-P") || a.text.starts_with("-O"))
        .take_while(|a| !a.text.starts_with(['-', '!', '(']))
}

/// The arguments of `words` that name a directory by a bare word, if one of that name exists.
fn bare_directory_operands(words: &[Word]) -> Vec<&Word> {
    let Some((command, arguments)) = command_and_arguments(words) else {
        return Vec::new();
    };
    match super::cmd_basename(&command.text) {
        name if TARGET_RUNNERS.contains(&name) => Vec::new(),
        "git" => git_subcommand(arguments).map_or_else(Vec::new, |(_, rest)| {
            rest.iter().filter(|a| is_operand(a)).collect()
        }),
        name if SUBCOMMAND_TOOLS.contains(&name) => {
            let mut operands = arguments.iter().filter(|a| is_operand(a));
            // What `run` is followed by names a script or an image.
            if operands.next().is_some_and(|sub| sub.text == "run") {
                operands.next();
            }
            operands.collect()
        }
        _ => arguments.iter().filter(|a| is_operand(a)).collect(),
    }
}

/// The directory that `word` of `command` names joined to its option, such as `-Csub` of `tar`
/// and `make`, `-dsub` of `unzip`, and `--directory=sub` of any command.
fn joined_directory<'a>(command: &str, word: &'a str) -> Option<&'a str> {
    if let Some((option, value)) = word.split_once('=') {
        // Long options may be abbreviated.
        let named = option.starts_with("--dir") && "--directory".starts_with(option);
        return named.then_some(value);
    }
    let flag = match command {
        "bsdtar" | "gmake" | "gtar" | "make" | "tar" => 'C',
        "unzip" => 'd',
        _ => return None,
    };
    let cluster = word
        .strip_prefix('-')
        .filter(|rest| !rest.starts_with('-'))?;
    let (_, value) = cluster.split_once(flag)?;
    (!value.is_empty()).then_some(value)
}

/// How a command known to delete reads one of its targets.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Path,
    /// Git matches it as a pattern, so it may name more than the path it looks like.
    Pathspec,
}

/// What a command that is known to delete is given to delete.
struct Destruction<'a> {
    targets: Vec<(Operand<'a>, Target)>,
    /// It deletes in the run directory without naming it.
    unnamed: bool,
    /// A file that a target names may be deleted or rewritten, not only read.
    changes_files: bool,
}

/// What `find` with an action, `git clean` and `rsync --delete` may delete; `None` for any other
/// command.
fn destruction(words: &[Word]) -> Option<Destruction<'_>> {
    let (command, arguments) = command_and_arguments(words)?;
    let path = |operand| (operand, Target::Path);
    match super::cmd_basename(&command.text) {
        "find" if !accounts_for_directories(words) => {
            let targets: Vec<_> = find_start_points(arguments)
                .map(Operand::from)
                .map(path)
                .collect();
            Some(Destruction {
                unnamed: targets.is_empty(),
                changes_files: true,
                targets,
            })
        }
        "git" => {
            let ("clean", rest) = git_subcommand(arguments)? else {
                return None;
            };
            let clean = clean_arguments(rest);
            if clean.dry_run {
                return None;
            }
            // `-C` and `--work-tree` name a directory that is cleaned.
            let mut targets: Vec<_> = git_directories(arguments, rest).map(path).collect();
            let unnamed = targets.is_empty() && clean.pathspecs.is_empty();
            let pathspecs = clean.pathspecs.iter().copied().map(Operand::from);
            targets.extend(pathspecs.map(|operand| (operand, Target::Pathspec)));
            Some(Destruction {
                targets,
                unnamed,
                changes_files: true,
            })
        }
        "rsync" if arguments.iter().any(|a| a.text.starts_with("--del")) => Some(Destruction {
            targets: arguments
                .iter()
                .filter(|a| is_operand(a))
                .map(Operand::from)
                .map(path)
                .collect(),
            unnamed: false,
            changes_files: false,
        }),
        _ => None,
    }
}

/// The directories that `-C` and `--work-tree` name before the subcommand, which `rest`
/// follows.
fn git_directories<'a>(arguments: &'a [Word], rest: &[Word]) -> impl Iterator<Item = Operand<'a>> {
    let global = arguments.len().saturating_sub(rest.len() + 1);
    let separate = arguments
        .iter()
        .take(global)
        .zip(arguments.iter().skip(1))
        .filter(|(option, _)| matches!(option.text.as_str(), "-C" | "--work-tree"))
        .map(|(_, value)| Operand::from(value));
    let joined = arguments.iter().take(global).filter_map(|option| {
        let name = option.text.strip_prefix("--work-tree=")?;
        Some(Operand {
            name,
            expands: option.expands,
            tilde: false,
        })
    });
    separate.chain(joined)
}

/// The directory, as the text names it, that a command rewrites without naming a file of it.
///
/// The whole work tree counts for `git`, wherever in it `-C` leads, so no `transaction_scope`
/// can leave such a rewrite out.
fn unnamed_rewrite(words: &[Word]) -> Option<&str> {
    let (command, arguments) = command_and_arguments(words)?;
    let rewrites = match super::cmd_basename(&command.text) {
        "git" => {
            let (subcommand, rest) = git_subcommand(arguments)?;
            let named = git_directories(arguments, rest)
                .map(|operand| operand.name)
                .filter(|name| !name.is_empty())
                .last();
            return git_discards_changes(subcommand, rest).then(|| named.unwrap_or("."));
        }
        "bsdtar" | "gtar" | "tar" => tar_extracts_here(arguments),
        "unzip" => unzip_extracts_here(arguments),
        "cargo" => cargo_cleans(arguments),
        "gmake" | "make" => make_cleans_here(arguments),
        _ => false,
    };
    rewrites.then_some(".")
}

/// Whether `git` with `subcommand` and `arguments` may discard or replace uncommitted work in
/// files that it does not name.
fn git_discards_changes(subcommand: &str, arguments: &[Word]) -> bool {
    let separator = arguments.iter().position(|a| a.text == "--");
    let mut options = arguments
        .iter()
        .take(separator.unwrap_or(arguments.len()))
        .map(|a| a.text.as_str());
    match subcommand {
        "reset" => options.any(|a| matches!(a, "--hard" | "--merge" | "--keep")),
        "stash" => !arguments.first().is_some_and(|a| {
            matches!(
                a.text.as_str(),
                "list" | "show" | "drop" | "clear" | "create" | "store"
            )
        }),
        "checkout" => {
            // Only the paths after `--` are written then, and they are named.
            let names_paths = separator.is_some_and(|at| at + 1 < arguments.len());
            !names_paths
                && options.any(|a| {
                    a == "--force"
                        || (a.starts_with('-') && !a.starts_with("--") && a.contains('f'))
                })
        }
        _ => false,
    }
}

/// Whether `tar` with `arguments` extracts into the directory it runs in.
fn tar_extracts_here(arguments: &[Word]) -> bool {
    let (mut extracts, mut elsewhere) = (false, false);
    for (at, argument) in arguments.iter().enumerate() {
        let text = argument.text.as_str();
        if let Some(long) = text.strip_prefix("--") {
            let name = long.split_once('=').map_or(long, |(name, _)| name);
            // Long options may be abbreviated.
            let is = |option: &str, least| name.len() >= least && option.starts_with(name);
            extracts |= name == "get" || is("extract", 4);
            elsewhere |= is("directory", 3) || is("to-stdout", 4);
            continue;
        }
        // The first argument may bundle options without a dash; their values follow it.
        let (cluster, dashed) = match text.strip_prefix('-') {
            Some(cluster) => (cluster, true),
            None if at == 0 => (text, false),
            None => continue,
        };
        for flag in cluster.chars() {
            extracts |= flag == 'x';
            elsewhere |= matches!(flag, 'C' | 'O');
            // The rest of a dashed cluster is the value of such an option.
            if dashed && "bCfFgHIKLNTVX".contains(flag) {
                break;
            }
        }
    }
    extracts && !elsewhere
}

/// Whether `unzip` with `arguments` extracts into the directory it runs in.
fn unzip_extracts_here(arguments: &[Word]) -> bool {
    let mut archive = false;
    for argument in arguments {
        let Some(cluster) = argument.text.strip_prefix('-') else {
            archive = true;
            continue;
        };
        for flag in cluster.chars() {
            // `-d` names another directory; the others only list, test or print.
            if matches!(flag, 'd' | 'l' | 't' | 'v' | 'p' | 'c' | 'z' | 'Z') {
                return false;
            }
            // The rest is a password.
            if flag == 'P' {
                break;
            }
        }
    }
    archive
}

/// Whether `cargo` with `arguments` removes what it built.
fn cargo_cleans(arguments: &[Word]) -> bool {
    let mut words = arguments.iter().map(|a| a.text.as_str());
    let subcommand = loop {
        match words.next() {
            Some("--color" | "--config" | "--manifest-path" | "-C" | "-Z") => {
                words.next();
            }
            Some(word) if word.starts_with(['-', '+']) => {}
            other => break other,
        }
    };
    subcommand == Some("clean") && !words.any(|a| matches!(a, "--dry-run" | "-n" | "--help" | "-h"))
}

/// Whether `make` with `arguments` runs its `clean` target in the directory it runs in.
fn make_cleans_here(arguments: &[Word]) -> bool {
    for argument in arguments {
        let text = argument.text.as_str();
        if let Some(long) = text.strip_prefix("--") {
            if matches!(long, "dry-run" | "just-print" | "recon") || long.starts_with("directory") {
                return false;
            }
        } else if let Some(cluster) = text.strip_prefix('-') {
            for flag in cluster.chars() {
                if matches!(flag, 'C' | 'n') {
                    return false;
                }
                // The rest is the value of such an option.
                if "fIjloWE".contains(flag) {
                    break;
                }
            }
        }
    }
    arguments.iter().any(|a| a.text == "clean")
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
    /// A `git clean` pathspec that names no file or directory as written.
    Pathspec,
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
            Self::Pathspec => "it is a pathspec that may match other files",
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
    /// The command may change a directory, or delete something its text does not tell, which
    /// makes it a write command even when no keyword and no written operand says so.
    pub directory_at_risk: bool,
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
    directory_at_risk: bool,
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
        let directory = operand_directory(&command.words, &command.directory, targets.home);
        for operand in written_words(&command.words) {
            match targets.written(operand, &directory) {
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

    /// Something a rollback cannot put back, which alone makes the command a write command.
    fn report_at_risk(&mut self, name: &str, gap: Gap) {
        self.uncovered.insert((name.to_owned(), gap));
        self.directory_at_risk = true;
    }

    /// The directories that a command which may change them names by a bare word.
    ///
    /// Only directories: a bare word that names a file is never captured here.
    fn add_directories_at_risk(
        &mut self,
        words: &[Word],
        directory: &Directory,
        targets: &mut Targets<'_>,
    ) {
        for word in bare_directory_operands(words) {
            let paths = targets.mentioned(&word.text, directory);
            if paths.iter().any(|path| path.is_dir()) {
                self.report_at_risk(&word.text, Gap::Directory);
            }
        }
    }

    /// What a command known to delete is given: its files are captured, and all else that it
    /// may delete is reported, also when the text does not tell what that is.
    fn add_destroyed(
        &mut self,
        destruction: &Destruction<'_>,
        directory: &Directory,
        targets: &mut Targets<'_>,
    ) {
        let here = Operand {
            name: ".",
            expands: false,
            tilde: false,
        };
        let unnamed = destruction.unnamed.then_some((here, Target::Path));
        for (operand, target) in destruction.targets.iter().copied().chain(unnamed) {
            let pathspec = target == Target::Pathspec;
            // Git reads these itself, however the shell quoted them.
            let pattern = pathspec
                && !operand.expands
                && (operand.name.starts_with(':') || operand.name.contains(['*', '?', '[']));
            let found = if pattern {
                Err(Gap::Pathspec)
            } else {
                targets.written(operand, directory)
            };
            let paths = match found {
                Ok(paths) => paths,
                Err(gap) => {
                    self.report_at_risk(operand.name, gap);
                    continue;
                }
            };
            if paths.iter().any(|path| path.is_dir()) {
                self.report_at_risk(operand.name, Gap::Directory);
                continue;
            }
            let is_file = |path: &PathBuf| path.symlink_metadata().is_ok_and(|meta| meta.is_file());
            let files: Vec<_> = paths.iter().filter(|path| is_file(path)).cloned().collect();
            if destruction.changes_files && !files.is_empty() {
                self.add_bare(&files);
                self.written.extend(files);
                self.directory_at_risk = true;
            } else if pathspec && !paths.is_empty() {
                self.report_at_risk(operand.name, Gap::Pathspec);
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
            let written = operand_directory(&command.words, directory, targets.home);
            for operand in written_words(&command.words) {
                let paths = targets.mentioned(operand.name, &written);
                self.add_bare(&paths);
            }
        }
        let data = command.origin == Origin::Data;
        let destruction = (!data).then(|| destruction(&command.words)).flatten();
        if let Some(destruction) = &destruction {
            // Not the guessed directory: what cannot be told is reported.
            self.add_destroyed(destruction, &command.directory, targets);
        }
        let rewrite = (!data).then(|| unnamed_rewrite(&command.words)).flatten();
        if let Some(directory) = rewrite {
            self.report_at_risk(directory, Gap::Directory);
        }
        let destructive = destruction.is_some() || rewrite.is_some();
        // The words of an array are data, unless they are a command known to delete.
        let accounted = data
            || (command.array_literal && !destructive)
            || accounts_for_directories(&command.words);
        if !accounted && !destructive {
            self.add_directories_at_risk(&command.words, directory, targets);
        }
        let redirected = command.redirections.iter().map(|r| &r.target);
        let mut previous = "";
        let name = command_and_arguments(&command.words)
            .map_or("", |(name, _)| super::cmd_basename(&name.text));
        let words = command.words.iter().map(|word| {
            // `tar -C dir`, `tar -Cdir` and `find .` name a directory without making it look
            // like a path.
            let joined = (!accounted)
                .then(|| joined_directory(name, &word.text))
                .flatten();
            let bare_directory = !accounted
                && (joined.is_some()
                    || matches!(previous, "-C" | "--directory")
                    || word.text == ".");
            previous = &word.text;
            let text = joined.unwrap_or(&word.text);
            (word, text, accounted, bare_directory)
        });
        // A redirection cannot write to a directory.
        let redirections = redirected
            .clone()
            .map(|word| (word, word.text.as_str(), true, false));
        for (word, text, accounted, bare_directory) in words.chain(redirections) {
            let token = text.trim_end_matches([';', '&', '|']);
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
                    self.report_at_risk(token, Gap::Directory);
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
    for name in &walked.indirect.expanded_eval {
        found.report_at_risk(name, Gap::Expanded);
    }
    AffectedPaths {
        named: found.named.into_iter().collect(),
        bare: found.bare.into_iter().collect(),
        written: found.written.into_iter().collect(),
        uncovered: found.uncovered.into_iter().collect(),
        skipped_script: walked.skipped_script,
        directory_at_risk: found.directory_at_risk,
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

    /// #7620: a global option before the subcommand does not hide what `git` writes, and `-C`
    /// or `--work-tree` says where it writes.
    #[test]
    fn git_writes_are_read_behind_global_options() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("f"), b"x").unwrap();
        std::fs::write(root.join("sub/f"), b"x").unwrap();

        for (command, file) in [
            ("git -c core.quotepath=off rm -qf f", "f"),
            ("git -c k=v checkout -- f", "f"),
            ("git -C . rm -qf f", "f"),
            ("git -C . checkout --theirs f", "f"),
            ("git -C sub rm -qf f", "sub/f"),
            ("git -C sub restore f", "sub/f"),
            ("git -C . -C sub mv f g", "sub/f"),
            ("git --no-pager -c a=b -C sub checkout -- f", "sub/f"),
            ("git --work-tree=sub checkout -- f", "sub/f"),
            ("git --work-tree sub checkout -- f", "sub/f"),
        ] {
            let affected = affected_paths(command, &root, None, &[]);

            let captured: Vec<_> = affected.bare.iter().chain(&affected.written).collect();
            assert!(
                captured.contains(&&root.join(file)),
                "{command}: {captured:?}"
            );
            assert!(is_write_command(command), "{command}");
        }
        for command in ["git -C \"$D\" rm f", "git --work-tree=\"$D\" rm f"] {
            let affected = affected_paths(command, &root, None, &[]);

            assert!(
                affected
                    .uncovered
                    .contains(&("f".to_owned(), Gap::UnknownDirectory)),
                "{command}: {:?}",
                affected.uncovered
            );
        }
    }

    /// #7568: a command known to only read does not put the directory it names at risk.
    #[test]
    fn readers_do_not_put_a_named_directory_at_risk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        let at_risk = |command: &str| affected_paths(command, &root, None, &[]).directory_at_risk;

        for command in [
            "uname ./sub",
            "ls ./sub",
            "eza ./sub",
            "tokei ./sub",
            "ag pattern ./sub",
            "lsof +D ./sub",
            "git --git-dir ./sub log",
            "git --work-tree ./sub status",
            "git ls-tree HEAD ./sub",
            "git check-ignore ./sub",
            "git shortlog -- ./sub",
        ] {
            assert!(!at_risk(command), "{command}");
        }
        for command in [
            "pytest ./sub",
            "git --work-tree ./sub checkout .",
            "git --git-dir ./sub clean -fd ./sub",
        ] {
            assert!(at_risk(command), "{command}");
        }
    }

    /// #7568: a bare word that names a directory counts, and so does an implicit run directory.
    #[test]
    fn bare_and_implicit_directories_are_at_risk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for name in ["sub", "test", "build", "docs"] {
            std::fs::create_dir(root.join(name)).unwrap();
        }
        std::fs::write(root.join("f"), b"x").unwrap();
        let at_risk = |command: &str| affected_paths(command, &root, None, &[]).directory_at_risk;

        for command in [
            "find sub -delete",
            "find -delete",
            "find -L sub -exec rm {} +",
            "find f -exec unlink {} +",
            "find sub -exec sed -i s/a/b/ {} +",
            "find sub -exec cat {} + -delete",
            "find sub -exec grep x {} + -exec rm {} +",
            "find sub -exec \"$C\" {} +",
            "find sub -execdir sh -c x ';'",
            "git --attr-source HEAD clean -fd",
            "git --config-env a.b=HOME clean -fd",
            "git clean -fdq",
            "git clean -fdq sub",
            "git clean -fdx -e target",
            "git clean -fde target --",
            "git clean -fd -enode_modules",
            "git clean -fdenode",
            "git clean -fd -ebin",
            "git clean -fd -e -n",
            "git clean -fd --exclude -n",
            "git clean -fd --excl -n",
            "tar -Csub -xf a.tar",
            "tar -xCsub -f a.tar",
            "tar --dir=sub -xf a.tar",
            "gmake -sCsub",
            "git clean -fd -- -n",
            "git clean -n --no-dry-run -fd",
            "files=($(mytool sub))",
            "cmd=(find sub -delete); \"${cmd[@]}\"",
            "cd \"$X\" && git clean -fd",
            "cd \"$X\" && find . -delete",
            "rsync -a --delete empty/ sub",
            "unzip -o a.zip -d sub",
            "rmdir sub",
            "sudo mytool sub",
            "docker cp box:/x sub",
            "npm exec clean sub",
        ] {
            assert!(at_risk(command), "{command}");
        }
        for command in [
            "cargo test",
            "cargo +nightly build",
            "npm run build",
            "yarn build",
            "make docs",
            "gradle build",
            "swift build",
            "deno test",
            "git clean -n",
            "git clean -ndx sub",
            "git clean --dry-run",
            "git switch main",
            "find . -name sub",
            "find sub -type f",
            "tar -Cmissing -xf a.tar",
            "make -j4 --jobs=sub",
            "grep --directory=sub x",
            "find . -exec grep -l x {} +",
            "find sub -exec cat {} ';'",
            "find . -type f -exec wc -l {} + -execdir head {} +",
            "while read -r sub; do :; done",
            "unset build; shift; return",
            "echo sub test",
            "mytool --name=sub",
            "mytool \"$X\"",
            "cd \"$X\" && mytool sub",
            "find \"$D\" -type f",
            "git clean -n \"$D\"",
            "git clean -nfd :/",
            "rsync -a \"$S\" elsewhere",
            "dirs=(sub test); echo ok",
            "arr=(docs build); ls",
            "x+=(sub ./sub)",
            "declare -a d=(\n  sub # docs\n  test\n)",
        ] {
            assert!(!at_risk(command), "{command}");
        }
        let scope = build_scope_matchers(&["other/**".to_owned()]);
        let excluded = affected_paths("git clean -fd", &root, None, &scope);
        assert!(!excluded.directory_at_risk);
    }

    /// #7623: a command that rewrites the run directory names nothing in it.
    #[test]
    fn a_rewrite_of_the_run_directory_is_at_risk_without_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        let at_risk = |command: &str| affected_paths(command, &root, None, &[]).directory_at_risk;
        for command in [
            "git reset -q --hard",
            "git --work-tree=sub reset --hard",
            "git stash -q",
            "git stash apply",
            "git checkout -qf main",
            "git checkout -f --",
            "sudo tar -zxvf a.tar.gz",
            "tar -f a.tar -x",
            "gtar --extr -f a.tar",
            "unzip -qo a.zip",
            "unzip -P secret a.zip",
            "cargo +nightly --color never clean -p x",
            "gmake -j 8 clean",
        ] {
            assert!(at_risk(command), "{command}");
        }
        for command in [
            "git reset --soft HEAD~1",
            "git reset -- --hard",
            "git stash drop",
            "git checkout -- -f",
            "git checkout -f -- f",
            "git checkout -b fix",
            "tar -czf a.tar.gz f",
            "tar -xf a.tar --to-stdout",
            "tar --exclude=x -cf a.tar f",
            "unzip -p a.zip",
            "unzip -h",
            "cargo clean -n",
            "cargo build",
            "make --just-print clean",
            "make -f clean.mk",
        ] {
            assert!(!at_risk(command), "{command}");
        }
    }

    #[test]
    fn a_transaction_scope_does_not_hide_a_rewrite_of_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        let scope = build_scope_matchers(&["*.rs".to_owned()]);
        for (command, named) in [
            ("git reset --hard", "."),
            ("git stash", "."),
            ("git -C sub checkout -f", "sub"),
            ("make clean", "."),
            ("tar -xf a.tar", "."),
        ] {
            let affected = affected_paths(command, &root, None, &scope);
            assert!(affected.directory_at_risk, "{command}");
            assert_eq!(
                affected.uncovered,
                [(named.to_owned(), Gap::Directory)],
                "{command}"
            );
        }
    }

    #[test]
    fn writes_behind_nested_quoting_and_loop_headers_are_seen() {
        for command in [
            "cat <<\"E F\"\nx\nE F\nrm f",
            "echo `echo \\`rm f\\``",
            "for ((i=0; i<1; i++)) { rm f; }",
        ] {
            let affected = affected_paths(command, Path::new("/w"), None, &[]);
            assert_eq!(affected.written, [Path::new("/w/f")], "{command:?}");
        }
    }

    /// #7621: `eval` joins its arguments, so a redirection shows only in the joined text.
    #[test]
    fn eval_arguments_are_read_as_one_script() {
        for command in [
            r"eval echo x \> f",
            "eval -- echo x '>' f",
            "builtin eval echo x '>' f",
            "! eval echo x '>' f",
        ] {
            assert!(is_write_command(command), "{command}");
            let affected = affected_paths(command, Path::new("/w"), None, &[]);
            assert_eq!(affected.written, [Path::new("/w/f")], "{command}");
        }
        let expanded = affected_paths("eval echo \"$X\"", Path::new("/w"), None, &[]);
        assert_eq!(expanded.uncovered, [("$X".to_owned(), Gap::Expanded)]);
        let data = affected_paths("cat <<'E'\neval \"$X\"\nE", Path::new("/w"), None, &[]);
        assert!(!data.directory_at_risk);
    }

    /// #7568: `git clean` deletes the bare file it names, so the file is captured.
    #[test]
    fn a_file_that_git_clean_names_is_captured() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("f"), b"x").unwrap();

        let affected = affected_paths("git clean -f f", &root, None, &[]);

        assert!(affected.directory_at_risk);
        assert_eq!(affected.bare, [root.join("f")]);
        assert_eq!(affected.uncovered, []);
    }

    /// #7568: an action of `find` may delete or rewrite the bare file it starts at, so the
    /// file is captured.
    #[test]
    fn a_file_that_a_find_action_starts_at_is_captured() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("f"), b"x").unwrap();

        for command in [
            "find f -delete",
            "find f -exec unlink {} +",
            "find f -execdir rm {} ';'",
            "find f -ok rm {} ';'",
        ] {
            let affected = affected_paths(command, &root, None, &[]);

            assert!(affected.directory_at_risk, "{command}");
            assert_eq!(affected.bare, [root.join("f")], "{command}");
            assert_eq!(affected.uncovered, [], "{command}");
        }
    }

    /// #7568: the value of `--work-tree=` is a directory that `git clean` cleans.
    #[test]
    fn git_clean_reports_the_work_tree_given_with_an_equals_sign() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("f"), b"x").unwrap();

        for (command, name, gap) in [
            ("git --work-tree=sub clean -fd f", "sub", Gap::Directory),
            ("git --work-tree=\"$W\" clean -fd f", "$W", Gap::Expanded),
        ] {
            let affected = affected_paths(command, &root, None, &[]);

            assert_eq!(affected.uncovered, [(name.to_owned(), gap)], "{command}");
        }
    }

    /// #7564: with a side of a conflict chosen, every operand of `git checkout` is a path.
    #[test]
    fn checkout_of_one_side_takes_every_operand_for_a_path() {
        for flag in ["--theirs", "--ours", "-2", "-3"] {
            let command = format!("git checkout {flag} \"$F\"");

            let affected = affected_paths(&command, Path::new("/w"), None, &[]);

            assert!(
                matches!(affected.uncovered[..], [(_, Gap::Expanded)]),
                "{command}: {:?}",
                affected.uncovered
            );
        }
    }

    /// #7566: a directory made at a new path is removed after what was captured in it.
    #[test]
    fn rollback_removes_directories_made_at_new_paths() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let inner = out.join("f");
        let snapshot = TransactionSnapshot::capture(&[out.clone(), inner.clone()], 0).unwrap();
        std::fs::create_dir(&out).unwrap();
        std::fs::write(&inner, b"made").unwrap();

        let report = snapshot.rollback().unwrap();

        assert_eq!(report.deleted_count, 2);
        assert!(!out.exists());
    }

    #[test]
    fn rollback_keeps_a_new_directory_that_holds_uncaptured_files() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let snapshot = TransactionSnapshot::capture(std::slice::from_ref(&out), 0).unwrap();
        std::fs::create_dir(&out).unwrap();
        std::fs::write(out.join("f"), b"made").unwrap();

        let error = snapshot.rollback().unwrap_err();

        assert_eq!(error.failed_count, 1);
        assert!(out.join("f").exists());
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
