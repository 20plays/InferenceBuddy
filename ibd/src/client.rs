//! Requester side: a local OpenAI-compatible endpoint that forwards each request to a
//! friend whose machine is available and serves the requested model.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};
use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::future::join_all;
use iroh::{Endpoint, EndpointId, endpoint::Connection};
use tokio::sync::Mutex;
use tokio_util::io::ReaderStream;
use tracing::{info, warn};

use crate::{
    config::Friend,
    owner::OwnerShared,
    proto::{self, Info, ReqHead, RespHead},
};

/// How long a friend's info (availability, models) is trusted before asking again.
const INFO_TTL: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct ClientState {
    pub endpoint: Endpoint,
    pub friends: crate::friends::FriendBook,
    /// One slot per friend, so dialing an offline friend never blocks the others.
    pub conns: Arc<Mutex<HashMap<EndpointId, Arc<Mutex<Option<Connection>>>>>>,
    /// Friends that failed to connect: don't retry before the instant; backoff doubles.
    pub backoff: Arc<std::sync::Mutex<HashMap<EndpointId, (Instant, Duration)>>>,
    pub info_cache: Arc<Mutex<HashMap<EndpointId, (Instant, Option<Info>)>>>,
    pub owner: Arc<OwnerShared>,
    /// Only with --force-idle: lets tests flip the idle signal.
    pub idle_test: Option<Arc<tokio::sync::watch::Sender<bool>>>,
}

