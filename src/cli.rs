use crate::{
    client,
    connection_code::ConnectionCode,
    endpoint::{Channel, Contact},
    git,
    model::Peer,
    platform,
    protocol::{APPROVAL_TIMEOUT, EnrollmentNotice, Notify},
    server::{self, Host, Shutdown},
    storage::{Alias, AliasStore, Device, FileLock, Hints, HostKey, ShareStore, TrustStore},
};
use anstyle::{AnsiColor, Effects, Style};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::{
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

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

// Keep the cancelled prompt until its line has been consumed. A delayed "y"
// for a disconnected guest must never approve the next guest.
#[derive(Default)]
enum ApprovalInput {
    #[default]
    Idle,
    Prompt(tokio::sync::oneshot::Sender<bool>),
    Clear(EnrollmentNotice),
    Closed,
}

/// Approval expires, so call back a host operator who is using another window.
/// Windows Terminal and most others turn this into a sound or a taskbar flash.
fn bell(terminal: bool) -> &'static str {
    if terminal { "\x07" } else { "" }
}

impl ApprovalInput {
    fn request(&mut self, notice: EnrollmentNotice, repository: &Path) {
        match self {
            Self::Closed => {
                anstream::eprintln!("Cannot approve registration: standard input is closed.");
            }
            Self::Idle => {
                let peer = notice.peer;
                anstream::eprintln!(
                    "\n{ATTENTION}!{ATTENTION:#} {BOLD}Registration requested{BOLD:#} from {:?} [{}]\n  Allow read/write access to {:?}? [y/N] ({}s)",
                    peer.name,
                    peer.short_id(),
                    repository,
                    APPROVAL_TIMEOUT.as_secs()
                );
                *self = Self::Prompt(notice.decision);
            }
            Self::Prompt(_) | Self::Clear(_) => {
                anstream::eprintln!("Previous request ended. Press Enter to show the new request.");
                *self = Self::Clear(notice);
            }
        }
    }

    fn answer(&mut self, line: &str, repository: &Path) {
        match std::mem::take(self) {
            Self::Prompt(decision) => {
                let _ = decision.send(line.trim().eq_ignore_ascii_case("y"));
            }
            Self::Clear(notice) if !notice.decision.is_closed() => self.request(notice, repository),
            _ => {}
        }
    }
}

fn approvals(repository: &Path) -> Result<Notify> {
    // A dedicated reader discards unsolicited lines and never blocks the runtime on shutdown.
    let input = Arc::new(Mutex::new(ApprovalInput::Idle));
    let reader = Arc::downgrade(&input);
    let path = repository.to_owned();
    std::thread::Builder::new()
        .name("blugit-approval".into())
        .spawn(move || {
            loop {
                let mut line = String::new();
                let read = io::stdin().read_line(&mut line);
                let Some(input) = reader.upgrade() else { break };
                let mut input = input.lock().unwrap();
                if !matches!(read, Ok(n) if n > 0) {
                    *input = ApprovalInput::Closed;
                    break;
                }
                input.answer(&line, &path);
            }
        })
        .context("start approval input reader")?;
    let path = repository.to_owned();
    Ok(Arc::new(move |notice| {
        eprint!("{}", bell(io::stderr().is_terminal()));
        input.lock().unwrap().request(notice, &path)
    }))
}

fn suggested_alias(repository: &Path) -> Alias {
    let name = repository
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let stem = match name.rsplit_once('.') {
        Some((stem, extension)) if extension.eq_ignore_ascii_case("git") => stem,
        _ => &name,
    };
    let alias = stem
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let alias = alias.trim_start_matches(['-', '_']);
    alias[..alias.len().min(32)]
        .parse()
        .unwrap_or_else(|_| "repo".parse().expect("valid fallback alias"))
}

fn print_host(repository: &Path, peer: &Peer, code: ConnectionCode, automatic: bool) {
    let name = suggested_alias(repository);
    let channel = code.0.channel.get();
    let allocation = if automatic { "automatic" } else { "specified" };
    anstream::println!(
        "{BOLD}Sharing{BOLD:#} {}\
         \n  Device:          {} [{}]\
         \n  Channel:         {channel} ({allocation})\
         \n  Connection code: {HIGHLIGHT}{code}{HIGHLIGHT:#}\
         \n\nOn the guest, run (you can change the local name):\
         \n  {BOLD}blugit join {code} {name}{BOLD:#}",
        repository.display(),
        peer.name,
        peer.short_id(),
    );
    anstream::eprintln!(
        "\nPress {BOLD}Ctrl+C{BOLD:#} to stop sharing. Active transfers may finish."
    );
}

