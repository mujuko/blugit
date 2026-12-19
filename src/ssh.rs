//! SSH directly over the RFCOMM byte stream. Only a single Git exec is allowed.
use crate::{
    endpoint::Endpoint,
    git::{self, GitService},
    model::Peer,
    platform::Connection,
    server::Shutdown,
    storage::{Device, ShareStore, TrustStore, Turn},
};
use anyhow::{Context, Result, bail, ensure};
use russh::{
    Channel, ChannelId, ChannelMsg,
    keys::{PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate},
};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{oneshot, watch},
};
use tokio_util::sync::{CancellationToken, DropGuard};

const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
// A radio link can fall silent without reporting an error. Both sides answer
// keepalives even while Git is busy, so five minutes without any data is final.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(60);
const KEEPALIVE_MAX: usize = 4;
/// russh cannot send keepalives while a write is blocked; bound that separately.
const STALL_TIMEOUT: Duration = Duration::from_secs(300);

#[cfg(test)]
mod tests;

/// Russh runs its protocol loop in a background task. Cancelling the owner must
/// also close that loop, the radio stream and any Git child owned by its handler.
struct CancelStream {
    inner: Connection,
    cancelled: Pin<Box<dyn Future<Output = ()> + Send>>,
    /// Runs only while output is blocked.
    stall: Option<Pin<Box<tokio::time::Sleep>>>,
}
impl CancelStream {
    fn wrap(inner: Connection) -> (Self, DropGuard) {
        let token = CancellationToken::new();
        let cancelled = Box::pin(token.clone().cancelled_owned());
        let stream = Self {
            inner,
            cancelled,
            stall: None,
        };
        (stream, token.drop_guard())
    }
    fn check(&mut self, cx: &mut TaskContext<'_>) -> std::io::Result<()> {
        if self.cancelled.as_mut().poll(cx).is_ready() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "SSH session cancelled",
            ));
        }
        Ok(())
    }
    fn progress<T>(
        &mut self,
        cx: &mut TaskContext<'_>,
        result: Poll<std::io::Result<T>>,
    ) -> Poll<std::io::Result<T>> {
        if result.is_ready() {
            self.stall = None;
            return result;
        }
        let stall = self
            .stall
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(STALL_TIMEOUT)));
        stall.as_mut().poll(cx).map(|()| {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the connection stopped accepting data",
            ))
        })
    }
}
impl AsyncRead for CancelStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}
impl AsyncWrite for CancelStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.check(cx)?;
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.progress(cx, result)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        self.check(cx)?;
        let result = Pin::new(&mut self.inner).poll_flush(cx);
        self.progress(cx, result)
    }
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn is_silence(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<russh::Error>() {
        Some(russh::Error::KeepaliveTimeout) => true,
        Some(russh::Error::IO(io)) => io.kind() == std::io::ErrorKind::TimedOut,
        _ => false,
    }
}
/// Name the peer that went silent instead of the library's internal timeout.
fn explain_silence(error: anyhow::Error, peer: &str) -> anyhow::Error {
    if !is_silence(&error) {
        return error;
    }
    error.context(format!(
        "the {peer} stopped responding for {} minutes",
        STALL_TIMEOUT.as_secs() / 60
    ))
}

fn public_bytes(key: &PublicKey) -> Option<[u8; 32]> {
    key.key_data().ed25519().map(|key| key.0)
}

/// The registered host proved its identity but does not accept this device for
/// the requested repository. It answers the same on every channel.
#[derive(Debug)]
pub struct AccessRefused;
impl std::fmt::Display for AccessRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SSH public key authentication refused: share ID does not match the hosted repository, or device is not registered or was revoked; run blugit join")
    }
}

