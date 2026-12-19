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
const MAX_CONNECTIONS: usize = 16;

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

/// Accepts guests, and listens again whenever Bluetooth has been unavailable.
/// Established sessions are independent of the listener and keep running.
struct Reception<L> {
    listener: L,
    backoff: Backoff,
    /// The failure that has already been shown to the user.
    reported: Option<String>,
}
impl<L: Acceptor> Reception<L> {
    fn new(listener: L) -> Self {
        Self {
            listener,
            backoff: Backoff::new(),
            reported: None,
        }
    }
    /// Can be dropped while it waits; the next call continues from there.
    async fn next_guest(&mut self) -> Connection {
        loop {
            if let Some(retry) = self.backoff.retry {
                tokio::time::sleep_until(retry).await;
                if let Err(error) = self.listener.reopen().await {
                    self.failed(&error);
                    continue;
                }
                self.backoff.reopened();
                self.reported = None;
            }
            match self.listener.accept().await {
                Ok(stream) => return stream,
                Err(error) => self.failed(&error),
            }
        }
    }
    fn failed(&mut self, error: &anyhow::Error) {
        let reason = format!("{error:#}");
        if self.reported.as_ref() != Some(&reason) {
            eprintln!(
                "Cannot accept connections: {reason}\
                 \n  Sharing resumes when Bluetooth is available again. Press Ctrl+C to stop."
            );
            self.reported = Some(reason);
        }
        self.backoff.failed();
    }
}

type Sessions = JoinSet<Result<()>>;

fn admit(
    stream: Connection,
    sessions: &mut Sessions,
    host: &Arc<Host>,
    shutdown: &watch::Receiver<Shutdown>,
) {
    if sessions.len() >= MAX_CONNECTIONS {
        eprintln!("Connection limit reached; try again later");
        return;
    }
    let (host, shutdown) = (host.clone(), shutdown.clone());
    sessions.spawn(async move { host.handle(stream, shutdown).await });
}

pub async fn run<L: Acceptor>(
    listener: L,
    host: Arc<Host>,
    mut shutdown: watch::Receiver<Shutdown>,
) -> Result<()> {
    let mut reception = Reception::new(listener);
    let mut sessions = Sessions::new();
    while *shutdown.borrow() == Shutdown::Running {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() {
                    sessions.abort_all();
                    break;
                }
            }
            result = sessions.join_next(), if !sessions.is_empty() => report(result),
            stream = reception.next_guest() => admit(stream, &mut sessions, &host, &shutdown),
        }
    }
    // Dropping the listener refuses new sessions while established Git drains.
    drop(reception);
    eprintln!(
        "Sharing stopped; waiting for {} connection(s). Press Ctrl+C again to abort.",
        sessions.len()
    );
    while !sessions.is_empty() {
        if *shutdown.borrow() == Shutdown::Abort {
            sessions.abort_all();
        }
        tokio::select! {
            result = sessions.join_next() => report(result),
            changed = shutdown.changed() => {
                if changed.is_err() {
                    sessions.abort_all();
                }
            }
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
    /// A host that nobody registers with.
    fn quiet_host(directory: &std::path::Path) -> Result<Arc<Host>> {
        let repo = directory.join("repo");
        std::fs::create_dir(&repo)?;
        let device = Device::open(directory.join("state"), None)?;
        let share = ShareStore::register(device.root().into(), &repo)?;
        Ok(Arc::new(Host::new(device, share, Arc::new(|_| {}))))
    }
    #[tokio::test(start_paused = true)]
    async fn a_guest_beyond_the_connection_limit_is_turned_away() -> Result<()> {
        use tokio::io::AsyncReadExt;
        let d = tempfile::tempdir()?;
        let (guests, accepted) = mpsc::channel(1);
        let (reopened, _) = mpsc::unbounded_channel();
        let (stop, shutdown) = watch::channel(Shutdown::Running);
        let listener = Flaky {
            guests: accepted,
            reopened,
            attempts: 0,
        };
        let running = tokio::spawn(run(listener, quiet_host(d.path())?, shutdown));
        let mut streams = Vec::new();
        for _ in 0..=MAX_CONNECTIONS {
            let (guest, stream) = tokio::io::duplex(64);
            assert!(guests.send(Ok(Box::new(stream))).await.is_ok());
            streams.push(guest);
        }
        let mut excess = streams.pop().context("no streams")?;
        assert_eq!(excess.read(&mut [0]).await?, 0);
        for admitted in &mut streams {
            let mut byte = [0];
            let closed = tokio::time::timeout(Duration::from_millis(10), admitted.read(&mut byte));
            assert!(closed.await.is_err());
        }
        stop.send(Shutdown::Drain)?;
        running.await??;
        Ok(())
    }
    #[tokio::test]
    async fn idle_host_stops_without_waiting_for_an_accept() -> Result<()> {
        let d = tempfile::tempdir()?;
        let (tx, rx) = watch::channel(Shutdown::Running);
        let running = tokio::spawn(run(Empty, quiet_host(d.path())?, rx));
        tx.send(Shutdown::Drain)?;
        tokio::time::timeout(std::time::Duration::from_secs(1), running).await???;
        Ok(())
    }
}
