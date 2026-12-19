#![cfg(feature = "test-transport")]
//! Replace only the radio: real CLI registration, remote helper and Git processes.
use std::{
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    time::Duration,
};
use tempfile::TempDir;

struct RunningHost {
    child: Child,
    address: String,
    code: String,
    prompts: mpsc::Receiver<()>,
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    input: std::sync::Mutex<Option<std::process::ChildStdin>>,
}
impl RunningHost {
    fn start(repository: &Path, state: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_blugit"));
        command
            .arg("--state-dir")
            .arg(state)
            .arg("__test-host")
            .arg(repository)
            .env("NO_COLOR", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().unwrap();
        let stderr = child.stderr.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (prompt_tx, prompts) = mpsc::channel();
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let lines = log.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                lines.lock().unwrap().push(line.clone());
                if line.trim().starts_with("Allow read/write access to ") && line.contains("[y/N]")
                {
                    let _ = prompt_tx.send(());
                } else {
                    eprintln!("{line}");
                }
            }
        });
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let lines: Vec<_> = BufReader::new(stdout)
                .lines()
                .take(2)
                .map_while(Result::ok)
                .collect();
            let _ = tx.send(lines);
        });
        let mut host = Self {
            input: std::sync::Mutex::new(child.stdin.take()),
            child,
            address: String::new(),
            code: String::new(),
            prompts,
            log,
        };
        let lines = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("host startup timed out");
        assert_eq!(lines.len(), 2, "host failed to start");
        host.address = lines[0].strip_prefix("TEST_ADDR=").unwrap().to_owned();
        host.code = lines[1]
            .strip_prefix("CONNECTION_CODE=")
            .unwrap()
            .to_owned();
        host
    }
    fn respond(&self, answer: &str) {
        self.prompts
            .recv_timeout(Duration::from_secs(10))
            .expect("host did not ask for approval");
        writeln!(self.input.lock().unwrap().as_mut().unwrap(), "{answer}").unwrap();
    }
    /// The host reports the end of a transfer just after the guest has exited.
    fn wait_for_log(&self, expected: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !self
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains(expected))
        {
            assert!(
                std::time::Instant::now() < deadline,
                "host never logged {expected:?}: {:?}",
                self.log.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Drop for RunningHost {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Harness {
    _directory: TempDir,
    root: PathBuf,
    repository: PathBuf,
    host_state: PathBuf,
    guest_state: PathBuf,
    helper_path: std::ffi::OsString,
    host: RunningHost,
    /// What each channel on the host device leads to, if not only the host on 7.
    routes: Option<String>,
    /// Channels that an SDP query would return, as a JSON list.
    adverts: &'static str,
}
/// A host device on which only channel 7 is in use.
fn route(address: &str) -> String {
    serde_json::json!({ "7": address }).to_string()
}
impl Harness {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_owned();
        let repository = root.join("host repo.git");
        Self::init_bare(&repository);
        let host_state = root.join("host state");
        let guest_state = root.join("guest state");
        let host = RunningHost::start(&repository, &host_state);
        let bin = root.join("helper bin");
        fs::create_dir(&bin).unwrap();
        let helper = Path::new(env!("CARGO_BIN_EXE_git-remote-blugit"));
        fs::copy(helper, bin.join(helper.file_name().unwrap())).unwrap();
        let mut paths = vec![bin];
        paths.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let helper_path = std::env::join_paths(paths).unwrap();
        Self {
            _directory: directory,
            root,
            repository,
            host_state,
            guest_state,
            helper_path,
            host,
            routes: None,
            adverts: "[]",
        }
    }
    fn init_bare(path: &Path) {
        assert!(
            Command::new("git")
                .args(["init", "--bare", "--initial-branch=main"])
                .arg(path)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    fn join(&self) {
        let output = self.enroll("demo", "y");
        assert!(
            output.status.success(),
            "join: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let instructions = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(instructions.contains("git clone blugit://demo"));
        // This guest uses --state-dir, which the helper started by Git cannot see.
        assert!(instructions.contains("BLUGIT_HOME"), "{instructions}");
    }
    fn enroll(&self, name: &str, answer: &str) -> Output {
        self.enroll_at(&self.host, name, answer)
    }
    fn enroll_at(&self, host: &RunningHost, name: &str, answer: &str) -> Output {
        let child = self.request(host, name);
        host.respond(answer);
        child.wait_with_output().unwrap()
    }
    fn request(&self, host: &RunningHost, name: &str) -> Child {
        Self::request_command(&self.guest_state, host, name)
            .spawn()
            .unwrap()
    }
    fn request_command(state: &Path, host: &RunningHost, name: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_blugit"));
        command
            .arg("--state-dir")
            .arg(state)
            .arg("join")
            .arg(&host.code)
            .arg(name)
            .env("BLUGIT_TEST_ROUTES", route(&host.address))
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
    fn routes(&self) -> String {
        self.routes
            .clone()
            .unwrap_or_else(|| route(&self.host.address))
    }
    fn git(&self, cwd: &Path, args: &[&OsStr]) -> Output {
        self.git_command(cwd, args).output().unwrap()
    }
    fn git_command(&self, cwd: &Path, args: &[&OsStr]) -> Command {
        let mut c = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GIT_") {
                c.env_remove(key);
            }
        }
        c.current_dir(cwd)
            .args(args)
            .env("PATH", &self.helper_path)
            .env("BLUGIT_HOME", &self.guest_state)
            .env("BLUGIT_TEST_ROUTES", self.routes())
            .env("BLUGIT_TEST_ADVERTS", self.adverts)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_AUTHOR_NAME", "Blugit Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Blugit Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_TERMINAL_PROMPT", "0");
        c
    }
    fn ok(&self, cwd: &Path, args: &[&str]) -> Vec<u8> {
        let args: Vec<_> = args.iter().map(OsStr::new).collect();
        let output = self.git(cwd, &args);
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }
    fn guest_cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_blugit"))
            .arg("--state-dir")
            .arg(&self.guest_state)
            .args(args)
            .output()
            .unwrap()
    }
    fn host_cli(&self, args: &[&OsStr]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_blugit"))
            .arg("--state-dir")
            .arg(&self.host_state)
            .args(args)
            .output()
            .unwrap()
    }
}

/// Forward every connection on `listener` to the host.
fn relay(listener: std::net::TcpListener, target: String) {
    std::thread::spawn(move || {
        for guest in listener.incoming().map_while(Result::ok) {
            let host = std::net::TcpStream::connect(&target).unwrap();
            for (mut from, mut to) in [
                (guest.try_clone().unwrap(), host.try_clone().unwrap()),
                (host, guest),
            ] {
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut from, &mut to);
                    let _ = to.shutdown(std::net::Shutdown::Both);
                });
            }
        }
    });
}

