//! Invites: pairing with a friend, or adding one of your own machines, with a code sent
//! over any chat.
//!
//! `ibd invite <name>` (a friend) or `ibd device link` (your own machine) makes a code
//! that works once, within 24 hours. The code names this person and machine and carries
//! a random 128-bit token; only the token's hash is stored here. The other side runs
//! `ibd join <code>`: its daemon dials this machine on a separate protocol that strangers
//! may use only while an invite is open, and the two exchange signed machine lists.
//! Friends: each adds the other. Own machine: the first machine (the only one with the
//! person key) signs a new list that includes the new machine and sends it the friend list.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use iroh::{
    EndpointId,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    friends::{FriendBook, OwnSync},
    identity::{Device, Roster},
};

pub const ALPN: &[u8] = b"inferencebuddy/join/0";
pub const TTL_SECS: i64 = 86400;
const MAX_MSG: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Friend,
    Device,
    /// A group code (reusable; see groups.rs).
    Group,
}

/// What the code says.
#[derive(Debug, Clone, PartialEq)]
pub struct Code {
    pub kind: Kind,
    pub person: EndpointId,
    pub device: EndpointId,
    pub token: [u8; 16],
    pub expires: i64,
}

const PREFIX: &str = "ibd1-";

impl Code {
    pub fn encode(&self) -> String {
        let mut b = Vec::with_capacity(89);
        b.push(match self.kind {
            Kind::Friend => 0,
            Kind::Device | Kind::Group => 1,
        });
        b.extend_from_slice(self.person.as_bytes());
        b.extend_from_slice(self.device.as_bytes());
        b.extend_from_slice(&self.token);
        b.extend_from_slice(&self.expires.to_be_bytes());
        format!("{PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b))
    }

    pub fn decode(s: &str) -> Result<Self> {
        // Chat apps add spaces, line breaks or quotes around pasted text.
        let s: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
        let body = s.strip_prefix(PREFIX).context("not an InferenceBuddy invite code (they start with ibd1-)")?;
        let b = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body).context("the invite code is damaged")?;
        ensure!(b.len() == 89, "the invite code is incomplete; copy all of it");
        let kind = match b[0] {
            0 => Kind::Friend,
            1 => Kind::Device,
            _ => bail!("unknown invite kind"),
        };
        let key = |r: &[u8]| EndpointId::from_bytes(r.try_into().unwrap()).context("the invite code is damaged");
        Ok(Self {
            kind,
            person: key(&b[1..33])?,
            device: key(&b[33..65])?,
            token: b[65..81].try_into().unwrap(),
            expires: i64::from_be_bytes(b[81..89].try_into().unwrap()),
        })
    }
}

/// An invite this machine made, waiting to be used.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Pending {
    /// blake3 of the token, hex. The token itself isn't kept.
    hash: String,
    kind: Kind,
    /// Your nickname for the friend (friend invites), if you gave one.
    name: String,
    expires: i64,
}

fn path(home: &Path) -> std::path::PathBuf {
    home.join("invites.json")
}

