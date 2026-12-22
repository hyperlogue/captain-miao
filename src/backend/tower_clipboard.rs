//! The dashboard owns one revocable local image relay per opted-in SSH host.
//! Each terminal offers its own Tower client and redeems one attachment ticket.
use super::{HostId, Path, clipboard::Relay, ssh, state};
use anyhow::{Context, Result, anyhow, ensure};
use cm_core::clipboard::{self, Format, Request, Response};
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::time::Instant;
use tower_protocol::{AttachInfo, ClipboardClient, ClipboardOffer, ImageFormat, RpcError};

#[derive(Default)]
enum RelayState {
    #[default]
    Idle,
    Active(Relay),
    Retired,
}

#[derive(Default)]
pub(super) struct Grant(Mutex<RelayState>);

impl Grant {
    pub(super) fn retire(&self) {
        *self.0.lock().unwrap() = RelayState::Retired;
    }

    pub(super) fn argv(
        &self,
        host: &HostId,
        id: &str,
        target: &str,
        options: &[String],
    ) -> Result<Vec<String>> {
        let mut state = self.0.lock().unwrap();
        if matches!(*state, RelayState::Idle) {
            *state = RelayState::Active(Relay::start(
                &state::ssh_sock_dir(),
                clipboard::paths::local_socket_path(),
            )?);
        }
        let RelayState::Active(relay) = &*state else {
            anyhow::bail!("Clipboard sharing ended")
        };
        let mut argv = vec![
            std::env::current_exe()?.to_string_lossy().into_owned(),
            "clipboard".into(),
            "tower-attach".into(),
            state::tower_forward_sock(&host.0)
                .to_string_lossy()
                .into_owned(),
            relay.path().to_string_lossy().into_owned(),
            id.into(),
            target.into(),
            "--".into(),
        ];
        argv.extend_from_slice(options);
        Ok(argv)
    }
}

/// Runs inside Tower's bounded reader subprocess, only after an image request.
pub(crate) async fn read(grant: &Path) -> Result<()> {
    let format = std::env::var("TOWER_CLIPBOARD_FORMAT")
        .ok()
        .and_then(|s| Format::from_mime(&s))
        .context("unsupported clipboard format")?;
    let mut client = UnixStream::connect(grant).await?;
    client
        .write_all(Request::Image(format).to_wire().as_bytes())
        .await?;
    let mut input = BufReader::new(client);
    let header = clipboard::read_ascii_line(&mut input, clipboard::MAX_RESPONSE_BYTES).await?;
    ensure!(
        header.as_deref().and_then(Response::parse) == Some(Response::Image(format)),
        "clipboard image unavailable"
    );
    let mut stdout = tokio::io::stdout();
    clipboard::read_body(&mut input, &mut stdout).await?;
    stdout.flush().await?;
    Ok(())
}

/// How long an attach window waits for the dashboard to restore its link.
/// Tokio's clock stops while macOS sleeps, so this counts time awake.
const RECONNECT_WAIT: Duration = Duration::from_secs(30);
const RECONNECT_POLL: Duration = Duration::from_millis(500);
/// Bounds each request made while setting up an attachment.
const SETUP_TIMEOUT: Duration = Duration::from_secs(10);

/// The dashboard's link to the host failed before the attachment settled.
/// Everything else is an answer, which waiting cannot change.
#[derive(Debug)]
struct LinkDown {
    reason: String,
    /// The terminal client may have drawn the session already.
    drawn: bool,
}

impl LinkDown {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            drawn: false,
        }
    }
}

impl std::fmt::Display for LinkDown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for LinkDown {}

/// Tower's client reports every socket failure as a failed clipboard transfer,
/// including those of requests that have nothing to do with the clipboard.
fn request_error(error: RpcError) -> anyhow::Error {
    match error.data.code.as_str() {
        "clipboard_io" | "clipboard_timeout" => {
            LinkDown::new("Tower's forwarded socket is not answering").into()
        }
        _ => error.into(),
    }
}

