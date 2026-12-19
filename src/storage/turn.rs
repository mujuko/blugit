//! Two devices can hold only one RFCOMM connection per channel between them, so
//! blugit processes on a guest take turns in talking to the same host.
use super::FileLock;
use crate::endpoint::Address;
use anyhow::{Result, ensure};
use std::{path::Path, time::Duration};
use tokio::time::Instant;

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const NOTICE_INTERVAL: Duration = Duration::from_secs(30);
/// A Git hook that contacts the host its own command is already talking to would
/// otherwise wait for itself forever.
const TURN_TIMEOUT: Duration = Duration::from_secs(600);

/// Held until the connection to the host is closed. A crashed process gives it up.
pub(crate) struct Turn {
    _lock: FileLock,
}
impl Turn {
    pub async fn wait(root: &Path, host: Address, mut notice: impl FnMut()) -> Result<Self> {
        let path = root
            .join("turns")
            .join(format!("{}.lock", hex::encode(host.0)));
        let start = Instant::now();
        let mut next_notice = start;
        loop {
            if let Some(_lock) = FileLock::try_acquire(&path)? {
                return Ok(Self { _lock });
            }
            ensure!(
                start.elapsed() < TURN_TIMEOUT,
                "another blugit operation with this host is still running after {} minutes; try again when it has finished",
                TURN_TIMEOUT.as_secs() / 60
            );
            if Instant::now() >= next_notice {
                notice();
                next_notice += NOTICE_INTERVAL;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn turns_are_per_host_and_waiting_is_announced_and_bounded() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let host = "AA:BB:CC:DD:EE:FF".parse()?;
        let other = "11:22:33:44:55:66".parse()?;
        let quiet = || panic!("nothing to wait for");
        let first = Turn::wait(dir.path(), host, quiet).await?;
        let _unrelated = Turn::wait(dir.path(), other, quiet).await?;
        let start = Instant::now();
        let mut notices = Vec::new();
        let error = Turn::wait(dir.path(), host, || notices.push(start.elapsed().as_secs()))
            .await
            .err()
            .expect("two operations used one host");
        assert!(error.to_string().contains("after 10 minutes"), "{error:#}");
        assert_eq!(notices, (0..600).step_by(30).collect::<Vec<_>>());
        let release = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(first);
        };
        let start = Instant::now();
        let (second, ()) = tokio::join!(Turn::wait(dir.path(), host, || {}), release);
        second?;
        assert_eq!(start.elapsed().as_secs(), 5);
        Ok(())
    }
}
