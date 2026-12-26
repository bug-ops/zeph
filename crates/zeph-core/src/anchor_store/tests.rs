// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use tokio_util::sync::CancellationToken;
use zeph_common::anchor::AnchorSubsystem;
use zeph_common::task_supervisor::TaskStatus;
use zeph_session::event::SessionEvent;
use zeph_session::log::SessionEventLog;

fn test_vault(dir: &Path) -> Arc<StdRwLock<AgeVaultProvider>> {
    AgeVaultProvider::init_vault(dir).unwrap();
    let provider =
        AgeVaultProvider::load(&dir.join("vault-key.txt"), &dir.join("secrets.age")).unwrap();
    Arc::new(StdRwLock::new(provider))
}

/// Replaces the vault in `dir` by a pre-migration x25519 one holding `secrets`.
#[expect(deprecated, reason = "the fixture builds a pre-migration x25519 vault")]
fn classical_vault(
    dir: &Path,
    secrets: &std::collections::BTreeMap<String, String>,
) -> Arc<StdRwLock<AgeVaultProvider>> {
    use age::secrecy::ExposeSecret as _;
    use std::io::Write as _;

    let identity = age::x25519::Identity::generate();
    let recipient = identity.to_public();
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
            .unwrap();
    let mut ciphertext = Vec::new();
    let mut writer = encryptor.wrap_output(&mut ciphertext).unwrap();
    writer
        .write_all(&serde_json::to_vec(secrets).unwrap())
        .unwrap();
    writer.finish().unwrap();

    let (key_path, vault_path) = (dir.join("vault-key.txt"), dir.join("secrets.age"));
    let key = identity.to_string();
    std::fs::write(&key_path, format!("{}\n", key.expose_secret())).unwrap();
    std::fs::write(&vault_path, ciphertext).unwrap();
    let provider = AgeVaultProvider::load(&key_path, &vault_path).unwrap();
    Arc::new(StdRwLock::new(provider))
}

/// #7290: the anchor of a shorter log stays valid when the vault can no longer be updated.
#[tokio::test]
#[serial_test::serial(session_history_integrity)]
async fn log_anchored_before_the_vault_became_read_only_reopens() {
    let vault_dir = tempfile::tempdir().unwrap();
    let session_dir = tempfile::tempdir().unwrap();
    let supervisor = TaskSupervisor::new(CancellationToken::new());
    let anchor_with = |vault: &Arc<StdRwLock<AgeVaultProvider>>| {
        install_anchor_store(Some(Arc::new(AgeVaultAnchorStore::new(
            Arc::clone(vault),
            supervisor.clone(),
        ))));
    };
    let event = || SessionEvent::SessionEnded {
        reason: "x".to_owned(),
    };
    zeph_session::log::configure_history_integrity(Some(Arc::new(
        zeph_common::hash_chain::ChainKeyRing::new(
            0,
            zeph_common::hash_chain::ChainKey::new([7u8; 32]),
        ),
    )));

    let writable = test_vault(vault_dir.path());
    anchor_with(&writable);
    let log = SessionEventLog::open(session_dir.path()).await.unwrap();
    log.append(None, None, event()).await.unwrap();
    log.finalize().await.unwrap();
    drop(log);

    let secrets: std::collections::BTreeMap<String, String> = {
        let guard = writable.read().unwrap();
        guard
            .list_keys()
            .into_iter()
            .map(|key| (key.to_owned(), guard.get(key).unwrap().to_owned()))
            .collect()
    };
    assert!(
        secrets
            .keys()
            .any(|key| key.starts_with(zeph_common::anchor::ANCHOR_KEY_PREFIX))
    );
    anchor_with(&classical_vault(vault_dir.path(), &secrets));

    let log = SessionEventLog::open(session_dir.path()).await.unwrap();
    log.append(None, None, event()).await.unwrap();
    let refused = log.finalize().await.unwrap_err();
    assert!(refused.to_string().contains("migrate-pq"), "{refused}");
    drop(log);

    let log = SessionEventLog::open(session_dir.path()).await.unwrap();
    assert_eq!(log.read_all().await.unwrap().len(), 2);

    install_anchor_store(None);
    zeph_session::log::configure_history_integrity(None);
}