/// Listens again after Bluetooth has been unavailable. The OS may then assign
/// another channel, so a changed connection code has to be shown again.
struct RadioListener<F> {
    /// Closed while reopening, because the old listener may still hold its channel.
    listener: Option<platform::Listener>,
    channel: Option<Channel>,
    code: ConnectionCode,
    show: F,
}
async fn listen(
    requested: Option<Channel>,
    previous: Option<Channel>,
) -> Result<platform::Listener> {
    match requested {
        Some(_) => platform::listen(requested).await,
        None => platform::listen_again(previous).await,
    }
}
fn connection_code(listener: &platform::Listener) -> Result<ConnectionCode> {
    Ok(ConnectionCode(Contact {
        address: listener.address,
        channel: Channel::try_from(listener.channel)?,
    }))
}
#[async_trait::async_trait]
impl<F: Fn(ConnectionCode) + Send> platform::Acceptor for RadioListener<F> {
    async fn accept(&mut self) -> Result<platform::Connection> {
        let listener = self.listener.as_mut().context("Bluetooth is not ready")?;
        listener.accept().await
    }
    async fn reopen(&mut self) -> Result<()> {
        self.listener = None;
        let listener = listen(self.channel, Some(self.code.0.channel)).await?;
        let code = connection_code(&listener)?;
        self.listener = Some(listener);
        eprintln!("Bluetooth is available again; sharing has resumed.");
        if code != self.code {
            eprintln!(
                "The connection code has changed. Registered guests find the new channel automatically.\n"
            );
            (self.show)(code);
            self.code = code;
        }
        Ok(())
    }
}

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

