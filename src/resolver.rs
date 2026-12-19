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
use tokio::time::{Instant, sleep, sleep_until, timeout};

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

/// What is known about the channel that is dialed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Dial {
    /// The host used or advertised it, so it is worth waiting for.
    Known,
    /// It is one of all possible channels, and most of them do not answer.
    Guess,
}
impl Dial {
    /// Covers the connection and the authentication after it.
    fn time_limit(self) -> Duration {
        match self {
            Self::Known => Duration::from_secs(45),
            Self::Guess => Duration::from_secs(15),
        }
    }
}

/// Find the channel of the registered repository and connect to it. `discovery`
/// must limit its own time, and `dial` must authenticate both the pinned host
/// key and the requested share ID.
pub(crate) async fn resolve<T, F, Fut, D>(
    endpoint: &Endpoint,
    discovery: D,
    dial: F,
) -> Result<(T, Endpoint)>
where
    F: FnMut(Endpoint, Dial) -> Fut,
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
    F: FnMut(Endpoint, Dial) -> Fut,
    Fut: Future<Output = Result<T>>,
    D: Future<Output = Vec<Channel>>,
{
    let progress = Progress::default();
    narrated(search(endpoint, discovery, dial, &progress), || {
        notice(progress.to_string())
    })
    .await
}

/// The channels to dial in order, each of them once. Advertised channels replace
/// the saved one, and then no others are dialed: they belong to other services.
fn candidates(saved: Channel, advertised: Vec<Channel>) -> Vec<Channel> {
    let mut channels = advertised;
    if channels.is_empty() {
        let all = (1..=30).map(|number| Channel::try_from(number).expect("valid channel range"));
        channels.push(saved);
        channels.extend(all);
    }
    let mut seen = [false; 31];
    channels.retain(|channel| !std::mem::replace(&mut seen[usize::from(channel.get())], true));
    channels
}

async fn search<T, F, Fut, D>(
    endpoint: &Endpoint,
    discovery: D,
    mut dial: F,
    progress: &Progress,
) -> Result<(T, Endpoint)>
where
    F: FnMut(Endpoint, Dial) -> Fut,
    Fut: Future<Output = Result<T>>,
    D: Future<Output = Vec<Channel>>,
{
    let hints = discovery.await;
    let advertised = !hints.is_empty();
    let channels = candidates(endpoint.channel, hints);
    let total = channels.len();
    let mut candidates = channels.into_iter().map(|channel| Endpoint {
        channel,
        ..endpoint.clone()
    });
    let mut attempt = async |candidate: &Endpoint, kind: Dial| {
        let result = match timeout(kind.time_limit(), dial(candidate.clone(), kind)).await {
            Ok(result) => result,
            Err(error) => Err(anyhow::Error::from(error).context("connection timed out")),
        };
        if let Err(error) = &result
            && crate::platform::diagnostics()
        {
            let channel = candidate.channel.get();
            eprintln!("blugit: RFCOMM channel {channel}: {error:#}");
        }
        result
    };

    let first = candidates.next().expect("there is always a candidate");
    let mut result = attempt(&first, Dial::Known).await;
    // An advertisement was just received from the host, so a timeout then concerns
    // that channel. Otherwise the device is silent: ask it once more, and then
    // give up, because no other channel on it can be reached either.
    let silent = |error: &anyhow::Error| !advertised && error.is::<HostUnreachable>();
    if result.as_ref().is_err_and(silent) {
        sleep(UNREACHABLE_RETRY_DELAY).await;
        result = attempt(&first, Dial::Known).await;
    }
    let first_error = match result {
        Ok(session) => return Ok((session, first)),
        Err(error) if is_final(&error) || silent(&error) => return Err(error),
        Err(error) => error,
    };

    progress.failed.store(1, Relaxed);
    progress.total.store(total, Relaxed);
    eprintln!("blugit: locating the registered repository on the known host...");
    let kind = if advertised { Dial::Known } else { Dial::Guess };
    let others = async {
        for candidate in candidates {
            match attempt(&candidate, kind).await {
                Ok(session) => return Ok((session, candidate)),
                Err(error) if is_final(&error) => return Err(error),
                Err(_) => progress.failed.fetch_add(1, Relaxed),
            };
        }
        bail!(
            "registered repository could not be authenticated on the candidate RFCOMM channels; first connection: {first_error:#}"
        )
    };
    match timeout(SEARCH_TIMEOUT, others).await {
        Ok(result) => result,
        Err(_) => {
            bail!("timed out locating the registered repository; first connection: {first_error:#}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ShareId;
    use std::sync::{Arc, Mutex};
    fn endpoint() -> Endpoint {
        crate::test_support::endpoint(ShareId::generate())
    }
    #[tokio::test]
    async fn cached_connection_does_not_probe_other_channels() -> Result<()> {
        let endpoint = endpoint();
        let (value, resolved) = resolve(
            &endpoint,
            std::future::ready(Vec::new()),
            |candidate, dial| async move {
                assert_eq!(dial, Dial::Known);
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
            |candidate, dial| {
                let attempts = attempts.clone();
                let original = original.clone();
                async move {
                    assert_eq!(candidate.address, original.address);
                    assert_eq!(candidate.share, original.share);
                    let number = candidate.channel.get();
                    attempts.lock().unwrap().push(number);
                    assert_eq!(dial == Dial::Known, number == 7);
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
            |candidate, dial| async move {
                assert_eq!(
                    candidate.channel.get(),
                    10,
                    "stale port must not be dialed first"
                );
                assert_eq!(dial, Dial::Known);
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
        assert_eq!(
            Instant::now() - start,
            Dial::Known.time_limit() + SEARCH_TIMEOUT
        );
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
