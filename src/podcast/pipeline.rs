//! From a link to a finished episode: download, level, tag, cover, publish.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, Utc};
use serde::Deserialize;
use tempfile::TempDir;
use tokio::process::Command as AsyncCommand;
use tracing::{info, warn};

use super::store::{Episode, Folder};
use crate::config::{Config, PodcastConfig};
use crate::download::{
    aac_encoder, boost_filter, file_size, measure_loudness, run_ffmpeg, run_ytdlp, safe_stem,
    stream_codec, BoxError, Deadline, TARGET_LUFS,
};
use crate::helpers::{find_prefixed_file, media_duration};

/// AUDIO_FORMAT without its preference for tracks of 64 kbps and less, which is
/// there to keep uploads small. The original language and M4A still come first.
const PODCAST_FORMAT: &str = concat!(
    "ba[language_preference>=10][ext=m4a]/",
    "ba[language_preference>=10]/",
    "ba[ext=m4a]/",
    "ba/best"
);

const DESCRIPTION_CHARS: usize = 4000;

pub enum Outcome {
    Added(Episode),
    /// Already in the folder; nothing was downloaded.
    Exists(Episode),
}

/// The parts of yt-dlp's info.json used here.
#[derive(Debug, Default, Deserialize)]
struct Info {
    id: String,
    extractor: String,
    title: Option<String>,
    channel: Option<String>,
    uploader: Option<String>,
    description: Option<String>,
    webpage_url: Option<String>,
    /// `YYYYMMDD`
    upload_date: Option<String>,
    live_status: Option<String>,
    /// Audio bitrate in kbps.
    abr: Option<f64>,
    chapters: Option<Vec<Chapter>>,
}

#[derive(Debug, Deserialize)]
struct Chapter {
    start_time: f64,
    end_time: f64,
    title: Option<String>,
}

impl Info {
    fn title(&self) -> &str {
        non_empty(&self.title).unwrap_or(&self.id)
    }

    fn author(&self) -> &str {
        non_empty(&self.channel).or(non_empty(&self.uploader)).unwrap_or(&self.extractor)
    }

    fn description(&self) -> String {
        self.description.as_deref().unwrap_or("").trim().chars().take(DESCRIPTION_CHARS).collect()
    }

    fn upload_date(&self) -> Option<String> {
        let d = self.upload_date.as_deref()?;
        (d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()))
            .then(|| format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..]))
    }
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

pub async fn make_episode(
    url: &str,
    folder: &Folder,
    podcast: &PodcastConfig,
    config: &Config,
) -> Result<Outcome, BoxError> {
    // Fail on an unmounted disk now rather than after the download.
    folder.refresh().await?;
    let deadline = Deadline::start(podcast.download_timeout);
    let tmp = TempDir::new()?;

    let found = identify(url, tmp.path(), config, deadline).await?;
    if let Some(existing) = folder.find(&found.extractor, &found.id)? {
        return Ok(Outcome::Exists(existing));
    }
    if matches!(found.live_status.as_deref(), Some("is_live" | "is_upcoming")) {
        return Err("Пренос уживо још није завршен, пробај касније.".into());
    }

    let (info, audio) = download(url, tmp.path(), config, deadline).await?;
    let page = info.webpage_url.as_deref().unwrap_or(url);
    let level = level_filter(&audio, config).await;
    let cover = square_cover(tmp.path(), config).await;
    let finished = finish_audio(&audio, cover.as_deref(), &info, level.as_deref(), tmp.path(), config).await?;

    let added_at = Utc::now();
    let stem = episode_stem(added_at, info.title(), &info.id);
    let episode = Episode {
        id: info.id.clone(),
        extractor: info.extractor.clone(),
        url: page.to_string(),
        title: info.title().to_string(),
        author: info.author().to_string(),
        description: info.description(),
        added_at,
        upload_date: info.upload_date(),
        duration_secs: media_duration(&config.ffprobe_bin, &finished).await.unwrap_or(0.0).round() as u64,
        audio_file: format!("{stem}.m4a"),
        cover_file: cover.as_ref().map(|_| format!("{stem}.jpg")),
        size: file_size(&finished),
    };
    folder.add(episode.clone(), &finished, cover.as_deref()).await?;
    info!("Podcast episode added: {url}");
    Ok(Outcome::Added(episode))
}

