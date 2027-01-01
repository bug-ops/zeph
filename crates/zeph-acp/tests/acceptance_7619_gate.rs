// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acceptance tests for #7619: `AcpPermissionGate` enforces the auto-approve level while deny
//! rules and cached rejections apply at every level.

mod gate_common;

use gate_common::{Call, Gate, LEVELS, on_local_set};
use zeph_config::AcpAutoApproveLevel::{AutoEdit, FullAuto, Suggest};

#[tokio::test(flavor = "current_thread")]
async fn check_permission_level_decides_which_calls_skip_the_prompt() {
    on_local_set(async {
        // (call, prompts at suggest, auto-edit, full-auto)
        for (call, prompts) in [
            (Call::write(), [1, 0, 0]),
            (Call::shell("git status", &[]), [1, 1, 0]),
            (Call::input("yes\n"), [1, 1, 0]),
        ] {
            for (level, expected) in LEVELS.into_iter().zip(prompts) {
                let gate = Gate::new("", level).await;
                assert!(gate.check(&call).await, "{call:?} at {level:?}");
                assert_eq!(gate.prompts(), expected, "{call:?} at {level:?}");
            }
        }
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn check_permission_denied_name_is_refused_at_every_level() {
    let rules = [
        "[tools.bash.patterns]\nrm = \"deny\"\n",
        "[tools.rm.patterns]\nrm = \"deny\"\n",
        "[tools]\nrm = \"deny\"\n",
    ];
    on_local_set(async {
        for rule in rules {
            for call in [
                Call::shell("rm y", &[]),
                Call::shell("cd x && rm y", &[]),
                Call::shell("bash", &["-lc", "rm y"]),
                Call::shell("env FOO=1 rm y", &[]),
                Call::input("rm y\n"),
            ] {
                for level in LEVELS {
                    let gate = Gate::new(rule, level).await;
                    assert!(!gate.check(&call).await, "{rule:?} {call:?} at {level:?}");
                    assert_eq!(gate.prompts(), 0, "{rule:?} {call:?} at {level:?}");
                }
            }
        }
        for level in LEVELS {
            let gate = Gate::new("[tools]\nwrite_file = \"deny\"\n", level).await;
            assert!(!gate.check(&Call::write()).await, "{level:?}");
            assert_eq!(gate.prompts(), 0, "{level:?}");
        }
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn check_permission_bash_stdin_deny_refuses_terminal_input() {
    on_local_set(async {
        for level in LEVELS {
            let gate = Gate::new("[tools]\nbash_stdin = \"deny\"\n", level).await;
            assert!(!gate.check(&Call::input("yes\n")).await, "{level:?}");
            assert_eq!(gate.prompts(), 0, "{level:?}");
        }
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn check_permission_bash_default_deny_needs_an_allow_for_every_name() {
    let default_deny = "[tools.bash]\ndefault = \"deny\"\n[tools.bash.patterns]\ngit = \"allow\"\n";
    on_local_set(async {
        for (level, prompts) in LEVELS.into_iter().zip([1, 1, 0]) {
            for refused in [
                Call::shell("curl x", &[]),
                Call::shell("git status && curl x", &[]),
                Call::shell("eval \"$X\"", &[]),
            ] {
                let gate = Gate::new(default_deny, level).await;
                assert!(!gate.check(&refused).await, "{refused:?} at {level:?}");
                assert_eq!(gate.prompts(), 0, "{refused:?} at {level:?}");
            }
            let gate = Gate::new(default_deny, level).await;
            assert!(
                gate.check(&Call::shell("git status", &[])).await,
                "{level:?}"
            );
            assert_eq!(gate.prompts(), prompts, "{level:?}");
        }
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn check_permission_unreadable_text_with_deny_rules_asks_or_refuses() {
    // The stored allow for the title is not applied to text that cannot be analysed.
    let rules = "[tools]\neval = \"allow\"\n[tools.bash.patterns]\nrm = \"deny\"\n";
    on_local_set(async {
        let call = Call::shell("eval \"$X\"", &[]);
        for level in [Suggest, AutoEdit] {
            let gate = Gate::new(rules, level).await;
            assert!(gate.check(&call).await, "{level:?}");
            assert_eq!(gate.prompts(), 1, "{level:?}");
        }
        let gate = Gate::new(rules, FullAuto).await;
        assert!(!gate.check(&call).await);
        assert_eq!(gate.prompts(), 0);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn check_permission_reads_the_current_level_and_caches_no_auto_approval() {
    on_local_set(async {
        let gate = Gate::answering("", Suggest, "allow_once").await;
        let call = Call::shell("git status", &[]);
        gate.set_level(FullAuto);
        assert!(gate.check(&call).await);
        assert_eq!(gate.prompts(), 0);
        gate.set_level(Suggest);
        assert!(gate.check(&call).await);
        assert_eq!(gate.prompts(), 1, "an auto-approval must not be remembered");
        assert_eq!(
            gate.stored_rules(),
            "",
            "an auto-approval must not be persisted"
        );

        let gate = Gate::answering("", Suggest, "reject_always").await;
        let push = Call::shell("git push", &[]);
        assert!(!gate.check(&push).await);
        gate.set_level(FullAuto);
        assert!(!gate.check(&push).await, "a cached rejection holds");
        assert_eq!(gate.prompts(), 1);
    })
    .await;
}