/// Tells guests whether looking for this host's channel over SDP can succeed. The
/// identification is part of the signed key exchange, and older peers ignore it.
const HOST_ID: &str = if crate::platform::PUBLISHES_CHANNEL {
    concat!("SSH-2.0-blugit_", env!("CARGO_PKG_VERSION"), " channel=sdp")
} else {
    concat!(
        "SSH-2.0-blugit_",
        env!("CARGO_PKG_VERSION"),
        " channel=saved"
    )
};
fn advertises(host_id: &[u8]) -> Option<bool> {
    let id = std::str::from_utf8(host_id).ok()?;
    let (software, comment) = id.trim_end().split_once(' ')?;
    if !software.starts_with("SSH-2.0-blugit_") {
        return None;
    }
    match comment {
        "channel=sdp" => Some(true),
        "channel=saved" => Some(false),
        _ => None,
    }
}

pub struct Client {
    host_key: [u8; 32],
    advertises: Arc<OnceLock<bool>>,
}
impl russh::client::Handler for Client {
    type Error = anyhow::Error;
    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool> {
        ensure!(
            key.certificate().is_none() && public_bytes(&key.public_key()) == Some(self.host_key),
            "host key changed; ask the host in person. Only if it was reset, run blugit forget with this name and join again"
        );
        Ok(true)
    }
    async fn kex_done(
        &mut self,
        _: Option<&[u8]>,
        _: &russh::Names,
        session: &mut russh::client::Session,
    ) -> Result<()> {
        if let Some(value) = advertises(session.remote_sshid()) {
            let _ = self.advertises.set(value);
        }
        Ok(())
    }
}

pub struct Session {
    handle: russh::client::Handle<Client>,
    share: crate::model::ShareId,
    advertises: Arc<OnceLock<bool>>,
    _cancel: DropGuard,
    _turn: Option<Turn>,
}
pub(crate) fn username(share: crate::model::ShareId, peer: &Peer) -> String {
    format!("{share}.{}", peer.id())
}
impl Session {
    /// Keep other local operations away from this host until the session ends.
    pub(crate) fn hold(&mut self, turn: Turn) {
        self._turn = Some(turn);
    }
    /// Whether the host publishes its channel over SDP; unknown for older hosts.
    pub fn host_advertises(&self) -> Option<bool> {
        self.advertises.get().copied()
    }
    /// The virtual path is the registered share ID, never a filesystem path.
    pub async fn exec(
        &self,
        service: GitService,
        protocol_v2: bool,
    ) -> Result<Channel<russh::client::Msg>> {
        tokio::time::timeout(SETUP_TIMEOUT, async {
            let mut channel = self.handle.channel_open_session().await?;
            if protocol_v2 {
                // Like OpenSSH, ask without waiting. Hosts that do not know this
                // variable ignore it and Git falls back to the original protocol.
                let (name, value) = git::PROTOCOL_V2;
                channel.set_env(false, name, value).await?;
            }
            channel.exec(true, service.exec_command(self.share)).await?;
            let mut reason = Vec::new();
            loop {
                match channel.wait().await {
                    Some(ChannelMsg::Success) => return Ok(channel),
                    Some(ChannelMsg::ExtendedData { data, ext: 1 })
                        if reason.len() + data.len() <= 4096 =>
                    {
                        reason.extend_from_slice(&data)
                    }
                    _ => bail!(
                        "host refused the Git exec request: {}",
                        String::from_utf8_lossy(&reason)
                    ),
                }
            }
        })
        .await
        .context("SSH Git exec timed out")?
    }

    /// Git only notices that its stream ended. Prefer the reason, when known.
    pub async fn explain(self, symptom: anyhow::Error) -> anyhow::Error {
        match tokio::time::timeout(Duration::from_secs(1), self.handle).await {
            Ok(Err(reason)) if is_silence(&reason) => explain_silence(reason, "host"),
            _ => symptom,
        }
    }