fn load(home: &Path) -> Vec<Pending> {
    let now = crate::history::now();
    let v: Vec<Pending> = std::fs::read(path(home)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    v.into_iter().filter(|p| p.expires > now).collect()
}

fn save(home: &Path, v: &[Pending]) -> Result<()> {
    use std::io::Write;
    let p = path(home);
    let tmp = p.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = crate::fs_private::create_file(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(v)?)?;
    f.sync_all()?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

/// Make an invite; returns the code to send.
pub fn create(home: &Path, kind: Kind, name: &str, person: EndpointId, device: EndpointId) -> Result<String> {
    let token: [u8; 16] = hex::decode(crate::sandbox::random_hex(16))?.try_into().map_err(|_| anyhow::anyhow!("random"))?;
    let expires = crate::history::now() + TTL_SECS;
    let mut v = load(home);
    v.push(Pending { hash: blake3::hash(&token).to_hex().to_string(), kind, name: name.into(), expires });
    save(home, &v)?;
    Ok(Code { kind, person, device, token, expires }.encode())
}

pub fn any_pending(home: &Path) -> bool {
    !load(home).is_empty()
}

/// Use up the invite with this token, if there is a valid one.
fn take(home: &Path, token: &[u8; 16]) -> Option<Pending> {
    let h = blake3::hash(token);
    let mut v = load(home);
    // blake3::Hash compares in constant time.
    let i = v.iter().position(|p| blake3::Hash::from_hex(&p.hash).is_ok_and(|x| x == h))?;
    let p = v.remove(i);
    // Used up before anything is sent back.
    save(home, &v).ok()?;
    Some(p)
}

#[derive(Debug, Serialize, Deserialize)]
struct JoinReq {
    token: String,
    kind: Kind,
    /// Friend invites: the joiner's machines.
    roster: Option<Roster>,
    /// Device invites: what to call the new machine.
    device_name: Option<String>,
    /// Group codes: which group, and the name the joiner goes by.
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    person_name: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct JoinResp {
    error: Option<String>,
    roster: Option<Roster>,
    sync: Option<OwnSync>,
    #[serde(default)]
    group: Option<crate::groups::Group>,
    #[serde(default)]
    rosters: Vec<Roster>,
    /// The name the answering person goes by.
    #[serde(default)]
    person_name: String,
}

/// The name we go by: profile.name, or the hostname.
pub fn my_name(home: &Path) -> String {
    let n = crate::config::load_config(home).map(|c| c.profile.name).unwrap_or_default();
    if n.trim().is_empty() { crate::identity::hostname() } else { n.trim().to_string() }
}

/// Answers `ibd join` from other machines.
#[derive(Debug, Clone)]
pub struct JoinHandler {
    pub home: std::path::PathBuf,
    pub friends: FriendBook,
}

impl ProtocolHandler for JoinHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        // Strangers get nothing unless an invite is open or we're in a group (group codes
        // are reusable).
        if !any_pending(&self.home) && self.friends.groups().joined().is_empty() {
            conn.close(1u32.into(), b"no open invites");
            return Ok(());
        }
        let peer = conn.remote_id();
        let r = tokio::time::timeout(Duration::from_secs(15), async {
            let (mut send, mut recv) = conn.accept_bi().await?;
            let body = recv.read_to_end(MAX_MSG).await?;
            let resp = match serde_json::from_slice::<JoinReq>(&body) {
                Ok(req) => self.handle(peer, req).unwrap_or_else(|e| JoinResp { error: Some(format!("{e:#}")), ..Default::default() }),
                Err(_) => JoinResp { error: Some("bad request".into()), ..Default::default() },
            };
            send.write_all(&serde_json::to_vec(&resp)?).await?;
            send.finish()?;
            // Let the reply arrive before the connection goes away.
            let _ = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
            anyhow::Ok(())
        })
        .await;
        if let Ok(Err(e)) = r {
            warn!(peer = %peer.fmt_short(), "join failed: {e:#}");
        }
        Ok(())
    }
}

impl JoinHandler {
    fn handle(&self, peer: EndpointId, req: JoinReq) -> Result<JoinResp> {
        let token: [u8; 16] = hex::decode(&req.token).ok().and_then(|b| b.try_into().ok()).context("bad request")?;
        if req.kind == Kind::Group {
            let r = req.roster.context("bad request")?;
            ensure!(r.verify() && r.has(&peer), "your machine list isn't validly signed");
            let gid = req.group.context("bad request")?;
            ensure!(self.friends.groups().get(&gid).is_some(), "this group code doesn't work: the machine that made it isn't in that group any more");
            let name = req.person_name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "friend".into());
            let g = self.friends.groups().admit(&gid, &token, crate::groups::Member { person: r.person.clone(), name, since: 0 })?;
            self.friends.reconcile_groups(std::slice::from_ref(&r));
            info!(group = %g.doc.name, "someone joined a group with its code");
            let rosters = g.doc.active().iter().filter_map(|m| self.friends.roster_of(&m.person)).collect();
            return Ok(JoinResp { roster: Some(self.friends.me()), group: Some(g), rosters, person_name: my_name(&self.home), ..Default::default() });
        }
        let Some(p) = take(&self.home, &token) else {
            info!(peer = %peer.fmt_short(), "refused a join with an unknown, used or expired invite");
            bail!("this invite doesn't work: it was already used, it expired, or it was cancelled");
        };
        ensure!(p.kind == req.kind, "bad request");
        match p.kind {
            Kind::Friend => {
                let r = req.roster.context("bad request")?;
                ensure!(r.verify() && r.has(&peer), "your machine list isn't validly signed");
                let their = req.person_name.unwrap_or_default();
                let name = self.friends.add(&their, Some(&p.name), &r)?;
                info!(friend = %name, "new friend joined with an invite");
                Ok(JoinResp { roster: Some(self.friends.me()), person_name: my_name(&self.home), ..Default::default() })
            }
            Kind::Group => bail!("bad request"),
            Kind::Device => {
                let key = crate::identity::person_key(&self.home)
                    .context("only your first machine can add machines")?;
                let me = self.friends.me();
                let mut devices = me.devices.clone();
                if !me.has(&peer) {
                    let name = req.device_name.filter(|n| !n.trim().is_empty()).unwrap_or_else(crate::identity::hostname);
                    let name = crate::identity::unique_device_name(&devices, name.trim());
                    devices.push(Device { id: peer.to_string(), name });
                }
                let r = Roster::sign(&key, me.version + 1, devices);
                crate::identity::save_roster(&self.home, &r)?;
                self.friends.set_me(r.clone());
                info!(machines = r.devices.len(), "added one of your machines");
                Ok(JoinResp { roster: Some(r), sync: Some(self.friends.sync_payload()), person_name: my_name(&self.home), ..Default::default() })
            }
        }
    }
}