#[test]
fn join_retries_a_refused_connection_without_asking_the_user_to_start_over() {
    let h = Harness::new();
    // Nothing listens here until the guest has reported its first failure.
    let address = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut guest = Command::new(env!("CARGO_BIN_EXE_blugit"))
        .arg("--state-dir")
        .arg(&h.guest_state)
        .args(["join", &h.host.code, "demo"])
        .env("BLUGIT_TEST_ROUTES", route(&address.to_string()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut errors = BufReader::new(guest.stderr.take().unwrap());
    let mut first = String::new();
    errors.read_line(&mut first).unwrap();
    assert!(first.contains("Trying once more"), "{first}");
    relay(
        std::net::TcpListener::bind(address).unwrap(),
        h.host.address.clone(),
    );
    h.host.respond("y");
    assert!(guest.wait().unwrap().success());
    assert!(h.guest_state.join("aliases/alias-demo.json").exists());
}

#[test]
fn approval_is_scoped_to_one_connection_and_eof_denies() {
    let h = Harness::new();
    let first = h.request(&h.host, "first");
    h.host
        .prompts
        .recv_timeout(Duration::from_secs(10))
        .unwrap();
    // Another device: requests from the same one would take turns.
    let other = h.root.join("other guest state");
    let other = Harness::request_command(&other, &h.host, "other")
        .output()
        .unwrap();
    assert!(!other.status.success());
    assert!(String::from_utf8_lossy(&other.stderr).contains("another registration is pending"));
    drop(h.host.input.lock().unwrap().take());
    assert!(!first.wait_with_output().unwrap().status.success());
    assert!(!h.guest_state.join("hosts").exists());
}

#[test]
fn host_denial_and_bad_connection_code_never_register_a_name() {
    let h = Harness::new();
    let mut bad = h.host.code.clone().into_bytes();
    let last = bad.last_mut().unwrap();
    *last = if *last == b'0' { b'1' } else { b'0' };
    let invalid = Command::new(env!("CARGO_BIN_EXE_blugit"))
        .args(["--state-dir"])
        .arg(&h.guest_state)
        .args(["join", &String::from_utf8(bad).unwrap(), "demo"])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("checksum mismatch"));
    assert!(h.host.prompts.try_recv().is_err());
    for answer in ["n", "", "yes?"] {
        let failed = h.enroll("demo", answer);
        assert!(!failed.status.success());
        assert!(String::from_utf8_lossy(&failed.stderr).contains("host declined registration"));
        assert!(!h.guest_state.join("aliases/alias-demo.json").exists());
        assert!(!h.guest_state.join("hosts").exists());
        let peers = h.host_cli(&[OsStr::new("peers"), h.repository.as_os_str()]);
        assert!(String::from_utf8_lossy(&peers.stdout).contains("No registered devices"));
    }
    h.join();
    h.ok(&h.root, &["clone", "blugit://DEMO", "work"]);
}

#[test]
fn existing_name_keeps_its_repository_when_host_switches_shares() {
    let mut h = Harness::new();
    h.join();
    let alias_path = h.guest_state.join("aliases/alias-demo.json");
    let before = fs::read(&alias_path).unwrap();
    h.host.stop();
    let other = h.root.join("other.git");
    Harness::init_bare(&other);
    h.host = RunningHost::start(&other, &h.host_state);
    let rejected = Command::new(env!("CARGO_BIN_EXE_blugit"))
        .arg("--state-dir")
        .arg(&h.guest_state)
        .args(["join", &h.host.code, "Demo"])
        .env("BLUGIT_TEST_ROUTES", route(&h.host.address))
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("share ID does not match"));
    assert!(h.host.prompts.try_recv().is_err());
    assert_eq!(fs::read(&alias_path).unwrap(), before);
    let output = h.enroll("other", "Y");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    h.ok(&h.root, &["clone", "blugit://other", "other-work"]);
    assert_eq!(fs::read(&alias_path).unwrap(), before);
    let wrong = h.git(
        &h.root,
        &[
            OsStr::new("clone"),
            OsStr::new("blugit://demo"),
            OsStr::new("wrong-work"),
        ],
    );
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("share ID does not match"));
}

