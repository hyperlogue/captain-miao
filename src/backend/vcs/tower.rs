//! A Tower checkout is resolved by the host, including when the session cwd
//! is a subdirectory or a symlink. Only Tower's prepared plan ID can execute it.
use super::super::tower_remote::TowerLink;
use cm_core::vcs::{VcsOutcome, VcsSnapshot};
use serde::Deserialize;
use serde_json::{Value, json};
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
}

async fn resolve(link: &TowerLink, cwd: &str) -> anyhow::Result<Checkout> {
    let value = link
        .request("checkout.resolve", json!({"directory":cwd}))
        .await?;
    Ok(serde_json::from_value(value)?)
}

pub(super) async fn status(link: &TowerLink, cwd: &str) -> Option<VcsSnapshot> {
    match resolve(link, cwd).await {
        Ok(c) => Some(snapshot(c)),
        Err(e) => {
            let outcome = match TowerLink::error_code(&e)? {
                "not_repository" | "not_a_checkout" => VcsOutcome::NotACheckout,
                "path_unavailable" | "not_directory" => VcsOutcome::Missing,
                "denied" | "permission_denied" | "forbidden" => VcsOutcome::Denied,
                _ => VcsOutcome::Error,
            };
            Some(VcsSnapshot {
                outcome,
                ..Default::default()
            })
        }
    }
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