/// The client does not say how far it got. A link lost within the wrapper's
/// startup grace would leave its window held as a refused attach, so attach
/// again in place. After the grace the wrapper closes the window itself.
fn terminal_error(error: Box<dyn std::error::Error>, ran: Duration) -> anyhow::Error {
    use std::io::ErrorKind;
    let lost = error.is::<tokio::time::error::Elapsed>()
        || error.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                ErrorKind::NotFound
                    | ErrorKind::ConnectionRefused
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::NotConnected
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::TimedOut
            )
        });
    if lost && ran < crate::app::ATTACH_STARTUP_GRACE {
        return LinkDown {
            reason: format!("the terminal connection closed: {error}"),
            drawn: true,
        }
        .into();
    }
    anyhow!("{error}")
}

/// The wrapper stops its client with SIGTERM. Tower's client installs handlers
/// that outlive its own waits, so every other wait here has to listen too.
struct Stop {
    term: Signal,
    int: Signal,
}

impl Stop {
    fn new() -> Result<Self> {
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            int: signal(SignalKind::interrupt())?,
        })
    }

    async fn requested(&mut self) {
        tokio::select! { _ = self.term.recv() => {}, _ = self.int.recv() => {} }
    }
}

/// Attach to a session over the dashboard's forwarded Tower socket.
///
/// A sleeping laptop can drop the link between the dashboard opening this
/// window and this process using it. Wait here for the link to return: the
/// dashboard keeps the window's binding while this process lives, so its next
/// reconnect does not open a second window for the session.
pub(crate) async fn attach(
    socket: &Path,
    grant: &Path,
    id: &str,
    target: &str,
    options: &[String],
) -> Result<()> {
    let attachment = Attachment {
        socket,
        grant,
        id,
        target,
        options,
    };
    let mut stop = Stop::new()?;
    let mut deadline = None;
    let mut reoffered = false;
    loop {
        let down = match attachment.attempt(&mut stop, &mut reoffered).await {
            Ok(()) => return Ok(()),
            Err(error) => error.downcast::<LinkDown>()?,
        };
        let now = Instant::now();
        let first = deadline.is_none();
        ensure!(
            now < *deadline.get_or_insert(now + RECONNECT_WAIT),
            "{target} did not reconnect within {}s: {down}",
            RECONNECT_WAIT.as_secs()
        );
        if down.drawn {
            // Start over on a blank screen, as a new window would.
            eprint!("\x1bc");
        }
        if first || down.drawn {
            eprintln!("Waiting for {target} to reconnect… ({down})");
        }
        tokio::select! {
            () = tokio::time::sleep(RECONNECT_POLL) => {}
            () = stop.requested() => return Ok(()),
        }
    }
}

struct Attachment<'a> {
    socket: &'a Path,
    grant: &'a Path,
    id: &'a str,
    target: &'a str,
    options: &'a [String],
}

