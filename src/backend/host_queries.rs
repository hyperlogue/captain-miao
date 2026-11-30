//! Directory and history queries run on the host that owns the session.
mod ssh_workdirs;

use super::{Backend, ClientFrame, ConnState, RemoteBackend, ServerFrame, tower_remote::TowerLink};
use crate::agent::{AgentKind, ResumeCandidate};
use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

impl Backend {
    /// Tower can establish its connection as part of the asynchronous query.
    pub(crate) fn can_query_directories(&self) -> bool {
        match self.conn_state() {
            ConnState::Connected => true,
            ConnState::Connecting => self.is_ssh_tower(),
            _ => false,
        }
    }
}

impl TowerLink {
    async fn directory_query<T: DeserializeOwned>(&self, method: &str, params: Value) -> Result<T> {
        serde_json::from_value(self.request(method, params).await?)
            .with_context(|| format!("invalid Tower reply to {method}"))
    }

    /// Request each harness separately so the per-agent picker limit applies
    /// before sorting. An app-server inventory error must never surface native
    /// Codex threads from a different endpoint.
    pub(crate) async fn resume_candidates(
        self: Arc<Self>,
        limit: usize,
    ) -> (Vec<ResumeCandidate>, Vec<String>) {
        if let Err(error) = self.ready().await {
            return (Vec::new(), vec![error]);
        }
        let mut queries = tokio::task::JoinSet::new();
        for &agent in AgentKind::ALL {
            let Some(harness) = crate::tower::harness(agent) else {
                continue;
            };
            let harness = harness.id();
            let link = self.clone();
            queries.spawn(async move {
                let params = tower_protocol::ConversationListParams {
                    protocol: Some("terminal".into()),
                    harness: Some(harness.into()),
                    mode: (agent == AgentKind::Codex).then(|| "app-server".into()),
                    limit: Some(limit),
                    refresh: true,
                    include_details: true,
                    ..Default::default()
                };
                let reply = link
                    .request("conversation.list", serde_json::to_value(params)?)
                    .await
                    .with_context(|| format!("Tower history for {harness}"))?;
                let list: tower_protocol::ConversationList = serde_json::from_value(reply)?;
                let rows = list
                    .conversations
                    .into_iter()
                    .filter(|c| c.harness == harness && c.protocol == "terminal")
                    .map(|c| ResumeCandidate {
                        agent,
                        session_id: c.native_session_id,
                        cwd: c.cwd,
                        first_prompt: c.first_prompt,
                        custom_title: c.display_name,
                        git_branch: c.git_branch,
                        mtime: UNIX_EPOCH + Duration::from_millis(c.updated_at),
                    })
                    .collect::<Vec<_>>();
                Ok::<_, anyhow::Error>((rows, list.errors))
            });
        }
        let mut candidates = Vec::new();
        let mut errors = Vec::new();
        while let Some(reply) = queries.join_next().await {
            match reply {
                Ok(Ok((rows, issues))) => {
                    candidates.extend(rows);
                    errors.extend(issues);
                }
                Ok(Err(err)) => errors.push(format!("{err:#}")),
                Err(err) => errors.push(err.to_string()),
            }
        }
        candidates.sort_unstable_by(|a, b| {
            b.mtime
                .cmp(&a.mtime)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        errors.sort();
        errors.dedup();
        (candidates, errors)
    }
}

impl RemoteBackend {
    pub(crate) async fn recent_workdirs(&self) -> Result<Vec<String>> {
        if let Some(tower) = self.ssh_tower() {
            return match tower
                .directory_query::<tower_protocol::HostRecentDirectories>(
                    "host.recent_dirs",
                    json!({}),
                )
                .await
            {
                Ok(reply) => Ok(reply.cwds),
                Err(error) if TowerLink::error_code(&error) == Some("unsupported_capability") => {
                    Ok(Vec::new())
                }
                Err(error) => Err(error),
            };
        }
        match self
            .request_within(Duration::from_secs(30), |req_id| {
                ClientFrame::ListRecentDirs { req_id }
            })
            .await
        {
            Some(ServerFrame::RecentDirs { cwds, .. }) => Ok(cwds),
            _ => bail!("Could not load directories: host did not respond"),
        }
    }

    pub(crate) async fn complete_workdir(&self, prefix: String) -> Result<Vec<String>> {
        if let Some(tower) = self.ssh_tower() {
            return ssh_workdirs::complete(tower, &prefix).await;
        }
        match self
            .request_within(Duration::from_secs(30), |req_id| {
                ClientFrame::CompletePath { req_id, prefix }
            })
            .await
        {
            Some(ServerFrame::PathCompletions { matches, .. }) => Ok(matches),
            _ => bail!("Could not complete directory: host did not respond"),
        }
    }

    pub(crate) async fn check_workdir(&self, path: String) -> Result<bool> {
        if let Some(tower) = self.ssh_tower() {
            return ssh_workdirs::check(tower, &path).await;
        }
        match self
            .request_within(Duration::from_secs(30), |req_id| ClientFrame::CheckDir {
                req_id,
                path,
            })
            .await
        {
            Some(ServerFrame::DirChecked { exists, .. }) => Ok(exists),
            _ => bail!("Could not check directory: host did not respond"),
        }
    }

    pub(super) async fn forget_workdir(&self, cwd: String) -> Result<bool> {
        if let Some(tower) = self.ssh_tower() {
            let reply: tower_protocol::HostDirectoryChange = tower
                .directory_query("host.forget_recent_dir", json!({"cwd":cwd}))
                .await?;
            return Ok(reply.ok);
        }
        match self
            .request_within(super::FORGET_RECENT_DIR_TIMEOUT, |req_id| {
                ClientFrame::ForgetRecentDir { req_id, cwd }
            })
            .await
        {
            Some(ServerFrame::RecentDirForgotten { ok, .. }) => Ok(ok),
            _ => bail!("Host did not confirm forgetting a recent directory"),
        }
    }
}
