//! A radio channel is a hint. Only an authenticated host/repository can refresh it.
use crate::{
    endpoint::{Channel, Endpoint},
    platform::{HostUnreachable, RadioUnavailable},
    ssh::AccessRefused,
};
use anyhow::{Result, bail};
use std::{
    future::Future,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    time::Duration,
};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};

const CACHED_TIMEOUT: Duration = Duration::from_secs(45);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(8);
const CANDIDATE_TIMEOUT: Duration = Duration::from_secs(15);
const SEARCH_TIMEOUT: Duration = Duration::from_secs(120);
const UNREACHABLE_RETRY_DELAY: Duration = Duration::from_secs(2);
const FIRST_NOTICE: Duration = Duration::from_secs(3);
const NOTICE_INTERVAL: Duration = Duration::from_secs(10);

/// Slow radio operations are normal, so tell a waiting user that they continue.
pub(crate) async fn narrated<T>(work: impl Future<Output = T>, mut notice: impl FnMut()) -> T {
    tokio::pin!(work);
    let mut next = Instant::now() + FIRST_NOTICE;
    loop {
        tokio::select! {
            biased;
            result = &mut work => return result,
            () = sleep_until(next) => {
                notice();
                next += NOTICE_INTERVAL;
            }
        }
    }
}

#[derive(Default)]
struct Progress {
    failed: AtomicUsize,
    total: AtomicUsize,
}
impl std::fmt::Display for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.failed.load(Relaxed) {
            0 => f.write_str("still connecting to the host..."),
            failed => write!(
                f,
                "still looking for the registered repository ({failed} of {} channels checked)...",
                self.total.load(Relaxed)
            ),
        }
    }
}

/// The answer would be the same on every other channel.
fn is_final(error: &anyhow::Error) -> bool {
    error.is::<AccessRefused>() || error.is::<RadioUnavailable>()
}

/// Refresh advertised contacts before dialing a potentially stale channel.
/// `dial` must authenticate both the pinned host key and the requested share ID.
pub(crate) async fn resolve<T, F, Fut, D>(
    endpoint: &Endpoint,
    discovery: D,
    dial: F,
) -> Result<(T, Endpoint)>
where
    F: FnMut(Endpoint, bool) -> Fut,
    Fut: Future<Output = Result<T>>,
    D: Future<Output = Vec<Channel>>,
{
    resolve_with(endpoint, discovery, dial, |progress| {
        eprintln!("blugit: {progress}")
    })
    .await
}

async fn resolve_with<T, F, Fut, D>(
    endpoint: &Endpoint,
    discovery: D,
    dial: F,
    mut notice: impl FnMut(String),
) -> Result<(T, Endpoint)>
where
    F: FnMut(Endpoint, bool) -> Fut,
    Fut: Future<Output = Result<T>>,
    D: Future<Output = Vec<Channel>>,
{
    let progress = Progress::default();
    narrated(search(endpoint, discovery, dial, &progress), || {
        notice(progress.to_string())
    })
    .await
}