/// Ask yt-dlp what the link is, without downloading it.
async fn identify(url: &str, dir: &Path, config: &Config, deadline: Deadline) -> Result<Info, BoxError> {
    let out = dir.join("identify.json").to_string_lossy().into_owned();
    let args = [
        "--skip-download", "--no-warnings", "--no-progress",
        "--print-to-file", "%(.{id,extractor,live_status})j", &out,
    ];
    run_ytdlp(&args, url, config, deadline).await?;
    let raw = std::fs::read(&out).map_err(|_| "На овом линку нема ничега за преузимање.")?;
    Ok(serde_json::from_slice(&raw)?)
}

async fn download(
    url: &str,
    dir: &Path,
    config: &Config,
    deadline: Deadline,
) -> Result<(Info, PathBuf), BoxError> {
    let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let audio = path("audio.%(ext)s");
    let thumbnail = format!("thumbnail:{}", path("thumb.%(ext)s"));
    let infojson = format!("infojson:{}", path("meta"));
    let ffmpeg_dir = config.ffmpeg_bin.parent().unwrap_or(Path::new("")).to_string_lossy();

    let mut args = vec![
        "-f", PODCAST_FORMAT,
        "-o", &audio, "-o", &thumbnail, "-o", &infojson,
        "--write-info-json",
        // A playlist's own metadata would land in "audio.*" as well.
        "--no-write-playlist-metafiles",
        "--write-thumbnail", "--convert-thumbnails", "jpg",
        "--no-warnings", "--no-progress",
    ];
    if !ffmpeg_dir.is_empty() {
        args.extend(["--ffmpeg-location", &ffmpeg_dir]);
    }
    info!("Downloading podcast episode: {url}");
    run_ytdlp(&args, url, config, deadline).await?;

    let audio = find_prefixed_file(dir, "audio.").ok_or("Audio file was not created")?;
    let info = std::fs::read(dir.join("meta.info.json"))?;
    Ok((serde_json::from_slice(&info)?, audio))
}

/// The thumbnail as the 1400x1400 JPEG podcast apps want. An episode without a
/// cover is still worth having, so problems are only logged.
async fn square_cover(dir: &Path, config: &Config) -> Option<PathBuf> {
    let Some(thumb) = find_prefixed_file(dir, "thumb.") else {
        warn!("No thumbnail, so no cover");
        return None;
    };
    let cover = dir.join("cover.jpg");
    let result = run_ffmpeg(
        &[
            "-i".as_ref(), thumb.as_ref(),
            "-vf".as_ref(), "crop='min(iw,ih)':'min(iw,ih)',scale=1400:1400:flags=lanczos,setsar=1".as_ref(),
            "-frames:v".as_ref(), "1".as_ref(),
            "-pix_fmt".as_ref(), "yuvj420p".as_ref(),
            "-q:v".as_ref(), "3".as_ref(),
            cover.as_ref(),
        ],
        config,
    )
    .await;
    match result {
        Ok(()) if file_size(&cover) > 0 => Some(cover),
        Ok(()) => None,
        Err(e) => {
            warn!("Could not make a cover: {e}");
            None
        }
    }
}

/// Audio this close to TARGET_LUFS is left alone.
const LEVEL_TOLERANCE: f64 = 1.0;
/// With quiet and loud passages further apart than this, someone is hard to
/// hear at a volume that suits the others.
const MAX_RANGE: f64 = 8.0;