    /// Confirm the close reply reached the host before dropping a buffered radio
    /// bridge. A standard SSH keepalive round trip replaces the custom ACK frames.
    pub async fn finish(self) -> Result<()> {
        tokio::time::timeout(CLOSE_TIMEOUT, async {
            // REQUEST_FAILURE is the normal reply to this OpenSSH keepalive.
            // Unlike send_ping(), this API reports a missing reply as an error.
            match self
                .handle
                .send_global_request("keepalive@openssh.com", b"", true)
                .await
            {
                Ok(_) | Err(russh::Error::RequestDenied) => {}
                Err(error) => return Err(error).context("confirm SSH channel close"),
            }
            self.handle
                .disconnect(
                    russh::Disconnect::ByApplication,
                    "Git transfer complete",
                    "en",
                )
                .await?;
            if let Err(error) = self.handle.await
                && !matches!(
                    error.downcast_ref::<russh::Error>(),
                    Some(russh::Error::Disconnect)
                )
            {
                return Err(error);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("SSH completion timed out")?
    }
}

pub async fn connect(stream: Connection, device: &Device, endpoint: &Endpoint) -> Result<Session> {
    let host = TrustStore::new(device.root().into())
        .host(endpoint)?
        .context("repository not registered; run blugit join first")?;
    let host_key = host.ssh_key;
    let (stream, cancel) = CancelStream::wrap(stream);
    tokio::time::timeout(SETUP_TIMEOUT, async {
        let config = russh::client::Config {
            inactivity_timeout: None,
            keepalive_interval: Some(KEEPALIVE_INTERVAL),
            keepalive_max: KEEPALIVE_MAX,
            ..Default::default()
        };
        let advertises = Arc::new(OnceLock::new());
        let client = Client {
            host_key,
            advertises: advertises.clone(),
        };
        let mut handle = russh::client::connect_stream(Arc::new(config), stream, client).await?;
        let auth = handle
            .authenticate_publickey(
                username(endpoint.share, device.peer()),
                PrivateKeyWithHashAlg::new(Arc::new(device.ssh_private_key()), None),
            )
            .await?;
        if !auth.success() {
            return Err(anyhow::Error::msg(AccessRefused));
        }
        Ok(Session {
            handle,
            share: endpoint.share,
            advertises,
            _cancel: cancel,
            _turn: None,
        })
    })
    .await
    .context("SSH authentication timed out")?
}

/// The answer to a guest that asks to start Git.
enum ExecDecision {
    Start(GitService, Peer),
    /// With the reason to show to the guest.
    Refuse(&'static str),
}

struct Server {
    share: ShareStore,
    shutdown: watch::Receiver<Shutdown>,
    peer: Option<Peer>,
    channel: Option<Channel<russh::server::Msg>>,
    opened: bool,
    protocol_v2: bool,
    active: Arc<AtomicBool>,
    done: Option<oneshot::Sender<Result<()>>>,
    job: Option<tokio::task::JoinHandle<()>>,
}
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            job.abort();
        }
    }
}
impl Server {
    fn member(&self, user: &str, key: &PublicKey) -> Result<Option<Peer>> {
        let prefix = format!("{}.", self.share.id());
        let Some(user) = user.strip_prefix(&prefix) else {
            return Ok(None);
        };
        if *self.shutdown.borrow() != Shutdown::Running
            || user.len() != 64
            || !user.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Ok(None);
        }
        let mut id = [0; 32];
        hex::decode_to_slice(user, &mut id)?;
        Ok(self
            .share
            .member(&id)?
            .filter(|peer| Some(peer.ssh_key) == public_bytes(key)))
    }
    fn decide_exec(&self, id: ChannelId, command: &[u8]) -> Result<ExecDecision> {
        use ExecDecision::{Refuse, Start};
        let Some(service) = GitService::from_exec_command(command, self.share.id()) else {
            return Ok(Refuse(
                "share ID does not match the hosted repository, or unsupported Git command",
            ));
        };
        // Access may have been revoked since this connection authenticated.
        let member = match &self.peer {
            Some(peer) => self
                .share
                .member(&peer.key)?
                .filter(|current| current.ssh_key == peer.ssh_key),
            None => None,
        };
        let Some(peer) = member else {
            return Ok(Refuse("device access was revoked"));
        };
        // The channel is handed over to Git when a command starts.
        let unused = self.channel.as_ref().is_some_and(|c| c.id() == id);
        if !unused || *self.shutdown.borrow() != Shutdown::Running {
            return Ok(Refuse(
                "host is stopping, or a Git command was already started",
            ));
        }
        Ok(Start(service, peer))
    }
}
impl russh::server::Handler for Server {
    type Error = anyhow::Error;
    async fn channel_close(&mut self, _: ChannelId, _: &mut russh::server::Session) -> Result<()> {
        // A peer that initiates close before our output completes cancels Git.
        // Do not wait for a relay that may be blocked on the peer's SSH window.
        ensure!(
            self.job.as_ref().is_none_or(|job| job.is_finished()),
            "guest closed SSH channel before Git completed"
        );
        Ok(())
    }
    async fn shell_request(
        &mut self,
        id: ChannelId,
        session: &mut russh::server::Session,
    ) -> Result<()> {
        session.channel_failure(id)?;
        Ok(())
    }
    async fn subsystem_request(
        &mut self,
        id: ChannelId,
        _: &str,
        session: &mut russh::server::Session,
    ) -> Result<()> {
        session.channel_failure(id)?;
        Ok(())
    }
    async fn env_request(
        &mut self,
        id: ChannelId,
        name: &str,
        value: &str,
        session: &mut russh::server::Session,
    ) -> Result<()> {
        // Nothing the guest sends reaches Git's environment, only our own constant.
        if (name, value) == git::PROTOCOL_V2 && self.channel.as_ref().is_some_and(|c| c.id() == id)
        {
            self.protocol_v2 = true;
            session.channel_success(id)?;
        } else {
            session.channel_failure(id)?;
        }
        Ok(())
    }
    async fn pty_request(
        &mut self,
        id: ChannelId,
        _: &str,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: &[(russh::Pty, u32)],
        session: &mut russh::server::Session,
    ) -> Result<()> {
        session.channel_failure(id)?;
        Ok(())
    }
    async fn auth_publickey_offered(
        &mut self,
        user: &str,
        offer: russh::server::PublicKeyOffer<'_>,
    ) -> Result<russh::server::Auth> {
        Ok(if self.member(user, offer.public_key)?.is_some() {
            russh::server::Auth::Accept
        } else {
            russh::server::Auth::reject()
        })
    }
    async fn auth_publickey(
        &mut self,
        user: &str,
        key: russh::server::VerifiedPublicKey<'_>,
    ) -> Result<russh::server::Auth> {
        self.peer = self.member(user, key.public_key)?;
        Ok(if self.peer.is_some() {
            russh::server::Auth::Accept
        } else {
            russh::server::Auth::reject()
        })
    }
    async fn channel_open_session(
        &mut self,
        channel: Channel<russh::server::Msg>,
        reply: russh::server::ChannelOpenHandle,
        _: &mut russh::server::Session,
    ) -> Result<()> {
        if !self.opened && self.peer.is_some() && *self.shutdown.borrow() == Shutdown::Running {
            self.opened = true;
            self.channel = Some(channel);
            reply.accept().await;
        }
        Ok(())
    }
    async fn exec_request(
        &mut self,
        id: ChannelId,
        command: &[u8],
        session: &mut russh::server::Session,
    ) -> Result<()> {
        let (service, peer) = match self.decide_exec(id, command)? {
            ExecDecision::Start(service, peer) => (service, peer),
            ExecDecision::Refuse(reason) => {
                session.extended_data(id, 1, reason.as_bytes().to_vec())?;
                session.channel_failure(id)?;
                return Ok(());
            }
        };
        let child = match git::spawn(service, self.share.repository(), self.protocol_v2) {
            Ok(child) => child,
            Err(error) => {
                eprintln!("Cannot start Git: {error:#}");
                session.channel_failure(id)?;
                return Ok(());
            }
        };
        // No await between the stop/revocation checks and granting this operation.
        self.active.store(true, Ordering::Release);
        session.channel_success(id)?;
        let channel = self.channel.take().context("missing Git channel")?;
        let done = self.done.take().context("duplicate Git exec")?;
        let label = format!(
            "{:?} [{}]: {}",
            peer.name,
            peer.short_id(),
            service.operation()
        );
        eprintln!("{label} started.");
        self.job = Some(tokio::spawn(async move {
            let result = git::serve(channel, child).await;
            match &result {
                Ok(true) => eprintln!("{label} ended."),
                Ok(false) => eprintln!("{label} ended with a Git error."),
                // The server reports the interruption together with its reason.
                Err(_) => {}
            }
            let _ = done.send(
                result
                    .map(|_| ())
                    .with_context(|| format!("{label} interrupted")),
            );
        }));
        Ok(())
    }
}

