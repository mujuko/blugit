use super::{Connection, HostUnreachable, RadioUnavailable};
use crate::endpoint::{Address, Channel, Contact};
use anyhow::{Context, Result, ensure};
use bluer::rfcomm::{self, SocketAddr};
async fn adapter() -> Result<(bluer::Session, bluer::Adapter)> {
    let session = bluer::Session::new()
        .await
        .context("connect to BlueZ; is bluetoothd running?")?;
    let adapter = session.default_adapter().await?;
    ensure!(adapter.is_powered().await?, "Bluetooth is switched off");
    Ok((session, adapter))
}
/// The kernel reports a page timeout as EHOSTDOWN, and a missing or switched-off
/// local adapter as EHOSTUNREACH or ENETDOWN.
fn connect_error(error: std::io::Error) -> anyhow::Error {
    const EHOSTDOWN: i32 = 112;
    use std::io::ErrorKind::{HostUnreachable as NoRoute, NetworkDown};
    if error.raw_os_error() == Some(EHOSTDOWN) {
        anyhow::Error::new(error).context(HostUnreachable)
    } else if matches!(error.kind(), NoRoute | NetworkDown) {
        anyhow::Error::new(error).context(RadioUnavailable)
    } else {
        anyhow::Error::new(error).context("Bluetooth connection failed")
    }
}
pub async fn connect(e: &Contact) -> Result<Connection> {
    let address = SocketAddr::new(e.address.to_string().parse()?, e.channel.get());
    let stream = rfcomm::Stream::connect(address)
        .await
        .map_err(connect_error)?;
    Ok(Box::new(stream))
}
/// Reading SDP records of another device is not supported here. The channel is
/// then found by trying the candidates.
pub async fn discovery_channels(_: Address) -> Result<Vec<Channel>> {
    Ok(Vec::new())
}
pub struct Listener {
    pub address: Address,
    pub channel: u8,
    socket: rfcomm::Listener,
    _session: bluer::Session,
}
pub async fn listen(channel: Option<Channel>) -> Result<Listener> {
    let (session, adapter) = adapter().await?;
    let local = adapter.address().await?;
    // Channel zero requests atomic kernel allocation of an available channel.
    let socket = rfcomm::Listener::bind(SocketAddr::new(local, channel.map_or(0, Channel::get)))
        .await
        .context("bind RFCOMM channel; omit --channel for automatic allocation")?;
    let selected =
        super::allocated_channel(channel, u32::from(socket.as_ref().local_addr()?.channel))?;
    Ok(Listener {
        address: local.to_string().parse()?,
        channel: selected.get(),
        socket,
        _session: session,
    })
}
impl Listener {
    pub async fn accept(&mut self) -> Result<Connection> {
        loop {
            match self.socket.accept().await {
                Ok((stream, _)) => return Ok(Box::new(stream)),
                Err(error) if super::abandoned_by_guest(&error) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn kernel_errors_tell_an_absent_host_from_an_absent_local_adapter() {
        let classify = |code| connect_error(std::io::Error::from_raw_os_error(code));
        assert!(classify(112).is::<HostUnreachable>()); // EHOSTDOWN
        assert!(classify(113).is::<RadioUnavailable>()); // EHOSTUNREACH
        assert!(classify(100).is::<RadioUnavailable>()); // ENETDOWN
        let refused = classify(111); // ECONNREFUSED
        assert!(!refused.is::<HostUnreachable>() && !refused.is::<RadioUnavailable>());
    }
}
