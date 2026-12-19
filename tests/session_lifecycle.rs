//! Lifecycle integration: injectable byte streams, real Git child process.
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use blugit::{
    endpoint::{Channel, Endpoint},
    git::GitService,
    platform::{Acceptor, Connection},
    protocol,
    server::{self, Host, Shutdown},
    ssh,
    storage::{Device, ShareStore},
};
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, watch};

struct Queue(mpsc::Receiver<Connection>);
#[async_trait]
impl Acceptor for Queue {
    async fn accept(&mut self) -> Result<Connection> {
        self.0.recv().await.context("test acceptor closed")
    }
    async fn reopen(&mut self) -> Result<()> {
        anyhow::bail!("test acceptor closed")
    }
}

#[tokio::test]
async fn stopping_cancels_pending_registration_without_waiting_three_minutes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo)?;
    let host = Device::open(dir.path().join("host"), Some("Host".into()))?;
    let guest = Device::open(dir.path().join("guest"), Some("Guest".into()))?;
    let share = ShareStore::register(host.root().into(), &repo)?;
    let endpoint = Endpoint {
        address: "AA:BB:CC:DD:EE:FF".parse()?,
        share: share.id(),
        channel: Channel::try_from(7)?,
    };
    let (notice_tx, mut notices) = mpsc::unbounded_channel();
    let host = Arc::new(Host::new(
        host,
        share.clone(),
        Arc::new(move |n| {
            let _ = notice_tx.send(n.decision);
        }),
    ));
    let (connections, rx) = mpsc::channel(1);
    let (stop_tx, stop_rx) = watch::channel(Shutdown::Running);
    let running = tokio::spawn(server::run(Queue(rx), host, stop_rx));
    let (a, b) = tokio::io::duplex(4096);
    connections
        .send(Box::new(a))
        .await
        .map_err(|_| anyhow::anyhow!("acceptor stopped"))?;
    let client =
        tokio::spawn(async move { protocol::enroll(Box::new(b), &guest, &endpoint).await });
    let _pending = tokio::time::timeout(Duration::from_secs(2), notices.recv())
        .await?
        .context("registration did not start")?;
    stop_tx.send(Shutdown::Drain)?;
    tokio::time::timeout(Duration::from_secs(2), running).await???;
    client.abort();
    assert!(share.members()?.is_empty());
    Ok(())
}

#[tokio::test]
async fn graceful_stop_allows_git_to_reach_ssh_close_and_completion() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo.git");
    ensure!(
        std::process::Command::new("git")
            .args(["init", "--bare", "--initial-branch=main"])
            .arg(&repo)
            .output()?
            .status
            .success(),
        "git init failed"
    );
    let host = Device::open(dir.path().join("host"), Some("Host".into()))?;
    let guest = Device::open(dir.path().join("guest"), Some("Guest".into()))?;
    let share = ShareStore::register(host.root().into(), &repo)?;
    let endpoint = Endpoint {
        address: "AA:BB:CC:DD:EE:FF".parse()?,
        share: share.id(),
        channel: Channel::try_from(7)?,
    };
    let host = Arc::new(Host::new(
        host,
        share.clone(),
        Arc::new(move |n| {
            let _ = n.decision.send(true);
        }),
    ));
    let (connections, rx) = mpsc::channel(2);
    let (stop_tx, stop_rx) = watch::channel(Shutdown::Running);
    let running = tokio::spawn(server::run(Queue(rx), host, stop_rx));
    let (a, b) = tokio::io::duplex(4096);
    connections
        .send(Box::new(a))
        .await
        .map_err(|_| anyhow::anyhow!("acceptor stopped"))?;
    protocol::enroll(Box::new(b), &guest, &endpoint).await?;
    let (a, b) = tokio::io::duplex(65536);
    connections
        .send(Box::new(a))
        .await
        .map_err(|_| anyhow::anyhow!("acceptor stopped"))?;
    let client = ssh::connect(Box::new(b), &guest, &endpoint).await?;
    let mut channel = client.exec(GitService::UploadPack, false).await?;
    stop_tx.send(Shutdown::Drain)?;
    tokio::task::yield_now().await;
    assert!(!running.is_finished(), "stop aborted a running Git session");
    channel.eof().await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut status = None;
        let mut eof = false;
        let mut closed = false;
        while let Some(message) = channel.wait().await {
            match message {
                russh::ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                russh::ChannelMsg::Eof => eof = true,
                russh::ChannelMsg::Close => {
                    closed = true;
                    break;
                }
                _ => {}
            }
        }
        ensure!(
            status.is_some() && eof && closed,
            "missing SSH exit status, EOF or close"
        );
        client.finish().await?;
        Ok::<(), anyhow::Error>(())
    })
    .await??;
    tokio::time::timeout(Duration::from_secs(2), running).await???;
    Ok(())
}
