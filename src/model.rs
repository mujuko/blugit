//! Domain values. No filesystem, CLI, radio or process dependencies.
use anyhow::{Result, anyhow, ensure};
use rand::{Rng, rand_core::UnwrapErr, rngs::SysRng};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

fn from_hex<const N: usize>(value: &str, name: &str) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    hex::decode_to_slice(value, &mut bytes)
        .map_err(|_| anyhow!("{name} must be {} hex digits", N * 2))?;
    ensure!(bytes != [0; N], "invalid all-zero {name}");
    Ok(bytes)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ShareId([u8; 16]);

impl ShareId {
    pub fn generate() -> Self {
        let mut bytes = [0; 16];
        loop {
            UnwrapErr(SysRng).fill_bytes(&mut bytes);
            if bytes != [0; 16] {
                break;
            }
        }
        Self(bytes)
    }
}
impl fmt::Display for ShareId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}
impl FromStr for ShareId {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        from_hex(value, "share ID").map(Self)
    }
}
impl TryFrom<String> for ShareId {
    type Error = anyhow::Error;
    fn try_from(v: String) -> Result<Self> {
        v.parse()
    }
}
impl From<ShareId> for String {
    fn from(id: ShareId) -> Self {
        id.to_string()
    }
}

/// The X25519 public key of a device, which is also its identity.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct DeviceId([u8; 32]);
impl DeviceId {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
    /// Enough to tell devices apart on screen and to select one.
    pub fn short(&self) -> String {
        hex::encode(&self.0[..6])
    }
}
impl From<[u8; 32]> for DeviceId {
    fn from(key: [u8; 32]) -> Self {
        Self(key)
    }
}
impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}
impl FromStr for DeviceId {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        from_hex(value, "device ID").map(Self)
    }
}

/// The Ed25519 public key that a device uses for SSH.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SshKey([u8; 32]);
impl From<[u8; 32]> for SshKey {
    fn from(key: [u8; 32]) -> Self {
        Self(key)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    pub name: String,
    #[serde(rename = "key")]
    pub id: DeviceId,
    pub ssh_key: SshKey,
}
impl Peer {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.name.trim().is_empty()
                && self.name.len() <= 128
                && !self.name.chars().any(char::is_control),
            "device name must be 1..128 bytes without control characters"
        );
        ensure!(self.id.0 != [0; 32], "invalid device public key");
        ensure!(self.ssh_key.0 != [0; 32], "invalid SSH public key");
        Ok(())
    }
    pub fn short_id(&self) -> String {
        self.id.short()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::peer;
    #[test]
    fn ids_roundtrip_and_reject_invalid_input() -> Result<()> {
        let id = ShareId::generate();
        assert_eq!(id.to_string().parse::<ShareId>()?, id);
        assert_eq!(
            serde_json::from_str::<ShareId>(&serde_json::to_string(&id)?)?,
            id
        );
        for bad in [
            "",
            "../repo",
            "00000000000000000000000000000000",
            "0123456789012345678901234567890z",
        ] {
            assert!(bad.parse::<ShareId>().is_err());
        }
        let id = DeviceId([0xab; 32]);
        assert_eq!(id.to_string(), "ab".repeat(32));
        assert_eq!(id.short(), "abababababab");
        assert_eq!(id.to_string().parse::<DeviceId>()?, id);
        assert_eq!("AB".repeat(32).parse::<DeviceId>()?, id);
        for bad in ["", "ab", &"0".repeat(64), &"zz".repeat(32)] {
            assert!(bad.parse::<DeviceId>().is_err());
        }
        Ok(())
    }
    #[test]
    fn peers_are_written_as_in_saved_records_and_registrations() -> Result<()> {
        let peer = Peer {
            name: "PC".into(),
            id: [1; 32].into(),
            ssh_key: [3; 32].into(),
        };
        let json = serde_json::json!({"name": "PC", "key": vec![1; 32], "ssh_key": vec![3; 32]});
        assert_eq!(serde_json::to_value(&peer)?, json);
        assert_eq!(serde_json::from_value::<Peer>(json)?, peer);
        Ok(())
    }
    #[test]
    fn display_names_never_define_identity() {
        assert_ne!(peer("PC", 1).short_id(), peer("PC", 2).short_id());
        assert!(peer("PC", 1).validate().is_ok());
        for name in ["", "  ", "PC\nforged", "\u{1b}[31m"] {
            assert!(peer(name, 1).validate().is_err());
        }
    }
}