/// The filter that brings an episode to TARGET_LUFS, so that all of them play
/// equally loud, or `None` if it already does. Very uneven audio is evened out
/// first, with a slow and gentle compressor.
async fn level_filter(src: &Path, config: &Config) -> Option<String> {
    let Some(before) = measure_loudness(src, None, config).await else {
        warn!("Could not measure the loudness, leaving it as it is");
        return None;
    };
    let mut lufs = before.lufs;
    let mut compressor = None;
    if before.range > MAX_RANGE {
        // Low enough to act on all but the quietest passages.
        let threshold = (before.lufs - 8.0).clamp(-59.0, 0.0);
        let filter = format!("acompressor=threshold={threshold:.1}dB:ratio=2:attack=50:release=1000:knee=6");
        if let Some(after) = measure_loudness(src, Some(&filter), config).await {
            lufs = after.lufs;
            compressor = Some(filter);
        }
    }
    let gain = TARGET_LUFS - lufs;
    info!(
        "Episode is at {:.1} LUFS, range {:.1}{}: changing it by {gain:.1} dB",
        before.lufs,
        before.range,
        if compressor.is_some() { ", evened out" } else { "" },
    );
    match compressor {
        Some(compressor) => Some(format!("{compressor},{}", boost_filter(gain))),
        None => (gain.abs() > LEVEL_TOLERANCE).then(|| boost_filter(gain)),
    }
}

/// Tagged M4A with cover and chapters. AAC is copied; only another codec or a
/// change of level costs an encode, and then exactly one.
async fn finish_audio(
    src: &Path,
    cover: Option<&Path>,
    info: &Info,
    level: Option<&str>,
    dir: &Path,
    config: &Config,
) -> Result<PathBuf, BoxError> {
    let metadata = dir.join("tags.txt");
    std::fs::write(&metadata, ffmetadata(info))?;
    let is_aac = stream_codec(&config.ffprobe_bin, src, "a:0").await.as_deref() == Some("aac");

    let mut args: Vec<OsString> = vec!["-i".into(), src.into(), "-i".into(), metadata.into()];
    if let Some(cover) = cover {
        args.extend(["-i".into(), cover.into()]);
    }
    args.extend(["-map", "0:a:0"].map(Into::into));
    if cover.is_some() {
        args.extend(["-map", "2:v:0", "-c:v", "copy", "-disposition:v:0", "attached_pic"].map(Into::into));
    }
    if is_aac && level.is_none() {
        args.extend(["-c:a", "copy"].map(Into::into));
    } else {
        let kbps = source_kbps(src, info, config).await.clamp(64, 160);
        info!("Encoding podcast audio to {kbps}k AAC");
        if let Some(level) = level {
            args.extend(["-af".into(), level.into()]);
        }
        args.extend(["-c:a".into(), aac_encoder(config).into(), "-b:a".into(), format!("{kbps}k").into()]);
    }
    let dest = dir.join("episode.m4a");
    args.extend(["-map_metadata", "1", "-map_chapters", "1", "-movflags", "+faststart"].map(Into::into));
    args.push(dest.as_os_str().into());

    let argv: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
    run_ffmpeg(&argv, config).await?;
    if file_size(&dest) == 0 {
        return Err("Encoded episode is empty".into());
    }
    Ok(dest)
}

/// Bitrate of the audio track: as the file states it, as the site states it, or
/// worked out from the file size.
async fn source_kbps(src: &Path, info: &Info, config: &Config) -> u64 {
    let stated = AsyncCommand::new(&config.ffprobe_bin)
        .args(["-v", "error", "-select_streams", "a:0"])
        .args(["-show_entries", "stream=bit_rate", "-of", "csv=p=0"])
        .arg(src)
        .output()
        .await
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<f64>().ok())
        .map(|bps| bps / 1000.0);
    let kbps = match stated.or(info.abr).filter(|kbps| *kbps > 0.0) {
        Some(kbps) => kbps,
        None => match media_duration(&config.ffprobe_bin, src).await {
            Some(secs) if secs > 0.0 => file_size(src) as f64 * 8.0 / secs / 1000.0,
            _ => 128.0,
        },
    };
    kbps.ceil() as u64
}

