// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! File-system watcher for incremental re-indexing on save.
//!
//! [`IndexWatcher`] wraps `notify-debouncer-mini` and feeds file change events
//! through an async channel into a background Tokio task that calls
//! [`crate::indexer::CodeIndexer::reindex_file`].
//!
//! ## Debouncing
//!
//! Events pass through two debounce stages. The `notify-debouncer-mini` layer
//! coalesces OS-level inotify/kqueue/FSEvents bursts with a 1-second window.
//! A second 500 ms Tokio-side debounce batches any remaining rapid events into a
//! single reindex pass, further reducing redundant work on bursty saves.
//!
//! ## Gitignore filtering
//!
//! The watcher loads `.gitignore` from the project root and skips files matched by
//! it. This prevents spurious reindex calls for build artifacts in `target/` or
//! temporary files in `.local/`.
//!
//! ## TUI integration
//!
//! When `status_tx` is supplied, the watcher sends a short `"Re-indexing <file>..."`
//! message before each reindex and an empty string when it completes, so the TUI
//! status bar shows live feedback.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify_debouncer_mini::{
    DebounceEventResult, DebouncedEventBatch, DebouncedEventKind, new_debouncer,
};
use tokio::sync::mpsc;
use zeph_common::task_supervisor::TaskSupervisor;

use crate::error::Result;
use crate::indexer::CodeIndexer;
use crate::languages::is_indexable;

/// Build a gitignore matcher for `root` by loading `.gitignore` from the root directory.
/// Returns an empty (pass-all) matcher on any error so the watcher degrades gracefully.
fn build_gitignore(root: &Path) -> Gitignore {
    let mut builder = GitignoreBuilder::new(root);
    let _ = builder.add(root.join(".gitignore"));
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

/// Returns `true` if `path` should be skipped because it (or one of its ancestors)
/// is matched by the project's `.gitignore`.
fn is_gitignored(gitignore: &Gitignore, root: &Path, path: &Path) -> bool {
    // matched_path_or_any_parents requires a path relative to the gitignore root.
    let Ok(relative) = path.strip_prefix(root) else {
        // Path outside root — let is_indexable decide.
        return false;
    };
    gitignore
        .matched_path_or_any_parents(relative, false)
        .is_ignore()
}

/// Work requested from the reindex loop.
#[derive(Debug, PartialEq, Eq)]
enum IndexSignal {
    File(PathBuf),
    /// Events were lost, so the whole project must be indexed again.
    Rescan,
}

fn index_signals(batch: DebounceEventResult) -> Vec<IndexSignal> {
    match batch {
        Ok(DebouncedEventBatch::Events(events)) => events
            .into_iter()
            .filter(|e| e.kind == DebouncedEventKind::Any && is_indexable(&e.path))
            .map(|e| e.path)
            .collect::<HashSet<_>>()
            .into_iter()
            .map(IndexSignal::File)
            .collect(),
        Ok(DebouncedEventBatch::Rescan) => vec![IndexSignal::Rescan],
        Ok(_) => Vec::new(),
        Err(e) => {
            tracing::warn!("index watcher error: {e}");
            Vec::new()
        }
    }
}

/// Opaque handle keeping the background watcher task alive.
#[expect(
    dead_code,
    reason = "The enum value owns the watcher task handle for its lifetime."
)]
enum WatcherHandle {
    Supervised(zeph_common::task_supervisor::BlockingHandle<()>),
    Unsupervised(tokio::task::JoinHandle<()>),
}

