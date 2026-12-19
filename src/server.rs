//! Bounded session management and graceful stop; no CLI or OS signal handling.
use crate::{
    platform::{Acceptor, Connection},
    protocol,
    storage::{Device, ShareStore},
};
use anyhow::{Context, Result};
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinSet, time::Instant};

const REOPEN_DELAY: Duration = Duration::from_secs(2);
const MAX_REOPEN_DELAY: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shutdown {
    Running,
    Drain,
    Abort,
}
pub struct Host {
    auth: protocol::Server,
    device: Device,
    share: ShareStore,
}
impl Host {
    pub fn new(device: Device, share: ShareStore, notify: protocol::Notify) -> Self {
        Self {
            auth: protocol::Server::new(device.clone(), share.clone(), notify),
            device,
            share,
        }
    }
    async fn handle(
        &self,
        stream: Connection,
        mut shutdown: watch::Receiver<Shutdown>,
    ) -> Result<()> {
        if *shutdown.borrow() != Shutdown::Running {
            return Ok(());
        }
        use tokio::io::AsyncBufReadExt;
        let mut stream = tokio::io::BufReader::new(stream);
        let ssh = tokio::select! {
            biased;
            _=shutdown.changed()=>return Ok(()),
            result=tokio::time::timeout(Duration::from_secs(15), stream.fill_buf())=> {
                result.context("initial protocol identification timed out")??.starts_with(b"S")
            }
        };
        if ssh {
            crate::ssh::serve(Box::new(stream), &self.device, self.share.clone(), shutdown).await?;
        } else {
            let peer = tokio::select! {
                biased;
                _=shutdown.changed()=>return Ok(()),
                result=self.auth.accept(Box::new(stream))=>result?,
            };
            eprintln!("Registered {:?} [{}].", peer.name, peer.short_id());
        }
        Ok(())
    }
}

/// Waits between attempts to listen again. The delay starts over only after the
/// listener has stayed usable, so a flapping radio is not retried in a tight loop.
struct Backoff {
    delay: Duration,
    opened: Instant,
    /// When to try again; `None` while the listener is usable.
    retry: Option<Instant>,
}
impl Backoff {
    fn new() -> Self {
        Self {
            delay: REOPEN_DELAY,
            opened: Instant::now(),
            retry: None,
        }
    }
    fn failed(&mut self) {
        if self.retry.is_none() && self.opened.elapsed() > MAX_REOPEN_DELAY {
            self.delay = REOPEN_DELAY;
        }
        self.retry = Some(Instant::now() + self.delay);
        self.delay = (self.delay * 2).min(MAX_REOPEN_DELAY);
    }
    fn reopened(&mut self) {
        self.opened = Instant::now();
        self.retry = None;
    }
}

/// The next guest, or `None` after the listener has been reopened.
async fn next_connection<L: Acceptor>(
    listener: &mut L,
    retry: Option<Instant>,
) -> Result<Option<Connection>> {
    let Some(retry) = retry else {
        return listener.accept().await.map(Some);
    };
    tokio::time::sleep_until(retry).await;
    listener.reopen().await?;
    Ok(None)
}