impl Attachment<'_> {
    async fn info(&self, client: Option<&ClipboardClient>) -> Result<AttachInfo> {
        let mut params = serde_json::json!({"id": self.id});
        if let Some(client) = client {
            params["client_id"] = serde_json::json!(client.client_id);
            params["client_token"] = serde_json::json!(client.client_token);
        }
        tower_clipboard::client::call(
            self.socket,
            "session.attach_info",
            params,
            &Default::default(),
        )
        .await
        .map_err(request_error)
    }

    /// One attachment, from the clipboard offer to the end of the session. A
    /// requested stop ends it without an error.
    async fn attempt(&self, stop: &mut Stop, reoffered: &mut bool) -> Result<()> {
        let reader = vec![
            std::env::current_exe()?.to_string_lossy().into_owned(),
            "clipboard".into(),
            "tower-read".into(),
            self.grant.to_string_lossy().into_owned(),
        ];
        let offer = ClipboardOffer {
            name: "Miao".into(),
            formats: vec![ImageFormat::Png, ImageFormat::Bmp],
        };
        let (registered, identity) = tokio::sync::oneshot::channel();
        // Poll the provider for the whole attachment, so dropping this future
        // cancels outstanding reads and closes its offer on every exit path.
        let provider = tower_clipboard::client::provide(
            self.socket,
            offer,
            reader,
            Default::default(),
            |client| {
                let _ = registered.send(client.clone());
                Ok(())
            },
        );
        tokio::pin!(provider);
        let setup = async {
            let client = tokio::select! {
                result = &mut provider => {
                    result.map_err(request_error)?;
                    return Err(LinkDown::new("Tower closed the clipboard offer").into());
                }
                result = identity => result?,
            };
            let info = self.info(Some(&client)).await?;
            ensure!(
                info.clipboard.is_some(),
                "Tower did not grant a clipboard attachment"
            );
            Ok(info)
        };
        let setup = tokio::select! {
            setup = tokio::time::timeout(SETUP_TIMEOUT, setup) => setup,
            () = stop.requested() => return Ok(()),
        };
        let error = match setup.unwrap_or_else(|_| Err(anyhow!("Tower clipboard setup timed out")))
        {
            Ok(info) => {
                let attach = self.attach_pool(info, stop);
                tokio::pin!(attach);
                return tokio::select! {
                    result = &mut attach => result,
                    result = &mut provider => {
                        // A provider's disconnect revokes clipboard access. A live
                        // terminal can continue until its own pool connection ends.
                        if let Err(error) = result { tracing::warn!(%error, "Tower clipboard disconnected"); }
                        attach.await
                    }
                };
            }
            Err(error) => error,
        };
        // The clipboard is optional, so whether the session can be reached
        // without it decides between waiting, giving up and going on.
        let plain = tokio::select! {
            info = tokio::time::timeout(SETUP_TIMEOUT, self.info(None)) => info,
            () = stop.requested() => return Ok(()),
        };
        let info = plain
            .unwrap_or_else(|_| Err(LinkDown::new("Tower did not answer in time").into()))
            .inspect_err(|_| *reoffered = false)?;
        // The link can return between the two requests. Offer the clipboard
        // once more before settling for a terminal without it.
        if error.is::<LinkDown>() && !std::mem::replace(reoffered, true) {
            return Err(error);
        }
        eprintln!("Clipboard sharing unavailable: {error}");
        self.attach_pool(info, stop).await
    }

    async fn attach_pool(&self, mut info: AttachInfo, stop: &mut Stop) -> Result<()> {
        ensure!(
            Path::new(&info.pool_socket).is_absolute()
                && !info.pool_socket.contains([':', '\n', '\r']),
            "Tower returned an invalid pool socket path"
        );
        let parent = state::ssh_sock_dir();
        ssh::prepare_socket_dir(&parent)?;
        let directory = tempfile::Builder::new()
            .prefix("pool-")
            .tempdir_in(parent)?;
        let local = directory.path().join("s");
        let remote = std::mem::replace(&mut info.pool_socket, local.to_string_lossy().into_owned());
        let mut forward =
            super::forward_unix_socket(self.options, self.target, &local, &remote, "tower-attach")
                .await
                .context("Could not start the Tower pool SSH forward")?;
        let result = async {
            let ready = tokio::time::timeout(Duration::from_secs(15), async {
                while !local.exists() {
                    if forward.try_wait()?.is_some() {
                        return Err(LinkDown::new("the Tower pool SSH forward exited").into());
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Ok::<_, anyhow::Error>(())
            });
            tokio::select! {
                ready = ready => ready
                    .map_err(|_| LinkDown::new("the Tower pool SSH forward timed out"))??,
                () = stop.requested() => return Ok(()),
            }
            let started = Instant::now();
            tower_terminal::attach(info)
                .await
                .map_err(|error| terminal_error(error, started.elapsed()))
        }
        .await;
        super::cancel_unix_forward(self.options, self.target, &local, &remote).await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[test]
    fn only_a_link_lost_inside_the_startup_grace_attaches_again() {
        let grace = crate::app::ATTACH_STARTUP_GRACE;
        let retries = |error: Error, ran| terminal_error(error.into(), ran).is::<LinkDown>();
        assert!(retries(ErrorKind::UnexpectedEof.into(), Duration::ZERO));
        assert!(retries(ErrorKind::ConnectionRefused.into(), Duration::ZERO));
        // The wrapper closes this window; the dashboard's sweep opens the next.
        assert!(!retries(ErrorKind::UnexpectedEof.into(), grace));
        // The pool's refusals arrive as errors of no particular kind.
        let refusal = Error::other("not_found: session not found");
        assert!(!retries(refusal, Duration::ZERO));
    }

    #[test]
    fn a_refusal_from_tower_is_not_a_lost_link() {
        let error = |code| request_error(RpcError::application(code, "message"));
        assert!(error("clipboard_io").is::<LinkDown>());
        assert!(!error("not_found").is::<LinkDown>());
    }
}
