//! `miao launch` on Tower, run as the real binary against private state
//! roots: the launcher records the session, the agent's hooks reach it through
//! the same binary, and a stop ends both.

use std::os::unix::{fs::PermissionsExt, process::CommandExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tower_agents::runtime::Embedding;
use tower_launcher::local::{Local, Session};

// Stands in for Claude Code: reports through the helper its hooks would call.
const AGENT: &str = r#"#!/bin/sh
printf '%s\n' "$@" > claude.args
payload='{"session_id":"native-claude","model":"fixture-model","root_confirmed":true}'
report() { printf '%s' "$payload" | "$TOWER_HELPER" hook claude-code "$1"; }
report SessionStart
last=
while :; do
  phase=$(cat phase 2>/dev/null || :)
  if [ "$phase" != "$last" ]; then
    case $phase in work) report UserPromptSubmit;; idle) report Stop;; esac
    last=$phase
  fi
  sleep 0.03
done
"#;

/// Longer than any launcher step, so a miss means a lost update rather than a
/// slow machine; the panic names the state being awaited.
const WATCHDOG: Duration = Duration::from_secs(60);

fn await_session(local: &Local, phase: &str, ready: impl Fn(&Session) -> bool) -> Session {
    let deadline = Instant::now() + WATCHDOG;
    loop {
        let sessions = local.sessions().unwrap();
        if let Some(session) = sessions.iter().find(|session| ready(session)) {
            return session.clone();
        }
        assert!(
            Instant::now() < deadline,
            "timed out awaiting {phase}: {sessions:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Ends the launcher's process group when the test does, so a failed
/// assertion leaves no agent behind.
struct Group(std::process::Child);
impl Drop for Group {
    fn drop(&mut self) {
        // SAFETY: signals the group this test created with `process_group(0)`.
        unsafe { libc::kill(-(self.0.id() as i32), libc::SIGKILL) };
        let _ = self.0.wait();
    }
}

fn write(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
}

#[test]
fn a_tower_launch_tracks_its_agent_and_stops_on_request() {
    let root = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(root.path()).unwrap();
    let (state, bin, work) = (root.join("state"), root.join("bin"), root.join("work"));
    for dir in [&bin, &work] {
        std::fs::create_dir(dir).unwrap();
    }
    let agent = bin.join("claude");
    write(&agent, AGENT);
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();

    let miao = env!("CARGO_BIN_EXE_miao");
    let launcher = Command::new(miao)
        .args(["launch", "claude"])
        .arg(&work)
        .args(["--tower", "--launch-id", "L1-1", "--verbose"])
        .env_clear()
        .env("HOME", &root)
        .env("XDG_STATE_HOME", &state)
        // The launch gate only asks whether a supported terminal is present.
        .env("KITTY_PID", "1")
        .env("TERM", "xterm-kitty")
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut launcher = Group(launcher);

    let tower = state.join("captain-miao/tower");
    let local = Local::new(Embedding {
        helper: miao.into(),
        state: tower.to_string_lossy().into_owned(),
        codex_endpoint: None,
    })
    .unwrap();

    let started = await_session(&local, "agent start", |session| {
        session.live
            && session
                .state
                .native
                .as_ref()
                .is_some_and(|native| native.id == "native-claude")
    });
    assert_eq!(started.plan.id, "L1-1");
    assert_eq!(started.state.launcher_pid, launcher.0.id());
    let args = std::fs::read_to_string(work.join("claude.args")).unwrap();
    assert!(
        args.ends_with("--verbose\n") && !args.contains("--tower") && !args.contains("--launch-id"),
        "the agent receives its own arguments and none of the launch's: {args:?}"
    );
    let window: serde_json::Value =
        serde_json::from_slice(&std::fs::read(tower.join("sessions/L1-1/window.json")).unwrap())
            .unwrap();
    assert_eq!(window["terminfo"], "xterm-kitty");

    write(&work.join("phase"), "work");
    await_session(&local, "working", |session| {
        session.state.status == "working"
    });
    write(&work.join("phase"), "idle");
    await_session(&local, "idle", |session| session.state.status == "idle");

    local.stop("L1-1").unwrap();
    let deadline = Instant::now() + WATCHDOG;
    while launcher.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the launcher outlived its stop");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !tower.join("sessions/L1-1").exists(),
        "an ended session leaves no record for the dashboard to list"
    );
}

#[tokio::test]
async fn tower_clipboard_reader_serves_only_the_requested_image_from_its_grant() {
    use cm_core::clipboard::{Format, Request, Response};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let grant = dir.path().join("grant.sock");
    let listener = tokio::net::UnixListener::bind(&grant).unwrap();
    let reader = |format| {
        let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_miao"));
        c.args(["clipboard", "tower-read"])
            .arg(&grant)
            .env("TOWER_CLIPBOARD_FORMAT", format)
            .kill_on_drop(true);
        c
    };
    assert!(
        !reader("text/plain")
            .output()
            .await
            .unwrap()
            .status
            .success()
    );
    let serve = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        assert_eq!(line, Request::Image(Format::Png).to_wire());
        let mut image = Response::Image(Format::Png).to_wire().into_bytes();
        image.extend_from_slice(b"5\nimage0\n");
        stream.get_mut().write_all(&image).await.unwrap();
    };
    let mut command = reader("image/png");
    let (out, ()) = tokio::time::timeout(WATCHDOG, async { tokio::join!(command.output(), serve) })
        .await
        .expect("waiting for the Tower image reader and grant");
    let out = out.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"image");
}

