use super::*;
use crate::{endpoint::Channel, test_support::BufferedBridge};

struct Fixture {
    _dir: tempfile::TempDir,
    host: Device,
    guest: Device,
    share: ShareStore,
    endpoint: Endpoint,
}

#[tokio::test]
async fn invalid_registration_header_closes_connection_without_prompting() -> Result<()> {
    let f = Fixture::new()?;
    let (server, mut notices) = f.server();
    let (a, b) = tokio::io::duplex(4096);
    let mut guest: Connection = Box::new(b);
    guest.write_all(b"BLUGIT/0\n").await?;
    let error = server.accept(Box::new(a)).await.unwrap_err();
    assert_eq!(error.to_string(), "invalid registration protocol header");
    assert_eq!(guest.read(&mut [0]).await?, 0);
    assert!(notices.try_recv().is_err());
    assert!(f.share.members()?.is_empty());
    Ok(())
}

#[tokio::test]
async fn approval_pins_keys_only_after_confirmation_and_repeat_join_skips_prompt() -> Result<()> {
    let f = Fixture::new()?;
    let (server, mut notices) = f.server();
    let trust = TrustStore::new(f.guest.root().into());
    let (a, b) = tokio::io::duplex(67);
    let (host, guest) = tokio::join!(
        server.accept(Box::new(a)),
        enroll_at(Box::new(b), &f.guest, f.endpoint.contact(), None, |host| {
            assert_eq!(host, f.host.peer());
            assert!(trust.host(&f.endpoint).unwrap().is_none());
            assert!(f.share.members().unwrap().is_empty());
            let notice = notices.try_recv().unwrap();
            assert_eq!(notice.peer, *f.guest.peer());
            assert_eq!(notice.share, f.share.id());
            notice.decision.send(true).unwrap();
        })
    );
    assert_eq!(host?, *f.guest.peer());
    let (endpoint, host) = guest?;
    assert_eq!(endpoint, f.endpoint);
    assert_eq!(host, *f.host.peer());
    assert_eq!(trust.host(&endpoint)?.unwrap(), host);
    assert_eq!(
        f.share.member(&f.guest.peer().key)?.unwrap(),
        *f.guest.peer()
    );

    let (a, b) = tokio::io::duplex(67);
    let (host, guest) = tokio::join!(
        server.accept(Box::new(a)),
        enroll(Box::new(b), &f.guest, &f.endpoint)
    );
    host?;
    guest?;
    assert!(notices.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn modified_share_or_ssh_keys_fail_authentication_and_are_not_saved() -> Result<()> {
    for tamper in ["share", "host_ssh", "guest_ssh"] {
        let f = Fixture::new()?;
        let bogus_share = ShareId::generate();
        let (server, mut notices) = f.server();
        let (a, relay_host) = tokio::io::duplex(4096);
        let (relay_guest, b) = tokio::io::duplex(4096);
        let relay = async {
            let mut relay_host: Connection = Box::new(relay_host);
            let mut relay_guest: Connection = Box::new(relay_guest);
            let mut magic = vec![0; MAGIC.len()];
            relay_guest.read_exact(&mut magic).await?;
            relay_host.write_all(&magic).await?;
            let mut request: Request = framing::receive_json(&mut relay_guest).await?;
            if tamper == "guest_ssh" {
                request.peer.ssh_key = [42; 32];
            }
            framing::send_json(&mut relay_host, &request).await?;
            let mut response: Response = framing::receive_json(&mut relay_host).await?;
            if let Response::Ready { reply } = &mut response {
                if tamper == "share" {
                    reply.share = bogus_share;
                }
                if tamper == "host_ssh" {
                    reply.host.ssh_key = [42; 32];
                }
            }
            framing::send_json(&mut relay_guest, &response).await?;
            let _ = tokio::io::copy_bidirectional(&mut relay_host, &mut relay_guest).await;
            Ok::<_, anyhow::Error>(())
        };
        let (host, guest, relay) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                server.accept(Box::new(a)),
                enroll_at(
                    Box::new(b),
                    &f.guest,
                    f.endpoint.contact(),
                    None,
                    |_| panic!("tampering triggered an approval prompt")
                ),
                relay
            )
        })
        .await?;
        relay?;
        assert!(notices.try_recv().is_err());
        assert!(host.is_err() && guest.is_err());
        assert!(f.share.members()?.is_empty());
        let trust = TrustStore::new(f.guest.root().into());
        assert!(trust.host(&f.endpoint)?.is_none());
        let mut bogus = f.endpoint.clone();
        bogus.share = bogus_share;
        assert!(trust.host(&bogus)?.is_none());
    }
    Ok(())
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo.git");
        std::fs::create_dir(&repo)?;
        let host = Device::open(dir.path().join("host"), Some("Host".into()))?;
        let guest = Device::open(dir.path().join("guest"), Some("Guest".into()))?;
        let share = ShareStore::register(host.root().into(), &repo)?;
        let endpoint = Endpoint {
            address: "AA:BB:CC:DD:EE:FF".parse()?,
            share: share.id(),
            channel: Channel::try_from(7)?,
        };
        Ok(Self {
            _dir: dir,
            host,
            guest,
            share,
            endpoint,
        })
    }
    fn server(
        &self,
    ) -> (
        Server,
        tokio::sync::mpsc::UnboundedReceiver<EnrollmentNotice>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (
            Server::new(
                self.host.clone(),
                self.share.clone(),
                Arc::new(move |n| {
                    let _ = tx.send(n);
                }),
            ),
            rx,
        )
    }
}

