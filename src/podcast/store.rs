//! A podcast folder on disk: the episode files, `episodes.json`, `feed.xml` and
//! the secret that makes the feed URL unguessable.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine;
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, MutexGuard, OnceCell, Semaphore};
use tracing::{info, warn};

use super::feed;
use crate::download::BoxError;

const INDEX_FILE: &str = "episodes.json";
const FEED_FILE: &str = "feed.xml";
const SECRET_FILE: &str = ".feed-secret";

/// How long to wait for the folder while something else holds it: at worst,
/// macOS asking on screen whether the bot may use the disk.
const LOCK_WAIT: Duration = if cfg!(test) { Duration::from_millis(200) } else { Duration::from_secs(15) };

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Episode {
    pub id: String,
    pub extractor: String,
    pub url: String,
    pub title: String,
    pub author: String,
    pub description: String,
    pub added_at: DateTime<Utc>,
    /// `YYYY-MM-DD`, when the site reports one.
    pub upload_date: Option<String>,
    pub duration_secs: u64,
    pub audio_file: String,
    pub cover_file: Option<String>,
    pub size: u64,
}

impl Episode {
    pub fn guid(&self) -> String {
        format!("{}:{}", self.extractor, self.id)
    }

    fn files(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.audio_file.as_str()).chain(self.cover_file.as_deref())
    }
}

pub struct Folder {
    dir: PathBuf,
    base_url: String,
    /// Held across every read-change-write of the index and feed.
    lock: Mutex<()>,
    /// One episode at a time per folder; further links wait their turn. This is
    /// also what makes the duplicate check reliable.
    pub jobs: Semaphore,
    secret: OnceCell<String>,
    /// Set once the folder has been opened, whether or not that worked.
    opened: AtomicBool,
}

impl Folder {
    pub fn new(dir: PathBuf, base_url: &str) -> Self {
        Self {
            dir,
            base_url: base_url.to_string(),
            lock: Mutex::new(()),
            jobs: Semaphore::new(1),
            secret: OnceCell::new(),
            opened: AtomicBool::new(false),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn name(&self) -> String {
        self.dir.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }

    /// Create what is missing, forget episodes whose files are gone, and rewrite
    /// the feed, which picks up a changed PODCAST_BASE_URL.
    pub async fn refresh(&self) -> Result<(), BoxError> {
        let _guard = self.lock().await?;
        let result = async {
            std::fs::create_dir_all(&self.dir)?;
            let mut episodes = self.load()?;
            if self.forget_missing(&mut episodes)? {
                self.save(&episodes)?;
            }
            self.write_feed(&episodes).await
        }
        .await;
        self.opened.store(true, Ordering::Release);
        result
    }

    /// `refresh` for startup, on a thread of its own: while macOS waits for
    /// someone to allow access to the disk, opening a file blocks, for days if
    /// need be. It holds the lock meanwhile, so others wait there and give up
    /// instead of blocking as well.
    pub async fn open(self: std::sync::Arc<Self>) -> Result<(), BoxError> {
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || runtime.block_on(self.refresh())).await?
    }

    /// Whether the folder can be read without the risk of blocking.
    pub fn is_opened(&self) -> bool {
        self.opened.load(Ordering::Acquire)
    }

    async fn lock(&self) -> Result<MutexGuard<'_, ()>, BoxError> {
        tokio::time::timeout(LOCK_WAIT, self.lock.lock())
            .await
            .map_err(|_| "Подкаст фолдер тренутно није доступан. Провери диск и дозволе на серверу.".into())
    }

    pub async fn feed_url(&self) -> Result<String, BoxError> {
        self.refresh().await?;
        Ok(feed::feed_url(&self.base_url, self.secret().await?))
    }

    pub fn feed_path(&self) -> PathBuf {
        self.dir.join(FEED_FILE)
    }

    /// All episodes, newest first. Needs no lock: the index is only ever
    /// replaced whole, so this cannot see a half-written one.
    pub fn episodes(&self) -> Result<Vec<Episode>, BoxError> {
        self.load()
    }

    pub fn find(&self, extractor: &str, id: &str) -> Result<Option<Episode>, BoxError> {
        let episodes = self.episodes()?;
        Ok(episodes.into_iter().find(|e| e.extractor == extractor && e.id == id))
    }

    /// Path of a media file, but only if an episode lists exactly this name.
    pub fn listed_file(&self, name: &str) -> Option<PathBuf> {
        let episodes = self.episodes().ok()?;
        episodes
            .iter()
            .any(|e| e.files().any(|f| f == name))
            .then(|| self.dir.join(name))
    }