pub async fn run<L: Acceptor>(
    mut listener: L,
    host: Arc<Host>,
    mut shutdown: watch::Receiver<Shutdown>,
) -> Result<()> {
    let mut tasks = JoinSet::new();
    let mut backoff = Backoff::new();
    let mut reported = String::new();
    loop {
        if *shutdown.borrow() != Shutdown::Running {
            break;
        }
        tokio::select! {
            biased;
            changed=shutdown.changed()=>{if changed.is_err(){tasks.abort_all();break;}},
            result=tasks.join_next(),if !tasks.is_empty()=>report(result),
            connection=next_connection(&mut listener, backoff.retry)=>match connection {
                Ok(Some(stream)) if tasks.len()<16=>{let host=host.clone();let shutdown=shutdown.clone();tasks.spawn(async move{host.handle(stream,shutdown).await});},
                Ok(Some(_))=>eprintln!("Connection limit reached; try again later"),
                Ok(None)=>{backoff.reopened();reported.clear();},
                // Established sessions are independent of the listener and keep running.
                Err(error)=>{
                    let reason=format!("{error:#}");
                    if reason!=reported {
                        eprintln!("Cannot accept connections: {reason}\n  Sharing resumes when Bluetooth is available again. Press Ctrl+C to stop.");
                        reported=reason;
                    }
                    backoff.failed();
                },
            }
        }
    }
    // Dropping the listener refuses new sessions while established Git drains.
    drop(listener);
    eprintln!(
        "Sharing stopped; waiting for {} connection(s). Press Ctrl+C again to abort.",
        tasks.len()
    );
    while !tasks.is_empty() {
        if *shutdown.borrow() == Shutdown::Abort {
            tasks.abort_all();
        }
        tokio::select! {
            result=tasks.join_next()=>report(result),
            changed=shutdown.changed()=>{if changed.is_err(){tasks.abort_all();}},
        }
    }
    Ok(())
}
fn report(result: Option<Result<Result<()>, tokio::task::JoinError>>) {
    match result {
        Some(Ok(Err(error))) => eprintln!("Connection ended: {error:#}"),
        Some(Err(error)) if !error.is_cancelled() => eprintln!("Connection task failed: {error}"),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::{Channel, Endpoint};
    use anyhow::bail;
    use async_trait::async_trait;
    use tokio::sync::mpsc;
    struct Empty;
    #[async_trait]
    impl Acceptor for Empty {
        async fn accept(&mut self) -> Result<Connection> {
            std::future::pending().await
        }
        async fn reopen(&mut self) -> Result<()> {
            unreachable!("the listener never failed")
        }
    }
    /// Each accepted item is a guest or a radio failure. Reopening fails twice.
    struct Flaky {
        guests: mpsc::Receiver<Result<Connection>>,
        reopened: mpsc::UnboundedSender<(Instant, bool)>,
        attempts: usize,
    }
    #[async_trait]
    impl Acceptor for Flaky {
        async fn accept(&mut self) -> Result<Connection> {
            self.guests.recv().await.context("test ended")?
        }
        async fn reopen(&mut self) -> Result<()> {
            self.attempts += 1;
            let usable = self.attempts > 2;
            self.reopened.send((Instant::now(), usable))?;
            if !usable {
                bail!("Bluetooth is off");
            }
            Ok(())
        }
    }
    #[tokio::test(start_paused = true)]
    async fn radio_failure_keeps_active_sessions_and_sharing_resumes_without_a_restart()
    -> Result<()> {
        let d = tempfile::tempdir()?;
        let repo = d.path().join("repo");
        std::fs::create_dir(&repo)?;
        let device = Device::open(d.path().join("state"), None)?;
        let share = ShareStore::register(device.root().into(), &repo)?;
        let endpoint = Endpoint {
            address: "AA:BB:CC:DD:EE:FF".parse()?,
            channel: Channel::try_from(7)?,
            share: share.id(),
        };
        let (notify, mut notices) = mpsc::unbounded_channel();
        let host = Arc::new(Host::new(
            device,
            share,
            Arc::new(move |notice| {
                let _ = notify.send(notice.decision);
            }),
        ));
        let (guests, accepted) = mpsc::channel(1);
        let (reopened, mut attempts) = mpsc::unbounded_channel();
        let (stop, shutdown) = watch::channel(Shutdown::Running);
        let listener = Flaky {
            guests: accepted,
            reopened,
            attempts: 0,
        };
        let running = tokio::spawn(run(listener, host, shutdown));
        let join = |name: &str| -> Result<(Connection, _)> {
            let guest = Device::open(d.path().join(name), None)?;
            let (a, b) = tokio::io::duplex(4096);
            let endpoint = endpoint.clone();
            let session =
                tokio::spawn(async move { protocol::enroll(Box::new(b), &guest, &endpoint).await });
            Ok((Box::new(a), session))
        };
        let (stream, waiting) = join("first")?;
        assert!(guests.send(Ok(stream)).await.is_ok());
        let decision = notices.recv().await.context("no registration")?;
        let failed = Instant::now();
        assert!(
            guests
                .send(Err(anyhow::anyhow!("radio removed")))
                .await
                .is_ok()
        );
        for (delay, expected) in [(2, false), (6, false), (14, true)] {
            let (at, usable) = attempts.recv().await.context("did not reopen")?;
            assert_eq!(((at - failed).as_secs(), usable), (delay, expected));
        }
        // The session that was waiting during the failure completes normally.
        assert!(decision.send(true).is_ok());
        waiting.await??;
        let (stream, waiting) = join("second")?;
        assert!(guests.send(Ok(stream)).await.is_ok());
        let decision = notices.recv().await.context("sharing did not resume")?;
        assert!(decision.send(true).is_ok());
        waiting.await??;
        stop.send(Shutdown::Drain)?;
        running.await??;
        Ok(())
    }
    #[tokio::test(start_paused = true)]
    async fn reopening_backs_off_until_the_listener_has_stayed_usable() {
        let mut backoff = Backoff::new();
        let mut waits = Vec::new();
        for _ in 0..6 {
            backoff.failed();
            waits.push((backoff.retry.unwrap() - Instant::now()).as_secs());
            backoff.reopened();
        }
        assert_eq!(waits, [2, 4, 8, 16, 30, 30]);
        tokio::time::advance(Duration::from_secs(31)).await;
        backoff.failed();
        assert_eq!(backoff.retry.unwrap() - Instant::now(), REOPEN_DELAY);
    }
    #[tokio::test]
    async fn idle_host_stops_without_waiting_for_an_accept() -> Result<()> {
        let d = tempfile::tempdir()?;
        let repo = d.path().join("repo");
        std::fs::create_dir(&repo)?;
        let device = Device::open(d.path().join("state"), None)?;
        let share = ShareStore::register(device.root().into(), &repo)?;
        let host = Arc::new(Host::new(device, share, Arc::new(|_| {})));
        let (tx, rx) = watch::channel(Shutdown::Running);
        let running = tokio::spawn(run(Empty, host, rx));
        tx.send(Shutdown::Drain)?;
        tokio::time::timeout(std::time::Duration::from_secs(1), running).await???;
        Ok(())
    }
}
