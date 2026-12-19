//! Only byte-stream transport. No identities, permissions, repository paths or Git.
use crate::endpoint::{Address, Channel, Contact};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::timeout,
};
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
pub type Connection = Box<dyn Stream>;
pub const CHUNK: usize = 32768;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_discovery;
#[cfg(windows)]
mod windows_stream;
#[cfg(windows)]
use windows as native;
#[cfg(windows)]
pub use windows_discovery::internal_helper as internal_discovery_helper;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as native;
#[cfg(target_os = "macos")]
pub use macos::internal_helper;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as native;
pub use native::Listener;
/// macOS hosts publish their channel over SDP. The others do not, so asking them
/// for it before every connection only costs time.
pub const PUBLISHES_CHANNEL: bool = cfg!(target_os = "macos");
/// Attached when this device's own radio cannot be used, so that dialing again,
/// or dialing another channel, cannot help.
#[derive(Debug)]
pub struct RadioUnavailable;
impl std::fmt::Display for RadioUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Bluetooth is not available on this device; turn it on and allow access to it")
    }
}
/// Attached when the host device itself did not answer, so that no other channel
/// on it can be reached either.
#[derive(Debug)]
pub struct HostUnreachable;
impl std::fmt::Display for HostUnreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the host did not answer; check that it is nearby with Bluetooth turned on")
    }
}
/// Whether to trace connections on standard error. The macOS helper inherits and
/// reads the same variable.
pub(crate) fn diagnostics() -> bool {
    std::env::var_os("BLUGIT_BLUETOOTH_DIAGNOSTICS").is_some()
}
#[async_trait]
pub trait Acceptor: Send {
    /// An error means that this listener cannot accept anything until `reopen`
    /// succeeds. Problems with a single guest are not reported here.
    async fn accept(&mut self) -> Result<Connection>;
    async fn reopen(&mut self) -> Result<()>;
}
/// The guest went away before its connection was accepted.
#[cfg(not(target_os = "macos"))]
fn abandoned_by_guest(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    matches!(
        error.kind(),
        ConnectionAborted | ConnectionReset | Interrupted
    )
}
pub async fn listen(channel: Option<Channel>) -> Result<Listener> {
    native::listen(channel).await
}
/// Keep the previous channel while it is free, so that the connection code and the
/// guests' saved channels stay valid. macOS goes on advertising a channel after its
/// listener has gone and cannot serve it again, so it always needs a new one.
pub async fn listen_again(previous: Option<Channel>) -> Result<Listener> {
    let previous = previous.filter(|_| !PUBLISHES_CHANNEL);
    prefer(previous, native::listen).await
}
async fn prefer<T, F, Fut>(previous: Option<Channel>, mut listen: F) -> Result<T>
where
    F: FnMut(Option<Channel>) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    if previous.is_some()
        && let Ok(listener) = listen(previous).await
    {
        return Ok(listener);
    }
    // Also reports the real problem when no channel at all can be opened.
    listen(None).await
}
/// Validate the channel actually reserved by the OS before publishing its code.
fn allocated_channel(requested: Option<Channel>, selected: u32) -> Result<Channel> {
    let selected = Channel::try_from(
        u8::try_from(selected).context("OS returned an invalid RFCOMM channel")?,
    )?;
    ensure!(
        requested.is_none_or(|channel| channel == selected),
        "requested RFCOMM channel is unavailable; omit --channel to allocate a free channel"
    );
    Ok(selected)
}
/// The channels that a host advertises over SDP. They are only a hint, so a query
/// that fails or takes too long is the same as a host that advertises nothing.
pub(crate) async fn discovery_channels(address: Address) -> Vec<Channel> {
    #[cfg(feature = "test-transport")]
    if std::env::var_os("BLUGIT_TEST_ADDR").is_some()
        || std::env::var_os("BLUGIT_TEST_ROUTES").is_some()
    {
        let adverts = std::env::var("BLUGIT_TEST_ADVERTS").unwrap_or_else(|_| "[]".into());
        let adverts: Vec<u8> = serde_json::from_str(&adverts).expect("test adverts");
        return adverts
            .into_iter()
            .map(|channel| channel.try_into().expect("test channel"))
            .collect();
    }
    let found = match timeout(DISCOVERY_TIMEOUT, native::discovery_channels(address)).await {
        Ok(found) => found,
        Err(_) => Err(anyhow::anyhow!("no answer in time")),
    };
    found.unwrap_or_else(|error| {
        if diagnostics() {
            eprintln!("blugit Bluetooth: SDP discovery failed: {error:#}");
        }
        Vec::new()
    })
}
pub async fn connect(endpoint: &Contact) -> Result<Connection> {
    #[cfg(feature = "test-transport")]
    if let Some(routes) = std::env::var_os("BLUGIT_TEST_ROUTES") {
        let routes: std::collections::BTreeMap<u8, std::net::SocketAddr> =
            serde_json::from_str(&routes.to_string_lossy())?;
        let address = routes
            .get(&endpoint.channel.get())
            .context("no test listener on this channel")?;
        ensure!(
            address.ip().is_loopback(),
            "test transport must use loopback"
        );
        return Ok(Box::new(
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::net::TcpStream::connect(address),
            )
            .await??,
        ));
    }
    #[cfg(feature = "test-transport")]
    if let Some(address) = std::env::var_os("BLUGIT_TEST_ADDR") {
        let address: std::net::SocketAddr = address.to_string_lossy().parse()?;
        anyhow::ensure!(
            address.ip().is_loopback(),
            "test transport must use loopback"
        );
        return Ok(Box::new(
            tokio::time::timeout(
                std::time::Duration::from_secs(15),
                tokio::net::TcpStream::connect(address),
            )
            .await??,
        ));
    }
    #[cfg(target_os = "macos")]
    {
        native::connect(endpoint).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            native::connect(endpoint),
        )
        .await?
    }
}