/// The joining side: use a code someone sent us. Returns a message for the user.
pub async fn join(
    endpoint: &iroh::Endpoint,
    home: &Path,
    friends: &FriendBook,
    code: &str,
    name: Option<String>,
) -> Result<String> {
    if code.trim_start_matches(|c: char| !c.is_ascii_alphanumeric()).starts_with(crate::groups::CODE_PREFIX) {
        return join_group(endpoint, home, friends, code).await;
    }
    let code = Code::decode(code)?;
    ensure!(code.expires > crate::history::now(), "this invite expired; ask for a new one");
    let me = friends.me();
    ensure!(code.person.to_string() != me.person, "that's your own invite");
    let req = match code.kind {
        Kind::Friend => JoinReq {
            token: hex::encode(code.token),
            kind: code.kind,
            roster: Some(me.clone()),
            device_name: None,
            group: None,
            person_name: Some(my_name(home)),
        },
        Kind::Group => bail!("not an invite code"),
        Kind::Device => {
            ensure!(
                friends.people().is_empty() && me.devices.len() == 1,
                "this machine already has friends or other machines; only a fresh install can join your machines"
            );
            let device_name = name.clone().unwrap_or_else(crate::identity::hostname);
            JoinReq { token: hex::encode(code.token), kind: code.kind, roster: None, device_name: Some(device_name), group: None, person_name: None }
        }
    };
    let resp = ask(endpoint, code.device, &req).await?;
    let r = resp.roster.context("no machine list in the answer")?;
    ensure!(
        r.verify() && r.person == code.person.to_string() && r.has(&code.device),
        "the answer isn't validly signed by the person who made the invite"
    );
    match code.kind {
        Kind::Friend => {
            let used = friends.add(&resp.person_name, name.as_deref(), &r)?;
            Ok(format!("you and {used} are now friends ({} machine(s)).", r.devices.len()))
        }
        Kind::Group => unreachable!(),
        Kind::Device => {
            ensure!(r.has(&endpoint.id()), "the new machine list doesn't include this machine");
            crate::identity::adopt_roster(home, &r)?;
            friends.adopt(r.clone());
            if let Some(sync) = resp.sync {
                friends.merge_own(sync);
            }
            // One name for all your machines: a new machine takes the first one's.
            if !resp.person_name.trim().is_empty()
                && crate::config::load_config(home).is_ok_and(|c| c.profile.name.trim().is_empty())
                && let Err(e) = crate::config::set_name(home, &resp.person_name)
            {
                warn!("could not save your name on this machine: {e:#}");
            }
            Ok(format!("this machine is now one of yours ({} machines).", r.devices.len()))
        }
    }
}

