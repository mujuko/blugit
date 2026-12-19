//! Devices, repositories and byte streams for tests that need no radio.
use crate::{
    endpoint::{Channel, Endpoint},
    model::{Peer, ShareId},
    platform::Connection,
    protocol,
    ssh::Session,
    storage::{Device, ShareStore, TrustStore},
};
use anyhow::{Result, bail, ensure};
use russh::ChannelMsg;
use std::{
    path::Path,
    pin::Pin,
    task::{Context as TaskContext, Poll},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};

pub(crate) fn endpoint(share: ShareId) -> Endpoint {
    Endpoint {
        address: "AA:BB:CC:DD:EE:FF".parse().expect("valid address"),
        channel: Channel::try_from(7).expect("valid channel"),
        share,
    }
}

/// A device that exists only as a record. The number stands for its keys.
pub(crate) fn peer(name: &str, number: u8) -> Peer {
    Peer {
        name: name.into(),
        id: [number; 32].into(),
        ssh_key: [!number; 32].into(),
    }
}

/// A host sharing one repository, and a guest that has not registered yet. Test
/// modules add what they need to start their own layer.
pub(crate) struct Fixture {
    pub directory: tempfile::TempDir,
    pub host: Device,
    pub guest: Device,
    pub share: ShareStore,
    pub endpoint: Endpoint,
}
impl Fixture {
    /// The repository is an empty directory, so Git cannot serve it.
    pub fn new() -> Result<Self> {
        Self::sharing(|repository| Ok(std::fs::create_dir(repository)?))
    }
    pub fn with_git_repository() -> Result<Self> {
        Self::sharing(|repository| {
            let git = std::process::Command::new("git")
                .args(["init", "--bare", "--initial-branch=main"])
                .arg(repository)
                .output()?;
            ensure!(git.status.success(), "git init failed");
            Ok(())
        })
    }
    fn sharing(create: impl FnOnce(&Path) -> Result<()>) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let repository = directory.path().join("host repo.git");
        create(&repository)?;
        let host = Device::open(directory.path().join("host"), Some("Host".into()))?;
        let guest = Device::open(directory.path().join("guest"), Some("Guest".into()))?;
        let share = ShareStore::register(host.root().into(), &repository)?;
        let endpoint = endpoint(share.id());
        Ok(Self {
            directory,
            host,
            guest,
            share,
            endpoint,
        })
    }
    /// Save what a completed registration saves on both devices.
    pub fn register_guest(&self) -> Result<()> {
        self.share.grant(self.guest.peer())?;
        TrustStore::new(self.guest.root().into()).pin(&self.endpoint, self.host.peer())
    }
    pub fn another_guest(&self, name: &str) -> Result<Device> {
        Device::open(self.directory.path().join(name), Some(name.into()))
    }
}

/// Register with a host whose repository is already known.
pub(crate) async fn join(
    stream: Connection,
    guest: &Device,
    endpoint: &Endpoint,
) -> Result<(Endpoint, Peer)> {
    protocol::enroll(
        stream,
        guest,
        endpoint.contact(),
        Some(endpoint.share),
        |_| {},
    )
    .await
}

/// End the input of a Git service, and wait until it and the session are closed.
/// Returns Git's exit status, output and errors.
pub(crate) async fn complete(
    mut channel: russh::Channel<russh::client::Msg>,
    session: Session,
) -> Result<(u32, Vec<u8>, Vec<u8>)> {
    channel.eof().await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut status = None;
        let mut eof = false;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        while let Some(message) = channel.wait().await {
            match message {
                ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
                ChannelMsg::ExtendedData { data, ext: 1 } => stderr.extend_from_slice(&data),
                ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                ChannelMsg::Eof => eof = true,
                ChannelMsg::Close if eof && status.is_some() => {
                    session.finish().await?;
                    return Ok((status.unwrap(), stdout, stderr));
                }
                ChannelMsg::Close => bail!("SSH closed before exit status and EOF"),
                _ => {}
            }
        }
        bail!("SSH closed before completion")
    })
    .await?
}

/// A link that delivers data late, as the native radio bridges do.
pub(crate) struct BufferedBridge {
    local: DuplexStream,
    relay: tokio::task::JoinHandle<()>,
}

impl BufferedBridge {
    pub(crate) fn wrap(remote: DuplexStream) -> Connection {
        let (local, bridge) = tokio::io::duplex(65536);
        let relay = tokio::spawn(async move {
            let (mut input, mut output) = tokio::io::split(bridge);
            let (mut incoming, mut outgoing) = tokio::io::split(remote);
            let send = async {
                let mut bytes = [0; 4096];
                loop {
                    let count = input.read(&mut bytes).await?;
                    if count == 0 {
                        return outgoing.shutdown().await;
                    }
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    outgoing.write_all(&bytes[..count]).await?;
                    outgoing.flush().await?;
                }
            };
            let receive = async {
                tokio::io::copy(&mut incoming, &mut output).await?;
                output.shutdown().await
            };
            let _ = tokio::try_join!(send, receive);
        });
        Box::new(Self { local, relay })
    }
}

impl Drop for BufferedBridge {
    fn drop(&mut self) {
        self.relay.abort();
    }
}
impl AsyncRead for BufferedBridge {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.local).poll_read(cx, out)
    }
}
impl AsyncWrite for BufferedBridge {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.local).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.local).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.local).poll_shutdown(cx)
    }
}
