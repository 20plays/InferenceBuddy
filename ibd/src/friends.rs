//! The friend list, shared by the owner and requester sides and reloaded when
//! friends.toml changes (so `ibd friend add/remove` applies without a restart).

use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, SystemTime},
};

use anyhow::Result;
use iroh::EndpointId;
use tracing::{info, warn};

use crate::config::{self, Friend};

#[derive(Clone, Debug)]
pub struct FriendBook(Arc<RwLock<Vec<(Friend, EndpointId)>>>, Arc<tokio::sync::watch::Sender<u64>>);

impl Default for FriendBook {
    fn default() -> Self {
        Self(Default::default(), Arc::new(tokio::sync::watch::channel(0).0))
    }
}

impl FriendBook {
    pub fn load(home: &Path) -> Result<Self> {
        let book = Self::default();
        book.reload(home)?;
        Ok(book)
    }

    fn reload(&self, home: &Path) -> Result<()> {
        let mut parsed = Vec::new();
        for f in config::load_friends(home)?.friends {
            match f.id.parse::<EndpointId>() {
                Ok(id) => parsed.push((f, id)),
                Err(e) => warn!(friend = %f.name, "skipping friend with bad id: {e}"),
            }
        }
        *self.0.write().unwrap() = parsed;
        self.1.send_modify(|v| *v += 1);
        Ok(())
    }

    /// Notified whenever the list is reloaded.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.1.subscribe()
    }

    pub fn contains(&self, id: &EndpointId) -> bool {
        self.0.read().unwrap().iter().any(|(_, f)| f == id)
    }

    pub fn snapshot(&self) -> Vec<(Friend, EndpointId)> {
        self.0.read().unwrap().clone()
    }

    pub fn name_of(&self, id: &EndpointId) -> Option<String> {
        self.0.read().unwrap().iter().find(|(_, f)| f == id).map(|(f, _)| f.name.clone())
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
                    let before: Vec<String> = book.snapshot().into_iter().map(|(f, _)| f.name).collect();
                    match book.reload(&home) {
                        Ok(()) => {
                            let after: Vec<String> = book.snapshot().into_iter().map(|(f, _)| f.name).collect();
                            info!(?before, ?after, "friend list reloaded");
                        }
                        Err(e) => warn!("friends.toml not reloaded: {e:#}"),
                    }
                }
            }
        });
    }
}
