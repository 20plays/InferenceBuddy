//! Groups: a circle of friends who are all friends with each other. Anyone in the group
//! can hand out its code (reusable until a member makes a new one), and joining makes
//! you friends with every member, both ways. Each member's own budgets and allowances
//! still apply.
//!
//! A group has its own key, held by every member's machines. The member list is a signed
//! document that members pass to each other in presence; two lists made at the same time
//! (two people joined through different members) merge: a person is in the group if they
//! joined after they were last removed. Every change bumps the version and is re-signed.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use base64::Engine;
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::identity::Roster;

const SIG_PREFIX: &[u8] = b"inferencebuddy group v1\0";
pub const CODE_PREFIX: &str = "ibg1-";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub person: String,
    /// The name they gave themselves.
    pub name: String,
    /// Group version at which they (re)joined.
    pub since: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removal {
    pub person: String,
    pub at: u64,
}

/// The signed member list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupDoc {
    /// The group's public key.
    pub id: String,
    pub name: String,
    pub version: u64,
    pub members: Vec<Member>,
    pub removed: Vec<Removal>,
    /// blake3 of the current join token, and the version it was made at (newest wins).
    pub token_hash: String,
    pub token_at: u64,
    pub sig: String,
}

impl GroupDoc {
    fn body(&self) -> Vec<u8> {
        let mut b = SIG_PREFIX.to_vec();
        let v = (&self.id, &self.name, self.version, &self.members, &self.removed, &self.token_hash, self.token_at);
        b.extend(serde_json::to_vec(&v).unwrap_or_default());
        b
    }

    fn sign(mut self, key: &SecretKey) -> Self {
        self.members.sort_by(|a, b| a.person.cmp(&b.person));
        self.removed.sort_by(|a, b| a.person.cmp(&b.person));
        self.sig = hex::encode(key.sign(&self.body()).to_bytes());
        self
    }

    pub fn verify(&self) -> bool {
        let Ok(id) = self.id.parse::<iroh::PublicKey>() else { return false };
        let Some(sig) = hex::decode(&self.sig).ok().and_then(|b| <[u8; 64]>::try_from(b).ok()) else { return false };
        id.verify(&self.body(), &iroh::Signature::from_bytes(&sig)).is_ok()
    }

    /// Members right now.
    pub fn active(&self) -> Vec<&Member> {
        self.members
            .iter()
            .filter(|m| !self.removed.iter().any(|r| r.person == m.person && r.at >= m.since))
            .collect()
    }

    pub fn is_member(&self, person: &str) -> bool {
        self.active().iter().any(|m| m.person == person)
    }

    /// Both lists together; None when `other` adds nothing.
    fn merged(&self, other: &GroupDoc) -> Option<GroupDoc> {
        let mut out = self.clone();
        for m in &other.members {
            match out.members.iter_mut().find(|x| x.person == m.person) {
                Some(x) if m.since > x.since => *x = m.clone(),
                Some(_) => {}
                None => out.members.push(m.clone()),
            }
        }
        for r in &other.removed {
            match out.removed.iter_mut().find(|x| x.person == r.person) {
                Some(x) if r.at > x.at => *x = r.clone(),
                Some(_) => {}
                None => out.removed.push(r.clone()),
            }
        }
        if other.version > out.version {
            out.name = other.name.clone();
        }
        if other.token_at > out.token_at {
            out.token_hash = other.token_hash.clone();
            out.token_at = other.token_at;
        }
        out.version = out.version.max(other.version);
        (!same_content(&out, self)).then_some(out)
    }
}

/// Same members, removals, name and token (version and signature aside).
fn same_content(a: &GroupDoc, b: &GroupDoc) -> bool {
    let norm = |d: &GroupDoc| {
        let mut d = d.clone();
        d.members.sort_by(|x, y| x.person.cmp(&y.person));
        d.removed.sort_by(|x, y| x.person.cmp(&y.person));
        d.sig.clear();
        d.version = 0;
        d
    };
    norm(a) == norm(b)
}

