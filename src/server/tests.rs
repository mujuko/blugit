use super::*;
use crate::{
    git::GitService,
    ssh,
    test_support::{Fixture, complete, join},
};
use anyhow::{bail, ensure};
use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};

/// The host answers registrations only through the returned decisions.
fn host(f: &Fixture) -> (Arc<Host>, mpsc::UnboundedReceiver<oneshot::Sender<bool>>) {
    let (notify, decisions) = mpsc::unbounded_channel();
    let notify = Arc::new(move |notice: protocol::EnrollmentNotice| {
        let _ = notify.send(notice.decision);
    });
    let host = Host::new(f.host.clone(), f.share.clone(), notify);
    (Arc::new(host), decisions)
}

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
async fn radio_failure_keeps_active_sessions_and_sharing_resumes_without_a_restart() -> Result<()> {
    let f = Fixture::new()?;
    let (host, mut decisions) = host(&f);
    let (guests, accepted) = mpsc::channel(1);
    let (reopened, mut attempts) = mpsc::unbounded_channel();
    let (stop, shutdown) = watch::channel(Shutdown::Running);
    let listener = Flaky {
        guests: accepted,
        reopened,
        attempts: 0,
    };
    let running = tokio::spawn(run(listener, host, shutdown));
    let register = |name: &str| -> Result<(Connection, _)> {
        let guest = f.another_guest(name)?;
        let (a, b) = tokio::io::duplex(4096);
        let endpoint = f.endpoint.clone();
        let session = tokio::spawn(async move { join(Box::new(b), &guest, &endpoint).await });
        Ok((Box::new(a), session))
    };
    let (stream, waiting) = register("first")?;
    assert!(guests.send(Ok(stream)).await.is_ok());
    let decision = decisions.recv().await.context("no registration")?;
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
    let (stream, waiting) = register("second")?;
    assert!(guests.send(Ok(stream)).await.is_ok());
    let decision = decisions.recv().await.context("sharing did not resume")?;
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
#[tokio::test(start_paused = true)]
async fn a_guest_beyond_the_connection_limit_is_turned_away() -> Result<()> {
    use tokio::io::AsyncReadExt;
    let f = Fixture::new()?;
    let (guests, accepted) = mpsc::channel(1);
    let (reopened, _) = mpsc::unbounded_channel();
    let (stop, shutdown) = watch::channel(Shutdown::Running);
    let listener = Flaky {
        guests: accepted,
        reopened,
        attempts: 0,
    };
    let running = tokio::spawn(run(listener, host(&f).0, shutdown));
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
    let f = Fixture::new()?;
    let (tx, rx) = watch::channel(Shutdown::Running);
    let running = tokio::spawn(run(Empty, host(&f).0, rx));
    tx.send(Shutdown::Drain)?;
    tokio::time::timeout(std::time::Duration::from_secs(1), running).await???;
    Ok(())
}

/// Hands over the streams that a test sends, one after another.
struct Queue(mpsc::Receiver<Connection>);
#[async_trait]
impl Acceptor for Queue {
    async fn accept(&mut self) -> Result<Connection> {
        self.0.recv().await.context("test acceptor closed")
    }
    async fn reopen(&mut self) -> Result<()> {
        bail!("test acceptor closed")
    }
}
/// The guest's end of a new connection to the host behind the queue.
async fn dial(host: &mpsc::Sender<Connection>) -> Result<Connection> {
    let (a, b) = tokio::io::duplex(65536);
    ensure!(host.send(Box::new(a)).await.is_ok(), "acceptor stopped");
    Ok(Box::new(b))
}
#[tokio::test]
async fn stopping_cancels_pending_registration_without_waiting_three_minutes() -> Result<()> {
    let f = Fixture::new()?;
    let (host, mut decisions) = host(&f);
    let (connections, queue) = mpsc::channel(1);
    let (stop, shutdown) = watch::channel(Shutdown::Running);
    let running = tokio::spawn(run(Queue(queue), host, shutdown));
    let stream = dial(&connections).await?;
    let (guest, endpoint) = (f.guest.clone(), f.endpoint.clone());
    let client = tokio::spawn(async move { join(stream, &guest, &endpoint).await });
    let _pending = tokio::time::timeout(Duration::from_secs(2), decisions.recv())
        .await?
        .context("registration did not start")?;
    stop.send(Shutdown::Drain)?;
    tokio::time::timeout(Duration::from_secs(2), running).await???;
    client.abort();
    assert!(f.share.members()?.is_empty());
    Ok(())
}
#[tokio::test]
async fn graceful_stop_allows_git_to_reach_ssh_close_and_completion() -> Result<()> {
    let f = Fixture::with_git_repository()?;
    let (host, mut decisions) = host(&f);
    let (connections, queue) = mpsc::channel(2);
    let (stop, shutdown) = watch::channel(Shutdown::Running);
    let running = tokio::spawn(run(Queue(queue), host, shutdown));
    let approve = async { decisions.recv().await.map(|decision| decision.send(true)) };
    let stream = dial(&connections).await?;
    let (joined, approved) = tokio::join!(join(stream, &f.guest, &f.endpoint), approve);
    joined?;
    assert_eq!(approved, Some(Ok(())));
    let session = ssh::connect(dial(&connections).await?, &f.guest, &f.endpoint).await?;
    let channel = session.exec(GitService::UploadPack, false).await?;
    stop.send(Shutdown::Drain)?;
    tokio::task::yield_now().await;
    assert!(!running.is_finished(), "stop aborted a running Git session");
    complete(channel, session).await?;
    tokio::time::timeout(Duration::from_secs(2), running).await???;
    Ok(())
}
