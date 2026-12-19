//! First-use host approval binds device and SSH keys. Git sessions use pinned SSH.
mod framing;
mod handshake;
mod messages;
mod record;
#[cfg(test)]
mod tests;

use crate::{
    endpoint::{Contact, Endpoint},
    model::{Peer, ShareId},
    platform::Connection,
    storage::{Device, ShareStore, TrustStore},
};
use anyhow::{Context, Result, bail, ensure};
use messages::{MAGIC, Operation, Reply, Request, Response};
use rand::{Rng, rand_core::UnwrapErr, rngs::SysRng};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Semaphore, oneshot},
    time::timeout,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(180);

pub struct EnrollmentNotice {
    pub share: ShareId,
    pub peer: Peer,
    /// Only this connection may consume the answer. Dropping it means no.
    pub decision: oneshot::Sender<bool>,
}
pub type Notify = Arc<dyn Fn(EnrollmentNotice) + Send + Sync>;

/// Refusal of a registration for a repository other than the one being hosted.
#[derive(Debug)]
pub struct WrongShare;
const WRONG_SHARE: &str = "share ID does not match the hosted repository";
impl std::fmt::Display for WrongShare {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "host refused the request: {WRONG_SHARE}")
    }
}

pub struct Server {
    device: Device,
    share: ShareStore,
    slot: Semaphore,
    notify: Notify,
}

impl Server {
    pub fn new(device: Device, share: ShareStore, notify: Notify) -> Self {
        Self {
            device,
            share,
            slot: Semaphore::new(1),
            notify,
        }
    }
    pub async fn accept(&self, mut stream: Connection) -> Result<Peer> {
        let request: Request = timeout(HANDSHAKE_TIMEOUT, async {
            let mut magic = [0; MAGIC.len()];
            stream.read_exact(&mut magic).await?;
            ensure!(magic == MAGIC, "invalid registration protocol header");
            framing::receive_json(&mut stream).await
        })
        .await
        .context("initial registration request timed out")??;
        request.peer.validate()?;
        if request.share.is_some_and(|id| id != self.share.id()) {
            reject(&mut stream, WRONG_SHARE).await?;
            bail!("wrong repository requested");
        }
        let Ok(_slot) = self.slot.try_acquire() else {
            reject(&mut stream, "another registration is pending").await?;
            bail!("another registration is pending");
        };
        let mut nonce = [0; 16];
        UnwrapErr(SysRng).fill_bytes(&mut nonce);
        let reply = Reply {
            share: self.share.id(),
            host: self.device.peer().clone(),
            nonce,
        };
        let transcript = messages::transcript(&request, &reply)?;
        let peer = request.peer;
        let mut secure = timeout(HANDSHAKE_TIMEOUT, async {
            framing::send_json(&mut stream, &Response::Ready { reply }).await?;
            handshake::exchange(stream, &self.device, &peer, &transcript, false).await
        })
        .await
        .context("registration handshake timed out")??;

        // Only prompt after the peer has proved possession of its device key.
        let known = self.share.member(&peer.key)?;
        if let Some(member) = &known {
            if member.ssh_key != peer.ssh_key {
                send_status(&mut secure, messages::DENIED).await?;
                bail!("registered device SSH key changed");
            }
        } else {
            self.approve(&mut secure, &peer).await?;
        }
        timeout(HANDSHAKE_TIMEOUT, async {
            framing::send(&mut secure, messages::APPROVED).await?;
            ensure!(
                framing::receive(&mut secure).await? == messages::CONFIRM,
                "missing registration confirmation"
            );
            if known.is_some() {
                // Never re-grant access revoked during a repeat join.
                ensure!(
                    self.share.member(&peer.key)? == known,
                    "device access changed during registration"
                );
            } else {
                self.share.grant(&peer)?;
            }
            framing::send(&mut secure, messages::ACCEPTED).await?;
            ensure!(
                framing::receive(&mut secure).await? == messages::ACK,
                "device registered, but registration acknowledgement missing"
            );
            framing::send(&mut secure, messages::DONE).await?;
            Ok(peer)
        })
        .await
        .context("registration completion timed out")?
    }

