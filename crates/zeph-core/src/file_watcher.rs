// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use notify_debouncer_mini::{
    DebounceEventResult, DebouncedEventBatch, DebouncedEventKind, new_debouncer,
};
use tokio::sync::mpsc;
use zeph_common::{TaskSupervisor, task_supervisor::BlockingHandle};

#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum FileWatcherError {
    #[error("no watch paths configured")]
    NoWatchPaths,

    #[error("filesystem watcher error: {0}")]
    Notify(#[from] notify::Error),
}

/// Filesystem change event for a watched path.
#[derive(Debug, Clone)]
pub struct FileChangedEvent {
    pub path: PathBuf,
}

/// Watches a set of paths and sends `FileChangedEvent` on any change.
///
/// Uses `notify-debouncer-mini` to debounce rapid filesystem events.
/// Paths are resolved once at construction time from the project root.
///
/// Call `stop()` on the watcher to shut it down cleanly. The watcher
/// is also stopped automatically when all senders are dropped.
pub struct FileChangeWatcher {
    handle: BlockingHandle<()>,
}

impl std::fmt::Debug for FileChangeWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileChangeWatcher").finish_non_exhaustive()
    }
}

impl Drop for FileChangeWatcher {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl FileChangeWatcher {
    /// Start watching the given paths.
    ///
    /// `watch_paths` are watched recursively if they are directories.
    /// Each path in `watch_paths` is watched with `RecursiveMode::Recursive`.
    ///
    /// # Errors
    ///
    /// Returns an error if no paths are provided or if the watcher cannot be initialized.
    pub fn start(
        watch_paths: &[PathBuf],
        debounce_ms: u64,
        tx: mpsc::Sender<FileChangedEvent>,
        supervisor: &Arc<TaskSupervisor>,
    ) -> Result<Self, FileWatcherError> {
        if watch_paths.is_empty() {
            return Err(FileWatcherError::NoWatchPaths);
        }

        let (notify_tx, mut notify_rx) = mpsc::channel::<PathBuf>(64);

        // notify reports event paths in the form passed to `watch`; hooks expect absolute ones.
        let roots: Vec<PathBuf> = watch_paths
            .iter()
            .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()))
            .collect();
        let rescan_roots = roots.clone();

        let mut debouncer = new_debouncer(
            Duration::from_millis(debounce_ms),
            move |batch: DebounceEventResult| {
                for path in changed_paths(batch, &rescan_roots) {
                    let _ = notify_tx.blocking_send(path);
                }
            },
        )?;

        for path in &roots {
            if let Err(e) = debouncer
                .watcher()
                .watch(path, notify::RecursiveMode::Recursive)
            {
                tracing::warn!(path = %path.display(), error = %e, "file watcher: failed to watch path");
            }
        }

        let handle = supervisor.spawn_oneshot(
            std::sync::Arc::from("core.file_watcher"),
            move || async move {
                let _debouncer = debouncer;
                while let Some(path) = notify_rx.recv().await {
                    if tx.send(FileChangedEvent { path }).await.is_err() {
                        break;
                    }
                }
            },
        );

        Ok(Self { handle })
    }
}

/// A rescan means events were lost, so every watched root is reported as changed.
fn changed_paths(batch: DebounceEventResult, roots: &[PathBuf]) -> Vec<PathBuf> {
    match batch {
        Ok(DebouncedEventBatch::Events(events)) => events
            .into_iter()
            .filter(|e| e.kind == DebouncedEventKind::Any)
            .map(|e| e.path)
            .collect(),
        Ok(DebouncedEventBatch::Rescan) => roots.to_vec(),
        Ok(_) => Vec::new(),
        Err(e) => {
            tracing::warn!("file watcher error: {e}");
            Vec::new()
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::time::Duration;

    use tokio::sync::mpsc;
    use tokio::time::error::Elapsed;

    /// Longer than the 500 ms debounce window, so that each change can be delivered on its own.
    const REPEAT_EVERY: Duration = Duration::from_secs(1);
    /// Generous on purpose: passing tests return early, and a loaded machine reports events late.
    pub(crate) const EVENT_LIMIT: Duration = Duration::from_secs(120);

    /// Repeats `change` until the watcher reports an event, for at most [`EVENT_LIMIT`].
    ///
    /// Under load a single change made right after `start` can be reported very late or not at all.
    pub(crate) async fn recv_while_repeating<T>(
        rx: &mut mpsc::Receiver<T>,
        mut change: impl FnMut(),
    ) -> Result<T, Elapsed> {
        let repeat = async {
            loop {
                change();
                if let Ok(event) = tokio::time::timeout(REPEAT_EVERY, rx.recv()).await {
                    return event.expect("watcher channel closed");
                }
            }
        };
        tokio::time::timeout(EVENT_LIMIT, repeat).await
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;
    use tokio_util::sync::CancellationToken;
    use zeph_common::TaskSupervisor;

    use super::*;
    use crate::file_watcher::test_support;

    fn make_supervisor() -> Arc<TaskSupervisor> {
        Arc::new(TaskSupervisor::new(CancellationToken::new()))
    }

    #[tokio::test]
    async fn start_with_empty_paths_fails() {
        let sup = make_supervisor();
        let (tx, _rx) = mpsc::channel(16);
        let result = FileChangeWatcher::start(&[], 500, tx, &sup);
        assert!(result.is_err());
        assert_matches!(result.unwrap_err(), FileWatcherError::NoWatchPaths);
    }

    #[test]
    fn rescan_reports_every_root() {
        let roots = [PathBuf::from("/a"), PathBuf::from("/b")];
        assert_eq!(
            changed_paths(Ok(DebouncedEventBatch::Rescan), &roots),
            roots
        );
    }

    #[tokio::test]
    async fn start_with_valid_dir() {
        let dir = tempfile::tempdir().unwrap();
        let sup = make_supervisor();
        let (tx, _rx) = mpsc::channel(16);
        let result = FileChangeWatcher::start(&[dir.path().to_path_buf()], 500, tx, &sup);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn detects_file_change() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("test.txt");
        std::fs::write(&file_path, "initial").unwrap();

        let sup = make_supervisor();
        let (tx, mut rx) = mpsc::channel(16);
        let _watcher =
            FileChangeWatcher::start(&[dir.path().to_path_buf()], 500, tx, &sup).unwrap();

        // Only the arrival is checked: the reported path varies by backend (symlinks, temp paths).
        test_support::recv_while_repeating(&mut rx, || {
            std::fs::write(&file_path, "updated").unwrap();
        })
        .await
        .expect("expected FileChangedEvent within the limit");
    }
}