/// Join a group with its code: the member's machine named in it lets us in.
async fn join_group(endpoint: &iroh::Endpoint, home: &Path, friends: &FriendBook, code: &str) -> Result<String> {
    let code = crate::groups::GroupCode::decode(code)?;
    let me = friends.me();
    if let Some(g) = friends.groups().get(&code.group).filter(|g| !g.left) {
        bail!("you're already in {}", g.doc.name);
    }
    let person_name = my_name(home);
    let req = JoinReq {
        token: hex::encode(code.token),
        kind: Kind::Group,
        roster: Some(me.clone()),
        device_name: None,
        group: Some(code.group.clone()),
        person_name: Some(person_name),
    };
    let resp = ask(endpoint, code.contact, &req).await?;
    let g = resp.group.context("no group in the answer")?;
    ensure!(g.doc.id == code.group && g.doc.is_member(&me.person), "the answer doesn't let us in");
    friends.groups().adopt(g.clone())?;
    friends.reconcile_groups(&resp.rosters);
    Ok(format!("you joined {} ({} people).", g.doc.name, g.doc.active().len()))
}

/// Send a join request to a machine and read its answer.
async fn ask(endpoint: &iroh::Endpoint, device: EndpointId, req: &JoinReq) -> Result<JoinResp> {
    let _ = tokio::time::timeout(Duration::from_secs(10), endpoint.online()).await;
    let conn = tokio::time::timeout(Duration::from_secs(20), endpoint.connect(device, ALPN))
        .await
        .context("couldn't reach the machine that made the invite (is its ibd running?)")?
        .context("couldn't reach the machine that made the invite")?;
    let refused = |e: anyhow::Error| {
        if format!("{e:#}").contains("no open invites") {
            anyhow::anyhow!("this invite doesn't work: it was already used, it expired, or it was cancelled")
        } else {
            e
        }
    };
    let resp: JoinResp = tokio::time::timeout(Duration::from_secs(20), async {
        let (mut send, mut recv) = conn.open_bi().await?;
        send.write_all(&serde_json::to_vec(req)?).await?;
        send.finish()?;
        let body = recv.read_to_end(MAX_MSG).await?;
        anyhow::Ok(serde_json::from_slice(&body)?)
    })
    .await
    .context("no answer from the machine that made the invite")?
    .map_err(refused)?;
    conn.close(0u32.into(), b"done");
    if let Some(e) = resp.error {
        bail!("{e}");
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_round_trip_and_single_use() {
        let a = iroh::SecretKey::generate().public();
        let b = iroh::SecretKey::generate().public();
        let dir = std::env::temp_dir().join(format!("ibd-invite-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = create(&dir, Kind::Friend, "bob", a, b).unwrap();
        // Pasted with a line break and quotes.
        let mangled = format!("\"{}\n{}\"", &s[..40], &s[40..]);
        let c = Code::decode(&mangled).unwrap();
        assert_eq!((c.kind, c.person, c.device), (Kind::Friend, a, b));
        assert!(any_pending(&dir));
        assert_eq!(take(&dir, &c.token).unwrap().name, "bob");
        assert!(take(&dir, &c.token).is_none(), "second use refused");
        assert!(take(&dir, &[0; 16]).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
