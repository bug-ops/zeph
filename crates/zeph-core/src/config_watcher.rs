// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use notify_debouncer_mini::{
    DebounceEventResult, DebouncedEventBatch, DebouncedEventKind, new_debouncer,
};
use tokio::sync::mpsc;
use zeph_common::{TaskSupervisor, task_supervisor::BlockingHandle};

#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ConfigWatcherError {
    #[error("config path has no parent directory")]
    NoParentDir,

    #[error("config path has no filename")]
    NoFilename,

    #[error("filesystem watcher error: {0}")]
    Notify(#[from] notify::Error),
}

#[non_exhaustive]
#[derive(Clone)]
pub enum ConfigEvent {
    Changed,
}

pub struct ConfigWatcher {
    _handle: BlockingHandle<()>,
}

impl ConfigWatcher {
    /// Start watching a config file for changes.
    ///
    /// Watches the parent directory and filters for the target filename.
    /// Sends `ConfigEvent::Changed` on any modification (debounced 500ms).
    ///
    /// # Errors
    ///
    /// Returns an error if the filesystem watcher cannot be initialized
    /// or the config file path has no parent directory.
    pub fn start(
        path: &Path,
        tx: mpsc::Sender<ConfigEvent>,
        supervisor: &Arc<TaskSupervisor>,
    ) -> Result<Self, ConfigWatcherError> {
        let dir = path
            .parent()
            .ok_or(ConfigWatcherError::NoParentDir)?
            .to_path_buf();
        let filename = path
            .file_name()
            .ok_or(ConfigWatcherError::NoFilename)?
            .to_os_string();

        let (notify_tx, mut notify_rx) = mpsc::channel(16);

        let mut debouncer = new_debouncer(
            Duration::from_millis(500),
            move |batch: DebounceEventResult| {
                if needs_reload(batch, &filename) {
                    let _ = notify_tx.blocking_send(());
                }
            },
        )?;

        debouncer
            .watcher()
            .watch(&dir, notify::RecursiveMode::NonRecursive)?;

        let handle = supervisor.spawn_oneshot(
            std::sync::Arc::from("core.config_watcher"),
            move || async move {
                let _debouncer = debouncer;
                while notify_rx.recv().await.is_some() {
                    if tx.send(ConfigEvent::Changed).await.is_err() {
                        break;
                    }
                }
            },
        );

        Ok(Self { _handle: handle })
    }
}

/// A rescan means events were lost, so it counts as a change.
fn needs_reload(batch: DebounceEventResult, filename: &OsStr) -> bool {
    match batch {
        Ok(DebouncedEventBatch::Events(events)) => events.iter().any(|e| {
            e.kind == DebouncedEventKind::Any && e.path.file_name().is_some_and(|n| n == filename)
        }),
        Ok(DebouncedEventBatch::Rescan) => true,
        Ok(_) => false,
        Err(e) => {
            tracing::warn!("config watcher error: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;
    use zeph_common::TaskSupervisor;

    use super::*;

    fn make_supervisor() -> Arc<TaskSupervisor> {
        Arc::new(TaskSupervisor::new(CancellationToken::new()))
    }

    #[test]
    fn rescan_triggers_reload() {
        assert!(needs_reload(
            Ok(DebouncedEventBatch::Rescan),
            OsStr::new("config.toml")
        ));
    }

    #[tokio::test]
    async fn start_with_valid_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "key = 1").unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let sup = make_supervisor();
        let watcher = ConfigWatcher::start(&config_path, tx, &sup);
        assert!(watcher.is_ok());
    }

    #[tokio::test]
    async fn start_with_nonexistent_parent_fails() {
        let (tx, _rx) = mpsc::channel(16);
        let sup = make_supervisor();
        let result = ConfigWatcher::start(Path::new("/nonexistent/dir/config.toml"), tx, &sup);
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn detects_config_file_change() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "initial = true").unwrap();

        let (tx, mut rx) = mpsc::channel(16);
        let sup = make_supervisor();
        let _watcher = ConfigWatcher::start(&config_path, tx, &sup).unwrap();

        tokio::time::sleep(Duration::from_millis(100)).await;
        std::fs::write(&config_path, "updated = true").unwrap();

        let result = tokio::time::timeout(Duration::from_secs(3), rx.recv()).await;
        assert!(
            result.is_ok(),
            "expected ConfigEvent::Changed within timeout"
        );
    }

    #[tokio::test]
    async fn ignores_other_files_in_directory() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "key = 1").unwrap();

        let sup = make_supervisor();
        let (tx, mut rx) = mpsc::channel(16);
        let _watcher = ConfigWatcher::start(&config_path, tx, &sup).unwrap();

        // Drain any late FSEvents from the initial config write before creating other file
        tokio::time::sleep(Duration::from_millis(800)).await;
        while rx.try_recv().is_ok() {}

        let other_path = dir.path().join("other.txt");
        std::fs::write(&other_path, "content").unwrap();

        let result = tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await;
        assert!(
            result.is_err(),
            "should not receive event for non-config file"
        );
    }
}
