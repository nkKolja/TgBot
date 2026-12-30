# TgBot (Rust)

Telegram bot that downloads videos, audio and photos from links and sends them back in the chat, and turns video files sent to it (WebM and the like) into videos Telegram plays.

Supported platforms: YouTube, Facebook, Instagram, TikTok, Twitter/X, Reddit, LinkedIn, Twitch clips, Vimeo, Rumble, SoundCloud and Pinterest. Mirror links people paste for nicer previews (fxtwitter, vxtwitter, fixupx, ddinstagram, vxtiktok, rxddit) work too. yt-dlp supports 1800+ more sites, which can be enabled in `SUPPORTED_DOMAINS` (`src/helpers.rs`).

## Requirements

- **Rust** (1.86+) — [install](https://rustup.rs/)
- **yt-dlp** — `brew install yt-dlp`
- **gallery-dl** — `brew install gallery-dl` (photo posts and carousels; optional, but without it photo posts fail).
  On **macOS 12 or older** Homebrew has no ready-made packages and tries to compile
  Python, LLVM and Rust from source; install it with [uv](https://docs.astral.sh/uv/) instead, which needs no compiling:
  ```bash
  curl -LsSf https://astral.sh/uv/install.sh | sh
  ~/.local/bin/uv tool install --python 3.13 gallery-dl
  ```
  The bot finds it in `~/.local/bin` on its own, and `service update` keeps it current.
- **ffmpeg** (includes ffprobe) — `brew install ffmpeg`
- **Deno** — `brew install deno`. Recent yt-dlp needs a JavaScript runtime for
  YouTube; without one it warns *"No supported JavaScript runtime could be
  found"* and some formats are missing. On **macOS 12** use the official
  installer instead, which needs no compiling:
  `curl -fsSL https://deno.land/install.sh | sh`. The bot finds it in
  `~/.deno/bin` on its own, and `service update` keeps it current. Deno's
  Intel builds need macOS 12 or newer, so `service update` keeps the old copy
  if a new release no longer starts. Deno runs yt-dlp's challenge solver,
  which comes with yt-dlp's default extras: a yt-dlp installed with uv needs
  `uv tool install --python 3.13 "yt-dlp[default]"`.
- **Telegram bot token** — get one from [@BotFather](https://t.me/BotFather)

## Setup

```bash
cp .env.example .env
```

Edit `.env` and set your bot token:

```
TELEGRAM_BOT_TOKEN=your_token_here
```

`yt-dlp`, `gallery-dl`, `ffmpeg`, and `ffprobe` are auto-detected from PATH and common locations (`/opt/homebrew/bin`, `/usr/local/bin`, `~/.local/bin`). To override:

```
YTDLP_BIN=/opt/homebrew/bin/yt-dlp
GALLERY_DL_BIN=/usr/local/bin/gallery-dl
FFMPEG_BIN=/usr/local/bin/ffmpeg
FFPROBE_BIN=/usr/local/bin/ffprobe
```

### Optional: cookies for private / age-restricted posts

yt-dlp has **no username/password login** for any site this bot supports, so
the bot does not read `*_USERNAME`/`*_PASSWORD` any more (it logs a warning if
a password is still set). Private and age-restricted posts fail with
*"Age-restricted content — log in to continue"* without cookies. **Cookies are
the only way in.**

Export a Netscape-format `cookies.txt` while logged in to the site (browser
extensions such as "Get cookies.txt LOCALLY" do this) and point at it:

```
INSTAGRAM_COOKIES=/Users/you/.config/tgbot/instagram-cookies.txt
```

Same pattern for `FACEBOOK_`, `TWITTER_`, `TIKTOK_`, `REDDIT_`, `LINKEDIN_`,
`YOUTUBE_`. A shared jar for every other site:

```
COOKIES_FILE=/Users/you/.config/tgbot/cookies.txt
```

Or read them straight from a browser profile:

```
COOKIES_FROM_BROWSER=firefox
```

Note the difference between the two: anything set above (`*_COOKIES`,
`COOKIES_FILE`, `COOKIES_FROM_BROWSER`) is sent on **every** request.

**With none of them set, cookies are used only as a fallback** — the download is
attempted anonymously, and only if it hits a login or age wall is it retried
once with `--cookies-from-browser` against the first browser profile found on
disk, in this order: Firefox, Chrome, Brave, Edge, Vivaldi, Chromium. This is
the default, it needs no configuration, and it keeps ordinary public downloads
unattached to your account. Turn it off with `COOKIES_AUTO=false`.

Firefox is tried first on purpose. Its cookie jar is plain SQLite in your home
directory, so it works from a launchd background service. Chromium browsers
encrypt theirs with a macOS Keychain entry ("Chrome Safe Storage") that a
background daemon usually cannot unlock, and Safari needs Full Disk Access — if
the bot runs as a service, log in to the sites with Firefox.

There is no automated *login*: yt-dlp cannot sign in on your behalf for any of
these sites, so some browser on the machine must already hold a live session.

Keep cookie files out of the repo and `chmod 600` them; they are live session
credentials.

### File size limits

The Telegram Bot API caps bot uploads at **50 MB for every type** — audio,
video, and document alike, so sending a large file "as a document" does not get
around it. The bot instead makes the file fit:

- **Audio** over the limit is re-encoded to whatever AAC bitrate fits (down to
  32 kbps mono). If it is still too long, it is split into numbered parts and
  sent one after another.
- **Video** over the limit is re-encoded at a computed bitrate and scaled down
  to 720p or 480p. If it still will not fit, the bot suggests `/audio`.
- Anything Telegram refuses to treat as playable media falls back to being sent
  as a plain document.

Telegram also caps what a bot may **download** at **20 MB**, which limits the
video files people send the bot to convert.

To lift both caps properly, run your own
[Bot API server](https://github.com/tdlib/telegram-bot-api) in `--local` mode
(2000 MB) and set:

```
TELEGRAM_API_URL=http://localhost:8081
MAX_UPLOAD_MB=2000
```

### Re-encoding and older hardware

Video is downloaded as H.264 whenever the site offers it, so most links go out
with no re-encode at all. Only VP9/AV1 video, H.264 that phones cannot decode
(10-bit or 4:4:4), or Opus audio is converted, and each stream is handled
separately: a file with H.264 video and Opus audio gets its audio converted
while the video is copied. x264 runs with the `veryfast` preset and one encode
at a time, which keeps an older Xeon Mac Pro inside the timeouts. See
`X264_PRESET`, `MAX_CONCURRENT_ENCODES` and `ENCODE_TIMEOUT_SECS`.

### Converting video files sent to the bot

Send the bot a video file — a WebM above all, but also MKV, AVI, MOV, or an
MP4 sent as a file — and it comes back as an MP4 that Telegram plays inline,
named like the original (`clip.webm` comes back as `clip.mp4`). There is no
command for it: sending the file is the request.

- In a **private chat** every video is looked at. One that already plays gets a
  short note instead of a copy of itself.
- In **groups** only files Telegram shows as a bare attachment (WebM, MKV, AVI,
  MOV, …) are converted; ordinary videos people post are never downloaded.
- In `/audio` mode the sound comes back instead. A WebM with nothing but sound
  comes back as audio in any mode.
- A supported link in the same message wins over the attached file.
- At most 20 MB (see [File size limits](#file-size-limits)).
- Stickers, GIFs and round video messages are left alone.

Files come from anyone, so before ffmpeg touches one it is checked to be a real
video container (`-format_whitelist`), and it is never saved under the sender's
own file extension: a playlist dressed up as a video cannot make ffmpeg read
other files on the machine into the video it sends back.

### Photos and carousels

yt-dlp only downloads video, so photo posts go through
[gallery-dl](https://github.com/mikf/gallery-dl):

- **Instagram posts** (`instagram.com/p/…`) go to gallery-dl straight away,
  since a post can be photos, a video, or a carousel mixing both. Reels stay
  with yt-dlp.
- **Any other link** where yt-dlp reports that there is no video (an image
  tweet, say) or does not know the link at all (Reddit picture posts, i.redd.it
  images, TikTok slideshows) is retried as a photo post. This also applies in
  `/audio` mode.

Cookies work as for yt-dlp: anonymous first, then one retry with browser
cookies. Instagram does not show posts to logged-out visitors, so in practice
Instagram posts always use your Firefox login.

What gets sent, within Telegram's limits:

- Photos and videos go out as **albums** of up to 10, in post order. A carousel
  of 20 becomes two albums. Each album is kept under the upload limit in total.
- **Photos** must be JPEG or PNG, at most 10 MB, with width + height at most
  10000. Anything else (WebP, HEIC, AVIF, oversized images) is converted to
  JPEG and scaled to at most 2560 px, the largest size Telegram displays.
- Images more elongated than 20:1 (long screenshots) are sent as **files**,
  because Telegram refuses them as photos. GIFs are sent as **animations**.
- **Videos** in a post get the same H.264 conversion and size fitting as
  ordinary video links.
- Telegram's flood control ("Too Many Requests") is waited out rather than
  treated as an error, and items are paced about a second apart.
- At most 20 items are sent per link, and gallery-dl stops downloading there.

### Auto-dubbed audio

YouTube serves AI auto-dubbed audio tracks as the regional default, so
downloads could come back dubbed instead of in the creator's own voice. The bot
now selects on yt-dlp's `language_preference>=10`, which is how the *original*
track is marked, and falls back to the normal best-audio choice for videos with
no dubs.

## Run

```bash
cargo run
```

## Run as background service (macOS)

Service management is built into the binary. Run commands with `cargo run --`:

### Install (first time)

Builds a release binary, registers the launchd service, and starts the bot:

```bash
cargo run -- service install
```

### Update (after pulling changes)

Updates external tools (yt-dlp, gallery-dl, ffmpeg) through whatever installed
them (Homebrew, uv, or yt-dlp's own updater), rebuilds, and restarts the service.
On macOS 12 and older it skips `brew upgrade`, which would compile from source there.
Also works without the service installed — just updates tools and rebuilds:

```bash
cargo run -- service update
```

On macOS, `install` and `update` also sign the bot with a certificate they create
once in `~/.config/tgbot/signing`, so permissions such as access to an external
disk survive updates. The first signed build asks one more time. Keep that
folder private; if you delete it, macOS asks again.

### Uninstall

Stops the service and removes the plist:

```bash
cargo run -- service uninstall
```

### Status

```bash
cargo run -- service status
```

The service auto-starts on login and auto-restarts on crash (with a 10s cooldown). Logs are written to `tgbot.log` and `tgbot-error.log` in the repo directory.

## Server setup (dedicated Mac)

Start to finish on a machine that will run the bot full time. Do all of it
logged in as the user the bot will run as.

**1. Install the tools**

```bash
/bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"
brew install yt-dlp gallery-dl ffmpeg deno firefox
```

On macOS 12 or older (a 2013 Mac Pro, say), Homebrew compiles everything from
source, which can take hours and often fails. Install gallery-dl with uv as
shown under [Requirements](#requirements); yt-dlp can go the same way
(`uv tool install --python 3.13 "yt-dlp[default]"`), and Deno with its own installer
(`curl -fsSL https://deno.land/install.sh | sh`; Deno needs macOS 12 at least).

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

**2. Get the bot**

```bash
git clone <this repo> ~/TgBot && cd ~/TgBot
cp .env.example .env
```

Edit `.env` and set `TELEGRAM_BOT_TOKEN`.

**3. Log in to Instagram, once**

Open Firefox and log in to Instagram normally. Then:

- Check **Settings → Privacy & Security** that *"Delete cookies and site data
  when Firefox is closed"* is **off**, and that Firefox is not set to always use
  Private Browsing. Either one throws the session away.
- **Quit Firefox** (⌘Q). This matters: yt-dlp reads `cookies.sqlite` but not its
  `-wal` sidecar, so a login that is still buffered in the WAL is invisible to
  it. Quitting flushes it.

Firefox never has to run again. Log in to YouTube in the same browser too if you
want age-restricted videos to work.

**4. Check the cookies work before involving the bot**

```bash
yt-dlp --cookies-from-browser firefox -F "https://www.instagram.com/reel/SOME_REEL/"
gallery-dl --cookies-from-browser firefox -g "https://www.instagram.com/p/SOME_POST/"
```

A list of formats from the first and a list of image URLs from the second mean
you are done. `could not find firefox cookies database`, or gallery-dl
reporting a redirect to the login page, means step 3 did not stick.

**5. Leave `.env` alone**

Nothing to configure. With `COOKIES_FROM_BROWSER` **unset**, the bot downloads
anonymously and only reaches for browser cookies after a download actually hits
a login or age wall. That is the default and it is the mode you want.

Setting `COOKIES_FROM_BROWSER=firefox` switches to sending your cookies on
*every* request, which ties ordinary public downloads to your account for no
benefit. Only do that if anonymous downloads stop working entirely.

**6. Install the service**

```bash
cargo run -- service install
cargo run -- service status
tail -f tgbot.log
```

**If the Mac runs an outbound firewall (LuLu, Little Snitch)**, it holds each
new program's connections until someone approves them, and the background
service has nobody to click the alert: downloads just time out. Approve these
once, with the rule applying to the whole process (not just one address) and
lasting always:

- `tgbot` itself (send the bot a link after installing),
- yt-dlp,
- the Python that runs gallery-dl (`uv python find 3.13` shows its path), which
  you can trigger with the gallery-dl check from step 4.

An unsigned program can be asked about again after it changes (a rebuild, a
yt-dlp update), so if the bot suddenly times out on everything, look at the
firewall first.

**7. Make it survive reboots**

The bot installs as a **LaunchAgent**, which only starts inside a logged-in user
session. On a headless server, turn on **System Settings → Users & Groups →
Automatic login** for this user, or the bot stays down after a reboot until
someone logs in physically.

Also worth setting, in **System Settings → Energy**: *Prevent automatic
sleeping*, and *Start up automatically after a power failure*.

### When Instagram logs you out

Sessions last months, not forever. When downloads start failing again: open
Firefox, log in, quit Firefox. That is the whole fix — no rebuild, no restart,
the bot picks up the new cookies on its next download.

Use a throwaway Instagram account if you can. Pulling media through a session
automatically is the kind of traffic Meta flags, and a disabled account is
easier to shrug off when it is not your real one.

## Podcast feed

Optional, and off by default. People you list can turn a link into an episode of
their own private podcast: the bot downloads the audio at full quality, tags it,
saves it in that person's folder and adds it to their RSS feed, which any normal
podcast app can follow. Nobody else sees that the feature exists.

### 1. Configure

```
PODCAST_USERS=123456789:/Volumes/LaCie/Podcasts/Kolja,987654321:/Volumes/LaCie/Podcasts/Milica
PODCAST_BASE_URL=https://your-mac.your-tailnet.ts.net
```

- To find a **Telegram user id**, send any message to
  [@userinfobot](https://t.me/userinfobot).
- Folders must be absolute paths without commas. Missing ones are created.
  The folder name becomes the feed title ("Kolja Inbox").
- `PODCAST_PORT` (8787), `PODCAST_RETENTION_DAYS` (0 = keep forever) and
  `PODCAST_TIMEOUT_SECS` (1800) are optional.

If a folder is on an external disk and the bot runs as a background service,
macOS has to allow it access to removable volumes (**System Settings → Privacy &
Security → Files and Folders**, or **Full Disk Access**). Until someone allows it,
podcasts do not work, but the rest of the bot does. Update with
`cargo run -- service update`: a plain `cargo build` is unsigned, and macOS asks
again.

### 2. Make the feed reachable

The feed server only listens on `127.0.0.1`. [Tailscale Funnel](https://tailscale.com/kb/1223/funnel)
puts it on the internet with HTTPS, which podcast apps need because many of them
fetch feeds from their own servers.

1. In the [Tailscale admin console](https://login.tailscale.com/admin), enable
   **MagicDNS** and **HTTPS Certificates** under DNS, and allow Funnel for this
   Mac with the `funnel` node attribute under Access Controls. If Funnel is not
   allowed yet, the command below prints a link that does it for you.
2. On the Mac:

   ```bash
   tailscale funnel --bg 8787
   ```

3. `tailscale funnel status` shows the public address. Put it in
   `PODCAST_BASE_URL` and restart the bot.

Each feed's address contains a random 256-bit secret, and everything else gets
a 404. Anyone who has the address can listen, so do not share it. To replace a
leaked one, delete `.feed-secret` in the folder, restart the bot, and subscribe
again.

### 3. Subscribe

Send the bot `/feed` and add the address it replies with:

- **Overcast**: + → *Add URL*
- **Pocket Casts**: paste the address into the search field in *Discover*
- **Apple Podcasts**: Library → ⋯ → *Follow a Show by URL*

### Using it

For podcast users, in a private chat with the bot:

- A link is replaced by a small message with buttons under it: video, audio or
  podcast. If nobody taps one within 10 seconds, anything up to `LONG_VIDEO_SECS`
  (5 minutes) is sent as a video. For longer ones the buttons stay.
- `/podcast` sends every following link straight to the feed. `/video` and
  `/audio` switch to those modes, and `/start` brings the buttons back.
- The "✅ Додато" message of a finished episode has a 🗑 button that deletes the
  episode, its files and the message: tap it once you have listened to it.
- `/feed` shows the feed address, `/remove` deletes one of the 10 newest episodes.

The bot reacts to the link with 👀 while it works and 👎 if it fails (Telegram
does not let bots react with ⏳ or ❌). When the episode is ready, the link is
deleted and a confirmation takes its place. Several links are handled one after
another. Only links count: a video file sent to the bot is converted as usual,
not added to the feed. In groups the bot behaves for podcast users as it does
for everyone.

All episodes are brought to the same loudness (-16 LUFS, usual for podcasts), and
if some speakers are much quieter than others, that is evened out too. AAC audio
already at that level is kept as it is; everything else is encoded once, at up to
160 kbps.
Files are never shrunk or split. Do not edit `episodes.json`, `feed.xml` or
`.feed-secret` while the bot is running. Deleting episode files yourself, in
Finder or Plex, is fine: the bot drops them from its list and feed within an hour.

After you take someone out of `PODCAST_USERS`, their Telegram menu may still list
the podcast commands, which then do nothing.

### Plex

The folders hold ordinary tagged `.m4a` files with covers and chapters, and only
finished files ever appear in them.

1. Add **each person's folder as its own library** (type *Music*), not the parent
   folder.
2. In the library's advanced settings, turn on *Prefer local metadata*, so Plex
   uses the embedded tags.
3. Under **Settings → Users & Sharing**, choose for each user which libraries
   they can see, so everyone only gets their own.

## Bot usage

- `/start` — start the bot
- `/video` — switch to video mode (default)
- `/audio` — switch to audio mode
- `/video <link>`, `/audio <link>` — fetch that one link that way, without changing the mode. Also works sent as a reply to a message with a link (someone's video in a group, say, to get its sound)
- Send a link — bot downloads and sends back the video or audio
- In a private chat, a message with a link is deleted and a small message with just the link, without the preview, takes its place. Messages with an attachment or several links are kept, and so is everything in groups
- Send a video file — it comes back as a video Telegram plays (see [Converting video files](#converting-video-files-sent-to-the-bot))
- Instagram posts and other photo posts come back as photos (albums for carousels)
- SoundCloud links always come back as audio
- For long videos the bot asks whether to download as audio or continue as video. Each question remembers its own link, and in groups it replies to that link.
- The link can sit anywhere in the message ("look at this https://youtu.be/…"), or behind a text link
- Only links to one video or post count. Profile, channel, playlist, subreddit and board links are ignored (a profile link in a group would otherwise be answered with a whole feed), as are Twitch channel links, which are live streams. A YouTube link copied from a playlist or a Mix (`watch?v=…&list=…`) fetches just that video, and a stream that is live right now gets a message instead of a recording.
- Downloads are capped at `DOWNLOAD_TIMEOUT_SECS` (60s by default) in total, to avoid wasting time on files that exceed Telegram's size limit
- The audio/video buttons expire after 10 minutes and only work for the person who sent the link

In groups, the bot only responds to supported links (and video files Telegram cannot play) and stays silent on errors. Make sure **Group Privacy** is turned off in BotFather (`Bot Settings → Group Privacy → Turn off`).

## Configuration

| Variable | Default | Description |
|---|---|---|
| `TELEGRAM_BOT_TOKEN` | *required* | Bot token from BotFather |
| `YTDLP_BIN` | auto-detected | Path to yt-dlp binary |
| `FFMPEG_BIN` | auto-detected | Path to ffmpeg binary |
| `FFPROBE_BIN` | auto-detected | Path to ffprobe binary |
| `GALLERY_DL_BIN` | auto-detected | Path to gallery-dl binary (photo posts) |
| `DOWNLOAD_TIMEOUT_SECS` | `60` | Max seconds for downloading one link, across all attempts. Downloads exceeding this are cancelled to keep the bot responsive. |
| `ENCODE_TIMEOUT_SECS` | `600` | Max seconds for any single ffmpeg run (convert, shrink, split). |
| `X264_PRESET` | `veryfast` | x264 preset for re-encodes. `veryfast` suits older Intel Macs; `fast` or `medium` give smaller files on faster CPUs. |
| `MAX_CONCURRENT_ENCODES` | `1` | How many ffmpeg jobs may run at once. x264 already uses every core, so raising this rarely helps. |
| `MAX_UPLOAD_MB` | `50` | Largest upload the Bot API accepts. Raise only with a self-hosted Bot API server. |
| `TELEGRAM_API_URL` | *(unset)* | Self-hosted Bot API server URL. Also lifts the 20 MB cap on files sent to the bot for conversion. |
| `*_COOKIES`, `COOKIES_FILE`, `COOKIES_FROM_BROWSER`, `COOKIES_AUTO` | see above | Cookie handling for login-gated posts. |
| `LONG_VIDEO_SECS` | `300` | Videos longer than this (in seconds) trigger an audio/video choice prompt |
| `PODCAST_USERS` | *(unset)* | Podcast users and their folders, `<user id>:<absolute dir>[,…]`. Unset turns the feature off. See [Podcast feed](#podcast-feed). |
| `PODCAST_BASE_URL` | *required with `PODCAST_USERS`* | Public address of the feeds. |
| `PODCAST_PORT` | `8787` | Port of the feed server on `127.0.0.1`. |
| `PODCAST_RETENTION_DAYS` | `0` | Delete episodes older than this many days, checked hourly. `0` keeps them forever. |
| `PODCAST_TIMEOUT_SECS` | `1800` | Max seconds for downloading one episode. |
| `RUST_LOG` | `tgbot=info` | Log filter, e.g. `tgbot=debug`. Replaces the default entirely. |