/// A running file-system watcher that triggers incremental re-indexing on file saves.
///
/// Created by [`IndexWatcher::start`].
///
/// When started with a supervisor (`supervisor: Some`), the background task is owned by
/// the supervisor's `JoinSet` and lives until `supervisor.shutdown_all()` — dropping this
/// handle does not abort it.
///
/// When started without a supervisor (`supervisor: None`, test-only path), dropping this
/// handle aborts the background task and the underlying `notify` watcher.
///
/// # Examples
///
/// ```no_run
/// use std::sync::Arc;
/// use std::path::Path;
/// use zeph_index::watcher::IndexWatcher;
/// # async fn example() -> zeph_index::Result<()> {
/// # let indexer: Arc<zeph_index::indexer::CodeIndexer> = panic!("placeholder");
///
/// // Start watching — the returned handle keeps the watcher alive.
/// let _watcher = IndexWatcher::start(Path::new("."), indexer, None, None)?;
/// # Ok(())
/// # }
/// ```
pub struct IndexWatcher {
    _handle: WatcherHandle,
}

impl IndexWatcher {
    /// Start the file-system watcher.
    ///
    /// When `status_tx` is `Some`, a short status message is sent to it whenever a file
    /// reindex begins, and an empty string is sent when it completes (clearing the TUI
    /// status bar). Pass `None` in non-TUI modes where no status indicator is needed.
    ///
    /// When `supervisor` is `Some`, the background debounce-reindex loop is registered
    /// as a named `RunOnce` task under `"index.watcher"` so it appears in supervisor
    /// snapshots and is subject to graceful shutdown. When `None`, the task is spawned
    /// directly via `tokio::spawn` for backward-compatibility.
    ///
    /// # Errors
    ///
    /// Returns an error if the filesystem watcher cannot be initialized.
    pub fn start(
        root: &Path,
        indexer: Arc<CodeIndexer>,
        status_tx: Option<zeph_llm::status::StatusSender>,
        supervisor: Option<TaskSupervisor>,
    ) -> Result<Self> {
        const DEBOUNCE: Duration = Duration::from_millis(500);
        // Under sustained FS writes the deadline resets on every event. MAX_DEBOUNCE
        // caps the total wait so reindexing is never starved indefinitely.
        const MAX_DEBOUNCE: Duration = Duration::from_secs(5);

        let (notify_tx, mut notify_rx) = mpsc::channel::<IndexSignal>(64);

        let mut debouncer =
            new_debouncer(Duration::from_secs(1), move |batch: DebounceEventResult| {
                for signal in index_signals(batch) {
                    let _ = notify_tx.blocking_send(signal);
                }
            })?;

        debouncer
            .watcher()
            .watch(root, notify::RecursiveMode::Recursive)?;

        let root = root.to_path_buf();
        let gitignore = build_gitignore(&root);

        let fut = async move {
            let _debouncer = debouncer;
            let mut pending: HashSet<PathBuf> = HashSet::new();
            let mut deadline = tokio::time::Instant::now() + DEBOUNCE;
            let mut batch_start: Option<tokio::time::Instant> = None;
            let mut rescan = false;

            loop {
                tokio::select! {
                    msg = notify_rx.recv() => {
                        let Some(signal) = msg else { break };
                        match signal {
                            IndexSignal::File(path) => {
                                if is_gitignored(&gitignore, &root, &path) {
                                    tracing::trace!(path = %path.display(), "skipping gitignored path");
                                    continue;
                                }
                                pending.insert(path);
                            }
                            IndexSignal::Rescan => rescan = true,
                        }
                        let now = tokio::time::Instant::now();
                        let start = *batch_start.get_or_insert(now);
                        // Cap deadline so sustained writes cannot starve reindexing indefinitely.
                        deadline = (start + MAX_DEBOUNCE).min(now + DEBOUNCE);
                    }
                    () = tokio::time::sleep_until(deadline), if rescan || !pending.is_empty() => {
                        if std::mem::take(&mut rescan) {
                            let _status = status_tx
                                .as_ref()
                                .map(|tx| tx.scope("Re-indexing project...".to_owned()));
                            if let Err(e) = indexer.index_project(&root, None).await {
                                tracing::warn!("project reindex failed: {e:#}");
                            }
                        }
                        let paths: Vec<PathBuf> = pending.drain().collect();
                        batch_start = None;
                        tracing::trace!("debounce fired, reindexing {} paths", paths.len());
                        for path in paths {
                            let _status = status_tx.as_ref().map(|tx| {
                                let name = path.file_name().map_or_else(
                                    || path.display().to_string(),
                                    |n| n.to_string_lossy().into_owned(),
                                );
                                tx.scope(format!("Re-indexing {name}..."))
                            });
                            if let Err(e) = indexer.reindex_file(&root, &path).await {
                                tracing::warn!(path = %path.display(), "reindex failed: {e:#}");
                            }
                        }
                    }
                }
            }
        };

        let handle = if let Some(sup) = supervisor {
            let task_handle = sup.spawn_oneshot(std::sync::Arc::from("index.watcher"), move || fut);
            WatcherHandle::Supervised(task_handle)
        } else {
            WatcherHandle::Unsupervised(tokio::spawn(fut)) // EXEMPT: supervisor=None fallback (test environments only)
        };

        Ok(Self { _handle: handle })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "sqlite")]
    use zeph_llm::any::AnyProvider;
    #[cfg(feature = "sqlite")]
    use zeph_llm::ollama::OllamaProvider;
    #[cfg(feature = "sqlite")]
    use zeph_memory::QdrantOps;

    // Hardcodes `sqlx::SqlitePool` and is not portable to PostgreSQL; skipped entirely
    // when `postgres` is the active backend (see issue #5364).
    #[cfg(feature = "sqlite")]
    async fn create_test_pool() -> zeph_db::DbPool {
        zeph_db::sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap()
    }

    #[cfg(feature = "sqlite")]
    async fn create_test_indexer() -> Arc<CodeIndexer> {
        let ops = QdrantOps::new("http://localhost:6334", None).unwrap();
        let store = crate::store::CodeStore::with_ops(ops, create_test_pool().await);
        let provider = AnyProvider::Ollama(OllamaProvider::new(
            "http://127.0.0.1:1",
            "test".into(),
            "embed".into(),
        ));
        Arc::new(CodeIndexer::new(
            store,
            Arc::new(provider),
            crate::indexer::IndexerConfig::default(),
        ))
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn start_with_valid_directory() {
        let dir = tempfile::tempdir().unwrap();
        let watcher = IndexWatcher::start(dir.path(), create_test_indexer().await, None, None);
        assert!(watcher.is_ok());
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn start_with_nonexistent_directory_fails() {
        let result = IndexWatcher::start(
            Path::new("/nonexistent/path/xyz"),
            create_test_indexer().await,
            None,
            None,
        );
        assert!(result.is_err());
    }

    #[test]
    fn rescan_requests_project_reindex() {
        assert_eq!(
            index_signals(Ok(DebouncedEventBatch::Rescan)),
            [IndexSignal::Rescan]
        );
    }

    #[test]
    fn gitignore_filters_target_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "target/\n.local/\n").unwrap();

        let gitignore = build_gitignore(root);

        // Paths inside gitignored dirs must be filtered.
        assert!(is_gitignored(
            &gitignore,
            root,
            &root.join("target/debug/build")
        ));
        assert!(is_gitignored(
            &gitignore,
            root,
            &root.join(".local/testing/debug/dump.json")
        ));
        // Tracked source files must not be filtered.
        assert!(!is_gitignored(&gitignore, root, &root.join("src/main.rs")));
        assert!(!is_gitignored(
            &gitignore,
            root,
            &root.join("crates/zeph-core/src/lib.rs")
        ));
    }

    #[test]
    fn gitignore_passes_all_when_no_gitignore_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // No .gitignore — nothing should be filtered.
        let gitignore = build_gitignore(root);
        assert!(!is_gitignored(&gitignore, root, &root.join("src/lib.rs")));
        assert!(!is_gitignored(
            &gitignore,
            root,
            &root.join("target/debug/bin")
        ));
    }

    #[test]
    fn gitignore_ignores_path_outside_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
        let gitignore = build_gitignore(root);
        // Path outside root must not be filtered (strip_prefix fails → false).
        assert!(!is_gitignored(
            &gitignore,
            root,
            Path::new("/tmp/other/target/foo")
        ));
    }
}