#[tokio::test]
async fn anchor_sweep_ends_at_once_on_a_read_only_vault() {
    let dir = tempfile::tempdir().unwrap();
    let vault = classical_vault(dir.path(), &std::collections::BTreeMap::new());
    let supervisor = TaskSupervisor::new(CancellationToken::new());

    spawn_anchor_sweep(
        &supervisor,
        vault,
        dir.path().join("transcripts"),
        dir.path().join("sessions"),
        8,
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        while supervisor.snapshot().iter().any(|task| {
            task.name.as_ref() == "anchor-reconcile-sweep"
                && matches!(task.status, TaskStatus::Running)
        }) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the sweep task must end instead of ticking");
}

#[tokio::test]
async fn put_get_delete_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let vault = test_vault(dir.path());
    let supervisor = TaskSupervisor::new(CancellationToken::new());
    let store = AgeVaultAnchorStore::new(vault, supervisor);

    let head = zeph_common::hash_chain::chain_next(
        &zeph_common::hash_chain::ChainKey::new([1u8; 32]),
        &zeph_common::hash_chain::genesis(
            &zeph_common::hash_chain::ChainKey::new([1u8; 32]),
            "d",
            b"f",
            0,
        ),
        b"content",
    );
    let anchor = Anchor::new(0, 5, head);

    assert!(
        store
            .get(AnchorSubsystem::SubagentTranscript, b"task-1")
            .await
            .unwrap()
            .is_none()
    );

    store
        .put(
            AnchorSubsystem::SubagentTranscript,
            b"task-1",
            anchor.clone(),
        )
        .await
        .unwrap();

    let fetched = store
        .get(AnchorSubsystem::SubagentTranscript, b"task-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.count, 5);
    assert_eq!(fetched.head_hex, anchor.head_hex);

    store
        .delete(AnchorSubsystem::SubagentTranscript, b"task-1")
        .await
        .unwrap();
    assert!(
        store
            .get(AnchorSubsystem::SubagentTranscript, b"task-1")
            .await
            .unwrap()
            .is_none()
    );
}

/// Regression test for issue #6449 M1: an external `tokio::time::timeout` wrapping
/// `AnchorStore::get` must actually fire while the vault write lock is held (e.g. a
/// concurrent `put`/sweep `save()` in progress), never hang past it. Before the fix,
/// `get()` called `get_sync` synchronously in its own body before constructing the
/// returned future, so `store.get(..)` fully resolved (or deadlocked) as a plain
/// expression *before* `tokio::time::timeout` was ever invoked — the timeout wrapped an
/// already-resolved future with no suspension point to race against. With the bug present,
/// this test would hang forever (the writer is never released until *after* the awaited
/// call returns), not just fail an assertion — the outer `tokio::time::timeout` around the
/// whole test body is a safety net so a regression fails loudly instead of hanging CI.
#[tokio::test]
async fn get_is_a_real_suspension_point_and_honors_an_external_timeout() {
    let outcome = tokio::time::timeout(Duration::from_secs(5), async {
        let dir = tempfile::tempdir().unwrap();
        let vault = test_vault(dir.path());
        let supervisor = TaskSupervisor::new(CancellationToken::new());
        let store = AgeVaultAnchorStore::new(Arc::clone(&vault), supervisor);

        // Hold the write lock on a background OS thread, simulating a slow `save()` (a
        // concurrent `put`/`delete`/sweep) in progress.
        let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let vault_for_holder = Arc::clone(&vault);
        let holder = std::thread::spawn(move || {
            let _guard = vault_for_holder.write().unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap(); // block until the test tells us to release
        });
        held_rx.recv().unwrap(); // wait until the writer genuinely holds the lock

        let result = tokio::time::timeout(
            Duration::from_millis(100),
            store.get(AnchorSubsystem::SubagentTranscript, b"whatever"),
        )
        .await;
        assert!(
            result.is_err(),
            "the external 100ms timeout must fire while the write lock is held — a real \
             suspension point must exist for it to race against"
        );

        release_tx.send(()).unwrap();
        holder.join().unwrap();
    })
    .await;
    assert!(
        outcome.is_ok(),
        "test itself must not hang past its 5s safety-net timeout"
    );
}

/// Regression test for issue #6449 M1 on the transcript (sync) read path: `get_sync` must
/// fail closed under sustained vault write-lock contention rather than blocking forever.
#[test]
fn get_sync_bounded_times_out_under_contention_instead_of_hanging() {
    let dir = tempfile::tempdir().unwrap();
    let vault = test_vault(dir.path());
    let supervisor = TaskSupervisor::new(CancellationToken::new());
    let store = AgeVaultAnchorStore::new(Arc::clone(&vault), supervisor);

    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let vault_for_holder = Arc::clone(&vault);
    let holder = std::thread::spawn(move || {
        let _guard = vault_for_holder.write().unwrap();
        held_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    held_rx.recv().unwrap();

    let start = std::time::Instant::now();
    let result = store.get_sync_bounded(
        AnchorSubsystem::SubagentTranscript,
        b"whatever",
        Duration::from_millis(50),
    );
    let elapsed = start.elapsed();

    assert!(
        result.is_err(),
        "must fail closed, not hang, under contention"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "must return close to the 50ms bound, not block indefinitely (took {elapsed:?})"
    );

    release_tx.send(()).unwrap();
    holder.join().unwrap();
}

/// Once the writer releases, a bounded lookup must still succeed normally (the bound only
/// gates the contended case, never rejects an uncontended or since-released read).
#[test]
fn get_sync_bounded_succeeds_once_contention_clears() {
    let dir = tempfile::tempdir().unwrap();
    let vault = test_vault(dir.path());
    let supervisor = TaskSupervisor::new(CancellationToken::new());
    let store = AgeVaultAnchorStore::new(Arc::clone(&vault), supervisor);

    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let vault_for_holder = Arc::clone(&vault);
    let holder = std::thread::spawn(move || {
        let _guard = vault_for_holder.write().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        held_tx.send(()).unwrap();
    });

    let result = store.get_sync_bounded(
        AnchorSubsystem::SubagentTranscript,
        b"whatever",
        Duration::from_secs(2),
    );
    assert!(
        result.is_ok(),
        "a bound long enough to outlast contention must still succeed"
    );

    held_rx.recv().unwrap();
    holder.join().unwrap();
}

fn sample_anchor(count: u64) -> Anchor {
    let key = zeph_common::hash_chain::ChainKey::new([2u8; 32]);
    let base = zeph_common::hash_chain::genesis(&key, "d", b"f", 0);
    let head = zeph_common::hash_chain::chain_next(&key, &base, b"c");
    Anchor::new(0, count, head)
}

#[test]
fn plan_orphan_action_stamps_on_first_observation() {
    assert_eq!(plan_orphan_action(None, 1_000), OrphanAction::Stamp);
}

#[test]
fn plan_orphan_action_boundary_grace_minus_one_within_grace_at_grace_reaps() {
    let since = 1_000u64;
    assert_eq!(
        plan_orphan_action(Some(since), since + ORPHAN_REAP_GRACE_MS - 1),
        OrphanAction::WithinGrace
    );
    assert_eq!(
        plan_orphan_action(Some(since), since + ORPHAN_REAP_GRACE_MS),
        OrphanAction::Reap
    );
}

#[test]
fn plan_orphan_action_saturates_on_clock_skew_instead_of_reaping() {
    let since = 1_000u64;
    assert_eq!(
        plan_orphan_action(Some(since), since - 1),
        OrphanAction::WithinGrace,
        "now < orphaned_since must never underflow or reap"
    );
}

/// Write a raw anchor secret directly into the vault, bypassing the async `AnchorStore`
/// trait (tests operate on the synchronous `AgeVaultProvider` directly).
fn write_anchor(
    vault: &Arc<StdRwLock<AgeVaultProvider>>,
    subsystem: AnchorSubsystem,
    file_id: &[u8],
    anchor: &Anchor,
) {
    let mut guard = vault.write().unwrap();
    let key = zeph_common::anchor::anchor_key(subsystem, file_id);
    let json = serde_json::to_string(anchor).unwrap();
    guard.set_secret_mut(key, json, true).unwrap();
    guard.save().unwrap();
}

fn read_anchor(
    vault: &Arc<StdRwLock<AgeVaultProvider>>,
    subsystem: AnchorSubsystem,
    file_id: &[u8],
) -> Option<Anchor> {
    let guard = vault.read().unwrap();
    let key = zeph_common::anchor::anchor_key(subsystem, file_id);
    guard.get(&key).map(|v| serde_json::from_str(v).unwrap())
}

/// Issue #6462 two-phase regression: an orphan is stamped, not reaped, on the sweep that
/// first observes its file absent; only a later sweep — after the grace window has fully
/// elapsed — hard-deletes it.
#[test]
fn sweep_stamps_then_reaps_orphan_transcript_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let vault = test_vault(dir.path());
    let transcript_dir = dir.path().join("transcripts");
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&transcript_dir).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();
    write_anchor(
        &vault,
        AnchorSubsystem::SubagentTranscript,
        b"gone",
        &sample_anchor(1),
    );

    let t0 = 1_000_000u64;
    let first = run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, t0).unwrap();
    assert_eq!(first.orphans_stamped, 1, "first sweep must stamp, not reap");
    assert_eq!(first.orphans_reaped, 0);
    assert_eq!(
        vault.read().unwrap().list_keys().len(),
        1,
        "anchor must survive the first sweep"
    );
    let stamped = read_anchor(&vault, AnchorSubsystem::SubagentTranscript, b"gone").unwrap();
    assert_eq!(stamped.orphaned_since, Some(t0));

    let after_grace = t0 + ORPHAN_REAP_GRACE_MS;
    let second =
        run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, after_grace).unwrap();
    assert_eq!(
        second.orphans_reaped, 1,
        "second sweep past grace must reap"
    );
    assert_eq!(vault.read().unwrap().list_keys(), [] as [&str; 0]);
}

