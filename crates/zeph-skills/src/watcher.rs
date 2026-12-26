// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Filesystem hot-reload for skill directories.
//!
//! [`SkillWatcher`] wraps the `notify` crate behind a 500 ms debounce window
//! and forwards coalesced change events over a [`tokio::sync::mpsc`] channel.
//! Only `SKILL.md` file changes trigger an event; other filesystem activity is
//! silently ignored.
//!
//! The watcher task is registered with the provided [`TaskSupervisor`] under the
//! name `"skills.watcher"` so it is visible to `list_tasks()` and participates
//! in graceful shutdown via `shutdown_all()`.
//!
//! # Examples
//!
//! ```rust,no_run
//! use std::path::PathBuf;
//! use std::sync::Arc;
//!
//! use tokio::sync::mpsc;
//! use tokio_util::sync::CancellationToken;
//! use zeph_common::TaskSupervisor;
//! use zeph_skills::watcher::{SkillEvent, SkillWatcher};
//!
//! # async fn run() -> Result<(), zeph_skills::SkillError> {
//! let supervisor = TaskSupervisor::new(CancellationToken::new());
//! let (tx, mut rx) = mpsc::channel(16);
//! let _watcher = SkillWatcher::start(&[PathBuf::from("/path/to/skills")], tx, &supervisor)?;
//!
//! while let Some(event) = rx.recv().await {
//!     match event {
//!         SkillEvent::Changed => println!("skills changed, reloading"),
//!         _ => {}
//!     }
//! }
//! # Ok(())
//! # }
//! ```

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use notify_debouncer_mini::{
    DebounceEventResult, DebouncedEventBatch, DebouncedEventKind, new_debouncer,
};
use tokio::sync::mpsc;
use zeph_common::TaskSupervisor;

use crate::error::SkillError;

/// Events emitted by [`SkillWatcher`] when a `SKILL.md` file is created, modified, or removed.
#[non_exhaustive]
#[derive(Clone)]
pub enum SkillEvent {
    /// At least one `SKILL.md` file changed within the watched directories.
    ///
    /// Multiple rapid filesystem changes are coalesced into a single `Changed` event
    /// by the 500 ms debounce window.
    Changed,
}

/// Handle to the background filesystem watcher task.
///
/// When the `SkillWatcher` is dropped the underlying task is cancelled through the
/// supervisor's `CancellationToken`. All filesystem watches are released when the
/// `_debouncer` inside the task is dropped on exit.
pub struct SkillWatcher {
    _handle: zeph_common::task_supervisor::BlockingHandle<()>,
}

impl SkillWatcher {
    /// Start watching directories for SKILL.md changes.
    ///
    /// Sends `SkillEvent::Changed` on any filesystem change (debounced 500ms).
    /// The watcher task is registered under `"skills.watcher"` in `supervisor`
    /// and is visible to `list_tasks()` and abortable via `shutdown_all()`.
    ///
    /// # Errors
    ///
    /// Returns an error if the filesystem watcher cannot be initialized.
    pub fn start(
        paths: &[PathBuf],
        tx: mpsc::Sender<SkillEvent>,
        supervisor: &TaskSupervisor,
    ) -> Result<Self, SkillError> {
        let (notify_tx, mut notify_rx) = mpsc::channel(16);

        let mut debouncer = new_debouncer(
            Duration::from_millis(500),
            move |batch: DebounceEventResult| {
                if needs_reload(batch) {
                    let _ = notify_tx.blocking_send(());
                }
            },
        )?;

        for path in paths {
            debouncer
                .watcher()
                .watch(path, notify::RecursiveMode::Recursive)?;
        }

        let handle = supervisor.spawn_oneshot(Arc::from("skills.watcher"), move || async move {
            let _debouncer = debouncer;
            while notify_rx.recv().await.is_some() {
                if tx.send(SkillEvent::Changed).await.is_err() {
                    break;
                }
            }
        });

        Ok(Self { _handle: handle })
    }
}

/// A rescan means events were lost, so it counts as a change.
fn needs_reload(batch: DebounceEventResult) -> bool {
    match batch {
        Ok(DebouncedEventBatch::Events(events)) => events.iter().any(|e| {
            e.kind == DebouncedEventKind::Any && e.path.file_name().is_some_and(|n| n == "SKILL.md")
        }),
        Ok(DebouncedEventBatch::Rescan) => true,
        Ok(_) => false,
        Err(e) => {
            tracing::warn!("watcher error: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;
    use zeph_common::TaskSupervisor;

    use super::*;

    fn test_supervisor() -> Arc<TaskSupervisor> {
        Arc::new(TaskSupervisor::new(CancellationToken::new()))
    }

    #[test]
    fn rescan_triggers_reload() {
        assert!(needs_reload(Ok(DebouncedEventBatch::Rescan)));
    }

    #[tokio::test]
    async fn start_with_valid_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let sup = test_supervisor();
        let watcher = SkillWatcher::start(&[dir.path().to_path_buf()], tx, &sup);
        assert!(watcher.is_ok());
    }

    #[tokio::test]
    async fn start_with_multiple_directories() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let (tx, _rx) = mpsc::channel(16);
        let sup = test_supervisor();
        let watcher = SkillWatcher::start(
            &[dir1.path().to_path_buf(), dir2.path().to_path_buf()],
            tx,
            &sup,
        );
        assert!(watcher.is_ok());
    }

    #[tokio::test]
    async fn start_with_nonexistent_directory_fails() {
        let (tx, _rx) = mpsc::channel(16);
        let sup = test_supervisor();
        let result = SkillWatcher::start(&[PathBuf::from("/nonexistent/path/xyz")], tx, &sup);
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn start_with_empty_paths() {
        let (tx, _rx) = mpsc::channel(16);
        let sup = test_supervisor();
        let watcher = SkillWatcher::start(&[], tx, &sup);
        assert!(watcher.is_ok());
    }

    #[tokio::test]
    async fn detects_skill_file_change() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let sup = test_supervisor();
        let _watcher = SkillWatcher::start(&[dir.path().to_path_buf()], tx, &sup).unwrap();

        let skill_path = dir.path().join("SKILL.md");
        write_until_event(&skill_path, &mut rx).await;
    }

    /// Under load a single write can be reported very late or not at all, so it is repeated, with a
    /// pause longer than the 500 ms debounce window.
    async fn write_until_event(path: &std::path::Path, rx: &mut mpsc::Receiver<SkillEvent>) {
        let repeat = async {
            loop {
                std::fs::write(path, "updated content").unwrap();
                let pause = Duration::from_secs(1);
                if let Ok(event) = tokio::time::timeout(pause, rx.recv()).await {
                    return event;
                }
            }
        };

        let event = tokio::time::timeout(Duration::from_secs(120), repeat)
            .await
            .expect("expected SkillEvent::Changed within the limit");
        assert!(event.is_some(), "watcher channel closed");
    }

    #[tokio::test]
    async fn ignores_non_skill_file_change() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::channel(16);
        let sup = test_supervisor();
        let _watcher = SkillWatcher::start(&[dir.path().to_path_buf()], tx, &sup).unwrap();

        let other_path = dir.path().join("README.md");
        std::fs::write(&other_path, "content").unwrap();

        let result = tokio::time::timeout(std::time::Duration::from_millis(1500), rx.recv()).await;
        assert!(result.is_err(), "should not receive event for non-SKILL.md");
    }
}