async fn search<T, F, Fut, D>(
    endpoint: &Endpoint,
    discovery: D,
    mut dial: F,
    progress: &Progress,
) -> Result<(T, Endpoint)>
where
    F: FnMut(Endpoint, bool) -> Fut,
    Fut: Future<Output = Result<T>>,
    D: Future<Output = Vec<Channel>>,
{
    let hints = timeout(DISCOVERY_TIMEOUT, discovery)
        .await
        .unwrap_or_default();
    let advertised = !hints.is_empty();
    let channels = if advertised {
        hints
    } else {
        std::iter::once(endpoint.channel)
            .chain((1..=30).map(|number| Channel::try_from(number).expect("valid channel range")))
            .collect()
    };
    let mut tried = [false; 31];
    let channels: Vec<_> = channels
        .into_iter()
        .filter(|channel| !std::mem::replace(&mut tried[usize::from(channel.get())], true))
        .collect();
    let first = Endpoint {
        channel: channels[0],
        ..endpoint.clone()
    };
    let mut unanswered = false;
    let initial_error = loop {
        let error = match timeout(CACHED_TIMEOUT, dial(first.clone(), false)).await {
            Ok(Ok(session)) => return Ok((session, first)),
            Ok(Err(error)) => error,
            Err(error) => anyhow::Error::from(error).context("initial connection timed out"),
        };
        // An advertisement was just received from the host, so a timeout then
        // concerns that channel. Otherwise ask the silent host only once more.
        if advertised || !error.is::<HostUnreachable>() {
            break error;
        }
        if unanswered {
            return Err(error);
        }
        unanswered = true;
        sleep(UNREACHABLE_RETRY_DELAY).await;
    };
    progress.failed.store(1, Relaxed);
    progress.total.store(channels.len(), Relaxed);
    let diagnostics = std::env::var_os("BLUGIT_BLUETOOTH_DIAGNOSTICS").is_some();
    if diagnostics {
        eprintln!(
            "blugit: initial RFCOMM channel {}: {initial_error:#}",
            first.channel.get()
        );
    }
    if is_final(&initial_error) {
        return Err(initial_error);
    }
    // A legacy loopback test listener has no channel routing. Production never
    // takes this branch; the routed test transport below exercises rediscovery.
    #[cfg(feature = "test-transport")]
    if std::env::var_os("BLUGIT_TEST_ADDR").is_some()
        && std::env::var_os("BLUGIT_TEST_ROUTES").is_none()
    {
        return Err(initial_error);
    }
    eprintln!("blugit: locating the registered repository on the known host...");
    let deadline = Instant::now() + SEARCH_TIMEOUT;
    for channel in channels.into_iter().skip(1) {
        let number = channel.get();
        let candidate = Endpoint {
            channel,
            ..endpoint.clone()
        };
        let error = match timeout_at(
            deadline,
            timeout(
                if advertised {
                    CACHED_TIMEOUT
                } else {
                    CANDIDATE_TIMEOUT
                },
                dial(candidate.clone(), !advertised),
            ),
        )
        .await
        {
            Ok(Ok(Ok(session))) => return Ok((session, candidate)),
            Ok(Ok(Err(error))) => error,
            Ok(Err(error)) => anyhow::Error::from(error).context("candidate timed out"),
            Err(_) => bail!(
                "timed out locating the registered repository; first connection: {initial_error:#}"
            ),
        };
        if diagnostics {
            eprintln!("blugit: RFCOMM channel {number}: {error:#}");
        }
        if is_final(&error) {
            return Err(error);
        }
        progress.failed.fetch_add(1, Relaxed);
    }
    bail!(
        "registered repository could not be authenticated on the candidate RFCOMM channels; first connection: {initial_error:#}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ShareId;
    use std::sync::{Arc, Mutex};
    fn endpoint() -> Endpoint {
        Endpoint {
            address: "AA:BB:CC:DD:EE:FF".parse().unwrap(),
            channel: Channel::try_from(7).unwrap(),
            share: ShareId::generate(),
        }
    }
    #[tokio::test]
    async fn cached_connection_does_not_probe_other_channels() -> Result<()> {
        let endpoint = endpoint();
        let (value, resolved) = resolve(
            &endpoint,
            std::future::ready(Vec::new()),
            |candidate, probing| async move {
                assert!(!probing);
                assert_eq!(candidate.channel.get(), 7);
                Ok(42)
            },
        )
        .await?;
        assert_eq!(value, 42);
        assert_eq!(resolved, endpoint);
        Ok(())
    }
    #[tokio::test]
    async fn search_preserves_identity_and_updates_only_after_authentication() -> Result<()> {
        let original = endpoint();
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let (value, resolved) = resolve(
            &original,
            std::future::ready(Vec::new()),
            |candidate, probing| {
                let attempts = attempts.clone();
                let original = original.clone();
                async move {
                    assert_eq!(candidate.address, original.address);
                    assert_eq!(candidate.share, original.share);
                    let number = candidate.channel.get();
                    attempts.lock().unwrap().push(number);
                    assert_eq!(probing, number != 7);
                    // Reachable but unauthenticated/wrong-share candidates must not win.
                    if number != 4 {
                        bail!("not the pinned host and repository");
                    }
                    Ok("authenticated session")
                }
            },
        )
        .await?;
        assert_eq!(value, "authenticated session");
        assert_eq!(resolved.channel.get(), 4);
        assert_eq!(*attempts.lock().unwrap(), [7, 1, 2, 3, 4]);
        Ok(())
    }
    #[tokio::test]
    async fn advertised_candidates_are_prioritized_but_still_require_authentication() -> Result<()>
    {
        let original = endpoint();
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let hints = [3, 3, 7, 29]
            .map(|number| Channel::try_from(number).unwrap())
            .to_vec();
        let (_, resolved) = resolve(&original, std::future::ready(hints), |candidate, _| {
            let attempts = attempts.clone();
            let original = original.clone();
            async move {
                assert_eq!(candidate.address, original.address);
                assert_eq!(candidate.share, original.share);
                let channel = candidate.channel.get();
                attempts.lock().unwrap().push(channel);
                if channel != 29 {
                    bail!("advertised service has the wrong host key or share");
                }
                Ok(())
            }
        })
        .await?;
        assert_eq!(*attempts.lock().unwrap(), [3, 7, 29]);
        assert_eq!(resolved.channel.get(), 29);
        Ok(())
    }
    #[tokio::test]
    async fn fresh_advert_bypasses_the_stale_cache_and_never_scans_unadvertised_ports() -> Result<()>
    {
        let original = endpoint();
        let hints = vec![Channel::try_from(10)?];
        let (_, resolved) = resolve(
            &original,
            std::future::ready(hints),
            |candidate, probing| async move {
                assert_eq!(
                    candidate.channel.get(),
                    10,
                    "stale port must not be dialed first"
                );
                assert!(!probing);
                Ok(())
            },
        )
        .await?;
        assert_eq!(resolved.channel.get(), 10);
        let result = resolve::<(), _, _, _>(
            &original,
            std::future::ready(vec![Channel::try_from(10)?]),
            |candidate, _| async move {
                assert_eq!(
                    candidate.channel.get(),
                    10,
                    "do not disturb unrelated RFCOMM services"
                );
                bail!("wrong pinned host key");
            },
        )
        .await;
        assert!(format!("{:#}", result.unwrap_err()).contains("wrong pinned host key"));
        Ok(())
    }
    #[tokio::test(start_paused = true)]
    async fn unresponsive_channels_have_a_bounded_search_budget() {
        let start = Instant::now();
        let result = resolve::<(), _, _, _>(&endpoint(), std::future::ready(Vec::new()), |_, _| {
            std::future::pending::<Result<()>>()
        })
        .await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("timed out locating")
        );
        assert_eq!(Instant::now() - start, CACHED_TIMEOUT + SEARCH_TIMEOUT);
    }
    /// Dial from a script of outcomes and report the channels that were tried.
    async fn scripted(
        hints: &[u8],
        mut outcome: impl FnMut(usize, u8) -> Result<()>,
    ) -> (Result<u8>, Vec<u8>) {
        let hints = hints.iter().map(|n| Channel::try_from(*n).unwrap());
        let mut tried = Vec::new();
        let result = resolve(
            &endpoint(),
            std::future::ready(hints.collect()),
            |candidate, _| {
                let channel = candidate.channel.get();
                let result = outcome(tried.len(), channel);
                tried.push(channel);
                std::future::ready(result)
            },
        )
        .await;
        (result.map(|(_, endpoint)| endpoint.channel.get()), tried)
    }
    #[tokio::test]
    async fn an_answer_that_holds_for_every_channel_ends_the_search() {
        let (result, tried) = scripted(&[], |_, _| Err(anyhow::Error::msg(AccessRefused))).await;
        assert!(result.unwrap_err().is::<AccessRefused>());
        assert_eq!(tried, [7]);
        // The host moved, and the new channel answers with the pinned key.
        let (result, tried) = scripted(&[], |_, channel| match channel {
            2 => Err(anyhow::Error::msg(AccessRefused).context("authenticate")),
            _ => bail!("refused"),
        })
        .await;
        assert!(result.unwrap_err().is::<AccessRefused>());
        assert_eq!(tried, [7, 1, 2]);
        let (result, tried) = scripted(&[], |_, _| {
            Err(anyhow::anyhow!("powered off").context(RadioUnavailable))
        })
        .await;
        assert!(result.unwrap_err().is::<RadioUnavailable>());
        assert_eq!(tried, [7]);
    }
    #[tokio::test(start_paused = true)]
    async fn a_silent_host_is_asked_twice_unless_it_has_just_advertised() {
        let silent = || Err(anyhow::anyhow!("page timeout").context(HostUnreachable));
        let (result, tried) = scripted(&[], |_, _| silent()).await;
        assert!(result.unwrap_err().is::<HostUnreachable>());
        assert_eq!(tried, [7, 7]);
        let (result, tried) = scripted(&[], |n, _| if n == 0 { silent() } else { Ok(()) }).await;
        assert_eq!((result.unwrap(), tried), (7, vec![7, 7]));
        // Awake after all, but no longer on this channel.
        let (result, tried) = scripted(&[], |n, channel| match (n, channel) {
            (0, _) => silent(),
            (_, 2) => Ok(()),
            _ => bail!("refused"),
        })
        .await;
        assert_eq!((result.unwrap(), tried), (2, vec![7, 7, 1, 2]));
        let (result, tried) = scripted(
            &[9, 4],
            |_, channel| if channel == 9 { silent() } else { Ok(()) },
        )
        .await;
        assert_eq!((result.unwrap(), tried), (4, vec![9, 4]));
    }
    #[tokio::test(start_paused = true)]
    async fn waiting_is_reported_without_flooding_the_terminal() {
        let start = Instant::now();
        let mut notices = Vec::new();
        let result = resolve_with::<(), _, _, _>(
            &endpoint(),
            std::future::ready(Vec::new()),
            |_, _| std::future::pending::<Result<()>>(),
            |text| notices.push(((Instant::now() - start).as_secs(), text)),
        )
        .await;
        assert!(result.is_err());
        let times: Vec<_> = notices.iter().map(|(at, _)| *at).collect();
        assert_eq!(times, (3..165).step_by(10).collect::<Vec<_>>());
        assert_eq!(notices[0].1, "still connecting to the host...");
        // 45 seconds for the saved channel, then 15 for each of the others.
        assert!(notices[7].1.contains("(2 of 30 channels checked)"));
        let mut notices = 0;
        resolve_with(
            &endpoint(),
            std::future::ready(Vec::new()),
            |_, _| async {
                sleep(Duration::from_secs(1)).await;
                Ok(())
            },
            |_| notices += 1,
        )
        .await
        .unwrap();
        assert_eq!(notices, 0, "a normal connection stays quiet");
    }
    #[tokio::test]
    async fn failed_search_tries_each_channel_once_and_preserves_original_reason() {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let result = resolve::<(), _, _, _>(
            &endpoint(),
            std::future::ready(Vec::new()),
            |candidate, _| {
                let attempts = attempts.clone();
                async move {
                    attempts.lock().unwrap().push(candidate.channel.get());
                    bail!("host key changed");
                }
            },
        )
        .await;
        assert!(format!("{:#}", result.unwrap_err()).contains("host key changed"));
        let mut channels = attempts.lock().unwrap().clone();
        channels.sort();
        assert_eq!(channels, (1..=30).collect::<Vec<_>>());
    }
}