    /// Move finished files into the folder and publish the episode.
    pub async fn add(
        &self,
        episode: Episode,
        audio: &Path,
        cover: Option<&Path>,
    ) -> Result<(), BoxError> {
        let _guard = self.lock().await?;
        std::fs::create_dir_all(&self.dir)?;
        let mut episodes = self.load()?;

        let result = async {
            if let (Some(src), Some(name)) = (cover, &episode.cover_file) {
                move_in(src, &self.dir, name).await?;
            }
            move_in(audio, &self.dir, &episode.audio_file).await?;
            episodes.insert(0, episode.clone());
            self.save(&episodes)?;
            Ok::<(), BoxError>(())
        }
        .await;
        if let Err(e) = result {
            // Not in the index, so nothing else would ever clean these up.
            let _ = self.delete_files(&episode);
            return Err(e);
        }
        self.write_feed(&episodes).await
    }

    /// Delete the episode added at this moment. `None` if there is no such one.
    pub async fn remove(&self, added_ms: i64) -> Result<Option<Episode>, BoxError> {
        let removed = self
            .remove_where(|e| e.added_at.timestamp_millis() == added_ms)
            .await?;
        Ok(removed.into_iter().next())
    }

    /// Delete every episode added before `cutoff`.
    pub async fn prune(&self, cutoff: DateTime<Utc>) -> Result<Vec<Episode>, BoxError> {
        self.remove_where(|e| e.added_at < cutoff).await
    }

    async fn remove_where(&self, unwanted: impl Fn(&Episode) -> bool) -> Result<Vec<Episode>, BoxError> {
        let _guard = self.lock().await?;
        let (mut removed, mut kept, mut failure) = (Vec::new(), Vec::new(), None);
        for episode in self.load()? {
            if !unwanted(&episode) {
                kept.push(episode);
                continue;
            }
            // An episode whose files cannot be deleted stays listed, so it can
            // be tried again instead of being forgotten on disk.
            match self.delete_files(&episode) {
                Ok(()) => removed.push(episode),
                Err(e) => {
                    warn!("Could not delete \"{}\": {e}", episode.title);
                    failure = Some(e);
                    kept.push(episode);
                }
            }
        }
        if !removed.is_empty() {
            self.save(&kept)?;
            self.write_feed(&kept).await?;
        }
        match failure {
            Some(e) if removed.is_empty() => Err(e.into()),
            _ => Ok(removed),
        }
    }

    /// Bring the index and feed in line with what someone deleted in Finder or
    /// Plex. Writes nothing when there is nothing to do.
    pub async fn tidy(&self) -> Result<(), BoxError> {
        let _guard = self.lock().await?;
        let mut episodes = self.load()?;
        if self.forget_missing(&mut episodes)? {
            self.save(&episodes)?;
            self.write_feed(&episodes).await?;
        }
        Ok(())
    }

    /// Drop episodes whose audio is gone, along with a cover left behind, and
    /// covers that are gone. Returns whether anything changed.
    fn forget_missing(&self, episodes: &mut Vec<Episode>) -> Result<bool, BoxError> {
        // Only a clear "no such file" counts, not a disk that fails to answer.
        let gone = |name: &str| {
            std::fs::symlink_metadata(self.dir.join(name))
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        };
        let (missing, mut kept): (Vec<Episode>, Vec<Episode>) =
            episodes.drain(..).partition(|e| gone(&e.audio_file));
        let mut changed = !missing.is_empty();
        for episode in &mut kept {
            if episode.cover_file.as_deref().is_some_and(gone) {
                episode.cover_file = None;
                changed = true;
            }
        }
        *episodes = kept;
        // When the disk is unplugged half-way, everything looks deleted. The
        // index was there a moment ago, so it tells the two apart.
        if changed && gone(INDEX_FILE) {
            return Err(format!("{} went away", self.dir.display()).into());
        }
        for episode in &missing {
            info!("Forgetting \"{}\", its file was deleted", episode.title);
            if let Err(e) = self.delete_files(episode) {
                warn!("Could not delete the cover of \"{}\": {e}", episode.title);
            }
        }
        Ok(changed)
    }