fn root(path: Option<PathBuf>) -> Result<PathBuf> {
    match path {
        Some(p) => Ok(p),
        None => Device::default_root(),
    }
}
fn signals() -> (watch::Receiver<Shutdown>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = watch::channel(Shutdown::Running);
    let task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = tx.send(Shutdown::Drain);
        }
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = tx.send(Shutdown::Abort);
        }
        std::future::pending::<()>().await;
    });
    (rx, task)
}
pub async fn run() -> Result<u8> {
    let cli = Cli::parse();
    let root = root(cli.state_dir)?;
    match cli.command {
        Command::Host {
            repository,
            channel,
        } => {
            let repository = git::validate_repository(&repository).await?;
            let device = Device::open(root, None)?;
            let _lock = FileLock::acquire(&device.root().join("hosting.lock"), false)?;
            let share = ShareStore::register(device.root().into(), &repository)?;
            let (mut rx, signals) = signals();
            let hints = Hints::new(device.root().into());
            let listener = tokio::select! {
                result=listen(channel, hints.hosting_channel())=>result?,
                _=rx.changed()=>{signals.abort();return Ok(130);},
            };
            let code = connection_code(&listener)?;
            let show = {
                let (repository, peer) = (repository.clone(), device.peer().clone());
                move |code: ConnectionCode| {
                    hints.set_hosting_channel(code.0.channel);
                    print_host(&repository, &peer, code, channel.is_none())
                }
            };
            show(code);
            let result = server::run(
                RadioListener {
                    listener: Some(listener),
                    channel,
                    code,
                    show,
                },
                Arc::new(Host::new(device, share, approvals(&repository)?)),
                rx,
            )
            .await;
            signals.abort();
            result?;
        }
        #[cfg(feature = "test-transport")]
        Command::TestHost { repository } => {
            use async_trait::async_trait;
            struct Tcp(tokio::net::TcpListener);
            #[async_trait]
            impl platform::Acceptor for Tcp {
                async fn accept(&mut self) -> Result<platform::Connection> {
                    Ok(Box::new(self.0.accept().await?.0))
                }
                async fn reopen(&mut self) -> Result<()> {
                    Ok(())
                }
            }
            let repository = git::validate_repository(&repository).await?;
            let device = Device::open(root, None)?;
            let _lock = FileLock::acquire(&device.root().join("hosting.lock"), false)?;
            let share = ShareStore::register(device.root().into(), &repository)?;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let code = ConnectionCode(Contact {
                address: "AA:BB:CC:DD:EE:FF".parse()?,
                channel: Channel::try_from(7)?,
            });
            println!(
                "TEST_ADDR={}\nCONNECTION_CODE={code}",
                listener.local_addr()?
            );
            let (rx, signals) = signals();
            let result = server::run(
                Tcp(listener),
                Arc::new(Host::new(device, share, approvals(&repository)?)),
                rx,
            )
            .await;
            signals.abort();
            result?;
        }
        command => {
            tokio::select! {
                result=execute(command,root)=>result?,
                _=tokio::signal::ctrl_c()=>return Ok(130),
            }
        }
    }
    Ok(0)
}
async fn execute(command: Command, root: PathBuf) -> Result<()> {
    match command {
        Command::Device { name } => {
            let d = Device::open(root, name)?;
            println!(
                "Device: {}\nID: {}\nState: {}",
                d.peer().name,
                d.peer().id(),
                d.root().display()
            );
        }
        Command::Join { code, name } => {
            let device = Device::open(root, None)?;
            let host = client::enroll(&device, code.0, &name, |host| {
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
            if let Some(command) =
                helper_environment(device.root(), Device::default_root().ok().as_deref())
            {
                anstream::println!("  {BOLD}{command}{BOLD:#}");
            }
            anstream::println!("  {BOLD}git clone {}{BOLD:#}", name.url());
        }
        Command::List => {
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
        }
        Command::Forget { name } => {
            match AliasStore::new(root).forget(&name)? {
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
        }
        Command::Peers { repository } => {
            let share = ShareStore::load(root, &repository)?;
            let members = share.members()?;
            if members.is_empty() {
                println!("No registered devices.");
            }
            for peer in members.peers {
                println!("{}\t{}", peer.id(), peer.name);
            }
            for record in members.damaged {
                anstream::eprintln!(
                    "{ATTENTION}!{ATTENTION:#} Cannot read the record of device {}: {:#}\
                     \n  The device has no access. Remove the record with blugit revoke, then register it again.",
                    record.id,
                    record.error
                );
            }
        }
        Command::Revoke {
            repository,
            device_id,
        } => {
            let share = ShareStore::load(root, &repository)?;
            let device = share.revoke(&device_id)?;
            println!(
                "Revoked {} [{}]. New connections will be refused.",
                device.name.as_deref().unwrap_or("unreadable record"),
                &device.id[..12]
            );
        }
        _ => unreachable!("hosting is handled separately"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_yes_after_a_disconnect_is_discarded() {
        let make_request = || {
            let (decision, answer) = tokio::sync::oneshot::channel();
            let notice = EnrollmentNotice {
                share: crate::model::ShareId::generate(),
                peer: Peer {
                    name: "Guest".into(),
                    key: [1; 32],
                    ssh_key: [2; 32],
                },
                decision,
            };
            (notice, answer)
        };
        let repo = Path::new("demo.git");
        let mut input = ApprovalInput::Idle;
        let (first, answer) = make_request();
        input.request(first, repo);
        drop(answer);
        let (second, mut answer) = make_request();
        input.request(second, repo);
        input.answer("y\n", repo);
        assert_eq!(
            answer.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );
        input.answer("\n", repo);
        assert!(!answer.try_recv().unwrap());
    }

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

    #[test]
    fn approval_bell_never_reaches_redirected_output() {
        assert_eq!(bell(true), "\x07");
        assert_eq!(bell(false), "");
    }

    #[test]
    fn suggests_a_valid_join_name_from_the_repository() {
        for (repository, expected) in [
            ("../git-test/hoge.git/", "hoge"),
            ("test.git", "test"),
            ("My Project.GIT", "my-project"),
            ("Repo_v2", "repo_v2"),
            ("__Test.Tools.git", "test-tools"),
            ("日本語.git", "repo"),
            (".git", "repo"),
            (
                "abcdefghijklmnopqrstuvwxyz0123456789.git",
                "abcdefghijklmnopqrstuvwxyz012345",
            ),
        ] {
            assert_eq!(suggested_alias(Path::new(repository)).to_string(), expected);
        }
    }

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