#[test]
fn forgetting_a_name_recovers_from_a_reset_host_and_a_replaced_repository() {
    let mut h = Harness::new();
    h.join();
    h.ok(&h.root, &["clone", "blugit://demo", "work"]);
    let listed = h.guest_cli(&["list"]);
    assert!(String::from_utf8_lossy(&listed.stdout).starts_with("blugit://demo\t"));
    // The host lost its keys, but the repository keeps its share ID.
    h.host.stop();
    h.host = RunningHost::start(&h.repository, &h.root.join("reset host state"));
    for name in ["demo", "another-name"] {
        let refused = h.request(&h.host, name).wait_with_output().unwrap();
        let errors = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(!refused.status.success());
        assert!(errors.contains("host key changed"), "{errors}");
        assert!(errors.contains("run blugit forget demo"), "{errors}");
    }
    assert!(h.guest_cli(&["forget", "Demo"]).status.success());
    assert!(!h.guest_cli(&["forget", "demo"]).status.success());
    let listed = h.guest_cli(&["list"]);
    assert!(String::from_utf8_lossy(&listed.stdout).contains("No registered names"));
    h.join();
    // The existing clone keeps its origin.
    h.ok(&h.root.join("work"), &["fetch"]);

    // The host now shares a new repository under the name the guest wants to keep.
    h.host.stop();
    let replacement = h.root.join("replacement.git");
    Harness::init_bare(&replacement);
    h.host = RunningHost::start(&replacement, &h.root.join("reset host state"));
    let refused = h.request(&h.host, "demo").wait_with_output().unwrap();
    let errors = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert!(!refused.status.success());
    assert!(errors.contains("run blugit forget demo"), "{errors}");
    assert!(h.guest_cli(&["forget", "demo"]).status.success());
    h.join();
    h.ok(&h.root, &["clone", "blugit://demo", "replacement work"]);
}

