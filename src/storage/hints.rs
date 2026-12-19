//! Remembered connection details that only save time. None of them grants access
//! or identifies a peer, so a lost or damaged hint is the same as no hint.
use super::atomic;
use crate::endpoint::{Address, Channel};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hosting {
    schema: u32,
    channel: Channel,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Host {
    schema: u32,
    advertises: bool,
}
pub struct Hints {
    root: PathBuf,
}
impl Hints {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
    fn hosting_path(&self) -> PathBuf {
        self.root.join("last-channel.json")
    }
    fn host_path(&self, address: Address) -> PathBuf {
        self.root
            .join("hints")
            .join(format!("{}.json", hex::encode(address.0)))
    }
    /// The channel this device used the last time it hosted a repository.
    pub fn hosting_channel(&self) -> Option<Channel> {
        let hint: Hosting = atomic::read(&self.hosting_path()).ok()??;
        (hint.schema == 1).then_some(hint.channel)
    }
    pub fn set_hosting_channel(&self, channel: Channel) {
        if self.hosting_channel() != Some(channel) {
            let _ = atomic::write(&self.hosting_path(), &Hosting { schema: 1, channel });
        }
    }
    /// Whether a host publishes its channel over SDP, as told by the host itself.
    pub fn advertises(&self, host: Address) -> Option<bool> {
        let hint: Host = atomic::read(&self.host_path(host)).ok()??;
        (hint.schema == 1).then_some(hint.advertises)
    }
    pub fn set_advertises(&self, host: Address, advertises: bool) {
        if self.advertises(host) != Some(advertises) {
            let hint = Host {
                schema: 1,
                advertises,
            };
            let _ = atomic::write(&self.host_path(host), &hint);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    #[test]
    fn hints_are_kept_per_host_and_a_damaged_one_is_simply_unknown() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let hints = Hints::new(dir.path().into());
        let host: Address = "AA:BB:CC:DD:EE:FF".parse()?;
        let other: Address = "11:22:33:44:55:66".parse()?;
        assert_eq!(
            (hints.hosting_channel(), hints.advertises(host)),
            (None, None)
        );
        hints.set_hosting_channel(Channel::try_from(8)?);
        hints.set_advertises(host, false);
        hints.set_advertises(other, true);
        let hints = Hints::new(dir.path().into());
        assert_eq!(hints.hosting_channel(), Some(Channel::try_from(8)?));
        assert_eq!(hints.advertises(host), Some(false));
        assert_eq!(hints.advertises(other), Some(true));
        for path in [hints.hosting_path(), hints.host_path(host)] {
            std::fs::write(path, b"{")?;
        }
        assert_eq!(
            (hints.hosting_channel(), hints.advertises(host)),
            (None, None)
        );
        hints.set_advertises(host, true);
        assert_eq!(hints.advertises(host), Some(true));
        Ok(())
    }
    #[test]
    fn an_unwritable_hint_is_ignored() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("not a directory");
        std::fs::write(&file, b"")?;
        let hints = Hints::new(file);
        hints.set_hosting_channel(Channel::try_from(8)?);
        assert_eq!(hints.hosting_channel(), None);
        Ok(())
    }
}
