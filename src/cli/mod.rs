//! Commands, their arguments and what they print.
mod approval;
mod guest;
mod host;

use crate::{
    connection_code::ConnectionCode,
    endpoint::Channel,
    storage::{Alias, Device},
};
use anstyle::{AnsiColor, Effects, Style};
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

const BOLD: Style = Style::new().effects(Effects::BOLD);
const HIGHLIGHT: Style = AnsiColor::Cyan.on_default().effects(Effects::BOLD);
const ATTENTION: Style = AnsiColor::Yellow.on_default();
const SUCCESS: Style = AnsiColor::Green.on_default();

#[derive(Parser)]
#[command(
    version,
    about = "Share one Git repository securely over offline Bluetooth"
)]
pub struct Cli {
    /// User state directory (Git helper uses BLUGIT_HOME)
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Share an existing bare repository until Ctrl+C
    Host {
        repository: PathBuf,
        /// RFCOMM channel 1..30; omit to allocate a free channel automatically
        #[arg(long)]
        channel: Option<Channel>,
    },
    /// Request registration and wait for the host to approve this device
    Join {
        code: ConnectionCode,
        /// Local name used by git clone blugit://NAME
        name: Alias,
    },
    /// List the names registered on this device with join
    List,
    /// Remove a registered name from this device; the host keeps its record of this device
    Forget { name: Alias },
    /// Show this device's identity, or change its display name
    Device {
        #[arg(long)]
        name: Option<String>,
    },
    /// List devices allowed to access this repository
    Peers { repository: PathBuf },
    /// Revoke a device's access; already-started transfers may finish
    Revoke {
        repository: PathBuf,
        device_id: String,
    },
    #[cfg(feature = "test-transport")]
    #[command(hide = true, name = "__test-host")]
    TestHost { repository: PathBuf },
}

/// Returns the exit status.
pub async fn run() -> Result<u8> {
    let cli = Cli::parse();
    let root = match cli.state_dir {
        Some(path) => path,
        None => Device::default_root()?,
    };
    match cli.command {
        Command::Host {
            repository,
            channel,
        } => return host::host(root, &repository, channel).await,
        #[cfg(feature = "test-transport")]
        Command::TestHost { repository } => return host::test_host(root, &repository).await,
        Command::Join { code, name } => tokio::select! {
            result = guest::join(root, code, &name) => result?,
            _ = tokio::signal::ctrl_c() => return Ok(130),
        },
        Command::List => guest::list(root)?,
        Command::Forget { name } => guest::forget(root, &name)?,
        Command::Device { name } => device(root, name)?,
        Command::Peers { repository } => host::peers(root, &repository)?,
        Command::Revoke {
            repository,
            device_id,
        } => host::revoke(root, &repository, &device_id)?,
    }
    Ok(0)
}

fn device(root: PathBuf, name: Option<String>) -> Result<()> {
    let device = Device::open(root, name)?;
    println!(
        "Device: {}\nID: {}\nState: {}",
        device.peer().name,
        device.peer().id,
        device.root().display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::Contact;

    #[test]
    fn cli_exposes_only_v1_operations() {
        let automatic = Cli::try_parse_from(["blugit", "host", "demo.git"]).unwrap();
        assert!(matches!(
            automatic.command,
            Command::Host { channel: None, .. }
        ));
        let specified =
            Cli::try_parse_from(["blugit", "host", "demo.git", "--channel", "8"]).unwrap();
        assert!(
            matches!(specified.command, Command::Host { channel: Some(c), .. } if c.get() == 8)
        );
        assert!(Cli::try_parse_from(["blugit", "host", "demo.git", "--channel", "0"]).is_err());
        assert!(Cli::try_parse_from(["blugit", "list"]).is_ok());
        assert!(Cli::try_parse_from(["blugit", "forget", "demo"]).is_ok());
        assert!(Cli::try_parse_from(["blugit", "forget"]).is_err());
        for command in ["spike", "discover", "devices", "team"] {
            assert!(Cli::try_parse_from(["blugit", command]).is_err());
        }
        let code = ConnectionCode(Contact {
            address: "00:A7:50:41:8D:47".parse().unwrap(),
            channel: Channel::try_from(7).unwrap(),
        })
        .to_string();
        assert!(Cli::try_parse_from(["blugit", "join", &code, "demo"]).is_ok());
        assert!(Cli::try_parse_from(["blugit", "join", &code]).is_err());
        assert!(Cli::try_parse_from(["blugit", "join", &code, "../bad"]).is_err());
        assert!(Cli::try_parse_from(["blugit", "join", "123456", "demo"]).is_err());
        assert!(Cli::try_parse_from(["blugit", "join", &code, "--as", "demo"]).is_err());
    }
}
