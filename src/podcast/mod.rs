//! Private podcast feeds: links from a few chosen users become episodes in
//! their own folder and RSS feed. Off unless PODCAST_USERS is set.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use teloxide::types::UserId;
use tracing::{error, info, warn};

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

/// Prepare the folders and run the feed server and the hourly clean-up, all in
/// the background: a disk that is missing or waiting for permission must not
/// keep the rest of the bot from starting.
pub fn start(podcasts: &Arc<Podcasts>, config: &PodcastConfig) {
    let opening: Vec<_> = podcasts.folders().cloned().map(|f| tokio::spawn(open(f))).collect();
    tokio::spawn(server::serve(podcasts.clone(), config.port));
    let (podcasts, days) = (podcasts.clone(), config.retention_days);
    tokio::spawn(async move {
        for folder in opening {
            let _ = folder.await;
        }
        clean_up_hourly(podcasts, days).await;
    });
}

async fn open(folder: Arc<Folder>) {
    let dir = folder.dir().display().to_string();
    let mut opening = tokio::spawn(folder.open());
    let result = match tokio::time::timeout(Duration::from_secs(5), &mut opening).await {
        Ok(result) => result,
        Err(_) => {
            warn!("Still waiting for podcast folder {dir}: macOS may be asking on screen to allow access");
            opening.await
        }
    };
    match result {
        Ok(Ok(())) => info!("Podcast folder ready: {dir}"),
        // Kept: an external disk may simply not be mounted yet.
        Ok(Err(e)) => error!("Podcast folder {dir} is not usable right now: {e}"),
        Err(e) => error!("Podcast folder {dir} could not be opened: {e}"),
    }
}

/// Forget episodes someone deleted by hand and, if `days` is set, delete those
/// older than that.
async fn clean_up_hourly(podcasts: Arc<Podcasts>, days: Option<u32>) {
    let mut hourly = tokio::time::interval(Duration::from_secs(3600));
    loop {
        hourly.tick().await;
        for folder in podcasts.folders() {
            if let Err(e) = folder.tidy().await {
                error!("Podcast clean-up failed in {}: {e}", folder.dir().display());
                continue;
            }
            let Some(days) = days else { continue };
            let cutoff = chrono::Utc::now() - chrono::Duration::days(days.into());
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

    /// A FIFO blocks whoever opens it, as macOS does until someone allows
    /// access to a disk.
    #[tokio::test]
    async fn a_blocked_folder_holds_up_nothing_else() {
        let root = tempfile::TempDir::new().unwrap();
        let dir = root.path().join("Kolja");
        std::fs::create_dir(&dir).unwrap();
        let index = dir.join("episodes.json");
        assert!(std::process::Command::new("mkfifo").arg(&index).status().unwrap().success());

        let p = podcasts(root.path(), &[(1, "Kolja"), (2, "Milica")]);
        let config = PodcastConfig {
            users: Vec::new(),
            base_url: String::new(),
            port: 0,
            retention_days: Some(1),
            download_timeout: Duration::from_secs(60),
        };
        start(&p, &config);
        let (blocked, fine) = (p.folder(UserId(1)).unwrap(), p.folder(UserId(2)).unwrap());
        let opened = |folder: Arc<Folder>| async move {
            for _ in 0..200 {
                if folder.is_opened() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        };
        assert!(opened(fine.clone()).await);
        assert!(fine.feed_url().await.is_ok());
        assert!(!blocked.is_opened());
        assert!(blocked.feed_url().await.unwrap_err().to_string().contains("није доступан"));

        // Access is granted: the folder comes to life without a restart.
        // Swap in a real index first, so that only the waiting open sees the FIFO.
        let mut gate = std::fs::File::options().write(true).open(&index).unwrap();
        std::fs::write(dir.join("real"), "[]").unwrap();
        std::fs::rename(dir.join("real"), &index).unwrap();
        std::io::Write::write_all(&mut gate, b"[]").unwrap();
        drop(gate);
        assert!(opened(blocked.clone()).await);
        assert!(blocked.feed_url().await.is_ok());
    }
}
