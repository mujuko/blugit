//! Versioned, atomic state. Never deletes Git repository data.
mod aliases;
mod atomic;
mod device;
mod hints;
mod share;
mod trust;
mod turn;

pub use aliases::{Alias, AliasStore, HostKey};
pub(crate) use atomic::FileLock;
pub use device::Device;
pub(crate) use hints::Hints;
pub use share::ShareStore;
pub use trust::{HostKeyChanged, TrustStore};
pub(crate) use turn::Turn;
