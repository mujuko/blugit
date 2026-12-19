//! Bounded session management and graceful stop; no CLI or OS signal handling.
use crate::{
    platform::{Acceptor, Connection},
    protocol,
    storage::{Device, ShareStore},
};
use anyhow::{Context, Result};
use std::{sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinSet, time::Instant};

#[cfg(test)]
mod tests;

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
