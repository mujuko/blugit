use super::{FileLock, atomic};
use crate::{endpoint::Endpoint, model::Peer};
use anyhow::{Context, Error, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fmt, fs, path::PathBuf};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema: u32,
    endpoint: Endpoint,
    host: Peer,
}
/// A host no longer has the keys that were pinned when this device registered.
#[derive(Debug)]
pub struct HostKeyChanged {
    pub endpoint: Endpoint,
    /// Where the pinned keys are stored.
    pub record: PathBuf,
}
impl fmt::Display for HostKeyChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("host key changed; registration unchanged")
    }
}

#[derive(Clone)]
pub struct TrustStore {
    root: PathBuf,
}
impl TrustStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
    fn path(&self, e: &Endpoint) -> PathBuf {
        self.root
            .join("hosts")
            .join(format!("{}-{}.json", hex::encode(e.address.0), e.share))
    }
    pub fn host(&self, e: &Endpoint) -> Result<Option<Peer>> {
        let Some(record) = atomic::read::<Record>(&self.path(e))? else {
            return Ok(None);
        };
        ensure!(
            record.schema == 1
                && record.endpoint.address == e.address
                && record.endpoint.share == e.share,
            "invalid host trust record"
        );
        record.host.validate()?;
        Ok(Some(record.host))
    }
    pub(crate) fn check_keys(&self, e: &Endpoint, host: &Peer) -> Result<()> {
        let Some(known) = self.host(e)? else {
            return Ok(());
        };
        if known.id == host.id && known.ssh_key == host.ssh_key {
            return Ok(());
        }
        Err(Error::msg(HostKeyChanged {
            endpoint: e.clone(),
            record: self.path(e),
        }))
    }
    pub(crate) fn remove(&self, e: &Endpoint) -> Result<()> {
        let path = self.path(e);
        let _lock = FileLock::acquire(&path.with_extension("lock"))?;
        match fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("remove {}", path.display()))
            }
            _ => Ok(()),
        }
    }
    pub(crate) fn pin(&self, e: &Endpoint, host: &Peer) -> Result<()> {
        host.validate()?;
        // Different aliases may concurrently enroll the same host and share.
        let _lock = FileLock::acquire(&self.path(e).with_extension("lock"))?;
        self.check_keys(e, host)?;
        atomic::write(
            &self.path(e),
            &Record {
                schema: 1,
                endpoint: e.clone(),
                host: host.clone(),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::ShareId,
        test_support::{endpoint, peer},
    };
    #[test]
    fn host_trust_is_scoped_to_address_and_share() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = TrustStore::new(dir.path().into());
        let e = endpoint(ShareId::generate());
        let peer = peer("Host", 1);
        store.pin(&e, &peer)?;
        assert_eq!(store.host(&e)?, Some(peer));
        let mut different = e;
        different.share = ShareId::generate();
        assert!(store.host(&different)?.is_none());
        Ok(())
    }
}
