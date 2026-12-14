//! Friends are people; each person has one or more machines, listed in a roster signed
//! by their person key. This book knows every machine we may talk to: our friends'
//! machines and our own other machines. friends.toml (people) is reloaded when it
//! changes; rosters.json keeps the newest verified roster of each friend.
//!
//! Our own machines share their friend lists with each other (never with friends), so
//! a friend added or removed on one of them reaches the others.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, SystemTime},
};

use anyhow::Result;
use iroh::EndpointId;
use tracing::{info, warn};

use crate::{
    config::{self, Friend},
    identity::Roster,
};

/// What our own machines share with each other (never sent to friends).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct OwnSync {
    pub friends: Vec<Friend>,
    pub rosters: Vec<Roster>,
    #[serde(default)]
    pub groups: Vec<crate::groups::Group>,
}

/// Who a machine belongs to.
#[derive(Debug, Clone, PartialEq)]
pub struct Peer {
    /// The person's name ("you" for our own machines).
    pub name: String,
    /// Person id (or an old entry's machine id): what usage and limits are kept by.
    pub key: String,
    /// The machine's name, from the roster.
    pub device: String,
    /// One of our own machines.
    pub own: bool,
}

#[derive(Debug)]
struct Inner {
    home: PathBuf,
    me: Roster,
    my_id: EndpointId,
    /// Every entry, removed ones included (for syncing between our machines).
    friends: Vec<Friend>,
    rosters: BTreeMap<String, Roster>,
    devices: Vec<(Peer, EndpointId)>,
}

impl Inner {
    fn rebuild(&mut self) {
        let mut devices = Vec::new();
        for d in &self.me.devices {
            if let Ok(id) = d.id.parse::<EndpointId>()
                && id != self.my_id
            {
                let peer = Peer { name: "you".into(), key: self.me.person.clone(), device: d.name.clone(), own: true };
                devices.push((peer, id));
            }
        }
        for f in self.friends.iter().filter(|f| !f.removed) {
            let Some(key) = f.key() else { continue };
            match f.person.as_ref().and_then(|p| self.rosters.get(p)) {
                Some(r) => {
                    for d in &r.devices {
                        if let Ok(id) = d.id.parse::<EndpointId>()
                            && id != self.my_id
                            && !devices.iter().any(|(_, x)| *x == id)
                        {
                            let peer = Peer { name: f.display(), key: key.into(), device: d.name.clone(), own: false };
                            devices.push((peer, id));
                        }
                    }
                }
                None => {
                    // An old entry (just a machine id), or a person whose roster we
                    // haven't received yet.
                    if let Some(Ok(id)) = f.id.as_ref().map(|i| i.parse::<EndpointId>()) {
                        let peer = Peer { name: f.display(), key: key.into(), device: String::new(), own: false };
                        devices.push((peer, id));
                    }
                }
            }
        }
        self.devices = devices;
    }

    fn save_rosters(&self) {
        let res = serde_json::to_vec_pretty(&self.rosters).map_err(anyhow::Error::from).and_then(|j| {
            let p = self.home.join("rosters.json");
            let tmp = p.with_extension("json.tmp");
            std::fs::write(&tmp, j)?;
            std::fs::rename(&tmp, &p)?;
            Ok(())
        });
        if let Err(e) = res {
            warn!("could not save rosters: {e:#}");
        }
    }
}

#[derive(Clone, Debug)]
pub struct FriendBook(Arc<RwLock<Inner>>, Arc<tokio::sync::watch::Sender<u64>>, crate::groups::Groups);