#[test]
fn restart_revocation_and_repository_switch_preserve_boundaries() {
    let mut h = Harness::new();
    h.join();
    let url = "blugit://demo";
    let code = h.host.code.clone();
    h.ok(&h.root, &["clone", url, "work"]);
    h.host.stop();
    h.host = RunningHost::start(&h.repository, &h.host_state);
    assert_eq!(
        h.host.code, code,
        "restart must not change the connection code"
    );
    h.ok(&h.root.join("work"), &["fetch"]);
    let peers = h.host_cli(&[OsStr::new("peers"), h.repository.as_os_str()]);
    assert!(peers.status.success());
    let text = String::from_utf8(peers.stdout).unwrap();
    let id = text.split_whitespace().next().unwrap();
    assert_eq!(id.len(), 64);
    let revoked = h.host_cli(&[
        OsStr::new("revoke"),
        h.repository.as_os_str(),
        OsStr::new(id),
    ]);
    assert!(revoked.status.success());
    let denied = h.git(&h.root.join("work"), &[OsStr::new("fetch")]);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("not registered"));
    assert!(!h.enroll("demo", "n").status.success());
    h.join();
    h.ok(&h.root.join("work"), &["fetch"]);
    assert!(h.repository.join("HEAD").exists());
    h.host.stop();
    let other = h.root.join("other.git");
    Harness::init_bare(&other);
    h.host = RunningHost::start(&other, &h.host_state);
    assert_eq!(
        h.host.code, code,
        "routing code identifies the host, not its repository"
    );
    let wrong = h.git(&h.root.join("work"), &[OsStr::new("fetch")]);
    assert!(!wrong.status.success());
    // The new share has no enrollment for this guest: SSH refuses it before exec.
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("not registered"));
    let new_share = h.git(
        &h.root,
        &[
            OsStr::new("clone"),
            OsStr::new("blugit://other"),
            OsStr::new("unregistered"),
        ],
    );
    assert!(!new_share.status.success());
}

#[test]
fn damaged_device_record_does_not_block_managing_the_others() {
    let h = Harness::new();
    h.join();
    let devices = fs::read_dir(h.host_state.join("shares"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("devices");
    let damaged = "ab".repeat(32);
    fs::write(devices.join(format!("{damaged}.json")), b"{").unwrap();
    let repository = h.repository.as_os_str();
    let peers = h.host_cli(&[OsStr::new("peers"), repository]);
    assert!(peers.status.success());
    let listed = String::from_utf8(peers.stdout).unwrap();
    assert_eq!(listed.lines().count(), 1, "{listed}");
    assert!(String::from_utf8_lossy(&peers.stderr).contains(&damaged));
    for id in [listed.split_whitespace().next().unwrap(), &damaged] {
        let revoked = h.host_cli(&[OsStr::new("revoke"), repository, OsStr::new(id)]);
        assert!(
            revoked.status.success(),
            "{}",
            String::from_utf8_lossy(&revoked.stderr)
        );
    }
    assert_eq!(fs::read_dir(devices).unwrap().count(), 0);
}

#[test]
fn host_log_tells_fetches_from_pushes_and_reports_their_end() {
    let h = Harness::new();
    h.join();
    h.ok(&h.root, &["clone", "blugit://demo", "work"]);
    h.host.wait_for_log("]: fetch started.");
    h.host.wait_for_log("]: fetch ended.");
    assert!(
        !h.host
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("push"))
    );
    let work = h.root.join("work");
    h.ok(&work, &["commit", "--allow-empty", "-m", "change"]);
    h.ok(&work, &["push", "origin", "HEAD:main"]);
    h.host.wait_for_log("]: push started.");
    h.host.wait_for_log("]: push ended.");
    assert!(
        !h.host
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains('\x07')),
        "redirected output must not contain the approval bell"
    );
}

#[test]
fn another_host_cannot_replace_the_running_share() {
    let h = Harness::new();
    let other = h.root.join("other.git");
    Harness::init_bare(&other);
    let result = h.host_cli(&[OsStr::new("__test-host"), other.as_os_str()]);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("another blugit process"));
    assert!(!other.join(".blugit-share.json").exists());
}