pub async fn serve(
    stream: Connection,
    device: &Device,
    share: ShareStore,
    mut shutdown: watch::Receiver<Shutdown>,
) -> Result<()> {
    let (stream, _cancel) = CancelStream::wrap(stream);
    let config = russh::server::Config {
        server_id: russh::SshId::Standard(HOST_ID.into()),
        keys: vec![device.ssh_private_key()],
        methods: (&[russh::MethodKind::PublicKey][..]).into(),
        auth_rejection_time: Duration::from_millis(250),
        max_auth_attempts: 3,
        inactivity_timeout: None,
        keepalive_interval: Some(KEEPALIVE_INTERVAL),
        keepalive_max: KEEPALIVE_MAX,
        ..Default::default()
    };
    let active = Arc::new(AtomicBool::new(false));
    let (done, mut completed) = oneshot::channel();
    let handler = Server {
        share,
        shutdown: shutdown.clone(),
        peer: None,
        channel: None,
        opened: false,
        protocol_v2: false,
        active: active.clone(),
        done: Some(done),
        job: None,
    };
    let running = tokio::select! {
        _ = shutdown.changed() => return Ok(()),
        result = tokio::time::timeout(SETUP_TIMEOUT, russh::server::run_stream(Arc::new(config), stream, handler)) => result.context("SSH identification timed out")??,
    };
    let running = async {
        running
            .await
            .map_err(|error| explain_silence(error, "guest"))
    };
    tokio::pin!(running);
    let deadline = tokio::time::sleep(SETUP_TIMEOUT);
    tokio::pin!(deadline);
    let mut setup_pending = true;
    loop {
        tokio::select! {
            result = &mut running => {
                return match completed.try_recv() {
                    Ok(Ok(())) => after_git_close(result),
                    Ok(Err(error)) => Err(error),
                    Err(_) => result.context("SSH session"),
                };
            }
            result = &mut completed => {
                match result {
                    Ok(result) => result?,
                    Err(_) => return running.await.context("SSH Git task stopped"),
                }
                return after_git_close(tokio::time::timeout(CLOSE_TIMEOUT, &mut running).await.context("SSH disconnect timed out")?);
            }
            _ = &mut deadline, if setup_pending => {
                ensure!(active.load(Ordering::Acquire), "SSH authentication or Git exec timed out");
                setup_pending = false;
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() == Shutdown::Abort || !active.load(Ordering::Acquire) { return Ok(()); }
            }
        }
    }
}

fn after_git_close(result: Result<()>) -> Result<()> {
    match result {
        // Git has exited and queued its output, exit status, EOF and channel close.
        // A buffered bridge may drop the final SSH disconnect when it is released.
        Err(error)
            if matches!(
                error.downcast_ref::<russh::Error>(),
                Some(russh::Error::Disconnect | russh::Error::HUP)
            ) =>
        {
            Ok(())
        }
        Err(error)
            if matches!(error.downcast_ref::<russh::Error>(),
            Some(russh::Error::IO(io)) if matches!(io.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe)) =>
        {
            Ok(())
        }
        result => result,
    }
}