/// #6463: mirrors the transcript two-phase test for `AnchorSubsystem::SessionLog`, and
/// confirms a sibling *legitimate* session's anchor is untouched throughout — the orphan
/// reap of one identity must never cause a false read-time tamper signal on another.
#[test]
fn sweep_stamps_then_reaps_orphan_session_log_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let vault = test_vault(dir.path());
    let transcript_dir = dir.path().join("transcripts");
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&transcript_dir).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();

    // A legitimate, still-live session — must never be affected by the orphan below.
    std::fs::create_dir_all(zeph_session::session_dir(&sessions_dir, "legit")).unwrap();
    write_anchor(
        &vault,
        AnchorSubsystem::SessionLog,
        b"legit",
        &sample_anchor(1),
    );

    // The orphan: no backing session directory at all.
    write_anchor(
        &vault,
        AnchorSubsystem::SessionLog,
        b"gone",
        &sample_anchor(1),
    );

    let t0 = 2_000_000u64;
    let first = run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, t0).unwrap();
    assert_eq!(first.orphans_stamped, 1);
    assert_eq!(first.orphans_reaped, 0);
    assert!(
        read_anchor(&vault, AnchorSubsystem::SessionLog, b"gone")
            .unwrap()
            .orphaned_since
            .is_some()
    );
    assert!(
        read_anchor(&vault, AnchorSubsystem::SessionLog, b"legit")
            .unwrap()
            .orphaned_since
            .is_none(),
        "a live sibling session must never be stamped"
    );

    let after_grace = t0 + ORPHAN_REAP_GRACE_MS;
    let second =
        run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, after_grace).unwrap();
    assert_eq!(second.orphans_reaped, 1);
    assert!(
        read_anchor(&vault, AnchorSubsystem::SessionLog, b"gone").is_none(),
        "the orphan must be gone"
    );
    assert!(
        read_anchor(&vault, AnchorSubsystem::SessionLog, b"legit").is_some(),
        "the legitimate session's anchor must survive, undisturbed"
    );
}