#[tokio::test]
async fn wrong_repository_or_changed_host_keys_never_prompt_or_overwrite() -> Result<()> {
    for case in ["share", "device", "ssh"] {
        let f = Fixture::new()?;
        let (server, mut notices) = f.server();
        let mut endpoint = f.endpoint.clone();
        let mut pinned = f.host.peer().clone();
        match case {
            "share" => endpoint.share = ShareId::generate(),
            "device" => pinned.key = [42; 32],
            _ => pinned.ssh_key = [42; 32],
        }
        let trust = TrustStore::new(f.guest.root().into());
        trust.pin(&endpoint, &pinned)?;
        let (a, b) = tokio::io::duplex(4096);
        let (host, guest) = tokio::join!(
            server.accept(Box::new(a)),
            enroll(Box::new(b), &f.guest, &endpoint)
        );
        assert!(host.is_err() && guest.is_err());
        assert!(notices.try_recv().is_err());
        assert!(f.share.members()?.is_empty());
        assert_eq!(trust.host(&endpoint)?.unwrap(), pinned);
        if case != "share" {
            assert!(trust.pin(&endpoint, f.host.peer()).is_err());
        }
    }
    Ok(())
}

/// The codes are written out because renaming one would break other versions.
#[tokio::test]
async fn refusals_are_sent_as_codes_that_the_guest_can_act_on() -> Result<()> {
    let f = Fixture::new()?;
    let (server, _notices) = f.server();
    let refusal = async |share: ShareId| {
        let (a, b) = tokio::io::duplex(4096);
        let mut guest: Connection = Box::new(b);
        let asked = Request {
            operation: Operation::Enroll,
            share: Some(share),
            peer: f.guest.peer().clone(),
        };
        request(&mut guest, &asked).await?;
        assert!(server.accept(Box::new(a)).await.is_err());
        framing::receive(&mut guest).await
    };
    let wrong_share = refusal(ShareId::generate()).await?;
    let slot = server.slot.try_acquire()?;
    let pending = refusal(f.share.id()).await?;
    drop(slot);
    for (sent, code, refusal) in [
        (wrong_share, "wrong_share", Refusal::WrongShare),
        (
            pending,
            "registration_pending",
            Refusal::RegistrationPending,
        ),
    ] {
        let json: serde_json::Value = serde_json::from_slice(&sent)?;
        assert_eq!(
            json,
            serde_json::json!({"status": "Rejected", "code": code})
        );
        let (a, b) = tokio::io::duplex(4096);
        let (mut host, mut guest): (Connection, Connection) = (Box::new(a), Box::new(b));
        framing::send(&mut host, &sent).await?;
        let error = reply(&mut guest, None).await.err().context("accepted")?;
        assert_eq!(error.downcast_ref(), Some(&refusal));
    }
    Ok(())
}

#[tokio::test]
async fn same_device_cannot_replace_its_registered_ssh_key() -> Result<()> {
    let f = Fixture::new()?;
    let mut known = f.guest.peer().clone();
    known.ssh_key = [43; 32];
    f.share.grant(&known)?;
    let (server, mut notices) = f.server();
    let (a, b) = tokio::io::duplex(4096);
    let (host, guest) = tokio::join!(
        server.accept(Box::new(a)),
        enroll(Box::new(b), &f.guest, &f.endpoint)
    );
    assert!(host.is_err() && guest.is_err());
    assert!(notices.try_recv().is_err());
    assert_eq!(f.share.members()?.peers, vec![known]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn expiry_disconnect_and_denial_never_grant_and_release_the_slot() -> Result<()> {
    let f = Fixture::new()?;
    let (server, mut notices) = f.server();
    for scenario in ["expiry", "disconnect", "deny"] {
        let (a, b) = tokio::io::duplex(4096);
        let (host, guest) = tokio::join!(server.accept(Box::new(a)), async {
            let limit = if scenario == "disconnect" {
                Duration::from_secs(1)
            } else {
                APPROVAL_TIMEOUT + HANDSHAKE_TIMEOUT
            };
            timeout(
                limit,
                enroll_at(Box::new(b), &f.guest, f.endpoint.contact(), None, |_| {
                    if scenario == "deny" {
                        notices.try_recv().unwrap().decision.send(false).unwrap();
                    }
                }),
            )
            .await
        });
        assert!(host.is_err());
        if scenario == "disconnect" {
            assert!(guest.is_err());
        } else {
            let error = guest?.unwrap_err().to_string();
            assert!(
                error.contains(if scenario == "deny" {
                    "declined"
                } else {
                    "expired"
                }),
                "{error}"
            );
        }
        if scenario != "deny" {
            assert!(notices.try_recv()?.decision.send(true).is_err());
        }
        assert!(f.share.members()?.is_empty());
        assert!(
            TrustStore::new(f.guest.root().into())
                .host(&f.endpoint)?
                .is_none()
        );
    }
    Ok(())
}

#[tokio::test]
async fn registration_flushes_the_buffered_bridge_before_returning() -> Result<()> {
    let f = Fixture::new()?;
    let (server, mut notices) = f.server();
    let (a, b) = tokio::io::duplex(4096);
    let (host, guest) = timeout(Duration::from_secs(5), async {
        tokio::join!(
            server.accept(Box::new(a)),
            enroll_at(
                BufferedBridge::wrap(b),
                &f.guest,
                f.endpoint.contact(),
                None,
                |_| {
                    notices.try_recv().unwrap().decision.send(true).unwrap();
                }
            )
        )
    })
    .await?;
    host?;
    assert_eq!(guest?.1.key, f.host.peer().key);
    assert!(f.share.member(&f.guest.peer().key)?.is_some());
    Ok(())
}
