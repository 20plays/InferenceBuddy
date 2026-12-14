//! Requester side: a local OpenAI-compatible endpoint that forwards each request
//! to the first friend whose machine is available.

use std::{collections::HashMap, net::SocketAddr, sync::Arc};

use anyhow::{Result, anyhow};
use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use iroh::{Endpoint, EndpointId, endpoint::Connection};
use tokio::sync::Mutex;
use tokio_util::io::ReaderStream;
use tracing::{info, warn};

use crate::{

    owner::OwnerShared,
    proto::{self, ReqHead, RespHead},
};

#[derive(Clone)]
pub struct ClientState {
    pub endpoint: Endpoint,
    pub friends: crate::friends::FriendBook,
    pub conns: Arc<Mutex<HashMap<EndpointId, Connection>>>,
    pub owner: Arc<OwnerShared>,
    pub runtime_name: Option<String>,
    /// Only with --force-idle: lets tests flip the idle signal.
    pub idle_test: Option<Arc<tokio::sync::watch::Sender<bool>>>,
}

pub async fn serve(listen: SocketAddr, state: ClientState) -> Result<()> {
    let app = Router::new()
        .route("/ib/status", get(status))
        .route("/ib/test/idle/{state}", axum::routing::post(set_idle))
        .fallback(forward)
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(listen).await?;
    info!("OpenAI-compatible endpoint on http://{listen}/v1");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn status(State(s): State<ClientState>) -> impl IntoResponse {
    Json(serde_json::json!({
        "id": s.endpoint.id().to_string(),
        "owner": {
            "status": *s.owner.status.lock().unwrap(),
            "desktop_idle": s.owner.idle.load(std::sync::atomic::Ordering::SeqCst),
            "available": s.owner.available(),
            "inflight": s.owner.inflight(),
            "runtime": s.runtime_name,
        },
        "friends": s.friends.snapshot().into_iter().map(|(f, _)| f.name).collect::<Vec<_>>(),
    }))
}

async fn set_idle(
    State(s): State<ClientState>,
    axum::extract::Path(state): axum::extract::Path<String>,
) -> Response {
    let Some(tx) = &s.idle_test else {
        return err(StatusCode::NOT_FOUND, "only available with --force-idle");
    };
    let _ = tx.send(state == "on");
    (StatusCode::OK, "ok\n").into_response()
}

fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(serde_json::json!({"error": {"message": msg, "type": "inferencebuddy"}})))
        .into_response()
}

async fn forward(State(s): State<ClientState>, req: Request) -> Response {
    let method = req.method().to_string();
    let path = req.uri().path_and_query().map(|p| p.to_string()).unwrap_or_default();
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let body = match axum::body::to_bytes(req.into_body(), proto::MAX_BODY).await {
        Ok(b) => b,
        Err(_) => return err(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
    };
    if !proto::path_allowed(&path) {
        return err(StatusCode::NOT_FOUND, "not an allowed /v1 path");
    }
    let friends = s.friends.snapshot();
    if friends.is_empty() {
        return err(StatusCode::SERVICE_UNAVAILABLE, "no friends added yet");
    }
    for (friend, id) in friends.iter() {
        let head = ReqHead { method: method.clone(), path: path.clone(), content_type: content_type.clone() };
        match try_friend(&s, *id, &head, &body).await {
            Ok((rh, _)) if rh.ib_error.as_deref() == Some("not_available") => {
                info!(friend = %friend.name, "not available, trying next");
            }
            Ok((rh, recv)) => {
                info!(friend = %friend.name, status = rh.status, "forwarding response");
                let mut resp = Response::builder()
                    .status(StatusCode::from_u16(rh.status).unwrap_or(StatusCode::BAD_GATEWAY))
                    .header("x-inferencebuddy-friend", &friend.name);
                if let Some(ct) = rh.content_type {
                    resp = resp.header(header::CONTENT_TYPE, ct);
                }
                return resp
                    .body(Body::from_stream(ReaderStream::new(recv)))
                    .unwrap_or_else(|_| err(StatusCode::BAD_GATEWAY, "bad response"));
            }
            Err(e) => {
                warn!(friend = %friend.name, "unreachable: {e:#}");
                s.conns.lock().await.remove(id);
            }
        }
    }
    err(StatusCode::SERVICE_UNAVAILABLE, "no friend's machine is available right now")
}

async fn try_friend(
    s: &ClientState,
    id: EndpointId,
    head: &ReqHead,
    body: &[u8],
) -> Result<(RespHead, iroh::endpoint::RecvStream)> {
    let conn = {
        let mut conns = s.conns.lock().await;
        match conns.get(&id) {
            Some(c) if c.close_reason().is_none() => c.clone(),
            _ => {
                let c = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    s.endpoint.connect(id, proto::ALPN),
                )
                .await
                .map_err(|_| anyhow!("connect timed out"))??;
                conns.insert(id, c.clone());
                c
            }
        }
    };
    let (mut send, mut recv) = conn.open_bi().await?;
    proto::write_head(&mut send, head).await?;
    tokio::io::AsyncWriteExt::write_all(&mut send, body).await?;
    send.finish()?;
    let rh: RespHead = proto::read_head(&mut recv).await?;
    Ok((rh, recv))
}