impl FriendBook {
    pub fn load(home: &Path, me: Roster, my_id: EndpointId) -> Result<Self> {
        let rosters: BTreeMap<String, Roster> = std::fs::read(home.join("rosters.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let rosters = rosters.into_iter().filter(|(p, r)| *p == r.person && r.verify()).collect();
        let inner = Inner {
            home: home.to_path_buf(),
            me,
            my_id,
            friends: config::load_friends(home)?.friends,
            rosters,
            devices: Vec::new(),
        };
        let book = Self(Arc::new(RwLock::new(inner)), Arc::new(tokio::sync::watch::channel(0).0), crate::groups::Groups::load(home));
        book.0.write().unwrap().rebuild();
        Ok(book)
    }

    fn changed(&self) {
        self.1.send_modify(|v| *v += 1);
    }

    fn reload(&self) -> Result<()> {
        let mut g = self.0.write().unwrap();
        g.friends = config::load_friends(&g.home)?.friends;
        g.rebuild();
        drop(g);
        self.changed();
        Ok(())
    }

    fn save_friends(g: &Inner) {
        let f = config::Friends { friends: g.friends.clone() };
        if let Err(e) = config::save_friends(&g.home, &f) {
            warn!("could not save friends: {e:#}");
        }
    }

    pub fn groups(&self) -> &crate::groups::Groups {
        &self.2
    }

    /// The friend entry with this key (person id or old machine id).
    pub fn entry(&self, key: &str) -> Option<Friend> {
        self.0.read().unwrap().friends.iter().find(|f| !f.removed && f.key() == Some(key)).cloned()
    }

    /// Known machine list of a person (ours included).
    pub fn roster_of(&self, person: &str) -> Option<Roster> {
        let g = self.0.read().unwrap();
        if person == g.me.person { Some(g.me.clone()) } else { g.rosters.get(person).cloned() }
    }

    /// What we tell a friend about the groups we share with them.
    pub fn shares_for(&self, person: &str) -> Vec<crate::groups::Share> {
        self.2
            .all()
            .into_iter()
            // Members, and (after leaving) everyone still listed, so they hear we left.
            .filter(|g| g.doc.members.iter().any(|m| m.person == person))
            .filter(|g| !g.left || g.doc.is_member(person))
            .map(|g| {
                let rosters = g.doc.active().iter().filter_map(|m| self.roster_of(&m.person)).collect();
                // Someone removed only hears that they were: no code, no machine lists.
                if !g.doc.is_member(person) {
                    return crate::groups::Share { token: String::new(), doc: g.doc, rosters: Vec::new() };
                }
                crate::groups::Share { token: if g.left { String::new() } else { g.token.clone() }, doc: g.doc, rosters }
            })
            .collect()
    }

    /// A friend sent group lists: merge the ones they are (or were) in, then make the
    /// friend list match.
    pub fn note_shares(&self, from_person: &str, shares: &[crate::groups::Share]) {
        let me = self.me().person;
        let mut changed = false;
        let mut rosters = Vec::new();
        for sh in shares {
            if !sh.doc.members.iter().any(|m| m.person == from_person) {
                continue;
            }
            if self.2.merge(sh, &me).is_some() {
                changed = true;
            }
            rosters.extend(sh.rosters.iter().cloned());
        }
        if changed || !rosters.is_empty() {
            self.reconcile_groups(&rosters);
        }
    }

    /// Make friends match the groups: every member of a group we're in is a friend; a
    /// friend who came only through groups goes when no group is shared any more.
    pub fn reconcile_groups(&self, rosters: &[Roster]) {
        let me = self.me().person;
        let joined = self.2.joined();
        let mut g = self.0.write().unwrap();
        let mut changed = false;
        for r in rosters {
            if r.verify() && r.person != me && g.rosters.get(&r.person).is_none_or(|o| r.version > o.version) {
                g.rosters.insert(r.person.clone(), r.clone());
                changed = true;
            }
        }
        if changed {
            g.save_rosters();
        }
        // Group changes are worked out the same way on each of our machines, so they don't
        // count as edits (`updated`): only what you did yourself (an invite, a removal, a
        // nickname) wins when our machines compare friend lists.
        let mut fchanged = false;
        // Everyone we share a group with, and their name there.
        let mut want: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
        for grp in &joined {
            for m in grp.doc.active() {
                if m.person == me {
                    continue;
                }
                let e = want.entry(m.person.clone()).or_insert_with(|| (m.name.clone(), Vec::new()));
                e.1.push(grp.doc.id.clone());
            }
        }
        for f in g.friends.iter_mut() {
            let Some(p) = f.person.clone() else { continue };
            let groups = want.get(&p).map(|w| w.1.clone()).unwrap_or_default();
            if f.groups != groups {
                if !f.direct && groups.is_empty() && !f.removed {
                    f.removed = true;
                } else if !groups.is_empty() && f.removed {
                    // Back in a group with us: a friend again (through the group).
                    f.removed = false;
                    f.direct = false;
                }
                f.groups = groups;
                fchanged = true;
            }
        }
        for (p, (name, groups)) in want {
            if g.friends.iter().any(|f| f.person.as_deref() == Some(&p)) {
                continue;
            }
            let n = if name.trim().is_empty() { "friend".to_string() } else { name.trim().to_string() };
            info!(friend = %n, "new friend through a group");
            g.friends.push(Friend { name: n, nickname: None, person: Some(p), id: None, updated: 0, removed: false, direct: false, groups });
            fchanged = true;
        }
        if fchanged {
            Self::save_friends(&g);
        }
        if changed || fchanged {
            g.rebuild();
            drop(g);
            self.changed();
        }
    }

    /// Notified whenever the list changes.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.1.subscribe()
    }

    pub fn me(&self) -> Roster {
        self.0.read().unwrap().me.clone()
    }

    /// Our own roster changed (signed here, on the first machine).
    pub fn set_me(&self, r: Roster) {
        let mut g = self.0.write().unwrap();
        g.me = r;
        g.rebuild();
        drop(g);
        self.changed();
    }

    /// This machine joined another person's machines (it had no friends of its own).
    pub fn adopt(&self, r: Roster) {
        let mut g = self.0.write().unwrap();
        g.me = r;
        g.friends.clear();
        g.rosters.clear();
        g.rebuild();
        drop(g);
        self.changed();
    }

    pub fn contains(&self, id: &EndpointId) -> bool {
        self.0.read().unwrap().devices.iter().any(|(_, d)| d == id)
    }

    pub fn peer(&self, id: &EndpointId) -> Option<Peer> {
        self.0.read().unwrap().devices.iter().find(|(_, d)| d == id).map(|(p, _)| p.clone())
    }

    /// Every machine we may talk to: friends' and our own other machines.
    pub fn snapshot(&self) -> Vec<(Peer, EndpointId)> {
        self.0.read().unwrap().devices.clone()
    }

    pub fn name_of(&self, id: &EndpointId) -> Option<String> {
        self.peer(id).map(|p| p.name)
    }

    /// Name for a usage key (person id or old machine id).
    pub fn name_of_key(&self, key: &str) -> Option<String> {
        let g = self.0.read().unwrap();
        if key == g.me.person {
            return Some("your own machines".into());
        }
        g.friends.iter().find(|f| !f.removed && f.key() == Some(key)).map(|f| f.display())
    }

    /// A friend told us the name they go by: keep it (your nickname for them stays).
    pub fn note_name(&self, key: &str, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let mut g = self.0.write().unwrap();
        let Some(f) = g.friends.iter_mut().find(|f| !f.removed && f.key() == Some(key)) else { return };
        if f.name == name {
            return;
        }
        info!(from = %f.name, to = %name, "a friend changed their name");
        // Each of our machines hears it from them: not an edit of ours.
        f.name = name.to_string();
        Self::save_friends(&g);
        g.rebuild();
        drop(g);
        self.changed();
    }

    /// Set (or with an empty one, clear) what you call a friend.
    pub fn set_nickname(&self, key: &str, nickname: &str) -> Result<String> {
        let mut g = self.0.write().unwrap();
        let f = g.friends.iter_mut().find(|f| !f.removed && f.key() == Some(key)).ok_or_else(|| anyhow::anyhow!("no such friend"))?;
        let n = nickname.trim();
        f.nickname = (!n.is_empty()).then(|| n.to_string());
        f.updated = crate::history::now();
        let shown = f.display();
        Self::save_friends(&g);
        g.rebuild();
        drop(g);
        self.changed();
        Ok(shown)
    }

    /// All machines of the person with this key.
    pub fn devices_of(&self, key: &str) -> Vec<EndpointId> {
        self.0.read().unwrap().devices.iter().filter(|(p, _)| p.key == key).map(|(_, d)| *d).collect()
    }

    /// Friends (not removed), with their machines' names.
    pub fn people(&self) -> Vec<(Friend, Vec<String>)> {
        let g = self.0.read().unwrap();
        g.friends
            .iter()
            .filter(|f| !f.removed)
            .map(|f| {
                let names = match f.person.as_ref().and_then(|p| g.rosters.get(p)) {
                    Some(r) => r.devices.iter().map(|d| d.name.clone()).collect(),
                    None => Vec::new(),
                };
                (f.clone(), names)
            })
            .collect()
    }

    /// A roster a machine sent us. Kept if it is valid, newer than what we have, and
    /// belongs to us or a friend. An old entry whose machine is in it becomes that person.
    /// Returns true if anything changed.
    pub fn note_roster(&self, from: Option<&EndpointId>, r: &Roster) -> bool {
        if !r.verify() {
            return false;
        }
        let mut g = self.0.write().unwrap();
        if r.person == g.me.person {
            if r.version <= g.me.version {
                return false;
            }
            if !r.has(&g.my_id) {
                warn!("a newer roster of yours no longer lists this machine; ignoring it");
                return false;
            }
            if let Err(e) = crate::identity::save_roster(&g.home, r) {
                warn!("could not save roster: {e:#}");
            }
            g.me = r.clone();
            info!(version = r.version, machines = r.devices.len(), "your machines changed");
        } else {
            let mut upgraded = false;
            let now = crate::history::now();
            for f in g.friends.iter_mut().filter(|f| !f.removed && f.person.is_none()) {
                // Only the machine itself may tell us which person it belongs to.
                if let Some(id) = &f.id
                    && from.is_some_and(|x| x.to_string() == *id)
                    && r.devices.iter().any(|d| d.id == *id)
                {
                    f.person = Some(r.person.clone());
                    f.updated = now;
                    upgraded = true;
                }
            }
            if upgraded {
                Self::save_friends(&g);
            }
            let is_friend = g.friends.iter().any(|f| !f.removed && f.person.as_deref() == Some(&r.person));
            let newer = g.rosters.get(&r.person).is_none_or(|old| r.version > old.version);
            if !is_friend || (!newer && !upgraded) {
                return false;
            }
            if newer {
                g.rosters.insert(r.person.clone(), r.clone());
                g.save_rosters();
            }
        }
        g.rebuild();
        drop(g);
        self.changed();
        true
    }

    /// Add a friend (from an invite): `name` is the name they go by, `nickname` what you
    /// call them, if anything. Returns the name shown.
    pub fn add(&self, name: &str, nickname: Option<&str>, r: &Roster) -> Result<String> {
        anyhow::ensure!(r.verify(), "their machine list isn't validly signed");
        let mut g = self.0.write().unwrap();
        anyhow::ensure!(r.person != g.me.person, "that's you");
        let now = crate::history::now();
        let old = g.friends.iter().find(|f| f.person.as_deref() == Some(&r.person)).cloned();
        let groups = old.as_ref().map(|f| f.groups.clone()).unwrap_or_default();
        let name = if name.trim().is_empty() { old.as_ref().map_or("friend".to_string(), |f| f.name.clone()) } else { name.trim().to_string() };
        let nickname = nickname.map(str::trim).filter(|n| !n.is_empty()).map(String::from).or(old.and_then(|f| f.nickname));
        g.friends.retain(|f| f.person.as_deref() != Some(&r.person));
        let f = Friend { name, nickname, person: Some(r.person.clone()), id: None, updated: now, removed: false, direct: true, groups };
        let shown = f.display();
        g.friends.push(f);
        let newer = g.rosters.get(&r.person).is_none_or(|old| r.version > old.version);
        if newer {
            g.rosters.insert(r.person.clone(), r.clone());
            g.save_rosters();
        }
        Self::save_friends(&g);
        g.rebuild();
        drop(g);
        self.changed();
        Ok(shown)
    }

    /// What our other machines need: every friend entry (with removals) and rosters.
    pub fn sync_payload(&self) -> OwnSync {
        let g = self.0.read().unwrap();
        OwnSync { friends: g.friends.clone(), rosters: g.rosters.values().cloned().collect(), groups: self.2.all() }
    }

    /// Merge what one of our own machines sent: per person, the newest entry wins.
    pub fn merge_own(&self, OwnSync { friends, rosters, groups }: OwnSync) {
        let me = self.me().person;
        if self.2.merge_own(&groups, &me) {
            self.reconcile_groups(&[]);
        }
        let mut g = self.0.write().unwrap();
        let mut changed = false;
        for f in friends {
            let Some(key) = f.key().map(String::from) else { continue };
            match g.friends.iter_mut().find(|x| x.key() == Some(&key)) {
                Some(x) if f.updated > x.updated => {
                    *x = f;
                    changed = true;
                }
                Some(_) => {}
                None => {
                    g.friends.push(f);
                    changed = true;
                }
            }
        }
        if changed {
            Self::save_friends(&g);
        }
        let mut rchanged = false;
        for r in rosters {
            if r.verify() && r.person != g.me.person && g.rosters.get(&r.person).is_none_or(|o| r.version > o.version) {
                g.rosters.insert(r.person.clone(), r);
                rchanged = true;
            }
        }
        if rchanged {
            g.save_rosters();
        }
        if changed || rchanged {
            g.rebuild();
            drop(g);
            self.changed();
        }
    }

    /// Poll friends.toml and reload it when it changes.
    pub fn spawn_watch(&self, home: PathBuf) {
        let book = self.clone();
        tokio::spawn(async move {
            let path = home.join("friends.toml");
            let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
            let mut last: Option<SystemTime> = mtime(&path);
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let now = mtime(&path);
                if now != last {
                    last = now;
                    if let Err(e) = book.reload() {
                        warn!("friends.toml not reloaded: {e:#}");
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Device;
    use iroh::SecretKey;

    fn dev(k: &SecretKey, name: &str) -> Device {
        Device { id: k.public().to_string(), name: name.into() }
    }

    #[test]
    fn people_rosters_and_sync() {
        let dir = std::env::temp_dir().join(format!("ib-friends-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (me_p, me_a, me_b) = (SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
        let mine = Roster::sign(&me_p, 1, vec![dev(&me_a, "pc"), dev(&me_b, "server")]);
        // An old entry: just one machine id.
        let (bob_p, bob_1, bob_2) = (SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
        let toml = format!("[[friend]]\nname = \"bob\"\nid = \"{}\"\n", bob_1.public());
        std::fs::write(dir.join("friends.toml"), toml).unwrap();
        let book = FriendBook::load(&dir, mine, me_a.public()).unwrap();
        assert!(book.peer(&me_b.public()).unwrap().own, "our other machine is known");
        assert!(book.peer(&me_a.public()).is_none(), "not ourselves");
        assert!(book.contains(&bob_1.public()));

        let bobs = Roster::sign(&bob_p, 1, vec![dev(&bob_1, "desk"), dev(&bob_2, "rack")]);
        // Someone else can't claim bob's old entry.
        assert!(!book.note_roster(Some(&bob_2.public()), &bobs));
        assert!(!book.contains(&bob_2.public()));
        // Bob's machine itself can: the entry becomes bob the person, with both machines.
        assert!(book.note_roster(Some(&bob_1.public()), &bobs));
        let p = book.peer(&bob_2.public()).unwrap();
        assert_eq!((p.name.as_str(), p.key.clone(), p.device.as_str()), ("bob", bob_p.public().to_string(), "rack"));
        // A forged roster (machine added without the person key) is ignored.
        let mut forged = Roster::sign(&bob_p, 2, vec![dev(&bob_1, "desk")]);
        forged.devices.push(dev(&SecretKey::generate(), "evil"));
        assert!(!book.note_roster(Some(&bob_1.public()), &forged));
        // Bob removes a machine: a newer roster wins, an older one doesn't come back.
        let v2 = Roster::sign(&bob_p, 2, vec![dev(&bob_1, "desk")]);
        assert!(book.note_roster(None, &v2));
        assert!(!book.contains(&bob_2.public()));
        assert!(!book.note_roster(None, &bobs));

        // Our other machine removed bob later: the removal wins.
        let mut sync = book.sync_payload();
        sync.friends[0].removed = true;
        sync.friends[0].updated += 10;
        book.merge_own(sync);
        assert!(!book.contains(&bob_1.public()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn your_edits_survive_automatic_changes() {
        let dir = std::env::temp_dir().join(format!("ib-friends-nick-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (me_p, me_a) = (SecretKey::generate(), SecretKey::generate());
        let book = FriendBook::load(&dir, Roster::sign(&me_p, 1, vec![dev(&me_a, "pc")]), me_a.public()).unwrap();
        let (bob_p, bob_1) = (SecretKey::generate(), SecretKey::generate());
        let bobs = Roster::sign(&bob_p, 1, vec![dev(&bob_1, "desk")]);
        let key = bob_p.public().to_string();
        assert_eq!(book.add("Bob", None, &bobs).unwrap(), "Bob");
        assert_eq!(book.set_nickname(&key, "Bobby").unwrap(), "Bobby");
        let edited = book.entry(&key).unwrap().updated;
        // They rename themselves: the nickname stays, and it isn't an edit of ours.
        book.note_name(&key, "Robert");
        let e = book.entry(&key).unwrap();
        assert_eq!((e.name.as_str(), e.display().as_str(), e.updated), ("Robert", "Bobby", edited));
        // Another of our machines met Bob only through a group (no nickname, not direct):
        // our own edit wins.
        let mut other = e.clone();
        other.nickname = None;
        other.direct = false;
        other.updated = 0;
        book.merge_own(OwnSync { friends: vec![other], rosters: Vec::new(), groups: Vec::new() });
        let e = book.entry(&key).unwrap();
        assert!(e.direct && e.display() == "Bobby");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