/// Self-heal: if the backing file reappears before the grace window elapses,
/// `orphaned_since` is cleared and the anchor is never reaped.
#[test]
fn sweep_self_heals_when_orphaned_file_reappears_before_grace_elapses() {
    let dir = tempfile::tempdir().unwrap();
    let vault = test_vault(dir.path());
    let transcript_dir = dir.path().join("transcripts");
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&transcript_dir).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();
    write_anchor(
        &vault,
        AnchorSubsystem::SubagentTranscript,
        b"flaky",
        &sample_anchor(1),
    );

    let t0 = 1_000_000u64;
    let first = run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, t0).unwrap();
    assert_eq!(first.orphans_stamped, 1);

    // The file reappears (e.g. a concurrent re-finalize) before the grace window elapses.
    std::fs::write(transcript_dir.join("flaky.jsonl"), b"").unwrap();
    let heal_time = t0 + 1;
    let second = run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, heal_time).unwrap();
    assert_eq!(second.orphans_cleared, 1);
    assert_eq!(second.orphans_reaped, 0);
    let healed = read_anchor(&vault, AnchorSubsystem::SubagentTranscript, b"flaky").unwrap();
    assert_eq!(
        healed.orphaned_since, None,
        "self-heal must clear the stamp"
    );

    // Even long past what would have been the original grace deadline, the anchor survives
    // while the file stays present — but this alone doesn't prove the clock *reset* (a file
    // that still exists is never reaped regardless of any stamp). Prove the reset directly:
    // delete the file again, at a time already past the ORIGINAL (t0-based) grace deadline,
    // and confirm the sweep stamps a *fresh* `orphaned_since` instead of reaping immediately
    // off the stale t0 clock.
    let far_future = t0 + ORPHAN_REAP_GRACE_MS * 10;
    let third = run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, far_future).unwrap();
    assert_eq!(third.orphans_reaped, 0);
    assert!(
        vault
            .read()
            .unwrap()
            .list_keys()
            .contains(&"ZEPH_HISTORY_ANCHOR_SUBAGENT_flaky")
    );

    std::fs::remove_file(transcript_dir.join("flaky.jsonl")).unwrap();
    let re_orphan_time = far_future + 1;
    let fourth =
        run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, re_orphan_time).unwrap();
    assert_eq!(
        fourth.orphans_stamped, 1,
        "a fresh absence must be stamped again, not treated as already-expired leftover \
         from the pre-heal clock"
    );
    assert_eq!(
        fourth.orphans_reaped, 0,
        "must not reap immediately — if the clock had merely paused instead of resetting, \
         this sweep (already well past t0 + GRACE) would incorrectly reap right away"
    );
    let re_stamped = read_anchor(&vault, AnchorSubsystem::SubagentTranscript, b"flaky").unwrap();
    assert_eq!(
        re_stamped.orphaned_since,
        Some(re_orphan_time),
        "orphaned_since must restart from the new absence time, not resume counting from t0"
    );

    // The new clock must independently reach its own grace deadline.
    let past_new_grace = re_orphan_time + ORPHAN_REAP_GRACE_MS;
    let fifth =
        run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, past_new_grace).unwrap();
    assert_eq!(fifth.orphans_reaped, 1);
    assert_eq!(vault.read().unwrap().list_keys(), [] as [&str; 0]);
}

