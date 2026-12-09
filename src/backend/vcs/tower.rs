//! A Tower checkout is resolved by the host, including when the session cwd
//! is a subdirectory or a symlink. Only Tower's prepared plan ID can execute it.
use super::super::tower_remote::TowerLink;
use cm_core::vcs::{REMOTE_REFRESH_INTERVAL, RemoteCheck, VcsCommit, VcsOutcome, VcsSnapshot};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tower_protocol::Checkout;

#[derive(Debug)]
pub(crate) enum Prepared<T> {
    Legacy(Box<T>),
    Tower(Plan),
}

#[derive(Debug)]
pub(crate) struct Plan {
    id: String,
    operation: String,
    pub(crate) branch: String,
    pub(crate) destination: String,
    pub(crate) target: String,
    /// What the push sends, when the host's Tower lists it.
    pub(crate) outgoing: Option<Outgoing>,
}

#[cfg(test)]
impl Plan {
    pub(crate) fn for_test(outgoing: Option<Outgoing>) -> Self {
        Self {
            id: "plan".into(),
            operation: "push".into(),
            branch: "main".into(),
            destination: "example:repo (main)".into(),
            target: "ab12".into(),
            outgoing,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Outgoing {
    /// Newest first; Tower may list fewer than `total`.
    pub(crate) commits: Vec<VcsCommit>,
    pub(crate) total: u64,
}

async fn resolve(link: &TowerLink, cwd: &str) -> anyhow::Result<Checkout> {
    let value = link
        .request("checkout.resolve", json!({"directory":cwd}))
        .await?;
    Ok(serde_json::from_value(value)?)
}

/// The local snapshot, with the checkout it came from when one resolved.
pub(super) async fn status(link: &TowerLink, cwd: &str) -> Option<(VcsSnapshot, Option<Checkout>)> {
    match resolve(link, cwd).await {
        Ok(c) => Some((snapshot(c.clone()), Some(c))),
        Err(e) => {
            let outcome = match TowerLink::error_code(&e)? {
                "not_repository" | "not_a_checkout" => VcsOutcome::NotACheckout,
                "path_unavailable" | "not_directory" => VcsOutcome::Missing,
                "denied" | "permission_denied" | "forbidden" => VcsOutcome::Denied,
                _ => VcsOutcome::Error,
            };
            Some((
                VcsSnapshot {
                    outcome,
                    ..Default::default()
                },
                None,
            ))
        }
    }
}

/// Advertised by a Tower that answers `vcs.remote`.
const REMOTE_CAPABILITY: &str = "vcs.remote.v1";

/// The last upstream check of each checkout on one host. Tower keeps no
/// cooldown of its own, so this enforces [`REMOTE_REFRESH_INTERVAL`] between
/// checks of a checkout, whichever session or command asks.
#[derive(Default)]
pub(crate) struct RemoteChecks(Mutex<HashMap<String, Checked>>);

struct Checked {
    attempted: Instant,
    /// The local state the counts compare. Other evidence is not shown.
    local: Local,
    evidence: Evidence,
}

enum Evidence {
    /// In flight, or discarded because a Git command may have changed the remote.
    None,
    Checked(Remote),
    Failed,
}

#[derive(PartialEq)]
struct Local {
    head: Option<String>,
    branch: Option<String>,
    upstream: Option<String>,
}

impl Local {
    fn of(c: &Checkout) -> Self {
        Self {
            head: c.head.clone(),
            branch: c.branch.clone(),
            upstream: c.tracking_ref.clone(),
        }
    }
}

#[derive(Clone, Copy)]
struct Remote {
    at: u64,
    ahead: u32,
    behind: u32,
    gone: bool,
}

#[derive(Deserialize)]
pub(super) struct RemoteReply {
    checkout_id: String,
    oid: Option<String>,
    ahead: u64,
    behind: u64,
    /// Milliseconds since the epoch.
    checked_at: u64,
}

impl RemoteChecks {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Checked>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reserve a check of `c` if one is allowed now.
    pub(super) fn claim(&self, link: &TowerLink, c: &Checkout) -> bool {
        if !link.supports(REMOTE_CAPABILITY) {
            return false;
        }
        let mut checks = self.lock();
        checks.retain(|_, checked| checked.attempted.elapsed() < Duration::from_secs(3600));
        if checks
            .get(&c.id)
            .is_some_and(|checked| checked.attempted.elapsed() < REMOTE_REFRESH_INTERVAL)
        {
            return false;
        }
        checks.insert(
            c.id.clone(),
            Checked {
                attempted: Instant::now(),
                local: Local::of(c),
                evidence: Evidence::None,
            },
        );
        true
    }

    pub(super) fn record(&self, c: &Checkout, reply: Result<RemoteReply, String>) {
        let evidence = match reply {
            Ok(r) if r.checkout_id == c.id => Evidence::Checked(Remote {
                at: r.checked_at / 1000,
                ahead: r.ahead.try_into().unwrap_or(u32::MAX),
                behind: r.behind.try_into().unwrap_or(u32::MAX),
                gone: r.oid.is_none(),
            }),
            _ => Evidence::Failed,
        };
        if let Some(checked) = self.lock().get_mut(&c.id) {
            checked.evidence = evidence;
        }
    }

    /// Show the last check while the local state it compared is unchanged.
    pub(super) fn apply(&self, c: &Checkout, snap: &mut VcsSnapshot) {
        let checks = self.lock();
        let Some(checked) = checks.get(&c.id).filter(|k| k.local == Local::of(c)) else {
            return;
        };
        match checked.evidence {
            Evidence::None => {}
            Evidence::Checked(r) => {
                snap.ahead = r.ahead;
                snap.behind = r.behind;
                snap.upstream_gone = r.gone;
                snap.remote_check = RemoteCheck::Checked { at: r.at };
            }
            Evidence::Failed => snap.remote_check = RemoteCheck::Failed,
        }
    }

    /// A Git command may have changed the remote. Keep only the cooldown.
    pub(super) fn invalidate(&self) {
        for checked in self.lock().values_mut() {
            checked.evidence = Evidence::None;
        }
    }
}

pub(super) async fn check_remote(
    link: &TowerLink,
    checkout_id: &str,
    socket: Option<String>,
) -> Result<RemoteReply, String> {
    let params = json!({"checkout_id": checkout_id, "auth": auth(socket)});
    let response = link
        .request("vcs.remote", params)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::from_value(response).map_err(|e| e.to_string())
}

fn snapshot(c: Checkout) -> VcsSnapshot {
    VcsSnapshot {
        outcome: if c.available {
            VcsOutcome::Ready
        } else {
            VcsOutcome::Missing
        },
        system: Some(c.system),
        detached: c.branch.is_none() && c.head.is_some(),
        head: c
            .branch
            .or_else(|| c.head.map(|s| s.chars().take(12).collect())),
        dirty: c.dirty,
        conflicts: c.conflicts,
        upstream: c.tracking_ref,
        ahead: c.ahead.unwrap_or_default().try_into().unwrap_or(u32::MAX),
        behind: c.behind.unwrap_or_default().try_into().unwrap_or(u32::MAX),
        ..Default::default()
    }
}

fn auth(socket: Option<String>) -> Value {
    match socket {
        Some(socket) => json!({"kind":"ssh_agent", "socket":socket}),
        None => json!({"kind":"host"}),
    }
}

#[derive(Deserialize)]
struct Operation {
    plan_id: String,
    checkout_id: Option<String>,
    operation: String,
    state: String,
    review: Review,
    error: Option<tower_protocol::RpcError>,
}

#[derive(Deserialize)]
struct Review {
    branch: Option<String>,
    remote: Option<String>,
    target: Option<String>,
    #[serde(default)]
    commits: Vec<ReviewCommit>,
    commit_count: Option<u64>,
}

#[derive(Deserialize)]
struct ReviewCommit {
    time: String,
    author: String,
    subject: String,
}

/// Tower reports strict ISO 8601 (`%cI`); the review renders Git's `%ci`.
/// Anything else passes through verbatim.
fn git_time(iso: &str) -> String {
    let b = iso.as_bytes();
    if iso.len() == 25 && iso.is_ascii() && b[10] == b'T' && b[22] == b':' {
        format!(
            "{} {} {}{}",
            &iso[..10],
            &iso[11..19],
            &iso[19..22],
            &iso[23..]
        )
    } else {
        iso.to_string()
    }
}

pub(super) async fn prepare(
    link: &TowerLink,
    cwd: String,
    operation: &str,
    socket: Option<String>,
) -> Result<Plan, String> {
    let c = resolve(link, &cwd).await.map_err(|e| e.to_string())?;
    let params =
        json!({"checkout_id": c.id, "operation":operation, "options":{}, "auth":auth(socket)});
    let response = link
        .request("vcs.prepare", params)
        .await
        .map_err(|e| e.to_string())?;
    let op: Operation = serde_json::from_value(response).map_err(|e| e.to_string())?;
    if op.plan_id.is_empty()
        || op.operation != operation
        || op.state != "prepared"
        || op.checkout_id.as_deref() != Some(&c.id)
    {
        return Err("Tower returned a different checkout or operation".into());
    }
    let reference = op.review.branch.as_deref().unwrap_or("HEAD");
    let destination = format!(
        "{} ({})",
        op.review.remote.as_deref().unwrap_or("configured remote"),
        reference.strip_prefix("refs/heads/").unwrap_or(reference)
    );
    Ok(Plan {
        id: op.plan_id,
        operation: op.operation,
        branch: c.branch.unwrap_or_else(|| "HEAD".into()),
        destination,
        outgoing: op.review.commit_count.map(|total| Outgoing {
            total,
            commits: op
                .review
                .commits
                .into_iter()
                .map(|c| VcsCommit {
                    time: git_time(&c.time),
                    author: c.author,
                    subject: c.subject,
                })
                .collect(),
        }),
        target: op
            .review
            .target
            .ok_or("Tower did not report the target commit")?,
    })
}

pub(super) async fn execute(
    link: &TowerLink,
    plan: Plan,
    socket: Option<String>,
) -> Result<String, String> {
    let params = json!({"plan_id":plan.id, "auth":auth(socket)});
    let response =
        link.request("vcs.execute", params)
            .await
            .map_err(|e| match TowerLink::error_code(&e) {
                Some("checkout_in_use") => e.to_string(),
                _ => format!("{e}; verify the outcome before retrying"),
            })?;
    let op: Operation = serde_json::from_value(response).map_err(|e| e.to_string())?;
    if op.plan_id != plan.id || op.operation != plan.operation {
        return Err(
            "Tower returned a different Git operation; verify the outcome before retrying".into(),
        );
    }
    match op.state.as_str() {
        "completed" => Ok(format!("Git {} completed", plan.operation)),
        "failed" => Err(op.error.map_or_else(
            || "Tower Git operation failed".into(),
            |e| format!("{}: {}", e.data.code, e.message),
        )),
        state => Err(format!(
            "Tower reports operation {} is {state}; verify the outcome before retrying",
            plan.id
        )),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn git_time_converts_strict_iso_and_keeps_anything_else() {
        assert_eq!(
            super::git_time("2026-12-03T10:04:05+08:00"),
            "2026-12-03 10:04:05 +0800"
        );
        assert_eq!(
            super::git_time("1969-12-31T20:00:00-04:00"),
            "1969-12-31 20:00:00 -0400"
        );
        assert_eq!(super::git_time("yesterday"), "yesterday");
    }
}