#[test]
fn clone_push_pull_binary_rejection_and_rebase() {
    let harness = Harness::new();
    harness.join();
    let url = "blugit://demo";
    harness.ok(
        &harness.root,
        &["-c", "init.defaultBranch=main", "clone", url, "guest one"],
    );
    let first = harness.root.join("guest one");
    let second = harness.root.join("guest two");
    let mut state = 0x11223344u32;
    // Exceed SSH's initial 2 MiB window to exercise flow control in both directions.
    let binary: Vec<_> = (0..3 * 1024 * 1024)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect();
    fs::write(first.join("binary.dat"), &binary).unwrap();
    harness.ok(&first, &["add", "."]);
    harness.ok(&first, &["commit", "-m", "initial binary data"]);
    harness.ok(&first, &["push", "-u", "origin", "main"]);
    harness.ok(&harness.root, &["clone", url, "guest two"]);
    assert_eq!(fs::read(second.join("binary.dat")).unwrap(), binary);
    fs::write(second.join("from-other.txt"), b"second guest\n").unwrap();
    harness.ok(&second, &["add", "."]);
    harness.ok(&second, &["commit", "-m", "other guest change"]);
    harness.ok(&second, &["push"]);
    harness.ok(&first, &["pull", "--ff-only"]);
    assert_eq!(
        fs::read(first.join("from-other.txt")).unwrap(),
        b"second guest\n"
    );
    harness.ok(&first, &["pull", "--ff-only"]);

    fs::write(second.join("remote.txt"), b"remote advance\n").unwrap();
    harness.ok(&second, &["add", "."]);
    harness.ok(&second, &["commit", "-m", "remote advance"]);
    harness.ok(&second, &["push"]);
    let head = harness.ok(&harness.repository, &["rev-parse", "main"]);
    fs::write(first.join("local.txt"), b"local advance\n").unwrap();
    harness.ok(&first, &["add", "."]);
    harness.ok(&first, &["commit", "-m", "local advance"]);
    let rejected = harness.git(&first, &[OsStr::new("push")]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("rejected"));
    assert_eq!(
        harness.ok(&harness.repository, &["rev-parse", "main"]),
        head
    );
    harness.ok(&first, &["pull", "--rebase"]);
    harness.ok(&first, &["push"]);
    assert_eq!(
        harness.ok(&first, &["rev-parse", "HEAD"]),
        harness.ok(&harness.repository, &["rev-parse", "main"])
    );
    harness.ok(&harness.repository, &["fsck", "--full"]);
}

