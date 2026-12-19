use super::*;
use crate::{endpoint::Channel as RfcommChannel, model::ShareId};
use tokio::time::timeout;

struct Fixture {
    _dir: tempfile::TempDir,
    host: Device,
    guest: Device,
    share: ShareStore,
    endpoint: Endpoint,
}
impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("host repo.git");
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
        share.grant(guest.peer())?;
        let endpoint = Endpoint {
            address: "AA:BB:CC:DD:EE:FF".parse()?,
            channel: RfcommChannel::try_from(7)?,
            share: share.id(),
        };
        TrustStore::new(guest.root().into()).pin(&endpoint, host.peer())?;
        Ok(Self {
            _dir: dir,
            host,
            guest,
            share,
            endpoint,
        })
    }
    fn start(
        &self,
    ) -> (
        Connection,
        watch::Sender<Shutdown>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let (a, b) = tokio::io::duplex(4096);
        let (stop, shutdown) = watch::channel(Shutdown::Running);
        let host = self.host.clone();
        let share = self.share.clone();
        let task = tokio::spawn(async move { serve(Box::new(a), &host, share, shutdown).await });
        (Box::new(b), stop, task)
    }
}

async fn complete(
    mut channel: Channel<russh::client::Msg>,
    session: Session,
) -> Result<(u32, Vec<u8>, Vec<u8>)> {
    channel.eof().await?;
    timeout(Duration::from_secs(5), async {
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

#[tokio::test]
async fn ssh_carries_git_output_stderr_and_nonzero_exit_without_wire_frames() -> Result<()> {
    let f = Fixture::new()?;
    let (stream, _stop, task) = f.start();
    let session = connect(stream, &f.guest, &f.endpoint).await?;
    let channel = session.exec(GitService::UploadPack, false).await?;
    // EOF without a Git request makes upload-pack report a real protocol error.
    let (status, stdout, stderr) = complete(channel, session).await?;
    ensure!(
        status != 0 && !stdout.is_empty() && !stderr.is_empty(),
        "missing Git output/error/status"
    );
    timeout(Duration::from_secs(2), task).await???;
    Ok(())
}

#[tokio::test]
async fn host_git_speaks_protocol_v2_only_when_the_guest_asks_for_it() -> Result<()> {
    for requested in [true, false] {
        let f = Fixture::new()?;
        let (stream, _stop, task) = f.start();
        let session = connect(stream, &f.guest, &f.endpoint).await?;
        let channel = session.exec(GitService::UploadPack, requested).await?;
        let (_, stdout, _) = complete(channel, session).await?;
        let greeting = String::from_utf8_lossy(&stdout).contains("version 2");
        assert_eq!(greeting, requested);
        timeout(Duration::from_secs(2), task).await???;
    }
    Ok(())
}

#[tokio::test]
async fn guest_learns_from_the_authenticated_host_whether_it_advertises() -> Result<()> {
    let f = Fixture::new()?;
    let (stream, _stop, task) = f.start();
    let session = connect(stream, &f.guest, &f.endpoint).await?;
    assert_eq!(
        session.host_advertises(),
        Some(crate::platform::PUBLISHES_CHANNEL)
    );
    drop(session);
    let _ = timeout(Duration::from_secs(2), task).await?;
    for (id, expected) in [
        ("SSH-2.0-blugit_9.9.9 channel=saved", Some(false)),
        ("SSH-2.0-blugit_9.9.9 channel=sdp\r", Some(true)),
        ("SSH-2.0-blugit_9.9.9 channel=other", None),
        ("SSH-2.0-russh_0.65.1", None),
        ("SSH-2.0-other channel=saved", None),
    ] {
        assert_eq!(advertises(id.as_bytes()), expected, "{id}");
    }
    Ok(())
}

#[tokio::test]
async fn changed_ssh_host_key_is_rejected_even_when_enrollment_key_matches() -> Result<()> {
    let f = Fixture::new()?;
    let guest = Device::open(f._dir.path().join("other-guest"), None)?;
    let mut pinned = f.host.peer().clone();
    pinned.ssh_key = f.guest.peer().ssh_key;
    TrustStore::new(guest.root().into()).pin(&f.endpoint, &pinned)?;
    let (stream, _stop, task) = f.start();
    let error = connect(stream, &guest, &f.endpoint)
        .await
        .err()
        .context("changed key accepted")?;
    ensure!(
        format!("{error:#}").contains("host key changed"),
        "wrong error: {error:#}"
    );
    let _ = timeout(Duration::from_secs(2), task).await?;
    Ok(())
}

#[tokio::test]
async fn ssh_authentication_is_bound_to_the_registered_repository() -> Result<()> {
    let f = Fixture::new()?;
    let mut wrong = f.endpoint.clone();
    wrong.share = ShareId::generate();
    TrustStore::new(f.guest.root().into()).pin(&wrong, f.host.peer())?;
    let (stream, _stop, task) = f.start();
    let error = connect(stream, &f.guest, &wrong)
        .await
        .err()
        .context("authenticated the wrong repository")?;
    ensure!(
        error.to_string().contains("share ID does not match"),
        "{error:#}"
    );
    let _ = timeout(Duration::from_secs(2), task).await?;
    Ok(())
}

#[tokio::test]
async fn revoked_devices_cannot_authenticate_or_start_a_new_exec() -> Result<()> {
    let f = Fixture::new()?;
    let (stream, _stop, task) = f.start();
    let session = connect(stream, &f.guest, &f.endpoint).await?;
    f.share.revoke(&f.guest.peer().id())?;
    let refused = session.exec(GitService::ReceivePack, false).await;
    let error = refused.err().context("revoked device started Git")?;
    assert!(
        error.to_string().contains("device access was revoked"),
        "{error:#}"
    );
    drop(session);
    let _ = timeout(Duration::from_secs(2), task).await?;
    let (stream, _stop, task) = f.start();
    assert!(connect(stream, &f.guest, &f.endpoint).await.is_err());
    let _ = timeout(Duration::from_secs(2), task).await?;
    Ok(())
}

#[tokio::test]
async fn device_id_and_display_name_cannot_substitute_for_the_ssh_private_key() -> Result<()> {
    let f = Fixture::new()?;
    let stranger = Device::open(
        f._dir.path().join("stranger"),
        Some(f.guest.peer().name.clone()),
    )?;
    let (stream, _stop, task) = f.start();
    let (stream, _cancel) = CancelStream::wrap(stream);
    let mut client = russh::client::connect_stream(
        Arc::new(Default::default()),
        stream,
        Client {
            host_key: f.host.peer().ssh_key,
            advertises: Arc::default(),
        },
    )
    .await?;
    let result = client
        .authenticate_publickey(
            username(f.endpoint.share, f.guest.peer()),
            PrivateKeyWithHashAlg::new(Arc::new(stranger.ssh_private_key()), None),
        )
        .await?;
    assert!(!result.success());
    drop(_cancel);
    let _ = timeout(Duration::from_secs(2), task).await?;
    Ok(())
}

/// The reason that the host gives before it fails a request.
async fn refusal(channel: &mut Channel<russh::client::Msg>) -> Result<String> {
    let mut reason = Vec::new();
    loop {
        match channel.wait().await {
            Some(ChannelMsg::ExtendedData { data, ext: 1 }) => reason.extend_from_slice(&data),
            Some(ChannelMsg::Failure) => return Ok(String::from_utf8(reason)?),
            Some(ChannelMsg::Data { .. }) => {} // From a Git that is already running.
            other => bail!("request was not refused: {other:?}"),
        }
    }
}

#[tokio::test]
async fn wrong_share_shell_forwarding_and_extra_channels_are_refused() -> Result<()> {
    let f = Fixture::new()?;
    let (stream, _stop, task) = f.start();
    let session = connect(stream, &f.guest, &f.endpoint).await?;
    assert!(
        session
            .handle
            .channel_open_direct_tcpip("localhost", 22, "localhost", 0)
            .await
            .is_err()
    );
    let mut channel = session.handle.channel_open_session().await?;
    assert!(session.handle.channel_open_session().await.is_err());
    channel.request_shell(true).await?;
    assert!(matches!(channel.wait().await, Some(ChannelMsg::Failure)));
    for (name, value) in [
        ("GIT_PROTOCOL", "version=1"),
        ("GIT_PROTOCOL", "version=2:injected"),
        ("git_protocol", "version=2"),
        ("GIT_DIR", "elsewhere"),
        ("PATH", "elsewhere"),
    ] {
        channel.set_env(true, name, value).await?;
        assert!(
            matches!(channel.wait().await, Some(ChannelMsg::Failure)),
            "{name}={value}"
        );
    }
    for command in [
        format!("git-upload-pack '{}'", ShareId::generate()),
        format!("git-upload-pack '{}'; echo injected", f.share.id()),
    ] {
        channel.exec(true, command).await?;
        assert!(
            refusal(&mut channel)
                .await?
                .contains("share ID does not match")
        );
    }
    channel
        .exec(true, format!("git-upload-pack '{}'", f.share.id()))
        .await?;
    assert!(matches!(channel.wait().await, Some(ChannelMsg::Success)));
    // Repeated exec must not spawn another Git process in an active channel.
    channel
        .exec(true, format!("git-receive-pack '{}'", f.share.id()))
        .await?;
    assert!(refusal(&mut channel).await?.contains("already started"));
    complete(channel, session).await?;
    timeout(Duration::from_secs(2), task).await???;
    Ok(())
}

#[tokio::test]
async fn revocation_after_exec_allows_the_authorized_transfer_to_finish() -> Result<()> {
    let f = Fixture::new()?;
    let (stream, _stop, task) = f.start();
    let session = connect(stream, &f.guest, &f.endpoint).await?;
    let channel = session.exec(GitService::UploadPack, false).await?;
    f.share.revoke(&f.guest.peer().id())?;
    complete(channel, session).await?;
    timeout(Duration::from_secs(2), task).await???;
    Ok(())
}

#[tokio::test]
async fn stop_cancels_authenticated_connections_waiting_for_exec() -> Result<()> {
    let f = Fixture::new()?;
    let (stream, stop, task) = f.start();
    let session = connect(stream, &f.guest, &f.endpoint).await?;
    stop.send(Shutdown::Drain)?;
    timeout(Duration::from_secs(2), task).await???;
    assert!(
        timeout(
            Duration::from_secs(2),
            session.exec(GitService::UploadPack, false)
        )
        .await?
        .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn buffered_radio_bridge_delivers_final_ssh_close_before_it_is_dropped() -> Result<()> {
    let f = Fixture::new()?;
    let (a, b) = tokio::io::duplex(67);
    let (_stop, shutdown) = watch::channel(Shutdown::Running);
    let host = f.host.clone();
    let share = f.share.clone();
    let task = tokio::spawn(async move {
        serve(
            crate::test_support::BufferedBridge::wrap(a),
            &host,
            share,
            shutdown,
        )
        .await
    });
    let session = connect(
        crate::test_support::BufferedBridge::wrap(b),
        &f.guest,
        &f.endpoint,
    )
    .await?;
    let channel = session.exec(GitService::UploadPack, false).await?;
    complete(channel, session).await?;
    timeout(Duration::from_secs(2), task).await???;
    Ok(())
}

#[tokio::test]
async fn abort_stops_an_active_git_session_and_its_ssh_transport() -> Result<()> {
    let f = Fixture::new()?;
    let (stream, stop, task) = f.start();
    let session = connect(stream, &f.guest, &f.endpoint).await?;
    let mut channel = session.exec(GitService::UploadPack, false).await?;
    stop.send(Shutdown::Abort)?;
    timeout(Duration::from_secs(2), task).await???;
    timeout(Duration::from_secs(2), async {
        while let Some(message) = channel.wait().await {
            assert!(
                !matches!(message, ChannelMsg::ExitStatus { exit_status: 0 }),
                "aborted transfer reported success"
            );
        }
    })
    .await?;
    Ok(())
}

/// A radio link that keeps accepting output but has stopped delivering anything.
struct Muted {
    inner: tokio::io::DuplexStream,
    muted: Arc<AtomicBool>,
}
impl AsyncRead for Muted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.muted.load(Ordering::Acquire) {
            return Poll::Pending;
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}
impl AsyncWrite for Muted {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.muted.load(Ordering::Acquire) {
            return Poll::Ready(Ok(buf.len()));
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Start Git over a link whose ends can be muted, then switch to virtual time.
async fn idle_git_session(
    f: &Fixture,
) -> Result<(
    Arc<AtomicBool>,
    Session,
    Channel<russh::client::Msg>,
    watch::Sender<Shutdown>,
    tokio::task::JoinHandle<Result<()>>,
)> {
    let muted = Arc::new(AtomicBool::new(false));
    let (a, b) = tokio::io::duplex(65536);
    let end = |inner| {
        Box::new(Muted {
            inner,
            muted: muted.clone(),
        })
    };
    let (a, b) = (end(a), end(b));
    let (stop, shutdown) = watch::channel(Shutdown::Running);
    let (host, share) = (f.host.clone(), f.share.clone());
    let task = tokio::spawn(async move { serve(a, &host, share, shutdown).await });
    let session = connect(b, &f.guest, &f.endpoint).await?;
    let mut channel = session.exec(GitService::UploadPack, false).await?;
    // The advertisement has arrived; Git now waits for the guest's request.
    ensure!(
        matches!(channel.wait().await, Some(ChannelMsg::Data { .. })),
        "no Git advertisement"
    );
    tokio::time::pause();
    Ok((muted, session, channel, stop, task))
}

/// Move virtual time forward without relying on an idle runtime: on Windows the
/// pending read from the Git child blocks a worker and stops automatic advance.
fn run_clock() -> tokio::task::JoinHandle<()> {
    tokio::spawn(async {
        loop {
            tokio::time::advance(Duration::from_secs(1)).await;
            // Let both SSH loops exchange their messages before time moves again.
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
        }
    })
}

#[tokio::test]
async fn a_silent_link_ends_git_on_both_sides_within_five_minutes() -> Result<()> {
    let f = Fixture::new()?;
    let (muted, session, mut channel, _stop, task) = idle_git_session(&f).await?;
    muted.store(true, Ordering::Release);
    let start = tokio::time::Instant::now();
    let clock = run_clock();
    while channel.wait().await.is_some() {}
    let ended = task.await?.err().context("host kept waiting")?;
    let elapsed = start.elapsed();
    clock.abort();
    tokio::time::resume();
    let reason = session.explain(anyhow::anyhow!("SSH disconnected")).await;
    ensure!(
        format!("{reason:#}").contains("the host stopped responding for 5 minutes"),
        "{reason:#}"
    );
    let ended = format!("{ended:#}");
    ensure!(
        ended.contains("stopped responding") || ended.contains("SSH disconnected"),
        "{ended}"
    );
    ensure!(
        elapsed >= Duration::from_secs(300) && elapsed <= Duration::from_secs(310),
        "{elapsed:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_quiet_but_healthy_link_is_never_closed() -> Result<()> {
    let f = Fixture::new()?;
    let (_muted, session, mut channel, _stop, task) = idle_git_session(&f).await?;
    // For example, a receive hook that runs for an hour.
    let clock = run_clock();
    ensure!(
        timeout(Duration::from_secs(3600), async {
            while let Some(message) = channel.wait().await {
                assert!(matches!(message, ChannelMsg::Data { .. }), "{message:?}");
            }
        })
        .await
        .is_err(),
        "a healthy session ended"
    );
    ensure!(!task.is_finished(), "host closed a healthy session");
    clock.abort();
    tokio::time::resume();
    complete(channel, session).await?;
    timeout(Duration::from_secs(2), task).await???;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn blocked_output_fails_only_when_it_makes_no_progress_at_all() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (a, mut slow) = tokio::io::duplex(16);
    let (mut stream, _cancel) = CancelStream::wrap(Box::new(a));
    let start = tokio::time::Instant::now();
    let reader = async {
        for _ in 0..4 {
            tokio::time::sleep(STALL_TIMEOUT - Duration::from_secs(1)).await;
            slow.read_exact(&mut [0; 16]).await?;
        }
        Ok::<_, std::io::Error>(slow)
    };
    let (written, slow) = tokio::join!(stream.write_all(&[7; 80]), reader);
    written?;
    let _slow = slow?;
    assert!(start.elapsed() > STALL_TIMEOUT * 3);
    let start = tokio::time::Instant::now();
    let error = stream.write_all(&[7]).await.unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(start.elapsed(), STALL_TIMEOUT);
    Ok(())
}

#[tokio::test]
async fn premature_channel_close_cancels_git_without_waiting_for_more_input() -> Result<()> {
    let f = Fixture::new()?;
    let (stream, _stop, task) = f.start();
    let session = connect(stream, &f.guest, &f.endpoint).await?;
    let channel = session.exec(GitService::UploadPack, false).await?;
    channel.close().await?;
    assert!(timeout(Duration::from_secs(2), task).await??.is_err());
    assert!(session.finish().await.is_err());
    Ok(())
}

#[tokio::test]
async fn openssh_client_can_execute_the_git_service_with_a_pinned_host_key() -> Result<()> {
    match tokio::process::Command::new("ssh").arg("-V").output().await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("OpenSSH interoperability test skipped: ssh is not installed");
            return Ok(());
        }
        result => {
            result?;
        }
    }
    let f = Fixture::new()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let key_path = f._dir.path().join("id_ed25519");
    let hosts_path = f._dir.path().join("known_hosts");
    let private = f
        .guest
        .ssh_private_key()
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)?;
    {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&key_path)?.write_all(private.as_bytes())?;
    }
    #[cfg(windows)]
    {
        // OpenSSH rejects inherited read access for other Windows accounts.
        // Restrict only the disposable test key, using the actual process SID.
        let who = std::process::Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()?;
        ensure!(who.status.success(), "read test process SID");
        let identity = String::from_utf8(who.stdout)?;
        let sid = identity
            .trim()
            .rsplit(',')
            .next()
            .context("missing process SID")?
            .trim_matches('"');
        ensure!(sid.starts_with("S-1-"), "invalid test process SID");
        let acl = std::process::Command::new("icacls")
            .arg(&key_path)
            .args(["/inheritance:r", "/grant:r"])
            .arg(format!("*{sid}:R"))
            .output()?;
        ensure!(
            acl.status.success(),
            "restrict temporary OpenSSH key ACL: {}",
            String::from_utf8_lossy(&acl.stderr)
        );
    }
    std::fs::write(
        &hosts_path,
        format!(
            "[127.0.0.1]:{port} {}\n",
            f.host.ssh_private_key().public_key().to_openssh()?
        ),
    )?;
    let (_stop, shutdown) = watch::channel(Shutdown::Running);
    let host = f.host.clone();
    let share = f.share.clone();
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        serve(Box::new(stream), &host, share, shutdown).await
    });
    let output = timeout(
        Duration::from_secs(10),
        tokio::process::Command::new("ssh")
            .args([
                "-F",
                "none",
                "-T",
                "-n",
                "-o",
                "BatchMode=yes",
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "IdentityAgent=none",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "GlobalKnownHostsFile=none",
                "-o",
            ])
            .arg(format!("UserKnownHostsFile=\"{}\"", hosts_path.display()))
            .arg("-i")
            .arg(&key_path)
            .arg("-p")
            .arg(port.to_string())
            .arg("-l")
            .arg(username(f.endpoint.share, f.guest.peer()))
            .arg("127.0.0.1")
            .arg(format!("git-upload-pack '{}'", f.share.id()))
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    ensure!(
        output.status.code() == Some(128)
            && !output.stdout.is_empty()
            && String::from_utf8_lossy(&output.stderr).contains("fatal"),
        "OpenSSH did not receive Git output and status: {:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    timeout(Duration::from_secs(2), task).await???;
    Ok(())
}
