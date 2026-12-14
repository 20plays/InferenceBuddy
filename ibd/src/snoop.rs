//! Snooping reports about friends' machines, kept on this machine.
//!
//! When a friend's ibd finds a debugger attached to its model, it unloads the model and
//! reports it in its presence (`privacy.debugger_seen`). Each friend that hears it keeps
//! its own copy here for 30 days, so the report can't be taken back by deleting the
//! owner's privacy.json or restarting ibd. Each daemon also passes on the reports it
//! heard first-hand (`Info.snoop_reports`), so friends who were offline at the time hear
//! about it from someone else.

use std::{path::PathBuf, sync::Mutex};

use iroh::EndpointId;
use serde::{Deserialize, Serialize};
use tracing::warn;

const KEEP_SECS: i64 = 30 * 86400;

/// A debugger was seen on `about`'s model at `at` (unix seconds).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Report {
    pub about: String,
    pub at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Entry {
    about: String,
    at: i64,
    /// Who told us; None when the machine's own ibd reported it.
    #[serde(default)]
    via: Option<String>,
}

#[derive(Debug)]
pub struct SnoopLog {
    path: PathBuf,
    entries: Mutex<Vec<Entry>>,
    friends: crate::friends::FriendBook,
}

impl SnoopLog {
    pub fn friends(&self) -> &crate::friends::FriendBook {
        &self.friends
    }

    /// Reports about any machine of this person: a debugger on one of someone's machines
    /// means none of their machines get prompts.
    pub fn about_person(&self, key: &str) -> Vec<i64> {
        let mut v: Vec<i64> = self.friends.devices_of(key).iter().flat_map(|d| self.about(d)).map(|(t, _)| t).collect();
        v.sort();
        v.dedup();
        v
    }
}

impl SnoopLog {
    pub fn load(home: &std::path::Path, friends: crate::friends::FriendBook) -> Self {
        let path = home.join("snoop-reports.json");
        let entries = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Self { path, entries: Mutex::new(entries), friends }
    }

    /// Note reports in a friend's presence: `from`'s own debugger times, and the
    /// first-hand reports it passes on about others.
    pub fn note(&self, from: EndpointId, own: &[i64], relayed: &[Report]) {
        let cutoff = crate::history::now() - KEEP_SECS;
        let from_s = from.to_string();
        let mut new = Vec::new();
        {
            let mut entries = self.entries.lock().unwrap();
            let before = entries.len();
            entries.retain(|e| e.at > cutoff);
            let mut changed = entries.len() != before;
            let candidates = own
                .iter()
                .map(|&at| Entry { about: from_s.clone(), at, via: None })
                .chain(relayed.iter().filter(|r| r.about != from_s).map(|r| Entry {
                    about: r.about.clone(),
                    at: r.at,
                    via: Some(from_s.clone()),
                }));
            for e in candidates {
                // Only reports about our friends, at most a day in the future (clock skew).
                let known = e.about.parse::<EndpointId>().is_ok_and(|id| self.friends.contains(&id));
                if e.at <= cutoff || e.at > crate::history::now() + 86400 || !known {
                    continue;
                }
                // The same event heard first-hand replaces a relayed copy.
                if let Some(old) = entries.iter_mut().find(|o| o.about == e.about && o.at == e.at) {
                    if old.via.is_some() && e.via.is_none() {
                        old.via = None;
                        changed = true;
                    }
                    continue;
                }
                new.push(e.clone());
                entries.push(e);
                changed = true;
            }
            if changed && let Err(err) = std::fs::write(&self.path, serde_json::to_vec(&*entries).unwrap_or_default()) {
                warn!("saving {}: {err}", self.path.display());
            }
        }
        for e in new {
            self.announce(&e);
        }
    }

    /// Times a debugger was seen on this friend's model, newest last, with who told us
    /// (None = their own ibd).
    pub fn about(&self, id: &EndpointId) -> Vec<(i64, Option<String>)> {
        let (id, cutoff) = (id.to_string(), crate::history::now() - KEEP_SECS);
        let mut v: Vec<_> = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.about == id && e.at > cutoff)
            .map(|e| (e.at, e.via.as_ref().map(|v| self.name(v))))
            .collect();
        v.sort();
        v
    }

    /// The reports we heard first-hand, to pass on to our friends.
    pub fn first_hand(&self) -> Vec<Report> {
        let cutoff = crate::history::now() - KEEP_SECS;
        self.entries
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.via.is_none() && e.at > cutoff)
            .map(|e| Report { about: e.about.clone(), at: e.at })
            .collect()
    }

    fn name(&self, id: &str) -> String {
        id.parse::<EndpointId>()
            .ok()
            .and_then(|i| self.friends.name_of(&i))
            .unwrap_or_else(|| id.chars().take(10).collect())
    }

    /// Tell the person at this machine: in the log and as a desktop notification.
    fn announce(&self, e: &Entry) {
        let who = self.name(&e.about);
        let when = chrono::DateTime::from_timestamp(e.at, 0)
            .map(|d| d.with_timezone(&chrono::Local).format("%a %b %-d %H:%M").to_string())
            .unwrap_or_default();
        let via = e.via.as_ref().map(|v| format!(" (reported by {})", self.name(v))).unwrap_or_default();
        let msg = format!(
            "A debugger attached to the model on {who}'s machine on {when}{via}. It may have been used to read prompts. \
             Your prompts won't go to {who} for 30 days."
        );
        warn!(friend = %who, "{msg}");
        let _ = std::process::Command::new("notify-send")
            .args(["--app-name=InferenceBuddy", "--urgency=critical", "InferenceBuddy: possible snooping", &msg])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|mut c| std::thread::spawn(move || c.wait()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    #[test]
    fn keeps_and_relays() {
        let dir = std::env::temp_dir().join(format!("ib-snoop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b, stranger) = (id(1), id(2), id(3));
        let toml = format!("[[friend]]\nname = \"a\"\nid = \"{a}\"\n\n[[friend]]\nname = \"b\"\nid = \"{b}\"\n");
        std::fs::write(dir.join("friends.toml"), toml).unwrap();
        let me = iroh::SecretKey::from_bytes(&[9; 32]);
        let roster = crate::identity::Roster::sign(&me, 1, vec![]);
        let friends = crate::friends::FriendBook::load(&dir, roster, me.public()).unwrap();
        assert!(friends.contains(&a), "{:?}", friends.snapshot());
        let t = crate::history::now() - 60;
        let log = SnoopLog::load(&dir, friends.clone());
        // b relays a report about a, and one about a stranger (ignored).
        log.note(b, &[], &[Report { about: a.to_string(), at: t }, Report { about: stranger.to_string(), at: t }]);
        assert_eq!(log.about(&a), vec![(t, Some("b".into()))]);
        assert!(log.about(&stranger).is_empty());
        assert!(log.first_hand().is_empty());
        // a's own report of the same event makes it first-hand, and it survives a reload
        // even though a no longer mentions it.
        log.note(a, &[t], &[]);
        let log = SnoopLog::load(&dir, friends);
        log.note(a, &[], &[]);
        assert_eq!(log.about(&a), vec![(t, None)]);
        assert_eq!(log.first_hand(), vec![Report { about: a.to_string(), at: t }]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
