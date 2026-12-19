//! Loopback TCP in place of the radio, for tests that run the real programs.
use super::{Acceptor, Connection};
use crate::endpoint::{Channel, Contact};
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, net::SocketAddr, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};

/// The listeners of the host device as a JSON object from channels to addresses.
/// A guest uses this transport only while the variable is set.
const ROUTES: &str = "BLUGIT_TEST_ROUTES";
/// The channels that an SDP query finds, as a JSON list. None if it is not set.
const ADVERTS: &str = "BLUGIT_TEST_ADVERTS";

pub fn selected() -> bool {
    std::env::var_os(ROUTES).is_some()
}
pub fn discovery_channels() -> Vec<Channel> {
    let adverts = std::env::var(ADVERTS).unwrap_or_else(|_| "[]".into());
    let adverts: Vec<u8> = serde_json::from_str(&adverts).expect("test adverts");
    adverts
        .into_iter()
        .map(|channel| channel.try_into().expect("test channel"))
        .collect()
}
pub async fn connect(channel: Channel) -> Result<Connection> {
    let routes: BTreeMap<u8, SocketAddr> = serde_json::from_str(&std::env::var(ROUTES)?)?;
    let address = routes
        .get(&channel.get())
        .context("no test listener on this channel")?;
    ensure!(
        address.ip().is_loopback(),
        "test transport must use loopback"
    );
    let stream = timeout(Duration::from_secs(5), TcpStream::connect(address)).await??;
    Ok(Box::new(stream))
}

pub struct Listener(TcpListener);
impl Listener {
    pub async fn bind() -> Result<Self> {
        Ok(Self(TcpListener::bind("127.0.0.1:0").await?))
    }
    pub fn address(&self) -> Result<SocketAddr> {
        Ok(self.0.local_addr()?)
    }
    /// Guests register with this contact. Their routes lead it to the address.
    pub fn contact() -> Contact {
        Contact {
            address: "AA:BB:CC:DD:EE:FF".parse().expect("valid address"),
            channel: Channel::try_from(7).expect("valid channel"),
        }
    }
}
#[async_trait::async_trait]
impl Acceptor for Listener {
    async fn accept(&mut self) -> Result<Connection> {
        Ok(Box::new(self.0.accept().await?.0))
    }
    async fn reopen(&mut self) -> Result<()> {
        Ok(())
    }
}