/// A host's Tower daemon and terminal pool, as an attach window meets them.
struct Host {
    dir: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Stands in for the shared SSH connection: a `-L local:remote` forward
        // is a link to the remote socket, and control requests do nothing.
        let ssh = dir.path().join("ssh");
        write(
            &ssh,
            "#!/bin/sh\nspec=\nwhile [ $# -gt 0 ]; do\n  case $1 in\n    -O) exit 0;;\n    \
             -L) spec=$2; shift;;\n  esac\n  shift\ndone\n\
             ln -s \"${spec#*:}\" \"${spec%%:*}\"\nexec sleep 60\n",
        );
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn socket(&self) -> std::path::PathBuf {
        self.dir.path().join("tower.sock")
    }

    fn pool(&self) -> std::path::PathBuf {
        self.dir.path().join("pool.sock")
    }

    fn attach(&self) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_miao"));
        let path = std::env::var("PATH").unwrap();
        command
            .args(["clipboard", "tower-attach"])
            .arg(self.socket())
            .arg(self.dir.path().join("grant.sock"))
            .args(["session-1", "box"])
            .env("PATH", format!("{}:{path}", self.dir.path().display()))
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }

    /// Answer Tower requests until dropped. `info` answers `session.attach_info`.
    fn serve(&self, info: serde_json::Value) -> tokio::task::JoinSet<()> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::UnixListener::bind(self.socket()).unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let info = info.clone();
                clients.spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let mut reply = match request["method"].as_str().unwrap() {
                        "clipboard.offer" => serde_json::json!({
                            "result": {"client_id": "client-1", "client_token": "token-1"},
                        }),
                        "session.attach_info" => info,
                        other => panic!("unexpected request {other}"),
                    };
                    reply["jsonrpc"] = "2.0".into();
                    reply["id"] = request["id"].clone();
                    let reply = format!("{reply}\n");
                    stream.get_mut().write_all(reply.as_bytes()).await.unwrap();
                    // An offer lasts as long as its connection.
                    let _ = stream.read_to_end(&mut Vec::new()).await;
                });
            }
        });
        tasks
    }
}

/// Collect `output` until it contains `wanted`, returning what came with it.
async fn await_output(
    output: &mut (impl tokio::io::AsyncRead + Unpin),
    seen: &mut String,
    wanted: &str,
) {
    use tokio::io::AsyncReadExt;
    let reading = async {
        let mut buf = [0; 4096];
        while !seen.contains(wanted) {
            let n = output.read(&mut buf).await.unwrap();
            assert_ne!(n, 0, "output ended before {wanted:?}: {seen:?}");
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    };
    let finished = tokio::time::timeout(WATCHDOG, reading).await.is_ok();
    assert!(finished, "timed out awaiting {wanted:?}: {seen:?}");
}

async fn await_exit(child: &mut tokio::process::Child, phase: &str) -> std::process::ExitStatus {
    tokio::time::timeout(WATCHDOG, child.wait())
        .await
        .unwrap_or_else(|_| panic!("timed out awaiting {phase}"))
        .unwrap()
}

#[tokio::test]
async fn an_attach_waits_for_its_link_but_not_after_a_refusal() {
    let host = Host::new();
    let mut child = host.attach().stderr(Stdio::piped()).spawn().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut seen = String::new();
    await_output(&mut stderr, &mut seen, "Waiting for box to reconnect").await;
    assert!(
        child.try_wait().unwrap().is_none(),
        "a missing link keeps the window: {seen}"
    );
    assert!(
        !seen.contains("Clipboard"),
        "a lost link is not a clipboard failure: {seen}"
    );

    let _tower = host.serve(serde_json::json!({
        "error": {"code": -32000, "message": "No such session", "data": {"code": "not_found"}},
    }));
    await_output(&mut stderr, &mut seen, "No such session").await;
    assert_eq!(await_exit(&mut child, "the refusal").await.code(), Some(1));
}

#[tokio::test]
async fn a_waiting_attach_stops_when_its_window_closes() {
    let host = Host::new();
    let mut child = host.attach().stderr(Stdio::piped()).spawn().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    await_output(&mut stderr, &mut String::new(), "Waiting for box").await;
    // SAFETY: signals the child this test spawned and has yet to reap, as the
    // attach wrapper does.
    unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) };
    assert!(await_exit(&mut child, "the stop").await.success());
}

