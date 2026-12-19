use super::atomic::{self, FileLock};
use crate::model::{Peer, ShareId};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

const MARKER: &str = ".blugit-share.json";
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    schema: u32,
    id: ShareId,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    schema: u32,
    id: ShareId,
    repository: PathBuf,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    schema: u32,
    peer: Peer,
}

/// A member record that cannot be read. It grants no access, but must neither
/// hide the other devices nor prevent their access from being revoked.
#[derive(Debug)]
pub struct DamagedMember {
    pub id: String,
    pub error: anyhow::Error,
}
#[derive(Debug, Default)]
pub struct Members {
    pub peers: Vec<Peer>,
    pub damaged: Vec<DamagedMember>,
}
impl Members {
    pub fn is_empty(&self) -> bool {
        self.peers.is_empty() && self.damaged.is_empty()
    }
}
pub struct Revoked {
    pub id: String,
    /// Unknown when the record was damaged.
    pub name: Option<String>,
}

#[derive(Clone)]
pub struct ShareStore {
    root: PathBuf,
    id: ShareId,
    repository: PathBuf,
}
impl ShareStore {
    pub fn register(root: PathBuf, repository: &Path) -> Result<Self> {
        let repository = dunce::canonicalize(repository)?;
        let _catalog = FileLock::acquire(&root.join("catalog.lock"), true)?;
        let marker = atomic::read::<Marker>(&repository.join(MARKER))?;
        let mut id = if let Some(marker) = marker {
            ensure!(marker.schema == 1, "unsupported share marker schema");
            marker.id
        } else {
            ShareId::generate()
        };
        if let Some(previous) =
            atomic::read::<Metadata>(&root.join("shares").join(id.to_string()).join("share.json"))?
        {
            ensure!(
                previous.schema == 1 && previous.id == id,
                "invalid share metadata"
            );
            // A filesystem copy must not inherit access to a still-existing repo.
            // A move (old path gone) keeps the identity and its authorizations.
            if previous.repository != repository && previous.repository.exists() {
                id = ShareId::generate();
            }
        }
        let store = Self {
            root,
            id,
            repository,
        };
        atomic::write(
            &store.directory().join("share.json"),
            &Metadata {
                schema: 1,
                id,
                repository: store.repository.clone(),
            },
        )?;
        atomic::write_in_existing_directory(
            &store.repository.join(MARKER),
            &Marker { schema: 1, id },
        )?;
        Ok(store)
    }
    pub fn load(root: PathBuf, repository: &Path) -> Result<Self> {
        let repository = dunce::canonicalize(repository)?;
        let marker = atomic::read::<Marker>(&repository.join(MARKER))?
            .context("repository is not shared yet; run blugit host first")?;
        ensure!(marker.schema == 1, "unsupported share marker schema");
        let store = Self {
            root,
            id: marker.id,
            repository,
        };
        let metadata = atomic::read::<Metadata>(&store.directory().join("share.json"))?
            .context("share is not registered for this device")?;
        ensure!(
            metadata.schema == 1 && metadata.id == store.id,
            "share metadata does not match repository"
        );
        // Same rule as register(): a move keeps its devices, so access can be
        // revoked before the repository is shared again. A copy has none.
        ensure!(
            metadata.repository == store.repository || !metadata.repository.exists(),
            "this is a copy of {}; manage the registered devices there, or run blugit host here to share the copy separately",
            metadata.repository.display()
        );
        Ok(store)
    }
    pub fn id(&self) -> ShareId {
        self.id
    }
    pub fn repository(&self) -> &Path {
        &self.repository
    }
    fn directory(&self) -> PathBuf {
        self.root.join("shares").join(self.id.to_string())
    }
    fn devices(&self) -> PathBuf {
        self.directory().join("devices")
    }
    pub fn member(&self, key: &[u8; 32]) -> Result<Option<Peer>> {
        let Some(member) =
            atomic::read::<Member>(&self.devices().join(format!("{}.json", hex::encode(key))))?
        else {
            return Ok(None);
        };
        ensure!(
            member.schema == 1 && member.peer.key == *key,
            "invalid member record"
        );
        member.peer.validate()?;
        Ok(Some(member.peer))
    }
    pub(crate) fn grant(&self, peer: &Peer) -> Result<()> {
        peer.validate()?;
        let _lock = FileLock::acquire(&self.directory().join("members.lock"), true)?;
        atomic::write(
            &self.devices().join(format!("{}.json", peer.id())),
            &Member {
                schema: 1,
                peer: peer.clone(),
            },
        )
    }
    pub fn members(&self) -> Result<Members> {
        let entries = match fs::read_dir(self.devices()) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Members::default()),
            Err(e) => return Err(e.into()),
        };
        let mut members = Members::default();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let id = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let mut key = [0; 32];
            let member = hex::decode_to_slice(&id, &mut key)
                .context("unexpected file name")
                .and_then(|()| self.member(&key));
            match member {
                Ok(Some(peer)) => members.peers.push(peer),
                Ok(None) => {}
                Err(error) => members.damaged.push(DamagedMember { id, error }),
            }
        }
        members.peers.sort_by_key(Peer::id);
        members.damaged.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(members)
    }
    pub fn revoke(&self, prefix: &str) -> Result<Revoked> {
        ensure!(
            (8..=64).contains(&prefix.len()) && prefix.bytes().all(|c| c.is_ascii_hexdigit()),
            "device ID must be 8..64 hex digits"
        );
        let prefix = prefix.to_ascii_lowercase();
        let _lock = FileLock::acquire(&self.directory().join("members.lock"), true)?;
        let members = self.members()?;
        let readable = members.peers.into_iter().map(|peer| Revoked {
            id: peer.id(),
            name: Some(peer.name),
        });
        let damaged = members
            .damaged
            .into_iter()
            .map(|record| Revoked {
                id: record.id.to_ascii_lowercase(),
                name: None,
            })
            .filter(|record| {
                record.id.len() == 64 && record.id.bytes().all(|c| c.is_ascii_hexdigit())
            });
        let matches: Vec<_> = readable
            .chain(damaged)
            .filter(|device| device.id.starts_with(&prefix))
            .collect();
        ensure!(!matches.is_empty(), "no registered device matches that ID");
        ensure!(
            matches.len() == 1,
            "device ID prefix is ambiguous; use a longer ID"
        );
        let device = matches.into_iter().next().unwrap();
        fs::remove_file(self.devices().join(format!("{}.json", device.id)))?;
        Ok(device)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Result<(tempfile::TempDir, ShareStore)> {
        let d = tempfile::tempdir()?;
        let p = d.path().join("repo.git");
        fs::create_dir(&p)?;
        let s = ShareStore::register(d.path().join("state"), &p)?;
        Ok((d, s))
    }
    #[test]
    fn permissions_are_scoped_and_revocation_never_deletes_git_data() -> Result<()> {
        let (d, a) = fixture()?;
        let other = d.path().join("other.git");
        fs::create_dir(&other)?;
        let b = ShareStore::register(d.path().join("state"), &other)?;
        let peer = Peer {
            name: "Guest".into(),
            key: [1; 32],
            ssh_key: [3; 32],
        };
        a.grant(&peer)?;
        assert!(a.member(&peer.key)?.is_some());
        assert!(b.member(&peer.key)?.is_none());
        fs::write(a.repository().join("objects.dat"), b"keep Git data")?;
        a.revoke(&peer.short_id())?;
        assert!(a.members()?.is_empty());
        assert_eq!(
            fs::read(a.repository().join("objects.dat"))?,
            b"keep Git data"
        );
        assert_eq!(
            ShareStore::register(d.path().join("state"), a.repository())?.id(),
            a.id()
        );
        Ok(())
    }
    #[test]
    fn copy_gets_new_identity_and_move_preserves_identity() -> Result<()> {
        let (d, a) = fixture()?;
        let copy = d.path().join("copy.git");
        fs::create_dir(&copy)?;
        fs::copy(a.repository().join(MARKER), copy.join(MARKER))?;
        let b = ShareStore::register(d.path().join("state"), &copy)?;
        assert_ne!(a.id(), b.id());
        let guest = Peer {
            name: "Guest".into(),
            key: [1; 32],
            ssh_key: [3; 32],
        };
        a.grant(&guest)?;
        let unshared_copy = d.path().join("unshared copy.git");
        fs::create_dir(&unshared_copy)?;
        fs::copy(a.repository().join(MARKER), unshared_copy.join(MARKER))?;
        let error = ShareStore::load(d.path().join("state"), &unshared_copy)
            .err()
            .context("copy managed the original's devices")?;
        assert!(error.to_string().contains("this is a copy of"), "{error:#}");
        fs::remove_dir_all(&unshared_copy)?;
        let moved = d.path().join("moved.git");
        fs::rename(a.repository(), &moved)?;
        let managed = ShareStore::load(d.path().join("state"), &moved)?;
        assert_eq!(managed.members()?.peers, [guest]);
        let moved = ShareStore::register(d.path().join("state"), &moved)?;
        assert_eq!(a.id(), moved.id());
        Ok(())
    }
    #[test]
    fn ambiguous_device_prefix_never_revokes_either_device() -> Result<()> {
        let (_d, a) = fixture()?;
        let mut key = [1; 32];
        a.grant(&Peer {
            name: "same".into(),
            key,
            ssh_key: [3; 32],
        })?;
        key[31] = 2;
        a.grant(&Peer {
            name: "same".into(),
            key,
            ssh_key: [3; 32],
        })?;
        assert!(a.revoke("01010101").is_err());
        assert_eq!(a.members()?.peers.len(), 2);
        assert!(a.revoke("../devices").is_err());
        Ok(())
    }
    #[test]
    fn damaged_record_hides_no_device_and_can_itself_be_revoked() -> Result<()> {
        let (_d, a) = fixture()?;
        let healthy = Peer {
            name: "Healthy".into(),
            key: [1; 32],
            ssh_key: [3; 32],
        };
        a.grant(&healthy)?;
        let damaged_key = [2; 32];
        fs::write(
            a.devices()
                .join(format!("{}.json", hex::encode(damaged_key))),
            b"",
        )?;
        fs::write(a.devices().join("02020202-copy.json"), b"{}")?;
        let members = a.members()?;
        assert_eq!(members.peers, std::slice::from_ref(&healthy));
        assert_eq!(members.damaged.len(), 2);
        assert!(
            a.member(&damaged_key).is_err(),
            "damaged record granted access"
        );
        // The stray file is reported, but is not a device that can be revoked.
        let revoked = a.revoke("02020202")?;
        assert_eq!((revoked.id, revoked.name), (hex::encode(damaged_key), None));
        assert!(a.member(&damaged_key)?.is_none());
        assert_eq!(a.revoke(&healthy.id())?.name.as_deref(), Some("Healthy"));
        assert!(a.members()?.peers.is_empty());
        assert!(a.devices().join("02020202-copy.json").exists());
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn registration_preserves_repository_directory_permissions() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir()?;
        let repo = d.path().join("repo.git");
        fs::create_dir(&repo)?;
        fs::set_permissions(&repo, fs::Permissions::from_mode(0o750))?;
        ShareStore::register(d.path().join("state"), &repo)?;
        assert_eq!(fs::metadata(repo)?.permissions().mode() & 0o777, 0o750);
        Ok(())
    }
}