/// Short, serial probes on an already-enrolled device. The Windows native
/// deadline also bounds its blocking connect worker, so probes cannot pile up.
pub(crate) async fn probe(endpoint: &Contact) -> Result<Connection> {
    let budget = std::time::Duration::from_secs(5);
    #[cfg(feature = "test-transport")]
    if std::env::var_os("BLUGIT_TEST_ROUTES").is_some()
        || std::env::var_os("BLUGIT_TEST_ADDR").is_some()
    {
        return tokio::time::timeout(budget, connect(endpoint)).await?;
    }
    #[cfg(windows)]
    {
        native::connect_with_timeout(endpoint, budget).await
    }
    #[cfg(not(windows))]
    {
        tokio::time::timeout(budget, native::connect(endpoint)).await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn previous_channel_is_preferred_but_never_required() -> Result<()> {
        let eight = Some(Channel::try_from(8)?);
        for (previous, in_use, expected) in [
            (None, false, vec![None]),
            (eight, false, vec![eight]),
            (eight, true, vec![eight, None]),
        ] {
            let mut requests = Vec::new();
            let opened = prefer(previous, |channel| {
                requests.push(channel);
                std::future::ready(if channel.is_some() && in_use {
                    Err(anyhow::anyhow!("channel in use"))
                } else {
                    Ok(channel)
                })
            })
            .await?;
            assert_eq!(opened, *expected.last().unwrap());
            assert_eq!(requests, expected);
        }
        let error = prefer(eight, |channel| {
            std::future::ready(Err::<(), _>(anyhow::anyhow!("{channel:?}")))
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "None");
        Ok(())
    }
    #[test]
    fn automatic_allocation_accepts_any_valid_channel_but_explicit_selection_must_match()
    -> Result<()> {
        for selected in 1..=30 {
            assert_eq!(allocated_channel(None, selected)?.get(), selected as u8);
        }
        let requested = Channel::try_from(8)?;
        assert_eq!(allocated_channel(Some(requested), 8)?, requested);
        assert!(allocated_channel(Some(requested), 9).is_err());
        for invalid in [0, 31, 256, u32::MAX] {
            assert!(allocated_channel(None, invalid).is_err());
        }
        Ok(())
    }
}
