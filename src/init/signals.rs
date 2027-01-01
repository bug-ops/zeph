// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which thread of `zeph init` receives a stop signal.
//!
//! A stop signal handled on the thread of a prompt interrupts the prompt's read, and the prompt
//! library then resets the terminal. After a suspension that is a write from the background, for
//! which the kernel stops the process with `SIGTTOU` instead of letting it end (#7587). The
//! wizard therefore blocks `SIGTERM` and `SIGHUP` on its thread: another thread takes them, and
//! the stop watcher ends the process.

use std::mem::DropGuard;

use nix::sys::signal::{SigSet, SigmaskHow, Signal};

/// Blocks or unblocks (`how`) the stop signals on the calling thread until the returned guard is
/// dropped, which restores the previous mask.
///
/// A child process inherits the mask of the thread that spawns it, so the wizard unblocks them
/// around the children it starts.
///
/// # Errors
///
/// Returns the error of `pthread_sigmask`.
pub(super) fn mask_stop_signals(
    how: SigmaskHow,
) -> nix::Result<DropGuard<SigSet, impl FnOnce(SigSet)>> {
    let mut stop = SigSet::empty();
    stop.add(Signal::SIGTERM);
    stop.add(Signal::SIGHUP);
    let previous = stop.thread_swap_mask(how)?;
    Ok(DropGuard::new(previous, |previous: SigSet| {
        if let Err(e) = previous.thread_set_mask() {
            tracing::debug!(error = %e, "signal mask not restored");
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocked() -> [bool; 2] {
        let mask = SigSet::thread_get_mask().expect("read the signal mask");
        [Signal::SIGTERM, Signal::SIGHUP].map(|signal| mask.contains(signal))
    }

    #[test]
    fn a_mask_change_lasts_as_long_as_its_guard() {
        assert_eq!(blocked(), [false, false]);
        {
            let _blocked = mask_stop_signals(SigmaskHow::SIG_BLOCK).expect("block");
            assert_eq!(blocked(), [true, true]);
            {
                let _unblocked = mask_stop_signals(SigmaskHow::SIG_UNBLOCK).expect("unblock");
                assert_eq!(blocked(), [false, false]);
            }
            assert_eq!(blocked(), [true, true]);
        }
        assert_eq!(blocked(), [false, false]);
    }
}
