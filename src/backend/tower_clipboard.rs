//! The dashboard owns one revocable local image relay per opted-in SSH host.
//! Each terminal offers its own Tower client and redeems one attachment ticket.
use super::{HostId, Path, clipboard::Relay, ssh, state};
use anyhow::{Context, Result, anyhow, ensure};
use cm_core::clipboard::{self, Format, Request, Response};
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tower_protocol::{AttachInfo, ClipboardOffer, ImageFormat};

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

pub(crate) async fn attach(
    socket: &Path,
    grant: &Path,
    id: &str,
    target: &str,
    options: &[String],
) -> Result<()> {
    let reader = vec![
        std::env::current_exe()?.to_string_lossy().into_owned(),
        "clipboard".into(),
        "tower-read".into(),
        grant.to_string_lossy().into_owned(),
    ];
    let offer = ClipboardOffer {
        name: "Miao".into(),
        formats: vec![ImageFormat::Png, ImageFormat::Bmp],
    };
    let (registered, identity) = tokio::sync::oneshot::channel();
    // Poll the provider for the whole attachment, so dropping this future
    // cancels outstanding reads and closes its offer on every exit path.
    let provider =
        tower_clipboard::client::provide(socket, offer, reader, Default::default(), |client| {
            let _ = registered.send(client.clone());
            Ok(())
        });
    tokio::pin!(provider);
    let setup = async {
        let client = tokio::select! {
            result = &mut provider => { result?; anyhow::bail!("Tower closed the clipboard offer") }
            result = identity => result?,
        };
        let info: AttachInfo = tower_clipboard::client::call(
            socket, "session.attach_info",
            serde_json::json!({"id":id, "client_id":client.client_id, "client_token":client.client_token}),
            &Default::default(),
        ).await?;
        ensure!(
            info.clipboard.is_some(),
            "Tower did not grant a clipboard attachment"
        );
        Ok::<_, anyhow::Error>(info)
    };
    let info = match tokio::time::timeout(Duration::from_secs(10), setup)
        .await
        .context("Tower clipboard setup timed out")
        .and_then(|info| info)
    {
        Ok(info) => info,
        Err(error) => {
            eprintln!("Clipboard sharing unavailable: {error}");
            let info = tower_clipboard::client::call(
                socket,
                "session.attach_info",
                serde_json::json!({"id":id}),
                &Default::default(),
            )
            .await?;
            return attach_pool(info, target, options).await;
        }
    };
    let attach = attach_pool(info, target, options);
    tokio::pin!(attach);
    tokio::select! {
        result = &mut attach => result,
        result = &mut provider => {
            // A provider's disconnect revokes clipboard access. A live
            // terminal can continue until its own pool connection ends.
            if let Err(error) = result { tracing::warn!(%error, "Tower clipboard disconnected"); }
            attach.await
        }
    }
}

async fn attach_pool(mut info: AttachInfo, target: &str, options: &[String]) -> Result<()> {
    ensure!(
        Path::new(&info.pool_socket).is_absolute() && !info.pool_socket.contains([':', '\n', '\r']),
        "Tower returned an invalid pool socket path"
    );
    let parent = state::ssh_sock_dir();
    ssh::prepare_socket_dir(&parent)?;
    let directory = tempfile::Builder::new()
        .prefix("pool-")
        .tempdir_in(parent)?;
    let local = directory.path().join("s");
    let remote = std::mem::replace(&mut info.pool_socket, local.to_string_lossy().into_owned());
    let mut forward = super::forward_unix_socket(options, target, &local, &remote, "tower-attach")
        .await
        .context("Could not start the Tower pool SSH forward")?;
    let result = async {
        tokio::time::timeout(Duration::from_secs(15), async {
            while !local.exists() {
                ensure!(
                    forward.try_wait()?.is_none(),
                    "Tower pool SSH forward exited"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("Tower pool SSH forward timed out")??;
        tower_terminal::attach(info)
            .await
            .map_err(|e| anyhow!("{e}"))
    }
    .await;
    super::cancel_unix_forward(options, target, &local, &remote).await;
    result
}