/// A group this person belongs to (or left: kept so members still hear that we left).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Group {
    pub doc: GroupDoc,
    /// The group's secret key, hex: every member can add and remove people.
    pub secret: String,
    /// The current join token, hex (members can show the code again).
    pub token: String,
    #[serde(default)]
    pub left: bool,
}

impl Group {
    fn key(&self) -> Option<SecretKey> {
        let b: [u8; 32] = hex::decode(&self.secret).ok()?.try_into().ok()?;
        Some(SecretKey::from_bytes(&b))
    }

    /// The code to share: this group, this machine to contact, the token.
    pub fn code(&self, contact: EndpointId) -> String {
        let mut b = Vec::with_capacity(80);
        b.extend(hex::decode(&self.doc.id).unwrap_or_default());
        b.extend_from_slice(contact.as_bytes());
        b.extend(hex::decode(&self.token).unwrap_or_default());
        format!("{CODE_PREFIX}{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b))
    }

    fn resign(&mut self, mut doc: GroupDoc) -> Result<()> {
        let key = self.key().context("damaged group key")?;
        doc.version += 1;
        self.doc = doc.sign(&key);
        Ok(())
    }
}

/// What a group code says.
pub struct GroupCode {
    pub group: String,
    pub contact: EndpointId,
    pub token: [u8; 16],
}

impl GroupCode {
    pub fn decode(s: &str) -> Result<Self> {
        let s: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
        let body = s.strip_prefix(CODE_PREFIX).context("not a group code (they start with ibg1-)")?;
        let b = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body).context("the group code is damaged")?;
        ensure!(b.len() == 80, "the group code is incomplete; copy all of it");
        Ok(Self {
            group: hex::encode(&b[..32]),
            contact: EndpointId::from_bytes(b[32..64].try_into().unwrap()).context("the group code is damaged")?,
            token: b[64..80].try_into().unwrap(),
        })
    }
}

/// What members send each other in presence: the list, the current token, and the
/// members' machine lists (so a new member's machines are known everywhere).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Share {
    pub doc: GroupDoc,
    pub token: String,
    pub rosters: Vec<Roster>,
}

#[derive(Debug, Clone)]
pub struct Groups {
    home: PathBuf,
    list: Arc<Mutex<BTreeMap<String, Group>>>,
}

fn random16() -> [u8; 16] {
    hex::decode(crate::sandbox::random_hex(16)).ok().and_then(|b| b.try_into().ok()).unwrap_or([0; 16])
}

