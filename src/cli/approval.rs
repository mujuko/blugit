//! Ask the host operator whether a device may register.
use super::{ATTENTION, BOLD};
use crate::protocol::{APPROVAL_TIMEOUT, EnrollmentNotice, Notify};
use anyhow::{Context, Result};
use std::{
    io::{self, IsTerminal},
    path::Path,
    sync::{Arc, Mutex},
};

// Keep the cancelled prompt until its line has been consumed. A delayed "y"
// for a disconnected guest must never approve the next guest.
#[derive(Default)]
enum ApprovalInput {
    #[default]
    Idle,
    Prompt(tokio::sync::oneshot::Sender<bool>),
    Clear(EnrollmentNotice),
    Closed,
}

/// Approval expires, so call back a host operator who is using another window.
/// Windows Terminal and most others turn this into a sound or a taskbar flash.
fn bell(terminal: bool) -> &'static str {
    if terminal { "\x07" } else { "" }
}

impl ApprovalInput {
    fn request(&mut self, notice: EnrollmentNotice, repository: &Path) {
        match self {
            Self::Closed => {
                anstream::eprintln!("Cannot approve registration: standard input is closed.");
            }
            Self::Idle => {
                let peer = notice.peer;
                anstream::eprintln!(
                    "\n{ATTENTION}!{ATTENTION:#} {BOLD}Registration requested{BOLD:#} from {:?} [{}]\n  Allow read/write access to {:?}? [y/N] ({}s)",
                    peer.name,
                    peer.short_id(),
                    repository,
                    APPROVAL_TIMEOUT.as_secs()
                );
                *self = Self::Prompt(notice.decision);
            }
            Self::Prompt(_) | Self::Clear(_) => {
                anstream::eprintln!("Previous request ended. Press Enter to show the new request.");
                *self = Self::Clear(notice);
            }
        }
    }

    fn answer(&mut self, line: &str, repository: &Path) {
        match std::mem::take(self) {
            Self::Prompt(decision) => {
                let _ = decision.send(line.trim().eq_ignore_ascii_case("y"));
            }
            Self::Clear(notice) if !notice.decision.is_closed() => self.request(notice, repository),
            _ => {}
        }
    }
}

pub fn approvals(repository: &Path) -> Result<Notify> {
    // A dedicated reader discards unsolicited lines and never blocks the runtime on shutdown.
    let input = Arc::new(Mutex::new(ApprovalInput::Idle));
    let reader = Arc::downgrade(&input);
    let path = repository.to_owned();
    std::thread::Builder::new()
        .name("blugit-approval".into())
        .spawn(move || {
            loop {
                let mut line = String::new();
                let read = io::stdin().read_line(&mut line);
                let Some(input) = reader.upgrade() else { break };
                let mut input = input.lock().unwrap();
                if !matches!(read, Ok(n) if n > 0) {
                    *input = ApprovalInput::Closed;
                    break;
                }
                input.answer(&line, &path);
            }
        })
        .context("start approval input reader")?;
    let path = repository.to_owned();
    Ok(Arc::new(move |notice| {
        eprint!("{}", bell(io::stderr().is_terminal()));
        input.lock().unwrap().request(notice, &path)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_yes_after_a_disconnect_is_discarded() {
        let make_request = || {
            let (decision, answer) = tokio::sync::oneshot::channel();
            let notice = EnrollmentNotice {
                peer: crate::test_support::peer("Guest", 1),
                decision,
            };
            (notice, answer)
        };
        let repo = Path::new("demo.git");
        let mut input = ApprovalInput::Idle;
        let (first, answer) = make_request();
        input.request(first, repo);
        drop(answer);
        let (second, mut answer) = make_request();
        input.request(second, repo);
        input.answer("y\n", repo);
        assert_eq!(
            answer.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        input.answer("\n", repo);
        assert!(!answer.try_recv().unwrap());
    }

    #[test]
    fn approval_bell_never_reaches_redirected_output() {
        assert_eq!(bell(true), "\x07");
        assert_eq!(bell(false), "");
    }
}