#[test]
fn moved_channel_is_authenticated_and_cached_without_reenrollment() {
    let mut h = Harness::new();
    h.join();
    let alias_path = h.guest_state.join("aliases/alias-demo.json");
    let before: serde_json::Value =
        serde_json::from_slice(&fs::read(&alias_path).unwrap()).unwrap();
    let trust_path = fs::read_dir(h.guest_state.join("hosts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let pinned = fs::read(&trust_path).unwrap();
    h.host.stop();
    h.host = RunningHost::start(&h.repository, &h.host_state);
    let other_repo = h.root.join("other.git");
    Harness::init_bare(&other_repo);
    // Other blugit hosts on the same device, each with keys of its own.
    let neighbour = RunningHost::start(&other_repo, &h.root.join("neighbour state"));
    let stranger = RunningHost::start(&other_repo, &h.root.join("stranger state"));
    h.routes = Some(
        serde_json::json!({"7":neighbour.address,"3":stranger.address,"12":h.host.address})
            .to_string(),
    );
    h.ok(&h.root, &["clone", "blugit://demo", "resolved-work"]);
    let resolved: serde_json::Value =
        serde_json::from_slice(&fs::read(&alias_path).unwrap()).unwrap();
    assert_eq!(resolved["endpoint"]["channel"], 12);
    assert_eq!(resolved["endpoint"]["share"], before["endpoint"]["share"]);
    assert_eq!(
        resolved["endpoint"]["address"],
        before["endpoint"]["address"]
    );
    assert_eq!(fs::read(&trust_path).unwrap(), pinned);
    assert!(
        h.host.prompts.try_recv().is_err(),
        "rediscovery must not require approval"
    );
    h.routes = Some(serde_json::json!({"12":h.host.address}).to_string());
    h.ok(&h.root.join("resolved-work"), &["fetch"]);
    let saved_alias = fs::read(&alias_path).unwrap();
    h.routes = Some(serde_json::json!({"12":stranger.address}).to_string());
    let denied = h.git(&h.root.join("resolved-work"), &[OsStr::new("fetch")]);
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("host key changed"));
    assert_eq!(fs::read(&alias_path).unwrap(), saved_alias);
    assert_eq!(fs::read(&trust_path).unwrap(), pinned);
}

#[test]
fn a_refusal_by_the_registered_host_is_not_repeated_on_every_channel() {
    let mut h = Harness::new();
    h.join();
    h.ok(&h.root, &["clone", "blugit://demo", "work"]);
    let work = h.root.join("work");
    let alias_path = h.guest_state.join("aliases/alias-demo.json");
    let before = fs::read(&alias_path).unwrap();
    let refused = |h: &Harness| {
        let fetched = h.git(&work, &[OsStr::new("fetch")]);
        let errors = String::from_utf8_lossy(&fetched.stderr);
        assert!(!fetched.status.success());
        assert!(errors.contains("share ID does not match"), "{errors}");
        assert!(!errors.contains("locating the registered"), "{errors}");
        assert_eq!(fs::read(&alias_path).unwrap(), before);
    };
    // The registered host, with its pinned key, now shares another repository.
    // It is the only listener; every dial to another channel would reach it too.
    h.host.stop();
    let other_repo = h.root.join("other.git");
    Harness::init_bare(&other_repo);
    h.host = RunningHost::start(&other_repo, &h.host_state);
    let everywhere: serde_json::Map<_, _> = (1..=30)
        .map(|n: u8| (n.to_string(), h.host.address.clone().into()))
        .collect();
    h.routes = Some(serde_json::Value::from(everywhere).to_string());
    // Being registered for the other repository as well must not matter.
    assert!(h.enroll("other", "y").status.success());
    refused(&h);

    h.host.stop();
    h.host = RunningHost::start(&h.repository, &h.host_state);
    h.routes = Some(serde_json::json!({"7":h.host.address,"8":h.host.address}).to_string());
    h.ok(&work, &["fetch"]);
    let peers = h.host_cli(&[OsStr::new("peers"), h.repository.as_os_str()]);
    let peers = String::from_utf8(peers.stdout).unwrap();
    let id = peers.split_whitespace().next().unwrap();
    let revoked = h.host_cli(&[
        OsStr::new("revoke"),
        h.repository.as_os_str(),
        OsStr::new(id),
    ]);
    assert!(revoked.status.success());
    refused(&h);
}

#[test]
fn hosts_that_never_advertise_are_dialed_without_asking_for_their_channel() {
    let mut h = Harness::new();
    h.join();
    h.routes = Some(serde_json::json!({"7":h.host.address,"8":h.host.address}).to_string());
    // Nothing is known about this host yet, so an advertisement is used if found.
    h.adverts = "[8]";
    h.ok(&h.root, &["clone", "blugit://demo", "work"]);
    let channel = |h: &Harness| -> serde_json::Value {
        let alias = fs::read(h.guest_state.join("aliases/alias-demo.json")).unwrap();
        serde_json::from_slice::<serde_json::Value>(&alias).unwrap()["endpoint"]["channel"].clone()
    };
    assert_eq!(channel(&h), 8);
    // Only macOS hosts advertise. Other hosts are not asked again, which this
    // misleading answer would reveal.
    h.adverts = "[12]";
    let work = h.root.join("work");
    let fetched = h.git(&work, &[OsStr::new("fetch")]);
    assert_eq!(fetched.status.success(), !cfg!(target_os = "macos"));
    assert_eq!(channel(&h), 8);
    // A damaged hint falls back to asking.
    let hint = fs::read_dir(h.guest_state.join("hints"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(hint, b"{").unwrap();
    h.adverts = "[7]";
    h.ok(&work, &["fetch"]);
    assert_eq!(channel(&h), 7);
}

#[test]
fn an_empty_clone_starts_on_the_branch_chosen_by_the_host() {
    let h = Harness::new();
    // No default of the guest's own Git can produce this name.
    h.ok(&h.repository, &["symbolic-ref", "HEAD", "refs/heads/trunk"]);
    h.join();
    let branch = |directory: &str| {
        let name = h.ok(
            &h.root.join(directory),
            &["symbolic-ref", "--short", "HEAD"],
        );
        String::from_utf8(name).unwrap().trim().to_owned()
    };
    h.ok(&h.root, &["clone", "blugit://demo", "first"]);
    assert_eq!(branch("first"), "trunk");
    let first = h.root.join("first");
    h.ok(&first, &["commit", "--allow-empty", "-m", "first"]);
    h.ok(&first, &["push", "-u", "origin", "trunk"]);
    // The original protocol stays available, and cannot carry the name.
    let original = ["-c", "protocol.version=0"];
    h.ok(&h.repository, &["symbolic-ref", "HEAD", "refs/heads/other"]);
    for (options, directory, expected) in [(&[][..], "new", true), (&original[..], "old", false)] {
        h.ok(
            &h.root,
            &[options, &["clone", "blugit://demo", directory]].concat(),
        );
        assert_eq!(branch(directory) == "other", expected, "{directory}");
        let work = h.root.join(directory);
        h.ok(&work, &[options, &["fetch"]].concat());
        h.ok(&work, &["rev-parse", "--verify", "origin/trunk"]);
    }
}

/// Git may start a second helper within one command, for example to follow tags.
/// It must never wait for the connection of its own command.
#[test]
fn one_git_command_never_waits_for_itself() {
    let h = Harness::new();
    h.join();
    h.ok(&h.root, &["clone", "blugit://demo", "author"]);
    let author = h.root.join("author");
    let commit = |name: &str| {
        fs::write(author.join(name), name).unwrap();
        h.ok(&author, &["add", "."]);
        h.ok(&author, &["commit", "-m", name]);
    };
    for name in ["one", "two", "three"] {
        commit(name);
    }
    h.ok(&author, &["push", "origin", "HEAD"]);
    h.ok(&h.root, &["clone", "blugit://demo", "reader"]);
    h.ok(
        &h.root,
        &["clone", "--depth", "1", "blugit://demo", "shallow"],
    );
    let is_shallow = || {
        let args = ["rev-parse", "--is-shallow-repository"];
        h.ok(&h.root.join("shallow"), &args).starts_with(b"true")
    };
    assert!(is_shallow());
    // Tags on known commits, then on commits that are still to be fetched.
    h.ok(&author, &["tag", "known-light", "HEAD~1"]);
    h.ok(&author, &["tag", "-a", "known-full", "-m", "x", "HEAD~1"]);
    commit("four");
    h.ok(&author, &["tag", "new-light"]);
    h.ok(&author, &["tag", "-a", "new-full", "-m", "x"]);
    commit("five");
    h.ok(&author, &["push", "--tags", "origin", "HEAD"]);
    let quietly = |directory: &str, args: &[&str]| {
        let args: Vec<_> = args.iter().map(OsStr::new).collect();
        let output = h.git(&h.root.join(directory), &args);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {errors}");
        assert!(
            !errors.contains("waiting for another"),
            "{args:?}: {errors}"
        );
    };
    quietly("reader", &["fetch"]);
    let tags = h.ok(&h.root.join("reader"), &["tag"]);
    assert_eq!(String::from_utf8_lossy(&tags).lines().count(), 4);
    quietly("shallow", &["fetch", "--deepen", "1"]);
    assert!(is_shallow());
    quietly("shallow", &["pull", "--unshallow"]);
    assert!(!is_shallow());
    quietly("shallow", &["fetch", "--shallow-since", "2001-01-01"]);
    quietly("reader", &["fetch", "--prune", "--tags", "--force"]);
}

#[test]
fn operations_with_one_host_take_turns_instead_of_failing() {
    let h = Harness::new();
    h.join();
    h.ok(&h.root, &["clone", "blugit://demo", "work"]);
    let work = h.root.join("work");
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(h.guest_state.join("turns/aabbccddeeff.lock"))
        .unwrap();
    let fetch = || h.git_command(&work, &[OsStr::new("fetch")]);
    let join = || Harness::request_command(&h.guest_state, &h.host, "second-name");
    for mut command in [fetch(), join()] {
        h.host.log.lock().unwrap().clear();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        let mut waiting = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut errors = BufReader::new(waiting.stderr.take().unwrap());
        let mut line = String::new();
        errors.read_line(&mut line).unwrap();
        assert!(line.contains("waiting for another"), "{line}");
        assert!(waiting.try_wait().unwrap().is_none());
        assert!(h.host.log.lock().unwrap().is_empty(), "did not wait");
        fs2::FileExt::unlock(&lock).unwrap();
        assert!(waiting.wait().unwrap().success());
    }
    // Processes that really overlap all succeed.
    let running: Vec<_> = (0..4)
        .map(|_| fetch().stderr(Stdio::null()).spawn().unwrap())
        .collect();
    for mut fetch in running {
        assert!(fetch.wait().unwrap().success());
    }
}

#[test]
fn an_unsaved_channel_does_not_discard_an_authenticated_connection() {
    let mut h = Harness::new();
    h.join();
    h.ok(&h.root, &["clone", "blugit://demo", "work"]);
    let work = h.root.join("work");
    let alias_path = h.guest_state.join("aliases/alias-demo.json");
    let before = fs::read(&alias_path).unwrap();
    h.routes = Some(serde_json::json!({"12":h.host.address}).to_string());
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(h.guest_state.join("aliases/alias-demo.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    let fetched = h.git(&work, &[OsStr::new("fetch")]);
    let errors = String::from_utf8_lossy(&fetched.stderr);
    assert!(fetched.status.success(), "{errors}");
    assert!(
        errors.contains("could not save the host's new channel"),
        "{errors}"
    );
    assert_eq!(fs::read(&alias_path).unwrap(), before);
    drop(lock);
    h.ok(&work, &["fetch"]);
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&alias_path).unwrap()).unwrap();
    assert_eq!(saved["endpoint"]["channel"], 12);
}

#[cfg(unix)]
#[test]
fn ctrl_c_drains_git_instead_of_interrupting_its_receive_hook() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;
    let mut h = Harness::new();
    h.join();
    h.ok(&h.root, &["clone", "blugit://demo", "signal-work"]);
    let work = h.root.join("signal-work");
    fs::write(
        work.join("marker"),
        b"transfer remains active through Ctrl+C\n",
    )
    .unwrap();
    h.ok(&work, &["add", "marker"]);
    h.ok(&work, &["commit", "-m", "test Ctrl+C drain"]);
    let entered = h.root.join("hook.entered");
    let release = h.root.join("hook.release");
    let quote = |p: &Path| format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"));
    let hook = h.repository.join("hooks/pre-receive");
    fs::write(&hook, format!("#!/bin/sh\nprintf entered > {}\nn=0\nwhile [ ! -f {} ] && [ $n -lt 500 ]; do n=$((n+1)); sleep 0.01; done\n[ -f {} ] || exit 1\nprintf 'drain-output-after-stop\\n' >&2\n", quote(&entered), quote(&release), quote(&release))).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let pushing = Command::new("git")
        .current_dir(&work)
        .args(["push", "origin", "HEAD:refs/heads/main"])
        .env("PATH", &h.helper_path)
        .env("BLUGIT_HOME", &h.guest_state)
        .env("BLUGIT_TEST_ROUTES", route(&h.host.address))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !entered.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let reached_hook = entered.exists();
    let host_pid = h.host.child.id() as libc::pid_t;
    // SAFETY: the test spawned this host in its own group. The parent/test runner
    // and push client are outside that group. Deliver the real terminal signal.
    let signalled = reached_hook
        && unsafe {
            libc::getpgid(host_pid) == host_pid && libc::kill(-host_pid, libc::SIGINT) == 0
        };
    std::thread::sleep(Duration::from_millis(150));
    let draining = h.host.child.try_wait().unwrap().is_none();
    fs::write(
        &release,
        b"finish Git after host stopped accepting connections",
    )
    .unwrap();
    let output = pushing.wait_with_output().unwrap();
    assert!(
        reached_hook && signalled,
        "Git did not reach the signal checkpoint"
    );
    assert!(
        draining,
        "Ctrl+C interrupted Git instead of waiting for the active transfer"
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("drain-output-after-stop"));
    assert!(h.host.child.wait().unwrap().success());
    assert_eq!(
        h.ok(&work, &["rev-parse", "HEAD"]),
        h.ok(&h.repository, &["rev-parse", "main"])
    );
}