pub async fn serve(listen: SocketAddr, state: ClientState) -> Result<()> {
    let app = Router::new()
        .route("/ib/status", get(status))
        .route("/ib/friends", get(friends_view))
        .route("/ib/test/idle/{state}", axum::routing::post(set_idle))
        .route("/v1/models", get(models))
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
            "desktop_idle": s.owner.idle.load(std::sync::atomic::Ordering::SeqCst),
            "inflight": s.owner.inflight(),
            "info": s.owner.info(),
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

/// Every friend with their current info (None = unreachable or not sharing).
async fn all_info(s: &ClientState) -> Vec<(Friend, EndpointId, Option<Info>)> {
    let friends = s.friends.snapshot();
    let infos = join_all(friends.iter().map(|(_, id)| friend_info(s, *id))).await;
    friends.into_iter().zip(infos).map(|((f, id), i)| (f, id, i)).collect()
}

async fn friend_info(s: &ClientState, id: EndpointId) -> Option<Info> {
    if let Some((at, info)) = s.info_cache.lock().await.get(&id)
        && at.elapsed() < INFO_TTL
    {
        return info.clone();
    }
    let head = ReqHead { method: "GET".into(), path: proto::INFO_PATH.into(), content_type: None };
    let info = match open_request(s, id, &head, &[]).await {
        Ok((rh, mut recv)) if rh.status == 200 => recv
            .read_to_end(1024 * 1024)
            .await
            .ok()
            .and_then(|b| serde_json::from_slice::<Info>(&b).ok()),
        Ok(_) => None,
        Err(e) => {
            warn!(friend = %id.fmt_short(), "info request failed: {e:#}");
            s.conns.lock().await.remove(&id);
            None
        }
    };
    s.info_cache.lock().await.insert(id, (Instant::now(), info.clone()));
    info
}

/// GET /v1/models: every model some friend can serve right now.
async fn models(State(s): State<ClientState>) -> Response {
    let mut data: Vec<serde_json::Value> = Vec::new();
    for (friend, _, info) in all_info(&s).await {
        let Some(info) = info.filter(|i| i.available) else { continue };
        for m in info.models {
            if !data.iter().any(|d| d["id"] == m) {
                data.push(serde_json::json!({"id": m, "object": "model", "owned_by": friend.name}));
            }
        }
    }
    Json(serde_json::json!({"object": "list", "data": data})).into_response()
}

/// GET /ib/friends: raw info per friend, for `ibd friends`.
async fn friends_view(State(s): State<ClientState>) -> Response {
    let rows: Vec<serde_json::Value> = all_info(&s)
        .await
        .into_iter()
        .map(|(f, id, info)| serde_json::json!({"name": f.name, "id": id.to_string(), "info": info}))
        .collect();
    Json(rows).into_response()
}

/// Model a request asks for, if any. "any"/"auto"/"" mean whatever is available.
fn requested_model(body: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let m = v.get("model")?.as_str()?;
    (!matches!(m, "" | "any" | "auto")).then(|| m.to_string())
}

async fn forward(State(s): State<ClientState>, req: Request) -> Response {
    let method = req.method().clone();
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
    let model = if method == Method::POST { requested_model(&body) } else { None };

    let infos = all_info(&s).await;
    if infos.is_empty() {
        return err(StatusCode::SERVICE_UNAVAILABLE, "no friends added yet");
    }
    let candidates: Vec<_> = infos
        .iter()
        .filter(|(_, _, i)| i.as_ref().is_some_and(|i| i.available))
        .filter(|(_, _, i)| match (&model, i) {
            (Some(m), Some(i)) => i.models.iter().any(|x| x == m),
            _ => true,
        })
        .collect();
    if candidates.is_empty() {
        let msg = match &model {
            Some(m) => format!("no available friend is serving model \"{m}\" right now (see GET /v1/models)"),
            None => "no friend's machine is available right now".into(),
        };
        return err(StatusCode::SERVICE_UNAVAILABLE, &msg);
    }

    for (friend, id, _) in candidates {
        let head = ReqHead { method: method.to_string(), path: path.clone(), content_type: content_type.clone() };
        match open_request(&s, *id, &head, &body).await {
            Ok((rh, _)) if rh.ib_error.as_deref() == Some("not_available") => {
                info!(friend = %friend.name, "no longer available, trying next");
                s.info_cache.lock().await.remove(id);
            }
            Ok((rh, _)) if rh.ib_error.is_some() => {
                let reason = rh.ib_error.unwrap_or_default();
                let msg = match reason.as_str() {
                    "session_limit" => "the owner's session time limit was reached",
                    "owner_returned" => "the machine's owner came back, so the session ended",
                    "runtime_error" => "the model on the owner's machine failed",
                    "path_not_allowed" => "that API path isn't shared",
                    _ => "the owner's machine refused the request",
                };
                info!(friend = %friend.name, %reason, "request ended by owner");
                let status = StatusCode::from_u16(rh.status).unwrap_or(StatusCode::BAD_GATEWAY);
                return (status, Json(serde_json::json!({"error": {"message": msg, "type": "inferencebuddy", "code": reason}})))
                    .into_response();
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
                s.info_cache.lock().await.remove(id);
            }
        }
    }
    err(StatusCode::SERVICE_UNAVAILABLE, "no friend's machine is available right now")
}

const DIAL_TIMEOUT: Duration = Duration::from_secs(6);
const BACKOFF_MIN: Duration = Duration::from_secs(60);
const BACKOFF_MAX: Duration = Duration::from_secs(300);

async fn connection(s: &ClientState, id: EndpointId) -> Result<Connection> {
    if let Some((until, _)) = s.backoff.lock().unwrap().get(&id)
        && Instant::now() < *until
    {
        bail!("unreachable recently, retrying later");
    }
    let slot = s.conns.lock().await.entry(id).or_default().clone();
    let mut slot = slot.lock().await;
    if let Some(c) = slot.as_ref()
        && c.close_reason().is_none()
    {
        return Ok(c.clone());
    }
    let dial = tokio::time::timeout(DIAL_TIMEOUT, s.endpoint.connect(id, proto::ALPN)).await;
    match dial {
        Ok(Ok(c)) => {
            s.backoff.lock().unwrap().remove(&id);
            *slot = Some(c.clone());
            Ok(c)
        }
        failed => {
            let mut b = s.backoff.lock().unwrap();
            let next = b.get(&id).map_or(BACKOFF_MIN, |(_, d)| (*d * 2).min(BACKOFF_MAX));
            b.insert(id, (Instant::now() + next, next));
            *slot = None;
            match failed {
                Ok(Err(e)) => Err(e.into()),
                _ => Err(anyhow!("connect timed out")),
            }
        }
    }
}

async fn open_request(
    s: &ClientState,
    id: EndpointId,
    head: &ReqHead,
    body: &[u8],
) -> Result<(RespHead, iroh::endpoint::RecvStream)> {
    let conn = connection(s, id).await?;
    let (mut send, mut recv) = conn.open_bi().await?;
    proto::write_head(&mut send, head).await?;
    tokio::io::AsyncWriteExt::write_all(&mut send, body).await?;
    send.finish()?;
    let rh: RespHead = proto::read_head(&mut recv).await?;
    if rh.status == 0 {
        bail!("bad response head");
    }
    Ok((rh, recv))
}
