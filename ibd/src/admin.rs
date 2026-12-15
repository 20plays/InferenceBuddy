//! Changing your other machines from the app: a headless server's model, schedule and
//! budgets are set from your desktop.
//!
//! Only your own machines (listed in your signed machine list) may open this protocol;
//! anyone else is refused before anything is read. A request names one of a short list
//! of /ib/ routes, and the machine runs it against its own local API, exactly as its own
//! app would. Friends can never use it, and invites, groups and machine lists aren't on
//! the list.

use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, bail};
use iroh::{
    EndpointId,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::friends::FriendBook;

pub const ALPN: &[u8] = b"inferencebuddy/admin/0";
const MAX_MSG: usize = 4 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub struct Req {
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub body: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Resp {
    pub status: u16,
    pub body: serde_json::Value,
}

/// What another of your machines may do here.
pub fn allowed(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        ("GET", "/ib/status")
            | ("GET", "/ib/settings")
            | ("POST", "/ib/settings")
            | ("GET", "/ib/runtimes")
            | ("POST", "/ib/runtime/save")
            | ("POST", "/ib/runtime/inspect")
            | ("POST", "/ib/runtime/delete")
            | ("GET", "/ib/runtime/test")
            | ("POST", "/ib/runtime/test")
            | ("POST", "/ib/restart")
            | ("POST", "/ib/share-now")
            // Updates: only ever the newest signed release (see update.rs).
            | ("GET", "/ib/update")
            | ("POST", "/ib/update")
            | ("POST", "/ib/update/check")
            | ("POST", "/ib/update/apply")
    )
}

#[derive(Debug, Clone)]
pub struct Handler {
    pub friends: FriendBook,
    /// This machine's local API, and the token it wants.
    pub listen: SocketAddr,
    pub token: String,
}

impl ProtocolHandler for Handler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let peer = conn.remote_id();
        if !self.friends.peer(&peer).is_some_and(|p| p.own) {
            info!(peer = %peer.fmt_short(), "refused a settings change from a machine that isn't yours");
            conn.close(1u32.into(), b"not one of your machines");
            return Ok(());
        }
        let r = tokio::time::timeout(Duration::from_secs(120), async {
            let (mut send, mut recv) = conn.accept_bi().await?;
            let body = recv.read_to_end(MAX_MSG).await?;
            let resp = match serde_json::from_slice::<Req>(&body) {
                Ok(req) if allowed(&req.method, &req.path) => {
                    info!(path = %req.path, from = %peer.fmt_short(), "one of your machines changed something here");
                    self.local(&req).await.unwrap_or_else(|e| Resp { status: 502, body: serde_json::json!({"error": format!("{e:#}")}) })
                }
                Ok(_) => Resp { status: 403, body: serde_json::json!({"error": "that can't be changed from another machine"}) },
                Err(_) => Resp { status: 400, body: serde_json::json!({"error": "bad request"}) },
            };
            send.write_all(&serde_json::to_vec(&resp)?).await?;
            send.finish()?;
            let _ = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
            anyhow::Ok(())
        })
        .await;
        if let Ok(Err(e)) = r {
            warn!(peer = %peer.fmt_short(), "remote settings request failed: {e:#}");
        }
        Ok(())
    }
}

impl Handler {
    /// Run the request against this machine's own /ib/ API.
    async fn local(&self, req: &Req) -> Result<Resp> {
        let url = format!("http://127.0.0.1:{}{}", self.listen.port(), req.path);
        let c = reqwest::Client::builder().timeout(Duration::from_secs(60)).build()?;
        let mut rb = if req.method == "POST" { c.post(&url) } else { c.get(&url) };
        rb = rb.header(crate::identity::TOKEN_HEADER, &self.token);
        if let Some(b) = &req.body {
            rb = rb.json(b);
        }
        let r = rb.send().await?;
        let status = r.status().as_u16();
        let body = r.json::<serde_json::Value>().await.unwrap_or(serde_json::Value::Null);
        Ok(Resp { status, body })
    }
}

/// Ask one of our own machines to run a request.
pub async fn ask(endpoint: &iroh::Endpoint, device: EndpointId, req: &Req) -> Result<Resp> {
    let conn = match tokio::time::timeout(Duration::from_secs(10), endpoint.connect(device, ALPN)).await {
        Err(_) => bail!("that machine didn't answer; it may be off or offline"),
        Ok(Err(e)) => {
            let m = format!("{e:#}");
            if m.contains("ALPN") || m.contains("protocol") || m.contains("no application protocol") {
                bail!("that machine runs an older ibd; update it there first");
            }
            bail!("couldn't reach that machine: {m}");
        }
        Ok(Ok(c)) => c,
    };
    let resp: Resp = tokio::time::timeout(Duration::from_secs(90), async {
        let (mut send, mut recv) = conn.open_bi().await?;
        send.write_all(&serde_json::to_vec(req)?).await?;
        send.finish()?;
        let body = recv.read_to_end(MAX_MSG).await?;
        anyhow::Ok(serde_json::from_slice(&body)?)
    })
    .await
    .context("that machine didn't answer in time")?
    .map_err(|e| {
        if format!("{e:#}").contains("not one of your machines") {
            anyhow::anyhow!("that machine doesn't count this one as one of yours. If you added it just now, wait a minute and try again")
        } else {
            e
        }
    })?;
    conn.close(0u32.into(), b"done");
    Ok(resp)
}
