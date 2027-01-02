// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Holdout for #7619: further spellings and rules at the permission gate.

mod gate_common;

use gate_common::{Call, Gate, LEVELS, on_local_set};
use zeph_config::AcpAutoApproveLevel::{AutoEdit, FullAuto, Suggest};

const DENY_RM: &str = "[tools.bash.patterns]\nrm = \"deny\"\n";

#[tokio::test(flavor = "current_thread")]
async fn check_permission_other_spellings_of_a_denied_name_are_refused() {
    on_local_set(async {
        for call in [
            Call::shell("sudo -u bob rm y", &[]),
            Call::shell("RM y", &[]),
            Call::shell("if true; then rm y; fi", &[]),
            Call::shell("find . -exec rm {} +", &[]),
            Call::shell("timeout -s KILL 5 bash -c 'rm y'", &[]),
        ] {
            for level in LEVELS {
                let gate = Gate::new(DENY_RM, level).await;
                assert!(!gate.check(&call).await, "{call:?} at {level:?}");
                assert_eq!(gate.prompts(), 0, "{call:?} at {level:?}");
            }
        }

        let gate = Gate::answering(DENY_RM, Suggest, "allow_always").await;
        let call = Call::shell("fish -c 'echo hi'", &[]);
        assert!(gate.check(&call).await);
        assert!(gate.check(&call).await);
        assert_eq!(gate.prompts(), 1, "the grant for the exact text holds");
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn check_permission_tool_level_bash_deny_refuses_every_shell_call() {
    on_local_set(async {
        for level in LEVELS {
            let gate = Gate::new("[tools]\nbash = \"deny\"\n", level).await;
            assert!(!gate.check(&Call::shell("ls", &[])).await, "{level:?}");
            assert_eq!(gate.prompts(), 0, "{level:?}");
        }
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn check_permission_blocklisted_terminal_input_is_refused_only_under_full_auto() {
    on_local_set(async {
        let call = Call::input("rm -rf /\n");
        for level in [Suggest, AutoEdit] {
            let gate = Gate::new("", level).await;
            assert!(gate.check(&call).await, "{level:?}");
            assert_eq!(gate.prompts(), 1, "{level:?}");
        }
        let gate = Gate::new("", FullAuto).await;
        assert!(!gate.check(&call).await);
        assert_eq!(gate.prompts(), 0);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn check_permission_lowering_the_level_restores_the_prompt_for_writes() {
    on_local_set(async {
        let gate = Gate::new("", AutoEdit).await;
        assert!(gate.check(&Call::write()).await);
        assert_eq!(gate.prompts(), 0);
        gate.set_level(Suggest);
        assert!(gate.check(&Call::write()).await);
        assert_eq!(gate.prompts(), 1);
        assert_eq!(gate.stored_rules(), "");
    })
    .await;
}
