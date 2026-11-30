//! The pinned Tower daemon lists native Codex rollouts alongside app-server
//! threads, but resolves an app-server resume through thread/read alone.
//! Query its configured host service and apply the same eligibility check.
use anyhow::{Result, anyhow};
use cm_core::agent::{AgentKind, ResumeCandidate};
use cm_core::resume::{Inventory, Snapshot};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use tower_agents::{codex_host, codex_service, runtime};

struct HostInventory {
    // A named socket can also be Codex's default socket. Tower only starts
    // it on demand when its configuration marks it as managed.
    source: Result<(PathBuf, bool), String>,
    inventory: Arc<Inventory>,
}

static HOST_INVENTORY: Mutex<Option<HostInventory>> = Mutex::new(None);

pub(super) fn snapshot(limit: usize, cached_only: bool, per_agent: bool) -> Snapshot {
    let inventory = inventory_for(tower_pal::Paths::discover());
    if cached_only {
        inventory.snapshot(limit, per_agent).unwrap_or_default()
    } else {
        inventory.refresh(limit, per_agent)
    }
}

fn inventory_for(paths: std::io::Result<tower_pal::Paths>) -> Arc<Inventory> {
    let mut current = HOST_INVENTORY.lock().unwrap();
    let configured = paths.map_err(|e| e.to_string()).and_then(|paths| {
        let config = codex_service::Config::load(&paths).map_err(|e| e.to_string())?;
        Ok((paths, config))
    });
    let source = configured
        .as_ref()
        .map(|(_, c)| (c.endpoint.clone(), c.managed))
        .map_err(Clone::clone);
    if let Some(current) = current.as_ref()
        && current.source == source
    {
        return current.inventory.clone();
    }
    let inventory = Arc::new(Inventory::with_codex_lookup(move |limit| {
        let (paths, config) = configured.as_ref().map_err(|e| anyhow!("{e}"))?;
        codex_threads(paths, config.clone(), limit)
    }));
    *current = Some(HostInventory {
        source,
        inventory: inventory.clone(),
    });
    inventory
}

fn codex_threads(
    paths: &tower_pal::Paths,
    config: codex_service::Config,
    limit: usize,
) -> Result<Vec<ResumeCandidate>> {
    runtime::codex_block(async {
        let host = codex_host::ensure_configured(paths, config).await?;
        let endpoint = &host.config.endpoint;
        let mut client = codex_service::Client::connect(endpoint).await?;
        let mut candidates = Vec::new();
        let mut cursor = Value::Null;
        let mut cursors = HashSet::new();
        let mut threads = HashSet::new();
        // Tower bounds a history scan to 50 pages and 4096 conversations.
        for _ in 0..50 {
            let page = client
                .request(
                    "thread/list",
                    json!({
                        "cursor": cursor, "limit": 100,
                        "modelProviders": [], "sortKey": "updated_at", "sortDirection": "desc",
                        "archived": false,
                    }),
                )
                .await?;
            let rows = page["data"]
                .as_array()
                .filter(|rows| rows.len() <= 100)
                .ok_or(codex_service::Error::Protocol)?;
            for row in rows {
                let Some(c) = runtime::codex_candidate(row, endpoint) else {
                    continue;
                };
                if !threads.insert(c.native.id.clone()) {
                    return Err(codex_service::Error::Protocol);
                }
                candidates.push(ResumeCandidate {
                    agent: AgentKind::Codex,
                    session_id: c.native.id,
                    cwd: c.cwd,
                    custom_title: c.title,
                    first_prompt: picker_text(&row["preview"]),
                    git_branch: picker_text(&row["gitInfo"]["branch"]),
                    mtime: UNIX_EPOCH + Duration::from_millis(c.updated_at),
                });
                if candidates.len() == limit.min(4096) {
                    return Ok(candidates);
                }
            }
            match &page["nextCursor"] {
                Value::Null => break,
                Value::String(next)
                    if !next.is_empty() && next.len() <= 4096 && cursors.insert(next.clone()) =>
                {
                    cursor = Value::String(next.clone());
                }
                _ => return Err(codex_service::Error::Protocol),
            }
        }
        Ok(candidates)
    })
    .map_err(|e| anyhow!("{} (Tower app-server)", e.message))
}

// Tower and Miao both keep up to 200 characters of Codex history titles.
// Use the same budget for the other text shown and searched in the picker.
fn picker_text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(200).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    #[tokio::test]
    async fn the_picker_uses_towers_endpoint_and_only_its_resumable_threads() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = tower_pal::Paths::rooted(dir.path().to_owned()).unwrap();
        paths.config_home = dir.path().into();
        std::fs::create_dir(dir.path().join("tower")).unwrap();
        let socket = dir.path().join("custom.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tower_pal::private_socket(&socket).unwrap();
        std::fs::write(
            dir.path().join("tower/config.toml"),
            format!("[codex]\nendpoint = 'unix://{}'\n", socket.display()),
        )
        .unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(Message::Text(frame))) = ws.next().await {
                    let request: Value = serde_json::from_str(&frame).unwrap();
                    let result = match request["method"].as_str().unwrap() {
                        "initialize" => json!({"userAgent": "codex_cli_rs/0.166.0"}),
                        "initialized" => continue,
                        "environment/info" => json!({"shell":{"path":"/bin/bash"}}),
                        "thread/list" if request["params"]["cursor"].is_null() => json!({
                            "data": [{"id":"child","cwd":"/work","updatedAt":10, "parentThreadId":"root"}],
                            "nextCursor":"page-2"
                        }),
                        "thread/list" => {
                            assert_eq!(request["params"]["cursor"], "page-2");
                            json!({"data":[{"id":"root","cwd":"/work","updatedAt":9, "name":"saved",
                                "preview":"提".repeat(201), "gitInfo":{"branch":"ß".repeat(201)}
                            }]})
                        }
                        other => panic!("unexpected inventory call {other}"),
                    };
                    ws.send(Message::text(
                        json!({"id":request["id"], "result":result}).to_string(),
                    ))
                    .await
                    .unwrap();
                }
            }
        });
        let inventory = inventory_for(Ok(paths.clone()));
        assert!(inventory.snapshot(1, true).is_none());
        let snapshot = tokio::task::spawn_blocking(move || inventory.refresh(1, true))
            .await
            .unwrap();
        let rows = snapshot
            .candidates
            .into_iter()
            .filter(|c| c.agent == AgentKind::Codex)
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 1, "{:?}", snapshot.errors);
        assert_eq!(rows[0].session_id, "root");
        assert_eq!(rows[0].custom_title.as_deref(), Some("saved"));
        assert_eq!(rows[0].first_prompt, Some("提".repeat(200)));
        assert_eq!(rows[0].git_branch, Some("ß".repeat(200)));
        assert_eq!(rows[0].mtime, UNIX_EPOCH + Duration::from_secs(9));
        server.await.unwrap();
        let cached = inventory_for(Ok(paths.clone())).snapshot(1, true).unwrap();
        assert!(cached.candidates.iter().any(|c| c.session_id == "root"));
        std::fs::write(
            dir.path().join("tower/config.toml"),
            "[codex]\nendpoint = 'unix://~/another.sock'\n",
        )
        .unwrap();
        assert!(inventory_for(Ok(paths)).snapshot(1, true).is_none());
    }
}
