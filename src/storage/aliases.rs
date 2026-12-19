//! Local Git names are durable bindings to a repository, not discovery names.
use super::{FileLock, TrustStore, atomic};
use crate::endpoint::Endpoint;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fmt, fs, path::PathBuf, str::FromStr};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Alias(String);
impl FromStr for Alias {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        ensure!(
            (1..=32).contains(&value.len())
                && value.as_bytes()[0].is_ascii_alphanumeric()
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "name must be 1..32 ASCII letters/digits, hyphens or underscores, starting with a letter/digit"
        );
        Ok(Self(value.to_ascii_lowercase()))
    }
}
impl Alias {
    pub fn from_url(url: &str) -> Result<Self> {
        url.strip_prefix("blugit://")
            .ok_or_else(|| anyhow::anyhow!("expected blugit://NAME"))?
            .parse()
    }
    pub fn url(&self) -> String {
        format!("blugit://{self}")
    }
}
impl fmt::Display for Alias {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl TryFrom<String> for Alias {
    type Error = anyhow::Error;
    fn try_from(value: String) -> Result<Self> {
        value.parse()
    }
}
impl From<Alias> for String {
    fn from(value: Alias) -> Self {
        value.0
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema: u32,
    name: Alias,
    endpoint: Endpoint,
}
#[derive(Debug, Default)]
pub struct Names {
    pub registered: Vec<(Alias, Endpoint)>,
    /// Names whose record cannot be read. They can still be forgotten.
    pub damaged: Vec<(Alias, anyhow::Error)>,
}
/// What happened to the pinned host key when its name was forgotten.
#[derive(Debug, Eq, PartialEq)]
pub enum HostKey {
    Removed,
    /// These other names still rely on it.
    InUse(Vec<Alias>),
    /// The name's own record was damaged, so its host is not known.
    Unknown,
}

pub struct AliasStore {
    root: PathBuf,
}
impl AliasStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
    fn path(&self, name: &Alias) -> PathBuf {
        self.root.join("aliases").join(format!("alias-{name}.json"))
    }
    pub fn resolve(&self, name: &Alias) -> Result<Option<Endpoint>> {
        let Some(record) = atomic::read::<Record>(&self.path(name))? else {
            return Ok(None);
        };
        ensure!(
            record.schema == 1 && record.name == *name,
            "invalid registered name record"
        );
        Ok(Some(record.endpoint))
    }
    pub fn list(&self) -> Result<Names> {
        let entries = match fs::read_dir(self.root.join("aliases")) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Names::default()),
            Err(e) => return Err(e).context("read registered names"),
        };
        let mut names = Names::default();
        for entry in entries {
            let file = entry?.file_name();
            let Some(Ok(name)) = file
                .to_str()
                .and_then(|file| file.strip_prefix("alias-")?.strip_suffix(".json"))
                .map(str::parse::<Alias>)
            else {
                continue; // Lock files and unrelated files are not names.
            };
            match self.resolve(&name) {
                Ok(Some(endpoint)) => names.registered.push((name, endpoint)),
                Ok(None) => {}
                Err(error) => names.damaged.push((name, error)),
            }
        }
        names.registered.sort_by(|a, b| a.0.0.cmp(&b.0.0));
        names.damaged.sort_by(|a, b| a.0.0.cmp(&b.0.0));
        Ok(names)
    }
    /// Names registered to the same repository of the same host.
    pub(crate) fn names_for(&self, endpoint: &Endpoint) -> Result<Vec<Alias>> {
        Ok(self
            .list()?
            .registered
            .into_iter()
            .filter(|(_, e)| e.address == endpoint.address && e.share == endpoint.share)
            .map(|(name, _)| name)
            .collect())
    }
    /// Remove a name, and the host key pinned for it unless another name needs it.
    pub fn forget(&self, name: &Alias) -> Result<HostKey> {
        let path = self.path(name);
        ensure!(
            path.exists(),
            "name {name} is not registered on this device; blugit list shows the registered names"
        );
        let _lock = self.lock(name)?;
        let host_key = match self.resolve(name) {
            Ok(Some(endpoint)) => {
                let mut others = self.names_for(&endpoint)?;
                others.retain(|other| other != name);
                if others.is_empty() {
                    // Key first: if removing the name then fails, forget can be repeated.
                    TrustStore::new(self.root.clone()).remove(&endpoint)?;
                    HostKey::Removed
                } else {
                    HostKey::InUse(others)
                }
            }
            _ => HostKey::Unknown,
        };
        fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        Ok(host_key)
    }
    // The lock file stays behind: removing it could split the lock in two.
    fn lock(&self, name: &Alias) -> Result<FileLock> {
        FileLock::acquire(
            &self.root.join("aliases").join(format!("alias-{name}.lock")),
            false,
        )
    }
    pub(crate) fn refresh_contact(
        &self,
        name: &Alias,
        previous: &Endpoint,
        authenticated: &Endpoint,
    ) -> Result<()> {
        ensure!(
            previous.address == authenticated.address && previous.share == authenticated.share,
            "channel resolution must not change the registered host or repository"
        );
        let reservation = self.reserve(name)?;
        ensure!(
            reservation.previous.as_ref() == Some(previous)
                || reservation.previous.as_ref() == Some(authenticated),
            "registration changed during channel resolution; retry the Git operation"
        );
        reservation.save(authenticated)
    }
    pub(crate) fn reserve(&self, name: &Alias) -> Result<Reservation> {
        let lock = self.lock(name)?;
        let previous = self.resolve(name)?;
        Ok(Reservation {
            path: self.path(name),
            name: name.clone(),
            previous,
            _lock: lock,
        })
    }
}
pub(crate) struct Reservation {
    path: PathBuf,
    name: Alias,
    pub previous: Option<Endpoint>,
    _lock: FileLock,
}
impl Reservation {
    pub fn save(&self, endpoint: &Endpoint) -> Result<()> {
        if let Some(previous) = &self.previous {
            ensure!(
                previous.address == endpoint.address && previous.share == endpoint.share,
                "name {name} is already bound to another repository; choose a different name, or run blugit forget {name} to reuse it",
                name = self.name
            );
        }
        atomic::write(
            &self.path,
            &Record {
                schema: 1,
                name: self.name.clone(),
                endpoint: endpoint.clone(),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{endpoint::Channel, model::ShareId};
    #[test]
    fn names_are_safe_and_urls_are_unambiguous() -> Result<()> {
        assert_eq!(
            Alias::from_url("blugit://My_Repo-1")?.url(),
            "blugit://my_repo-1"
        );
        for invalid in [
            "",
            "../x",
            "a/b",
            "a?x",
            "a#x",
            "a:7",
            "a%2fb",
            "-x",
            "a b",
            "日本語",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(invalid.parse::<Alias>().is_err());
        }
        assert!(Alias::from_url("https://demo").is_err());
        Ok(())
    }
    #[test]
    fn reservations_prevent_rebinding_and_concurrent_registration() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = AliasStore::new(dir.path().into());
        let name = "Demo".parse()?;
        let mut endpoint = Endpoint {
            address: "AA:BB:CC:DD:EE:FF".parse()?,
            channel: Channel::try_from(7)?,
            share: ShareId::generate(),
        };
        let reservation = store.reserve(&name)?;
        assert!(store.reserve(&name).is_err());
        assert!(store.resolve(&name)?.is_none());
        reservation.save(&endpoint)?;
        drop(reservation);
        endpoint.channel = Channel::try_from(9)?;
        store.reserve(&name)?.save(&endpoint)?;
        assert_eq!(
            store.resolve(&"demo".parse()?)?.unwrap().channel,
            endpoint.channel
        );
        endpoint.share = ShareId::generate();
        assert!(store.reserve(&name)?.save(&endpoint).is_err());
        let other = "other".parse()?;
        drop(store.reserve(&other)?);
        assert!(store.resolve(&other)?.is_none());
        // Prefixing filenames makes even Windows device names safe.
        store.reserve(&"con".parse()?)?.save(&endpoint)?;
        Ok(())
    }
    #[test]
    fn forgetting_a_name_releases_it_and_drops_only_an_unused_host_key() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = AliasStore::new(dir.path().into());
        let trust = TrustStore::new(dir.path().into());
        assert!(store.list()?.registered.is_empty());
        let [demo, second, broken]: [Alias; 3] =
            ["demo".parse()?, "second".parse()?, "broken".parse()?];
        assert!(store.forget(&demo).is_err());
        assert!(!dir.path().join("aliases").exists());
        let endpoint = Endpoint {
            address: "AA:BB:CC:DD:EE:FF".parse()?,
            channel: Channel::try_from(7)?,
            share: ShareId::generate(),
        };
        let mut host = crate::model::Peer {
            name: "Host".into(),
            key: [1; 32],
            ssh_key: [2; 32],
        };
        trust.pin(&endpoint, &host)?;
        store.reserve(&demo)?.save(&endpoint)?;
        // The same repository reached on another channel still shares one host key.
        let mut moved = endpoint.clone();
        moved.channel = Channel::try_from(9)?;
        store.reserve(&second)?.save(&moved)?;
        fs::write(store.path(&broken), b"{")?;
        let names = store.list()?;
        assert_eq!(
            names.registered,
            [(demo.clone(), endpoint.clone()), (second.clone(), moved)]
        );
        assert_eq!(names.damaged[0].0, broken);
        host.key = [9; 32];
        let error = trust.check_keys(&endpoint, &host).unwrap_err().to_string();
        assert!(
            error.contains("blugit forget demo, blugit forget second"),
            "{error}"
        );
        let reservation = store.reserve(&demo)?;
        assert!(store.forget(&demo).is_err(), "name is being registered");
        drop(reservation);
        assert_eq!(store.forget(&demo)?, HostKey::InUse(vec![second.clone()]));
        assert!(store.resolve(&demo)?.is_none());
        assert!(trust.host(&endpoint)?.is_some());
        assert_eq!(store.forget(&broken)?, HostKey::Unknown);
        assert!(trust.host(&endpoint)?.is_some());
        assert_eq!(store.forget(&second)?, HostKey::Removed);
        trust.check_keys(&endpoint, &host)?;
        // The released name accepts a different repository.
        let mut other = endpoint;
        other.share = ShareId::generate();
        store.reserve(&demo)?.save(&other)?;
        Ok(())
    }
    #[test]
    fn corrupt_name_records_fail_instead_of_resolving_another_repository() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = AliasStore::new(dir.path().into());
        let name = "demo".parse()?;
        let endpoint = Endpoint {
            address: "AA:BB:CC:DD:EE:FF".parse()?,
            channel: Channel::try_from(7)?,
            share: ShareId::generate(),
        };
        atomic::write(
            &store.path(&name),
            &Record {
                schema: 1,
                name: "other".parse()?,
                endpoint,
            },
        )?;
        assert!(store.resolve(&name).is_err());
        assert!(store.reserve(&name).is_err());
        Ok(())
    }
    #[test]
    fn discovered_channel_refreshes_only_the_original_binding() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = AliasStore::new(dir.path().into());
        let name = "demo".parse()?;
        let original = Endpoint {
            address: "AA:BB:CC:DD:EE:FF".parse()?,
            channel: Channel::try_from(7)?,
            share: ShareId::generate(),
        };
        store.reserve(&name)?.save(&original)?;
        let mut discovered = original.clone();
        discovered.channel = Channel::try_from(12)?;
        store.refresh_contact(&name, &original, &discovered)?;
        assert_eq!(store.resolve(&name)?, Some(discovered.clone()));
        let mut stranger = discovered.clone();
        stranger.share = ShareId::generate();
        assert!(
            store
                .refresh_contact(&name, &discovered, &stranger)
                .is_err()
        );
        stranger = discovered.clone();
        stranger.address = "11:22:33:44:55:66".parse()?;
        assert!(
            store
                .refresh_contact(&name, &discovered, &stranger)
                .is_err()
        );
        let mut concurrent = discovered.clone();
        concurrent.channel = Channel::try_from(15)?;
        store.reserve(&name)?.save(&concurrent)?;
        assert!(
            store
                .refresh_contact(&name, &original, &discovered)
                .is_err()
        );
        assert_eq!(store.resolve(&name)?, Some(concurrent));
        Ok(())
    }
}
