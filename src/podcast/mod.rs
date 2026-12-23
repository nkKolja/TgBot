//! Private podcast feeds: links from a few chosen users become episodes in
//! their own folder and RSS feed. Off unless PODCAST_USERS is set.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use teloxide::types::UserId;
use tracing::{error, info};

pub mod bot;
mod feed;
mod pipeline;
mod server;
mod store;

use crate::config::PodcastConfig;
use store::Folder;

/// Everyone's folders. Empty when the feature is off.
#[derive(Default)]
pub struct Podcasts {
    users: HashMap<UserId, Arc<Folder>>,
}

impl Podcasts {
    pub fn new(config: Option<&PodcastConfig>) -> Self {
        let Some(config) = config else { return Self::default() };
        // People may share a folder; they must then share its locks too.
        let mut by_dir: HashMap<PathBuf, Arc<Folder>> = HashMap::new();
        let users = config
            .users
            .iter()
            .map(|(id, dir)| {
                let folder = by_dir
                    .entry(dir.clone())
                    .or_insert_with(|| Arc::new(Folder::new(dir.clone(), &config.base_url)));
                (*id, folder.clone())
            })
            .collect();
        Self { users }
    }

    /// The user's folder, or `None` for everyone who may not use podcasts.
    fn folder(&self, user: UserId) -> Option<&Arc<Folder>> {
        self.users.get(&user)
    }

    /// May repeat a folder that several people share.
    fn folders(&self) -> impl Iterator<Item = &Arc<Folder>> {
        self.users.values()
    }

    pub fn users(&self) -> impl Iterator<Item = UserId> + '_ {
        self.users.keys().copied()
    }
}

/// Prepare the folders, then run the feed server and the hourly clean-up in the
/// background.
pub async fn start(podcasts: &Arc<Podcasts>, config: &PodcastConfig) {
    for folder in podcasts.folders() {
        match folder.refresh().await {
            Ok(()) => info!("Podcast folder ready: {}", folder.dir().display()),
            // Kept: an external disk may simply not be mounted yet.
            Err(e) => error!("Podcast folder {} is not usable right now: {e}", folder.dir().display()),
        }
    }
    tokio::spawn(server::serve(podcasts.clone(), config.port));
    if let Some(days) = config.retention_days {
        tokio::spawn(clean_up_hourly(podcasts.clone(), days));
    }
}

async fn clean_up_hourly(podcasts: Arc<Podcasts>, days: u32) {
    let mut hourly = tokio::time::interval(Duration::from_secs(3600));
    loop {
        hourly.tick().await;
        let cutoff = chrono::Utc::now() - chrono::Duration::days(days.into());
        for folder in podcasts.folders() {
            match folder.prune(cutoff).await {
                Ok(removed) => {
                    for e in removed {
                        info!("Deleted \"{}\", older than {days} days", e.title);
                    }
                }
                Err(e) => error!("Podcast clean-up failed in {}: {e}", folder.dir().display()),
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::path::Path;

    /// Podcast users with a folder each under `root`.
    pub fn podcasts(root: &Path, users: &[(u64, &str)]) -> Arc<Podcasts> {
        Arc::new(Podcasts::new(Some(&PodcastConfig {
            users: users.iter().map(|(id, name)| (UserId(*id), root.join(name))).collect(),
            base_url: "https://h.ts.net".into(),
            port: 0,
            retention_days: None,
            download_timeout: Duration::from_secs(60),
        })))
    }

    #[test]
    fn a_shared_folder_shares_its_lock() {
        let p = podcasts(Path::new("/x"), &[(1, "both"), (2, "both"), (3, "own")]);
        let get = |id| p.folder(UserId(id)).unwrap();
        assert!(Arc::ptr_eq(get(1), get(2)));
        assert!(!Arc::ptr_eq(get(1), get(3)));
        assert!(p.folder(UserId(4)).is_none());
    }
}