/// N-1 vs N boundary: one millisecond short of the grace window must not reap; reaching (or
/// exceeding) it must.
#[test]
fn sweep_orphan_reap_boundary_grace_minus_one_not_reaped_grace_reaped() {
    let dir = tempfile::tempdir().unwrap();
    let vault = test_vault(dir.path());
    let transcript_dir = dir.path().join("transcripts");
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&transcript_dir).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();
    write_anchor(
        &vault,
        AnchorSubsystem::SubagentTranscript,
        b"gone",
        &sample_anchor(1),
    );

    let t0 = 1_000_000u64;
    run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, t0).unwrap();

    let just_under = run_anchor_sweep(
        &vault,
        &transcript_dir,
        &sessions_dir,
        512,
        t0 + ORPHAN_REAP_GRACE_MS - 1,
    )
    .unwrap();
    assert_eq!(
        just_under.orphans_reaped, 0,
        "must not reap before the grace window elapses"
    );
    assert_eq!(vault.read().unwrap().list_keys().len(), 1);

    let at_grace = run_anchor_sweep(
        &vault,
        &transcript_dir,
        &sessions_dir,
        512,
        t0 + ORPHAN_REAP_GRACE_MS,
    )
    .unwrap();
    assert_eq!(
        at_grace.orphans_reaped, 1,
        "must reap once the grace window is reached"
    );
    assert_eq!(vault.read().unwrap().list_keys(), [] as [&str; 0]);
}

/// Clock skew: a backward clock jump (`now` older than the recorded `orphaned_since`) must
/// never panic or underflow, and must fail safe toward keeping the anchor.
#[test]
fn sweep_orphan_reap_saturates_instead_of_underflowing_on_clock_skew() {
    let dir = tempfile::tempdir().unwrap();
    let vault = test_vault(dir.path());
    let transcript_dir = dir.path().join("transcripts");
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&transcript_dir).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();
    write_anchor(
        &vault,
        AnchorSubsystem::SubagentTranscript,
        b"gone",
        &sample_anchor(1),
    );

    let t0 = 1_000_000u64;
    run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, t0).unwrap();

    // Clock jumps backward relative to the stamped `orphaned_since`.
    let report = run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, t0 - 1).unwrap();
    assert_eq!(
        report.orphans_reaped, 0,
        "must fail safe, never reap on a clock regression"
    );
    assert_eq!(vault.read().unwrap().list_keys().len(), 1);
}

