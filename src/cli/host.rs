//! Share a repository, and manage the devices that may use it.
use super::{ATTENTION, BOLD, HIGHLIGHT, approval::approvals};
use crate::{
    connection_code::ConnectionCode,
    endpoint::{Channel, Contact},
    git,
    model::Peer,
    platform,
    server::{self, Host, Shutdown},
    storage::{Alias, Device, FileLock, Hints, ShareStore},
};
use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::watch;

fn suggested_alias(repository: &Path) -> Alias {
    let name = repository
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let stem = match name.rsplit_once('.') {
        Some((stem, extension)) if extension.eq_ignore_ascii_case("git") => stem,
        _ => &name,
    };
    let alias = stem
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let alias = alias.trim_start_matches(['-', '_']);
    alias[..alias.len().min(32)]
        .parse()
        .unwrap_or_else(|_| "repo".parse().expect("valid fallback alias"))
}

fn print_host(repository: &Path, peer: &Peer, code: ConnectionCode, automatic: bool) {
    let name = suggested_alias(repository);
    let channel = code.0.channel.get();
    let allocation = if automatic { "automatic" } else { "specified" };
    anstream::println!(
        "{BOLD}Sharing{BOLD:#} {}\
         \n  Device:          {} [{}]\
         \n  Channel:         {channel} ({allocation})\
         \n  Connection code: {HIGHLIGHT}{code}{HIGHLIGHT:#}\
         \n\nOn the guest, run (you can change the local name):\
         \n  {BOLD}blugit join {code} {name}{BOLD:#}",
        repository.display(),
        peer.name,
        peer.short_id(),
    );
    anstream::eprintln!(
        "\nPress {BOLD}Ctrl+C{BOLD:#} to stop sharing. Active transfers may finish."
    );
}

/// Listens again after Bluetooth has been unavailable. The OS may then assign
/// another channel, so a changed connection code has to be shown again.
struct RadioListener<F> {
    /// Closed while reopening, because the old listener may still hold its channel.
    listener: Option<platform::Listener>,
    channel: Option<Channel>,
    code: ConnectionCode,
    show: F,
}
async fn listen(
    requested: Option<Channel>,
    previous: Option<Channel>,
) -> Result<platform::Listener> {
    match requested {
        Some(_) => platform::listen(requested).await,
        None => platform::listen_again(previous).await,
    }
}
fn connection_code(listener: &platform::Listener) -> Result<ConnectionCode> {
    Ok(ConnectionCode(Contact {
        address: listener.address,
        channel: Channel::try_from(listener.channel)?,
    }))
}
#[async_trait::async_trait]
impl<F: Fn(ConnectionCode) + Send> platform::Acceptor for RadioListener<F> {
    async fn accept(&mut self) -> Result<platform::Connection> {
        let listener = self.listener.as_mut().context("Bluetooth is not ready")?;
        listener.accept().await
    }
    async fn reopen(&mut self) -> Result<()> {
        self.listener = None;
        let listener = listen(self.channel, Some(self.code.0.channel)).await?;
        let code = connection_code(&listener)?;
        self.listener = Some(listener);
        eprintln!("Bluetooth is available again; sharing has resumed.");
        if code != self.code {
            eprintln!(
                "The connection code has changed. Registered guests find the new channel automatically.\n"
            );
            (self.show)(code);
            self.code = code;
        }
        Ok(())
    }
}

/// Ctrl+C lets active transfers finish. Pressing it again ends them.
fn signals() -> watch::Receiver<Shutdown> {
    let (tx, rx) = watch::channel(Shutdown::Running);
    tokio::spawn(async move {
        for shutdown in [Shutdown::Drain, Shutdown::Abort] {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = tx.send(shutdown);
            }
        }
        // A closed channel would look like another signal.
        std::future::pending::<()>().await;
    });
    rx
}

/// One repository that this device shares while no other process shares any.
struct Hosting {
    repository: PathBuf,
    device: Device,
    share: ShareStore,
    _lock: FileLock,
}
impl Hosting {
    async fn open(root: PathBuf, repository: &Path) -> Result<Self> {
        let repository = git::validate_repository(repository).await?;
        let device = Device::open(root, None)?;
        let lock = FileLock::acquire_now(&device.root().join("hosting.lock"))?;
        let share = ShareStore::register(device.root().into(), &repository)?;
        Ok(Self {
            repository,
            device,
            share,
            _lock: lock,
        })
    }
    async fn serve(
        self,
        listener: impl platform::Acceptor,
        shutdown: watch::Receiver<Shutdown>,
    ) -> Result<()> {
        let approvals = approvals(&self.repository)?;
        let host = Host::new(self.device, self.share, approvals);
        server::run(listener, Arc::new(host), shutdown).await
    }
}

pub async fn host(root: PathBuf, repository: &Path, channel: Option<Channel>) -> Result<u8> {
    let hosting = Hosting::open(root, repository).await?;
    let mut shutdown = signals();
    let hints = Hints::new(hosting.device.root().into());
    let listener = tokio::select! {
        result = listen(channel, hints.hosting_channel()) => result?,
        _ = shutdown.changed() => return Ok(130),
    };
    let code = connection_code(&listener)?;
    let (repository, peer) = (hosting.repository.clone(), hosting.device.peer().clone());
    let show = move |code: ConnectionCode| {
        hints.set_hosting_channel(code.0.channel);
        print_host(&repository, &peer, code, channel.is_none())
    };
    show(code);
    let listener = RadioListener {
        listener: Some(listener),
        channel,
        code,
        show,
    };
    hosting.serve(listener, shutdown).await?;
    Ok(0)
}

#[cfg(feature = "test-transport")]
pub async fn test_host(root: PathBuf, repository: &Path) -> Result<u8> {
    use platform::test_transport::Listener;
    let hosting = Hosting::open(root, repository).await?;
    let shutdown = signals();
    let listener = Listener::bind().await?;
    let code = ConnectionCode(Listener::contact());
    println!("TEST_ADDR={}\nCONNECTION_CODE={code}", listener.address()?);
    hosting.serve(listener, shutdown).await?;
    Ok(0)
}

pub fn peers(root: PathBuf, repository: &Path) -> Result<()> {
    let members = ShareStore::load(root, repository)?.members()?;
    if members.is_empty() {
        println!("No registered devices.");
    }
    for peer in members.peers {
        println!("{}\t{}", peer.id, peer.name);
    }
    for record in members.damaged {
        anstream::eprintln!(
            "{ATTENTION}!{ATTENTION:#} Cannot read the record of device {}: {:#}\
             \n  The device has no access. Remove the record with blugit revoke, then register it again.",
            record.id,
            record.error
        );
    }
    Ok(())
}

pub fn revoke(root: PathBuf, repository: &Path, device_id: &str) -> Result<()> {
    let device = ShareStore::load(root, repository)?.revoke(device_id)?;
    println!(
        "Revoked {} [{}]. New connections will be refused.",
        device.name.as_deref().unwrap_or("unreadable record"),
        device.id.short()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_a_valid_join_name_from_the_repository() {
        for (repository, expected) in [
            ("../git-test/hoge.git/", "hoge"),
            ("test.git", "test"),
            ("My Project.GIT", "my-project"),
            ("Repo_v2", "repo_v2"),
            ("__Test.Tools.git", "test-tools"),
            ("日本語.git", "repo"),
            (".git", "repo"),
            (
                "abcdefghijklmnopqrstuvwxyz0123456789.git",
                "abcdefghijklmnopqrstuvwxyz012345",
            ),
        ] {
            assert_eq!(suggested_alias(Path::new(repository)).to_string(), expected);
        }
    }
}
