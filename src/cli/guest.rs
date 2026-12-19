//! Register with hosts, and manage the names that stand for them.
use super::{ATTENTION, BOLD, SUCCESS};
use crate::{
    client,
    connection_code::ConnectionCode,
    storage::{Alias, AliasStore, Device, HostKey, TrustStore},
};
use anyhow::Result;
use std::path::{Path, PathBuf};

/// Git starts the remote helper itself, so --state-dir cannot reach it. Show how
/// to select the same directory when it is not the one the helper would use.
fn helper_environment(root: &Path, default: Option<&Path>) -> Option<String> {
    let root = std::path::absolute(root).unwrap_or_else(|_| root.into());
    if default
        .and_then(|path| std::path::absolute(path).ok())
        .as_ref()
        == Some(&root)
    {
        return None;
    }
    let root = root.to_string_lossy();
    Some(if cfg!(windows) {
        format!("$env:BLUGIT_HOME = '{}'", root.replace('\'', "''"))
    } else {
        format!("export BLUGIT_HOME='{}'", root.replace('\'', "'\\''"))
    })
}

pub async fn join(root: PathBuf, code: ConnectionCode, name: &Alias) -> Result<()> {
    let device = Device::open(root, None)?;
    let host = client::enroll(&device, code.0, name, |host| {
        anstream::eprintln!(
            "Waiting for approval from {:?} [{}]...\n  This device: {:?} [{}]",
            host.name,
            host.short_id(),
            device.peer().name,
            device.peer().short_id()
        );
    })
    .await?;
    anstream::println!(
        "\n{SUCCESS}✓{SUCCESS:#} Registered with {} [{}] as {BOLD}{name}{BOLD:#}.\
         \n\nTo clone the repository:",
        host.name,
        host.short_id(),
    );
    let default = Device::default_root().ok();
    if let Some(command) = helper_environment(device.root(), default.as_deref()) {
        anstream::println!("  {BOLD}{command}{BOLD:#}");
    }
    anstream::println!("  {BOLD}git clone {}{BOLD:#}", name.url());
    Ok(())
}

pub fn list(root: PathBuf) -> Result<()> {
    let names = AliasStore::new(root.clone()).list()?;
    if names.registered.is_empty() && names.damaged.is_empty() {
        println!("No registered names. Register with blugit join CODE NAME.");
    }
    let trust = TrustStore::new(root);
    for (name, endpoint) in names.registered {
        let host = match trust.host(&endpoint) {
            Ok(Some(host)) => format!("{} [{}]", host.name, host.short_id()),
            _ => format!("host key missing; run blugit forget {name} and join again"),
        };
        println!("{}\t{host}", name.url());
    }
    for (name, error) in names.damaged {
        anstream::eprintln!(
            "{ATTENTION}!{ATTENTION:#} Cannot read the record of {name}: {error:#}\
             \n  Run blugit forget {name}, then register it again."
        );
    }
    Ok(())
}

pub fn forget(root: PathBuf, name: &Alias) -> Result<()> {
    match AliasStore::new(root).forget(name)? {
        HostKey::Removed => println!("Forgot {name} and its saved host key."),
        HostKey::InUse(names) => {
            let names: Vec<_> = names.iter().map(Alias::to_string).collect();
            println!(
                "Forgot {name}. Its saved host key is kept for {}.",
                names.join(", ")
            );
        }
        HostKey::Unknown => {
            println!("Forgot {name}. Its record was damaged, so no host key was removed.")
        }
    }
    println!(
        "The host still allows this device until it runs blugit revoke. To use the repository again, run blugit join."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_instructions_select_a_custom_state_directory_for_the_git_helper() {
        let dir = tempfile::tempdir().unwrap();
        let custom = dir.path().join("it's here");
        assert_eq!(helper_environment(&custom, Some(&custom)), None);
        let command = helper_environment(&custom, Some(dir.path())).unwrap();
        assert!(command.contains("BLUGIT_HOME"), "{command}");
        let quoted = if cfg!(windows) {
            "it''s here'"
        } else {
            "it'\\''s here'"
        };
        assert!(command.ends_with(quoted), "{command}");
        assert!(helper_environment(&custom, None).is_some());
    }
}