impl Groups {
    pub fn load(home: &Path) -> Self {
        let list: BTreeMap<String, Group> = std::fs::read(home.join("groups.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<Group>>(&b).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|g| g.doc.verify())
            .map(|g| (g.doc.id.clone(), g))
            .collect();
        Self { home: home.to_path_buf(), list: Arc::new(Mutex::new(list)) }
    }

    fn save(&self, list: &BTreeMap<String, Group>) {
        let v: Vec<&Group> = list.values().collect();
        let r = serde_json::to_string_pretty(&v)
            .map_err(anyhow::Error::from)
            .and_then(|j| crate::identity::write_private(&self.home.join("groups.json"), &j));
        if let Err(e) = r {
            warn!("could not save groups: {e:#}");
        }
    }

    pub fn all(&self) -> Vec<Group> {
        self.list.lock().unwrap().values().cloned().collect()
    }

    pub fn get(&self, id: &str) -> Option<Group> {
        self.list.lock().unwrap().get(id).cloned()
    }

    /// Groups we're in (not left).
    pub fn joined(&self) -> Vec<Group> {
        self.all().into_iter().filter(|g| !g.left).collect()
    }

    /// Start a group with just us in it.
    pub fn create(&self, name: &str, me: &Member) -> Result<Group> {
        let key = SecretKey::generate();
        let token = random16();
        let doc = GroupDoc {
            id: key.public().to_string(),
            name: name.trim().to_string(),
            version: 1,
            members: vec![Member { since: 1, ..me.clone() }],
            removed: Vec::new(),
            token_hash: blake3::hash(&token).to_hex().to_string(),
            token_at: 1,
            sig: String::new(),
        }
        .sign(&key);
        let g = Group { doc, secret: hex::encode(key.to_bytes()), token: hex::encode(token), left: false };
        let mut l = self.list.lock().unwrap();
        l.insert(g.doc.id.clone(), g.clone());
        self.save(&l);
        info!(group = %g.doc.name, "created a group");
        Ok(g)
    }

    /// Apply a change to one group (re-signed, saved). Returns the new group.
    fn change(&self, id: &str, f: impl FnOnce(&mut Group, &mut GroupDoc) -> Result<()>) -> Result<Group> {
        let mut l = self.list.lock().unwrap();
        let g = l.get_mut(id).context("no such group")?;
        let mut doc = g.doc.clone();
        f(g, &mut doc)?;
        g.resign(doc)?;
        let out = g.clone();
        self.save(&l);
        Ok(out)
    }

    /// A new code: the old one stops working everywhere.
    pub fn new_code(&self, id: &str) -> Result<Group> {
        self.change(id, |g, d| {
            ensure!(!g.left, "you left this group");
            let t = random16();
            g.token = hex::encode(t);
            d.token_hash = blake3::hash(&t).to_hex().to_string();
            d.token_at = d.version + 1;
            Ok(())
        })
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Group> {
        self.change(id, |_, d| {
            d.name = name.trim().to_string();
            Ok(())
        })
    }

    /// Take someone out (or ourselves: leaving).
    pub fn remove(&self, id: &str, person: &str, me: &str) -> Result<Group> {
        self.change(id, |g, d| {
            let at = d.version + 1;
            d.removed.retain(|r| r.person != person);
            d.removed.push(Removal { person: person.into(), at });
            if person == me {
                g.left = true;
            } else {
                // They still know the old code: make a new one so they can't come back with it.
                let t = random16();
                g.token = hex::encode(t);
                d.token_hash = blake3::hash(&t).to_hex().to_string();
                d.token_at = at;
            }
            Ok(())
        })
    }

    /// Someone used our code: check the token and add them.
    pub fn admit(&self, id: &str, token: &[u8; 16], who: Member) -> Result<Group> {
        self.change(id, |g, d| {
            ensure!(!g.left, "this group code doesn't work any more");
            ensure!(
                blake3::Hash::from_hex(&d.token_hash).is_ok_and(|h| h == blake3::hash(token)),
                "this group code doesn't work any more: someone in the group made a new one"
            );
            let since = d.version + 1;
            d.members.retain(|m| m.person != who.person);
            d.members.push(Member { since, ..who });
            Ok(())
        })
    }

    /// We joined: keep what the member who let us in sent.
    pub fn adopt(&self, g: Group) -> Result<()> {
        ensure!(g.doc.verify() && g.key().is_some_and(|k| k.public().to_string() == g.doc.id), "the group answer isn't valid");
        let mut l = self.list.lock().unwrap();
        l.insert(g.doc.id.clone(), g);
        self.save(&l);
        Ok(())
    }

    /// A member (or one of our machines) sent the group's list. Returns the group if it
    /// changed here. Lists for groups we don't hold the key of are ignored.
    pub fn merge(&self, share: &Share, me: &str) -> Option<Group> {
        if !share.doc.verify() {
            return None;
        }
        let mut l = self.list.lock().unwrap();
        let g = l.get_mut(&share.doc.id)?;
        let merged = g.doc.merged(&share.doc)?;
        if share.doc.token_at > g.doc.token_at
            && blake3::Hash::from_hex(&share.doc.token_hash).is_ok_and(|h| hex::decode(&share.token).is_ok_and(|t| blake3::hash(&t) == h))
        {
            g.token = share.token.clone();
        }
        if same_content(&merged, &share.doc) && share.doc.version >= g.doc.version {
            g.doc = share.doc.clone();
        } else if g.resign(merged).is_err() {
            return None;
        }
        // Removed by someone else: we're out.
        if !g.doc.is_member(me) {
            g.left = true;
        }
        let out = g.clone();
        self.save(&l);
        Some(out)
    }

    /// Our own machine sent its groups: take ones we lack, merge the rest.
    pub fn merge_own(&self, groups: &[Group], me: &str) -> bool {
        let mut changed = false;
        for g in groups {
            if !g.doc.verify() {
                continue;
            }
            let have = self.list.lock().unwrap().contains_key(&g.doc.id);
            if !have {
                if self.adopt(g.clone()).is_ok() {
                    changed = true;
                }
            } else if self.merge(&Share { doc: g.doc.clone(), token: g.token.clone(), rosters: vec![] }, me).is_some() {
                changed = true;
            }
            if g.left {
                let mut l = self.list.lock().unwrap();
                if let Some(x) = l.get_mut(&g.doc.id).filter(|x| !x.left) {
                    x.left = true;
                    changed = true;
                    self.save(&l);
                }
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(p: &str, n: &str) -> Member {
        Member { person: p.into(), name: n.into(), since: 0 }
    }

    #[test]
    fn admit_merge_remove() {
        let dir = std::env::temp_dir().join(format!("ibd-groups-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        let a = Groups::load(&dir.join("a"));
        let g = a.create("lan crew", &m("alice", "Alice")).unwrap();
        let token: [u8; 16] = hex::decode(&g.token).unwrap().try_into().unwrap();
        // Bob joins through alice; bob's machines now hold the group too.
        let g = a.admit(&g.doc.id, &token, m("bob", "Bob")).unwrap();
        let b = Groups::load(&dir.join("b"));
        b.adopt(g.clone()).unwrap();
        // At the same time, carol joins through alice and dave through bob.
        let ga = a.admit(&g.doc.id, &token, m("carol", "Carol")).unwrap();
        let gb = b.admit(&g.doc.id, &token, m("dave", "Dave")).unwrap();
        let share = |g: &Group| Share { doc: g.doc.clone(), token: g.token.clone(), rosters: vec![] };
        let ga2 = a.merge(&share(&gb), "alice").unwrap();
        let gb2 = b.merge(&share(&ga), "bob").unwrap();
        for g in [&ga2, &gb2] {
            let mut names: Vec<_> = g.doc.active().iter().map(|m| m.name.clone()).collect();
            names.sort();
            assert_eq!(names, ["Alice", "Bob", "Carol", "Dave"]);
        }
        // A forged list (not signed by the group key) is ignored.
        let mut forged = ga2.doc.clone();
        forged.members.push(m("eve", "Eve"));
        assert!(!forged.verify());
        // A new code stops the old token.
        let g3 = a.new_code(&g.doc.id).unwrap();
        assert!(a.admit(&g.doc.id, &token, m("eve", "Eve")).is_err());
        // Bob takes carol out; alice hears of it; carol is gone, a rejoin later works.
        b.merge(&share(&g3), "bob");
        let gb3 = b.remove(&g.doc.id, "carol", "bob").unwrap();
        let ga4 = a.merge(&share(&gb3), "alice").unwrap();
        assert!(!ga4.doc.is_member("carol") && ga4.doc.is_member("dave"));
        let t2: [u8; 16] = hex::decode(&ga4.token).unwrap().try_into().unwrap();
        assert!(a.admit(&g.doc.id, &t2, m("carol", "Carol")).unwrap().doc.is_member("carol"));
        // Bob leaves.
        let gl = b.remove(&g.doc.id, "bob", "bob").unwrap();
        assert!(gl.left);
        let ga5 = a.merge(&share(&gl), "alice").unwrap();
        assert!(!ga5.doc.is_member("bob"));
        let code = GroupCode::decode(&ga5.code(iroh::SecretKey::generate().public())).unwrap();
        assert_eq!(code.group, g.doc.id);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
