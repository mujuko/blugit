use crate::model::ShareId;
use anyhow::{Context, Result, bail, ensure};
use russh::{Channel, ChannelMsg};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
};

fn git_command() -> Command {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
}

/// The only environment variable a guest may set, and its only accepted value.
pub(crate) const PROTOCOL_V2: (&str, &str) = ("GIT_PROTOCOL", "version=2");

/// Git tells its own SSH transport which protocol to request, but not a remote
/// helper. Follow the same setting; the version in use since Git 2.26 is 2.
pub(crate) async fn wants_protocol_v2() -> bool {
    // Keep GIT_*: they select the repository and carry `git -c` settings. Git is
    // talking to this process through stdin, so the child must not touch it.
    let setting = Command::new("git")
        .args(["config", "--get", "protocol.version"])
        .stdin(Stdio::null())
        .output()
        .await;
    setting.is_ok_and(|setting| match setting.status.code() {
        Some(0) => setting.stdout.trim_ascii() == b"2",
        Some(1) => true, // not set
        _ => false,
    })
}

pub async fn validate_repository(path: &Path) -> Result<PathBuf> {
    let path = dunce::canonicalize(path).with_context(|| {
        format!(
            "cannot open repository {}; create a new one with: git init --bare --initial-branch=main <path>",
            path.display()
        )
    })?;
    let output = git_command()
        .current_dir(&path)
        .args(["rev-parse", "--is-bare-repository"])
        .output()
        .await
        .context("run Git (is Git installed?)")?;
    // Git explains a missing, damaged or untrusted repository better than we can.
    ensure!(
        output.status.success(),
        "Git cannot use {} as a repository: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    ensure!(
        output.stdout == b"true\n",
        "host requires a bare repository; make a copy to share with: git clone --bare \"{path}\" \"{path}.git\"",
        path = path.display()
    );
    Ok(path)
}

/// Parse a restricted SSH exec without invoking a shell or accepting a path.
pub(crate) fn parse_exec(command: &[u8], share: ShareId) -> Option<&'static str> {
    for (service, subcommand) in [
        ("git-upload-pack", "upload-pack"),
        ("git-receive-pack", "receive-pack"),
    ] {
        if command == format!("{service} '{share}'").as_bytes() {
            return Some(subcommand);
        }
    }
    None
}

pub(crate) fn spawn(service: &str, repository: &Path, protocol_v2: bool) -> Result<Child> {
    let mut command = git_command();
    if protocol_v2 {
        command.env(PROTOCOL_V2.0, PROTOCOL_V2.1);
    }
    // Ctrl+C belongs to the host's drain/abort policy. Letting the terminal
    // broadcast it to Git (and its hooks) would interrupt an authorized transfer.
    #[cfg(windows)]
    command.creation_flags(0x0000_0200); // CREATE_NEW_PROCESS_GROUP
    #[cfg(unix)]
    command.process_group(0);
    command
        .arg(service)
        .arg(repository)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start git {service}"))
}

/// Relay one Git service and return whether Git itself exited successfully.
pub(crate) async fn serve(channel: Channel<russh::server::Msg>, mut child: Child) -> Result<bool> {
    let (mut input, output) = channel.split();
    let mut stdin = Some(child.stdin.take().context("Git stdin")?);
    let stdout = child.stdout.take().context("Git stdout")?;
    let stderr = child.stderr.take().context("Git stderr")?;
    let incoming = async {
        let mut eof = false;
        while let Some(message) = input.wait().await {
            match message {
                ChannelMsg::Data { data } => {
                    ensure!(!eof, "Git data received after EOF");
                    if let Some(pipe) = stdin.as_mut()
                        && let Err(error) = pipe.write_all(&data).await
                    {
                        if error.kind() != std::io::ErrorKind::BrokenPipe {
                            return Err(error.into());
                        }
                        stdin.take();
                    }
                }
                ChannelMsg::Eof => {
                    eof = true;
                    if let Some(mut pipe) = stdin.take() {
                        pipe.shutdown().await?;
                        drop(pipe);
                    }
                }
                ChannelMsg::Close => {
                    bail!("guest closed SSH channel before Git completed");
                }
                _ => {}
            }
        }
        bail!("SSH disconnected before Git completed")
    };
    async fn forward<R: AsyncRead + Unpin>(
        mut source: R,
        output: &russh::ChannelWriteHalf<russh::server::Msg>,
        stderr: bool,
    ) -> Result<()> {
        let mut buffer = vec![0; crate::platform::CHUNK];
        loop {
            let count = source.read(&mut buffer).await?;
            if count == 0 {
                return Ok(());
            }
            if stderr {
                output.extended_data(1, &buffer[..count]).await?;
            } else {
                output.data(&buffer[..count]).await?;
            }
        }
    }
    let outgoing = async {
        tokio::try_join!(
            forward(stdout, &output, false),
            forward(stderr, &output, true)
        )?;
        let status = child.wait().await?;
        output
            .exit_status(status.code().unwrap_or(1) as u32)
            .await?;
        output.eof().await?;
        output.close().await?;
        Ok::<_, anyhow::Error>(status.success())
    };
    tokio::pin!(incoming, outgoing);
    tokio::select! {
        result = &mut incoming => result,
        result = &mut outgoing => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn unusable_repositories_are_explained_by_their_actual_problem() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let init = |args: &[&str], path: &Path| -> Result<()> {
            let output = std::process::Command::new("git")
                .arg("init")
                .args(args)
                .arg(path)
                .output()?;
            ensure!(output.status.success(), "git init failed");
            Ok(())
        };
        let bare = dir.path().join("shared.git");
        init(&["--bare"], &bare)?;
        assert_eq!(
            validate_repository(&bare).await?,
            dunce::canonicalize(&bare)?
        );
        let project = dir.path().join("project");
        init(&[], &project)?;
        std::fs::write(bare.join("config"), "[core\n")?;
        for (path, expected, unrelated) in [
            (&project, "git clone --bare", "git init"),
            (
                &dir.path().join("missing.git"),
                "git init --bare",
                "git clone",
            ),
            (&bare, "config", "git init"),
        ] {
            let error = format!("{:#}", validate_repository(path).await.unwrap_err());
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains(unrelated), "{error}");
        }
        Ok(())
    }
    #[test]
    fn exec_accepts_only_git_services_for_the_hosted_share() {
        let share = ShareId::generate();
        assert_eq!(
            parse_exec(format!("git-upload-pack '{share}'").as_bytes(), share),
            Some("upload-pack")
        );
        assert_eq!(
            parse_exec(format!("git-receive-pack '{share}'").as_bytes(), share),
            Some("receive-pack")
        );
        for command in [
            format!("git-upload-pack '{}'", ShareId::generate()),
            "git-upload-pack '../other.git'".into(),
            format!("git-upload-pack '{share}'; echo injected"),
            "sh".into(),
        ] {
            assert_eq!(parse_exec(command.as_bytes(), share), None);
        }
    }
}