#[tokio::test]
async fn an_attach_whose_link_drops_during_setup_attaches_in_the_same_window() {
    use std::os::fd::{FromRawFd, OwnedFd};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    async fn receive(stream: &mut UnixStream) -> serde_json::Value {
        let length = stream.read_u32().await.unwrap() as usize;
        let mut frame = vec![0; length];
        stream.read_exact(&mut frame).await.unwrap();
        assert_eq!(frame[0], 0, "expected a control frame");
        serde_json::from_slice(&frame[1..]).unwrap()
    }
    async fn send(stream: &mut UnixStream, kind: u8, body: &[u8]) {
        stream.write_u32(body.len() as u32 + 1).await.unwrap();
        stream.write_u8(kind).await.unwrap();
        stream.write_all(body).await.unwrap();
    }
    async fn control(stream: &mut UnixStream, body: serde_json::Value) {
        send(stream, 0, body.to_string().as_bytes()).await;
    }

    let host = Host::new();
    let _tower = host.serve(serde_json::json!({"result": {
        "pool_socket": host.pool(),
        "pool_session": "pool-1",
        "clipboard": {"client_id": "client-1", "ticket": "ticket-1"},
    }}));
    let pool = tokio::net::UnixListener::bind(host.pool()).unwrap();

    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty writes two descriptors, owned from here on. macOS
    // declares the optional arguments mutable.
    let (master, slave) = unsafe {
        let null = std::ptr::null_mut();
        let size = std::ptr::null_mut();
        assert_eq!(
            libc::openpty(&mut master, &mut slave, null, std::ptr::null_mut(), size),
            0
        );
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    };
    let mut command = host.attach();
    command
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap());
    // SAFETY: both calls are async-signal-safe and use the child's own stdin.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    let mut screen = tokio::fs::File::from_std(std::fs::File::from(master));
    let mut seen = String::new();

    let accept = async || {
        let accepted = tokio::time::timeout(WATCHDOG, pool.accept()).await;
        let (mut stream, _) = accepted
            .expect("timed out awaiting the pool client")
            .unwrap();
        let hello = receive(&mut stream).await;
        assert_eq!(hello["type"], "hello");
        (stream, hello["version"].clone())
    };
    // The link goes away once the client has greeted the pool.
    drop(accept().await);
    await_output(&mut screen, &mut seen, "Waiting for box to reconnect").await;

    let (mut client, version) = accept().await;
    let capabilities = ["clipboard.images.v1"];
    let hello = serde_json::json!({
        "type": "hello", "version": version, "capabilities": capabilities,
    });
    control(&mut client, hello).await;
    let attach = receive(&mut client).await;
    assert_eq!(
        (&attach["type"], &attach["name"]),
        (&"attach".into(), &"pool-1".into())
    );
    assert_eq!(attach["clipboard"]["ticket"], "ticket-1");
    let size = &attach["size"];
    let attached = serde_json::json!({"type": "attached", "client_id": 1, "size": size});
    control(&mut client, attached).await;
    send(&mut client, 1, b"agent screen").await;
    await_output(&mut screen, &mut seen, "agent screen").await;
    let exited = serde_json::json!({"type": "exited", "name": "pool-1", "code": 0});
    control(&mut client, exited).await;
    // Keep reading, as a terminal does. macOS holds an exiting session leader
    // until everything it wrote has been read.
    let mut screen = screen.into_std().await;
    std::thread::spawn(move || std::io::copy(&mut screen, &mut std::io::sink()));
    let status = await_exit(&mut child, "the end of the session").await;
    assert!(status.success(), "{status}: {seen}");
    drop(slave);
}
