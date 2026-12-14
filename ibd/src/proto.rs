//! Wire format for one request over one iroh bi-directional stream.
//!
//! requester -> owner: [u32 BE len][ReqHead JSON][request body ... until FIN]
//! owner -> requester: [u32 BE len][RespHead JSON][response body bytes, streamed as-is]
//!
//! Response bodies (including SSE streams) are piped through unparsed.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const ALPN: &[u8] = b"inferencebuddy/infer/0";
pub const MAX_HEAD: u32 = 64 * 1024;
pub const MAX_BODY: usize = 64 * 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub struct ReqHead {
    pub method: String,
    pub path: String,
    pub content_type: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RespHead {
    pub status: u16,
    pub content_type: Option<String>,
    /// Set when the owner's daemon (not the model) answered, e.g. "not_available".
    pub ib_error: Option<String>,
}

pub async fn write_head<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, head: &T) -> Result<()> {
    let json = serde_json::to_vec(head)?;
    w.write_all(&(json.len() as u32).to_be_bytes()).await?;
    w.write_all(&json).await?;
    Ok(())
}

pub async fn read_head<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(r: &mut R) -> Result<T> {
    let len = r.read_u32().await?;
    if len > MAX_HEAD {
        bail!("head too large: {len}");
    }
    let mut buf = vec![0; len as usize];
    r.read_exact(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}

/// Paths a friend may call on the owner's runtime. Anything else (e.g. the runtime's
/// own admin endpoints such as /v1/vram) is refused.
pub fn path_allowed(path: &str) -> bool {
    let p = path.split('?').next().unwrap_or("");
    matches!(
        p,
        "/v1/chat/completions" | "/v1/completions" | "/v1/models" | "/v1/embeddings"
    )
}

/// Path a friend uses to ask what this machine is doing (answered by ibd itself).
pub const INFO_PATH: &str = "/ib/info";

/// What an owner tells friends about itself.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Info {
    pub available: bool,
    pub status: String,
    pub runtime: Option<String>,
    /// Model ids and aliases this machine serves while available.
    pub models: Vec<String>,
}