/// Tags and chapters in ffmpeg's metadata file format.
fn ffmetadata(info: &Info) -> String {
    let mut out = String::from(";FFMETADATA1\n");
    let mut tag = |key: &str, value: &str| {
        if !value.is_empty() {
            out.push_str(&format!("{key}={}\n", escape(value)));
        }
    };
    let description = info.description();
    tag("title", info.title());
    tag("artist", info.author());
    tag("album", info.author());
    tag("date", &info.upload_date().unwrap_or_default());
    tag("comment", &description);
    tag("description", &description);
    for chapter in info.chapters.iter().flatten() {
        if chapter.end_time <= chapter.start_time {
            continue;
        }
        out.push_str(&format!(
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\ntitle={}\n",
            (chapter.start_time * 1000.0) as u64,
            (chapter.end_time * 1000.0) as u64,
            escape(chapter.title.as_deref().unwrap_or("")),
        ));
    }
    out
}

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars().filter(|c| !matches!(c, '\0' | '\r')) {
        if matches!(c, '=' | ';' | '#' | '\\' | '\n') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `<date added> - <title> [<id>]`, short enough for a 255-byte file name.
fn episode_stem(added_at: DateTime<Utc>, title: &str, id: &str) -> String {
    let clean = |s: &str| safe_stem(&s.replace(|c: char| c.is_control(), " "), "epizoda");
    let date = added_at.with_timezone(&Local).format("%Y-%m-%d");
    let id: String = clean(id).chars().take(64).collect();
    let mut title = clean(title);
    // Cyrillic takes two bytes a letter, so count bytes, not characters.
    let room = 250 - format!("{date} -  [{id}].m4a").len().min(250);
    while title.len() > room {
        title.pop();
    }
    format!("{date} - {} [{id}]", title.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> Info {
        serde_json::from_str(
            r#"{"id":"abc","extractor":"youtube","title":"A=B; #1 \\ x","channel":"","uploader":"Канал",
                "description":"ред 1\nред 2","upload_date":"20260102","abr":129.5,
                "chapters":[{"start_time":0.0,"end_time":1.5,"title":"Увод"},
                            {"start_time":1.5,"end_time":1.5,"title":"празно"},
                            {"start_time":1.5,"end_time":3,"title":"Крај = #2"}]}"#,
        )
        .unwrap()
    }

    #[test]
    fn metadata_is_escaped_and_has_chapters() {
        assert_eq!(
            ffmetadata(&info()),
            ";FFMETADATA1\ntitle=A\\=B\\; \\#1 \\\\ x\nartist=Канал\nalbum=Канал\ndate=2026-01-02\n\
             comment=ред 1\\\nред 2\ndescription=ред 1\\\nред 2\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=1500\ntitle=Увод\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=1500\nEND=3000\ntitle=Крај \\= \\#2\n"
        );
    }

    #[test]
    fn file_names_are_safe_and_fit() {
        let day = "2026-01-02T12:00:00Z".parse().unwrap();
        assert_eq!(episode_stem(day, "a/b: c\nd", "x1"), "2026-01-02 - a_b_ c d [x1]");
        assert_eq!(episode_stem(day, "../..", "../x"), "2026-01-02 - .._.. [.._x]");
        let long = episode_stem(day, &"Ђ".repeat(300), &"i".repeat(200));
        assert!(long.len() + ".m4a".len() <= 255, "{}", long.len());
        assert!(long.ends_with(&format!("[{}]", "i".repeat(64))));
    }

    fn ffmpeg(args: &[&str], out: &Path) {
        let status = std::process::Command::new("ffmpeg")
            .args(["-y", "-loglevel", "error"])
            .args(args)
            .arg(out)
            .status()
            .expect("ffmpeg must be installed for this test");
        assert!(status.success());
    }

    fn probe(path: &Path) -> serde_json::Value {
        let out = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_format", "-show_streams", "-show_chapters", "-of", "json"])
            .arg(path)
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap()
    }

    #[tokio::test]
    #[ignore = "needs ffmpeg"]
    async fn episodes_are_tagged_with_cover_and_chapters() {
        let config = Config::from_env();
        let tmp = TempDir::new().unwrap();
        ffmpeg(&["-f", "lavfi", "-i", "testsrc=size=1280x720", "-frames:v", "1"], &tmp.path().join("thumb.jpg"));
        let cover = square_cover(tmp.path(), &config).await.unwrap();

        for (name, codec, boost) in [
            ("copy.m4a", "aac", None),
            ("boost.m4a", "aac", Some("volume=6dB")),
            ("opus.webm", "libopus", None),
        ] {
            let src = tmp.path().join(name);
            ffmpeg(&["-f", "lavfi", "-i", "sine=duration=3", "-c:a", codec, "-b:a", "96k"], &src);
            let out = finish_audio(&src, Some(&cover), &info(), boost, tmp.path(), &config).await.unwrap();
            let p = probe(&out);
            assert_eq!(p["streams"][0]["codec_name"], "aac", "{name}");
            // The chapter track sits between the audio and the cover.
            let streams = p["streams"].as_array().unwrap();
            let art = streams.iter().find(|s| s["codec_type"] == "video").unwrap();
            assert_eq!((&art["width"], &art["height"]), (&1400.into(), &1400.into()));
            assert_eq!(art["disposition"]["attached_pic"], 1);
            let tags = &p["format"]["tags"];
            assert_eq!(tags["title"], "A=B; #1 \\ x");
            assert_eq!(tags["artist"], "Канал");
            assert_eq!(tags["album"], "Канал");
            assert_eq!(tags["date"], "2026-01-02");
            assert_eq!(tags["comment"], "ред 1\nред 2");
            assert_eq!(tags["description"], "ред 1\nред 2");
            assert_eq!(p["chapters"].as_array().unwrap().len(), 2, "{name}");
            assert_eq!(p["chapters"][1]["tags"]["title"], "Крај = #2");
        }

        // Neither a cover nor chapters is required.
        let bare = Info { chapters: None, ..info() };
        let out = finish_audio(&tmp.path().join("copy.m4a"), None, &bare, None, tmp.path(), &config).await.unwrap();
        assert_eq!(probe(&out)["streams"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    #[ignore = "needs ffmpeg"]
    async fn episodes_end_up_equally_loud() {
        let config = Config::from_env();
        let tmp = TempDir::new().unwrap();
        // Quiet, loud, and two people of whom one can hardly be heard.
        for (name, volume) in [
            ("quiet.m4a", "0.03"),
            ("loud.m4a", "1"),
            ("uneven.m4a", "if(lt(mod(t,20),10),0.03,0.4)"),
        ] {
            let src = tmp.path().join(name);
            let filter = format!("volume='{volume}':eval=frame");
            // The sine source is at 1/8 of full scale.
            ffmpeg(&["-f", "lavfi", "-i", "sine=duration=80", "-af", &format!("volume=8,{filter}"), "-c:a", "aac"], &src);
            let before = measure_loudness(&src, None, &config).await.unwrap();
            let level = level_filter(&src, &config).await.expect("needs levelling");
            let out = finish_audio(&src, None, &info(), Some(&level), tmp.path(), &config).await.unwrap();
            let after = measure_loudness(&out, None, &config).await.unwrap();
            assert!((after.lufs - TARGET_LUFS).abs() < 1.0, "{name}: {before:?} -> {after:?}");
            if name == "uneven.m4a" {
                assert!(before.range > MAX_RANGE && after.range < before.range - 4.0, "{before:?} -> {after:?}");
            }
            // Once levelled, an episode is left alone.
            if name != "uneven.m4a" {
                assert_eq!(level_filter(&out, &config).await, None, "{name}");
            }
        }
    }
}