    fn delete_files(&self, episode: &Episode) -> std::io::Result<()> {
        for name in episode.files() {
            match std::fs::remove_file(self.dir.join(name)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }

    fn load(&self) -> Result<Vec<Episode>, BoxError> {
        let path = self.dir.join(INDEX_FILE);
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            // A new folder. When the folder itself is gone (disk not mounted),
            // that is an error and not an empty list.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.dir.is_dir() => return Ok(Vec::new()),
            Err(e) => return Err(format!("{}: {e}", path.display()).into()),
        };
        let mut episodes: Vec<Episode> =
            serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
        episodes.sort_by_key(|e| std::cmp::Reverse(e.added_at));
        Ok(episodes)
    }

    fn save(&self, episodes: &[Episode]) -> Result<(), BoxError> {
        write_atomic(&self.dir.join(INDEX_FILE), &serde_json::to_vec_pretty(episodes)?, false)?;
        Ok(())
    }

    async fn write_feed(&self, episodes: &[Episode]) -> Result<(), BoxError> {
        let xml = feed::render(&self.name(), &self.base_url, self.secret().await?, episodes);
        // The feed contains the secret, so it gets the same permissions.
        write_atomic(&self.feed_path(), xml.as_bytes(), true)?;
        Ok(())
    }

    /// The feed secret, created on first use.
    async fn secret(&self) -> Result<&str, BoxError> {
        self.secret
            .get_or_try_init(|| async {
                if let Some(secret) = self.read_secret()? {
                    return Ok(secret);
                }
                let mut bytes = [0u8; 32];
                rand::rngs::OsRng.fill_bytes(&mut bytes);
                let secret = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
                write_atomic(&self.dir.join(SECRET_FILE), secret.as_bytes(), true)?;
                info!("Created a feed secret in {}", self.dir.display());
                Ok(secret)
            })
            .await
            .map(String::as_str)
    }

    fn read_secret(&self) -> Result<Option<String>, BoxError> {
        match std::fs::read_to_string(self.dir.join(SECRET_FILE)) {
            Ok(raw) => {
                let secret = raw.trim();
                let ok = secret.len() >= 32
                    && secret.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
                if !ok {
                    warn!("The feed secret in {} is unusable, replacing it", self.dir.display());
                }
                Ok(ok.then(|| secret.to_string()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Whether this is the folder's secret. Never creates one.
    pub fn has_secret(&self, candidate: &str) -> bool {
        match self.secret.get() {
            Some(secret) => secret == candidate,
            None => self.read_secret().ok().flatten().is_some_and(|s| s == candidate),
        }
    }
}

/// Write to a temporary file next to `path`, then rename it into place.
fn write_atomic(path: &Path, data: &[u8], private: bool) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    // tempfile creates files with mode 0600.
    let mut tmp = tempfile::Builder::new().prefix(".tmp-").tempfile_in(dir)?;
    tmp.write_all(data)?;
    #[cfg(unix)]
    if !private {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file().set_permissions(std::fs::Permissions::from_mode(0o644))?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

/// Bring a finished file into the folder. The download directory is usually on
/// another disk, where a rename is impossible, so copy under a hidden name first
/// and rename: Plex never sees half a file.
async fn move_in(src: &Path, dir: &Path, name: &str) -> std::io::Result<()> {
    let part = tempfile::Builder::new()
        .prefix(".tmp-")
        .tempfile_in(dir)?
        .into_temp_path();
    tokio::fs::copy(src, &part).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o644))?;
    }
    tokio::fs::File::open(&part).await?.sync_all().await?;
    part.persist(dir.join(name))?;
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};
    use tempfile::TempDir;

    pub fn episode(id: &str, days: i64) -> Episode {
        Episode {
            id: id.into(),
            extractor: "youtube".into(),
            url: format!("https://youtu.be/{id}"),
            title: format!("Епизода {id}"),
            author: "Канал".into(),
            description: "Опис".into(),
            added_at: Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap() + Duration::days(days),
            upload_date: Some("2025-12-31".into()),
            duration_secs: 3725,
            audio_file: format!("Епизода & [{id}].m4a"),
            cover_file: Some(format!("Епизода & [{id}].jpg")),
            size: 5,
        }
    }

    /// Add an episode with dummy files, the way the pipeline does.
    pub async fn add(folder: &Folder, episode: Episode) {
        let tmp = TempDir::new().unwrap();
        let (audio, cover) = (tmp.path().join("a"), tmp.path().join("c"));
        std::fs::write(&audio, "0123456789").unwrap();
        std::fs::write(&cover, "cover").unwrap();
        folder.add(episode, &audio, Some(&cover)).await.unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn episodes_are_stored_found_and_removed() {
        let dir = TempDir::new().unwrap();
        let folder = Folder::new(dir.path().join("Kolja"), "https://h.ts.net");
        folder.refresh().await.unwrap();
        add(&folder, episode("a", 0)).await;
        add(&folder, episode("b", 1)).await;

        assert_eq!(folder.episodes().unwrap(), vec![episode("b", 1), episode("a", 0)]);
        assert!(folder.find("youtube", "a").unwrap().is_some());
        assert!(folder.find("vimeo", "a").unwrap().is_none());

        let ms = episode("a", 0).added_at.timestamp_millis();
        assert_eq!(folder.remove(ms).await.unwrap().unwrap().id, "a");
        assert!(folder.remove(ms).await.unwrap().is_none());
        // No leftovers, temporary or otherwise.
        assert_eq!(
            names(folder.dir()),
            [".feed-secret", "episodes.json", "feed.xml", "Епизода & [b].jpg", "Епизода & [b].m4a"]
        );
        let xml = std::fs::read_to_string(folder.feed_path()).unwrap();
        assert!(xml.contains("youtube:b") && !xml.contains("youtube:a"));
    }

    #[tokio::test]
    async fn pruning_deletes_only_old_episodes() {
        let dir = TempDir::new().unwrap();
        let folder = Folder::new(dir.path().to_path_buf(), "https://h.ts.net");
        for (id, day) in [("old", 0), ("edge", 5), ("new", 9)] {
            add(&folder, episode(id, day)).await;
        }
        std::fs::write(dir.path().join("mine.m4a"), "not the bot's").unwrap();

        let removed = folder.prune(episode("", 5).added_at).await.unwrap();
        assert_eq!(removed.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["old"]);
        assert!(!dir.path().join(episode("old", 0).audio_file).exists());
        assert!(!dir.path().join(episode("old", 0).cover_file.unwrap()).exists());
        assert!(dir.path().join(episode("edge", 5).audio_file).exists());
        assert!(dir.path().join("mine.m4a").exists());
        assert_eq!(folder.episodes().unwrap().len(), 2);
        let xml = std::fs::read_to_string(folder.feed_path()).unwrap();
        assert!(!xml.contains("youtube:old") && xml.contains("youtube:edge"));
    }

    #[tokio::test]
    async fn episodes_deleted_by_hand_are_forgotten() {
        let dir = TempDir::new().unwrap();
        let folder = Folder::new(dir.path().to_path_buf(), "https://h.ts.net");
        folder.refresh().await.unwrap();
        for (id, day) in [("a", 0), ("b", 1), ("c", 2)] {
            add(&folder, episode(id, day)).await;
        }
        let (a, b) = (episode("a", 0), episode("b", 1));
        let index = || std::fs::metadata(dir.path().join(INDEX_FILE)).unwrap().modified().unwrap();

        // Nothing deleted, nothing written.
        let before = index();
        folder.tidy().await.unwrap();
        assert_eq!(index(), before);

        // The audio of one, the cover of another.
        std::fs::remove_file(dir.path().join(&a.audio_file)).unwrap();
        std::fs::remove_file(dir.path().join(b.cover_file.as_ref().unwrap())).unwrap();
        folder.tidy().await.unwrap();
        let left = folder.episodes().unwrap();
        assert_eq!(left.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["c", "b"]);
        assert_eq!((left[0].cover_file.is_some(), left[1].cover_file.is_some()), (true, false));
        assert!(!dir.path().join(a.cover_file.as_ref().unwrap()).exists());
        let xml = std::fs::read_to_string(folder.feed_path()).unwrap();
        assert_eq!(xml.matches("<item>").count(), 2);

        // So the link can be added again.
        assert!(folder.find(&a.extractor, &a.id).unwrap().is_none());
    }

    #[tokio::test]
    async fn an_unplugged_disk_forgets_nothing() {
        let root = TempDir::new().unwrap();
        let (dir, away) = (root.path().join("Kolja"), root.path().join("away"));
        let folder = Folder::new(dir.clone(), "https://h.ts.net");
        folder.refresh().await.unwrap();
        add(&folder, episode("a", 0)).await;

        // Gone between reading the index and looking for the files...
        let mut episodes = folder.episodes().unwrap();
        std::fs::rename(&dir, &away).unwrap();
        assert!(folder.forget_missing(&mut episodes).is_err());
        // ...or before either.
        assert!(folder.tidy().await.is_err());

        std::fs::rename(&away, &dir).unwrap();
        folder.tidy().await.unwrap();
        assert_eq!(folder.episodes().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_missing_disk_or_broken_index_is_an_error() {
        let dir = TempDir::new().unwrap();
        let folder = Folder::new(dir.path().join("gone"), "https://h.ts.net");
        assert!(folder.episodes().is_err());

        let folder = Folder::new(dir.path().to_path_buf(), "https://h.ts.net");
        std::fs::write(dir.path().join(INDEX_FILE), "[{").unwrap();
        assert!(folder.refresh().await.is_err());
        assert_eq!(std::fs::read_to_string(dir.path().join(INDEX_FILE)).unwrap(), "[{");
    }

    #[tokio::test]
    async fn the_secret_is_long_private_and_stable() {
        let dir = TempDir::new().unwrap();
        let url = Folder::new(dir.path().to_path_buf(), "https://h.ts.net").feed_url().await.unwrap();
        let secret = url.strip_prefix("https://h.ts.net/").unwrap().strip_suffix("/feed.xml").unwrap();
        assert_eq!(secret.len(), 43);

        let reopened = Folder::new(dir.path().to_path_buf(), "https://h.ts.net");
        assert!(reopened.has_secret(secret));
        assert!(!reopened.has_secret(""));
        assert_eq!(reopened.feed_url().await.unwrap(), url);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = dir.path().join(SECRET_FILE).metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