    async fn approve(&self, secure: &mut Connection, peer: &Peer) -> Result<()> {
        send_status(secure, messages::PENDING).await?;
        let (decision, answer) = oneshot::channel();
        (self.notify)(EnrollmentNotice {
            share: self.share.id(),
            peer: peer.clone(),
            decision,
        });
        // There is no valid guest message until we have sent APPROVED.
        let result = tokio::select! {
            biased;
            _ = secure.read_u8() => bail!("registration cancelled while awaiting approval"),
            result = timeout(APPROVAL_TIMEOUT, answer) => result,
        };
        match result {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false) | Err(_)) => {
                send_status(secure, messages::DENIED).await?;
                bail!("registration declined");
            }
            Err(_) => {
                send_status(secure, messages::EXPIRED).await?;
                bail!("registration approval expired");
            }
        }
    }
}

async fn send_status(stream: &mut Connection, status: &[u8]) -> Result<()> {
    timeout(HANDSHAKE_TIMEOUT, framing::send(stream, status)).await?
}

async fn request(stream: &mut Connection, request: &Request) -> Result<()> {
    stream.write_all(MAGIC).await?;
    framing::send_json(stream, request).await
}
async fn reply(stream: &mut Connection, expected_share: Option<ShareId>) -> Result<Reply> {
    match framing::receive_json(stream).await? {
        Response::Ready { reply } => {
            reply.host.validate()?;
            ensure!(
                expected_share.is_none_or(|id| reply.share == id),
                "host replied with a different repository ID"
            );
            Ok(reply)
        }
        Response::Rejected { reason } if reason == WRONG_SHARE => {
            Err(anyhow::Error::msg(WrongShare))
        }
        Response::Rejected { reason } => bail!("host refused the request: {reason:?}"),
    }
}
async fn reject(stream: &mut Connection, reason: &str) -> Result<()> {
    timeout(
        HANDSHAKE_TIMEOUT,
        framing::send_json(
            stream,
            &Response::Rejected {
                reason: reason.into(),
            },
        ),
    )
    .await??;
    Ok(())
}

pub async fn enroll(stream: Connection, device: &Device, endpoint: &Endpoint) -> Result<Peer> {
    Ok(enroll_at(
        stream,
        device,
        endpoint.contact(),
        Some(endpoint.share),
        |_| {},
    )
    .await?
    .1)
}

/// Discover the share and pin its host only after the host accepts this device.
pub async fn enroll_at(
    mut stream: Connection,
    device: &Device,
    contact: Contact,
    expected_share: Option<ShareId>,
    waiting: impl FnOnce(&Peer),
) -> Result<(Endpoint, Peer)> {
    let request_ = Request {
        operation: Operation::Enroll,
        share: expected_share,
        peer: device.peer().clone(),
    };
    let reply = timeout(HANDSHAKE_TIMEOUT, async {
        request(&mut stream, &request_).await?;
        reply(&mut stream, expected_share).await
    })
    .await
    .context("registration request timed out")??;
    let transcript = messages::transcript(&request_, &reply)?;
    let endpoint = Endpoint {
        address: contact.address,
        channel: contact.channel,
        share: reply.share,
    };
    let trust = TrustStore::new(device.root().into());
    trust.check_keys(&endpoint, &reply.host)?;
    let mut secure = timeout(
        HANDSHAKE_TIMEOUT,
        handshake::exchange(stream, device, &reply.host, &transcript, true),
    )
    .await
    .context("registration handshake timed out")??;
    let mut status = timeout(HANDSHAKE_TIMEOUT, framing::receive(&mut secure)).await??;
    if status == messages::PENDING {
        waiting(&reply.host);
        status = timeout(
            APPROVAL_TIMEOUT + HANDSHAKE_TIMEOUT,
            framing::receive(&mut secure),
        )
        .await
        .context("waiting for host approval timed out")??;
    }
    match status.as_slice() {
        messages::APPROVED => (),
        messages::DENIED => bail!("host declined registration"),
        messages::EXPIRED => bail!("host approval expired; run blugit join again"),
        _ => bail!("unexpected registration response"),
    }
    timeout(HANDSHAKE_TIMEOUT, async {
        framing::send(&mut secure, messages::CONFIRM).await?;
        ensure!(
            framing::receive(&mut secure).await? == messages::ACCEPTED,
            "registration was not accepted"
        );
        trust.pin(&endpoint, &reply.host)?;
        framing::send(&mut secure, messages::ACK).await?;
        ensure!(
            framing::receive(&mut secure).await? == messages::DONE,
            "registration saved locally, but completion was not acknowledged"
        );
        Ok((endpoint, reply.host))
    })
    .await
    .context("registration completion timed out")?
}