#[test]
fn sweep_keeps_anchor_whose_file_exists() {
    let dir = tempfile::tempdir().unwrap();
    let vault = test_vault(dir.path());
    let transcript_dir = dir.path().join("transcripts");
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&transcript_dir).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::write(transcript_dir.join("alive.jsonl"), b"").unwrap();

    {
        let mut guard = vault.write().unwrap();
        let key = zeph_common::anchor::anchor_key(AnchorSubsystem::SubagentTranscript, b"alive");
        let json = serde_json::to_string(&sample_anchor(1)).unwrap();
        guard.set_secret_mut(key, json, true).unwrap();
        guard.save().unwrap();
    }

    let report = run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 512, 1_000_000).unwrap();
    assert_eq!(report.orphans_reaped, 0);
    assert_eq!(vault.read().unwrap().list_keys().len(), 1);
}

/// S3 regression: eviction must order by the anchor-embedded `written_at`, never by
/// filesystem mtime (attacker-writable).
#[test]
fn sweep_caps_session_anchors_by_embedded_written_at_not_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let vault = test_vault(dir.path());
    let transcript_dir = dir.path().join("transcripts");
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&transcript_dir).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();

    // Three sessions, each with a session directory on disk (so none are orphans) and an
    // anchor whose `written_at` we control directly (bypassing wall-clock timing).
    // Directories are deliberately created in the OPPOSITE order of `written_at`
    // ("s-new" first, "s-old" last), so filesystem mtime order is inverted relative to
    // anchor-content order — simulating an attacker who manipulates mtime (or simply the
    // natural case of a session directory touched more recently than its anchor's last
    // `written_at`). If eviction used mtime, it would wrongly evict "s-new" or "s-mid"
    // instead of the true oldest, "s-old".
    let mut anchors_by_name = Vec::new();
    for (name, written_at) in [("s-new", 300u64), ("s-mid", 200), ("s-old", 100)] {
        let session_path = zeph_session::session_dir(&sessions_dir, name);
        std::fs::create_dir_all(&session_path).unwrap();
        let mut anchor = sample_anchor(1);
        anchor.written_at = written_at;
        anchors_by_name.push((name, anchor));
    }

    {
        let mut guard = vault.write().unwrap();
        for (name, anchor) in &anchors_by_name {
            let key = zeph_common::anchor::anchor_key(AnchorSubsystem::SessionLog, name.as_bytes());
            let json = serde_json::to_string(anchor).unwrap();
            guard.set_secret_mut(key, json, true).unwrap();
        }
        guard.save().unwrap();
    }

    // Cap at 2: must evict "s-old" (written_at=100), the true oldest by anchor content —
    // NOT whichever mtime manipulation would suggest.
    let report = run_anchor_sweep(&vault, &transcript_dir, &sessions_dir, 2, 1_000_000).unwrap();
    assert_eq!(report.evicted_for_cap, 1);

    let remaining_keys: Vec<String> = vault
        .read()
        .unwrap()
        .list_keys()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let old_key = zeph_common::anchor::anchor_key(AnchorSubsystem::SessionLog, b"s-old");
    let mid_key = zeph_common::anchor::anchor_key(AnchorSubsystem::SessionLog, b"s-mid");
    let new_key = zeph_common::anchor::anchor_key(AnchorSubsystem::SessionLog, b"s-new");
    assert!(
        !remaining_keys.contains(&old_key),
        "the true oldest must be evicted"
    );
    assert!(remaining_keys.contains(&mid_key));
    assert!(remaining_keys.contains(&new_key));
}

#[test]
fn grandfather_set_round_trips_and_merges() {
    let a = zeph_durable::ExecutionId::new();
    let b = zeph_durable::ExecutionId::new();
    let rendered = render_grandfather_set("", &HashSet::from([a]));
    let parsed = parse_grandfather_set(&rendered);
    assert!(parsed.contains(&a));

    // Merging must be additive — an existing id is never dropped.
    let rendered2 = render_grandfather_set(&rendered, &HashSet::from([b]));
    let parsed2 = parse_grandfather_set(&rendered2);
    assert!(parsed2.contains(&a));
    assert!(parsed2.contains(&b));
}
