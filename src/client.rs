//! Client orchestration; protocol code only sees an already-connected stream.
use crate::{
    endpoint::{Address, Contact, Endpoint},
    model::Peer,
    platform, protocol,
    storage::{Alias, AliasStore, Device, Hints, TrustStore, Turn},
};
use anyhow::{Context, Result};
use std::{future::Future, time::Duration};

const RETRY_DELAY: Duration = Duration::from_secs(2);

/// A host that has just closed a registration can refuse the next radio
/// connection for a moment. Only the dial is repeated, never a registration.
async fn dial_with_retry<T, F, Fut>(mut dial: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    match dial().await {
        Err(error) if !error.is::<platform::RadioUnavailable>() => {
            eprintln!("Could not connect ({error:#}). Trying once more...");
            tokio::time::sleep(RETRY_DELAY).await;
            dial().await
        }
        result => result,
    }
}

pub async fn connect(name: &Alias) -> Result<crate::ssh::Session> {
    let device = Device::open(Device::default_root()?, None)?;
    connect_named(&device, name).await
}
/// Wait for other local operations with this host to finish.
async fn take_turn(device: &Device, host: Address) -> Result<Turn> {
    Turn::wait(device.root(), host, || {
        eprintln!("blugit: waiting for another blugit operation with this host to finish...")
    })
    .await
}
pub async fn connect_named(device: &Device, name: &Alias) -> Result<crate::ssh::Session> {
    let aliases = AliasStore::new(device.root().into());
    let registered = || {
        aliases.resolve(name)?.with_context(|| {
            format!("name {name} is not registered on this device; run blugit join CODE {name}")
        })
    };
    let mut endpoint = registered()?;
    let turn = loop {
        let turn = take_turn(device, endpoint.address).await?;
        // The operation that went first may have found a new channel, or even
        // registered the name on another host.
        let waited_for = endpoint.address;
        endpoint = registered()?;
        if endpoint.address == waited_for {
            break turn;
        }
    };
    let (mut session, resolved) = connect_resolved(device, &endpoint).await?;
    // The channel is only a hint for next time. Failing to save it must not
    // discard a connection that has already authenticated the right repository.
    if resolved.channel != endpoint.channel
        && let Err(error) = aliases.refresh_contact(name, &endpoint, &resolved)
    {
        eprintln!("blugit: connected, but could not save the host's new channel: {error:#}");
    }
    session.hold(turn);
    Ok(session)
}
pub async fn connect_as(device: &Device, endpoint: &Endpoint) -> Result<crate::ssh::Session> {
    let turn = take_turn(device, endpoint.address).await?;
    let (mut session, _) = connect_resolved(device, endpoint).await?;
    session.hold(turn);
    Ok(session)
}
async fn connect_resolved(
    device: &Device,
    endpoint: &Endpoint,
) -> Result<(crate::ssh::Session, Endpoint)> {
    TrustStore::new(device.root().into())
        .host(endpoint)?
        .context("repository not registered; run blugit join first")?;
    let hints = Hints::new(device.root().into());
    let discovery = async {
        // The host itself said that it never advertises: do not wait for nothing.
        if hints.advertises(endpoint.address) == Some(false) {
            return Vec::new();
        }
        platform::discovery_channels(endpoint.address).await
    };
    let (session, resolved) =
        crate::resolver::resolve(endpoint, discovery, |candidate, probing| async move {
            let stream = if probing {
                platform::probe(&candidate.contact()).await
            } else {
                platform::connect(&candidate.contact()).await
            }
            .context("connect Bluetooth transport")?;
            crate::ssh::connect(stream, device, &candidate)
                .await
                .context("authenticate repository connection")
        })
        .await?;
    if let Some(advertises) = session.host_advertises() {
        hints.set_advertises(endpoint.address, advertises);
    }
    Ok((session, resolved))
}
pub async fn enroll(
    device: &Device,
    contact: Contact,
    name: &Alias,
    waiting: impl FnOnce(&Peer),
) -> Result<Peer> {
    let reservation = AliasStore::new(device.root().into()).reserve(name)?;
    if let Some(previous) = &reservation.previous {
        anyhow::ensure!(
            previous.address == contact.address,
            "name {name} is already bound to another host; choose a different name, or run blugit forget {name} to reuse it"
        );
    }
    let _turn = take_turn(device, contact.address).await?;
    let stream = crate::resolver::narrated(dial_with_retry(|| platform::connect(&contact)), || {
        eprintln!("Still connecting to the host...")
    })
    .await
    .context("connect Bluetooth transport")?;
    let (endpoint, host) = protocol::enroll_at(
        stream,
        device,
        contact,
        reservation.previous.as_ref().map(|e| e.share),
        waiting,
    )
    .await
    .map_err(|error| {
        if error.downcast_ref() == Some(&protocol::Refusal::WrongShare) {
            return error.context(format!(
                "name {name} is registered to another repository of this host; choose a different name, or run blugit forget {name} to reuse it"
            ));
        }
        error
    })?;
    reservation
        .save(&endpoint)
        .context("device registered, but saving the local name failed; run join again")?;
    Ok(host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{endpoint::Channel, model::ShareId};
    #[tokio::test]
    async fn unknown_repository_is_rejected_before_accessing_a_radio() -> Result<()> {
        let d = tempfile::tempdir()?;
        let device = Device::open(d.path().into(), None)?;
        let endpoint = Endpoint {
            address: "AA:BB:CC:DD:EE:FF".parse()?,
            share: ShareId::generate(),
            channel: Channel::try_from(7)?,
        };
        let error = connect_as(&device, &endpoint)
            .await
            .err()
            .context("unregistered share was accepted")?;
        assert!(error.to_string().contains("not registered"));
        let error = connect_named(&device, &"missing".parse()?)
            .await
            .err()
            .context("unknown name accepted")?;
        assert!(error.to_string().contains("not registered on this device"));
        Ok(())
    }
    #[tokio::test(start_paused = true)]
    async fn a_failed_dial_is_repeated_once_unless_the_local_radio_is_unavailable() {
        for (failures, expected_dials, succeeds) in [(0, 1, true), (1, 2, true), (2, 2, false)] {
            let mut dials = 0;
            let result = dial_with_retry(|| {
                dials += 1;
                let failed = dials <= failures;
                async move {
                    anyhow::ensure!(!failed, "refused");
                    Ok(())
                }
            })
            .await;
            assert_eq!((dials, result.is_ok()), (expected_dials, succeeds));
        }
        let mut dials = 0;
        let error = dial_with_retry(|| {
            dials += 1;
            async {
                Err::<(), _>(anyhow::anyhow!("powered off").context(platform::RadioUnavailable))
            }
        })
        .await
        .unwrap_err();
        assert_eq!(dials, 1);
        assert!(format!("{error:#}").contains("turn it on"));
    }
    #[tokio::test]
    async fn existing_name_cannot_be_enrolled_on_a_different_host() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let device = Device::open(dir.path().into(), None)?;
        let name = "demo".parse()?;
        let endpoint = Endpoint {
            address: "AA:BB:CC:DD:EE:FF".parse()?,
            share: ShareId::generate(),
            channel: Channel::try_from(7)?,
        };
        let store = AliasStore::new(device.root().into());
        store.reserve(&name)?.save(&endpoint)?;
        let contact = Contact {
            address: "11:22:33:44:55:66".parse()?,
            channel: Channel::try_from(7)?,
        };
        let error = enroll(&device, contact, &name, |_| {
            panic!("must fail before connecting")
        })
        .await
        .expect_err("host changed");
        assert!(error.to_string().contains("already bound to another host"));
        assert_eq!(store.resolve(&name)?.unwrap().address, endpoint.address);
        // Failed enrollment released the registration lock.
        store.reserve(&name)?;
        Ok(())
    }
}
