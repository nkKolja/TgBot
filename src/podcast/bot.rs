//! The Telegram side of podcasts. Everything here is reachable only through
//! `allowed` / `callback_allowed`, and only in private chats: in a group, the
//! buttons and the feed URL would be on display for everyone.

use std::sync::Arc;
use std::time::Duration;

use teloxide::prelude::*;
use teloxide::types::{
    BotCommandScope, InlineKeyboardButton, InlineKeyboardMarkup, MessageId,
    ParseMode, ReactionType, Recipient, ReplyParameters,
};
use teloxide::utils::command::BotCommands;
use tracing::{error, info, warn};

use super::feed::hms;
use super::pipeline::{make_episode, Outcome};
use super::store::Folder;
use super::Podcasts;
use crate::config::Config;
use crate::handlers::{
    find_link, is_long, no_preview, post_small_link, process_link, sender_id, LongVideo,
};
use crate::helpers::user_facing_error;
use crate::types::{Cmd, Mode, PendingDownloads, PodcastCmd, UserModes};

const PICK_VIDEO: &str = "pod_video";
const PICK_AUDIO: &str = "pod_audio";
const PICK_PODCAST: &str = "pod_podcast";
/// Followed by the time the episode was added; ids can exceed the 64 bytes
/// Telegram allows here.
const REMOVE: &str = "pod_rm:";
/// The same, from the button under a finished episode's message.
const LISTENED: &str = "pod_done:";

const REMOVE_CHOICES: usize = 10;

/// How long the buttons wait for a tap before a short link is sent as video.
const PICK_AFTER: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(10) };

// Bots may only react with emoji from Telegram's fixed list, which has neither
// ⏳ nor ❌. These are the closest ones on it.
const WORKING: &str = "👀";
const FAILED: &str = "👎";

pub fn allowed(msg: &Message, podcasts: &Podcasts) -> bool {
    msg.chat.is_private() && podcasts.folder(sender_id(msg)).is_some()
}

pub fn callback_allowed(q: &CallbackQuery, podcasts: &Podcasts) -> bool {
    podcasts.folder(q.from.id).is_some()
        && q.data.as_deref().is_some_and(|d| d.starts_with("pod_"))
        && q.message.as_ref().is_some_and(|m| m.chat().is_private())
}

#[derive(Debug, PartialEq)]
pub enum LinkAction {
    /// Ask with buttons.
    Offer,
    Podcast,
    /// Send it to the chat, as the bot does for everyone.
    Send(Mode),
}

/// What to do with a link, given whether podcasts are allowed here and the mode
/// the sender has chosen, if any.
pub fn link_action(allowed: bool, sticky: Option<Mode>) -> LinkAction {
    match (allowed, sticky) {
        (true, None) => LinkAction::Offer,
        (true, Some(Mode::Podcast)) => LinkAction::Podcast,
        // A podcast user in podcast mode, but writing in a group.
        (false, Some(Mode::Podcast)) => LinkAction::Send(Mode::default()),
        (_, sticky) => LinkAction::Send(sticky.unwrap_or_default()),
    }
}

/// Add the podcast commands to the menu, in podcast users' chats only.
pub async fn register_commands(bot: &Bot, podcasts: &Podcasts) {
    for user in podcasts.users() {
        register_commands_for(bot, user.into()).await;
    }
}

async fn register_commands_for(bot: &Bot, chat: ChatId) {
    let mut commands = Cmd::bot_commands();
    commands.extend(PodcastCmd::bot_commands());
    let scope = BotCommandScope::Chat { chat_id: Recipient::Id(chat) };
    if let Err(e) = bot.set_my_commands(commands).scope(scope).await {
        // Fails until the user has opened the chat; /start tries again.
        warn!("Could not set the podcast commands for {chat}: {e}");
    }
}

/// `/start` for podcast users.
pub async fn welcome(bot: &Bot, chat: ChatId) -> ResponseResult<()> {
    register_commands_for(bot, chat).await;
    bot.send_message(
        chat,
        format!(
            "Ђе с' {}. Пошаљи линк па изабери: видео, аудио или подкаст. Ако не изабереш, кратак видео шаљем сам после {} секунди.\n\
             /video - видео мод\n\
             /audio - аудио мод\n\
             /podcast - подкаст мод\n\
             /feed - линк твог фида\n\
             /remove - обриши епизоду\n\
             /start - поново питај за сваки линк",
            crate::helpers::random_greeting(),
            PICK_AFTER.as_secs()
        ),
    )
    .await?;
    Ok(())
}

/// Ask what to do with the link in `msg`: a small message with the link and
/// buttons under it takes its place. The link is in the message itself, which
/// is how the button press finds it again, even after a restart.
pub async fn offer(bot: &Bot, msg: &Message, url: &str) -> ResponseResult<MessageId> {
    let buttons = InlineKeyboardMarkup::new([[
        InlineKeyboardButton::callback("🎬 Видео", PICK_VIDEO),
        InlineKeyboardButton::callback("🎵 Аудио", PICK_AUDIO),
        InlineKeyboardButton::callback("🎙 Подкаст", PICK_PODCAST),
    ]]);
    Ok(post_small_link(bot, msg, url, Some(buttons)).await?.id)
}

/// Send a short link as video when nobody has tapped a button of `question`
/// for a while. For a long one the buttons stay until someone does.
pub fn pick_video_unless_chosen(
    bot: Bot,
    msg: Message,
    url: String,
    question: MessageId,
    pending: PendingDownloads,
    config: Arc<Config>,
) {
    tokio::spawn(async move {
        let ((), long) = tokio::join!(tokio::time::sleep(PICK_AFTER), is_long(&url, &config));
        // Whoever takes the buttons away decides. This fails when a tap already
        // did, or when the message is gone because its episode is finished.
        if long || bot.edit_message_reply_markup(msg.chat.id, question).await.is_err() {
            return;
        }
        let result =
            process_link(&bot, &msg, url, Mode::Video, LongVideo::Download, &pending, &config).await;
        if let Err(e) = result {
            error!("Could not report on a link: {e}");
        }
    });
}

pub async fn handle_command(
    bot: Bot,
    msg: Message,
    cmd: PodcastCmd,
    modes: UserModes,
    podcasts: Arc<Podcasts>,
) -> ResponseResult<()> {
    let uid = sender_id(&msg);
    let Some(folder) = podcasts.folder(uid) else { return Ok(()) };
    match cmd {
        PodcastCmd::Podcast => {
            modes.insert(uid, Mode::Podcast);
            bot.send_message(msg.chat.id, "Мод је подешен на подкаст. Сад само пошаљи линк.")
                .await?;
        }
        PodcastCmd::Feed => match folder.feed_url().await {
            Ok(url) => {
                bot.send_message(
                    msg.chat.id,
                    format!(
                        "<code>{url}</code>\n\n\
                         Overcast и Pocket Casts: „Add URL“. Apple Podcasts: „Follow a Show by URL“. \
                         Линк је само твој, не дели га."
                    ),
                )
                .parse_mode(ParseMode::Html)
                // A preview would send the private address to Telegram's crawler.
                .link_preview_options(no_preview())
                .await?;
            }
            Err(e) => report(&bot, msg.chat.id, &e.to_string()).await?,
        },
        PodcastCmd::Remove => match folder.refresh().await.and_then(|()| folder.episodes()) {
            Ok(episodes) if episodes.is_empty() => {
                bot.send_message(msg.chat.id, "Нема ниједне епизоде.").await?;
            }
            Ok(episodes) => {
                let rows = episodes.iter().take(REMOVE_CHOICES).map(|e| {
                    let mut label: String = e.title.chars().take(60).collect();
                    if label.len() < e.title.len() {
                        label.push('…');
                    }
                    let data = format!("{REMOVE}{}", e.added_at.timestamp_millis());
                    [InlineKeyboardButton::callback(label, data)]
                });
                bot.send_message(msg.chat.id, "Коју епизоду да обришем?")
                    .reply_markup(InlineKeyboardMarkup::new(rows))
                    .await?;
            }
            Err(e) => report(&bot, msg.chat.id, &e.to_string()).await?,
        },
    }
    Ok(())
}

async fn report(bot: &Bot, chat: ChatId, err: &str) -> ResponseResult<()> {
    error!("Podcast command failed: {err}");
    bot.send_message(chat, user_facing_error(err)).await?;
    Ok(())
}

pub async fn handle_callback(
    bot: Bot,
    q: CallbackQuery,
    pending: PendingDownloads,
    podcasts: Arc<Podcasts>,
    config: Arc<Config>,
) -> ResponseResult<()> {
    let uid = q.from.id;
    let Some(folder) = podcasts.folder(uid) else { return Ok(()) };
    let data = q.data.as_deref().unwrap_or("");
    let Some(buttons) = q.message.as_ref().and_then(|m| m.regular_message()) else {
        bot.answer_callback_query(q.id.clone()).text("Линк је истекао, пошаљи поново.").await?;
        return Ok(());
    };

    if let Some(added_ms) = data.strip_prefix(LISTENED) {
        bot.answer_callback_query(q.id.clone()).await?;
        let gone = match folder.remove(added_ms.parse().unwrap_or(-1)).await {
            Ok(Some(e)) => format!("🗑 Обрисано: {}", e.title),
            Ok(None) => "Та епизода је већ обрисана.".to_string(),
            // The button stays, to try again.
            Err(e) => return report(&bot, buttons.chat.id, &e.to_string()).await,
        };
        // Messages older than two days cannot be deleted, only edited.
        if bot.delete_message(buttons.chat.id, buttons.id).await.is_err() {
            bot.edit_message_text(buttons.chat.id, buttons.id, gone).await?;
        }
        return Ok(());
    }

    if let Some(added_ms) = data.strip_prefix(REMOVE) {
        bot.answer_callback_query(q.id.clone()).await?;
        let text = match folder.remove(added_ms.parse().unwrap_or(-1)).await {
            Ok(Some(e)) => format!("🗑 Обрисано: {}", e.title),
            Ok(None) => "Та епизода је већ обрисана.".to_string(),
            Err(e) => {
                error!("Could not remove an episode: {e}");
                user_facing_error(&e.to_string())
            }
        };
        bot.edit_message_text(buttons.chat.id, buttons.id, text).await?;
        return Ok(());
    }

    // Buttons sent by older versions are a reply to the link instead.
    let link = [Some(buttons), buttons.reply_to_message()]
        .into_iter()
        .flatten()
        .find_map(|m| find_link(m).map(|url| (m, url)));
    let Some((link_msg, url)) = link else {
        bot.answer_callback_query(q.id.clone()).text("Линк је истекао, пошаљи поново.").await?;
        return Ok(());
    };
    bot.answer_callback_query(q.id.clone()).await?;
    // Take the buttons away first; the link stays. When they are already gone,
    // this is the second half of a double tap.
    if bot.edit_message_reply_markup(buttons.chat.id, buttons.id).await.is_err() {
        return Ok(());
    }

    let mode = match data {
        PICK_VIDEO => Mode::Video,
        PICK_AUDIO => Mode::Audio,
        PICK_PODCAST => {
            spawn_job(&bot, (link_msg.chat.id, link_msg.id), uid, url, &podcasts, &config);
            return Ok(());
        }
        _ => return Ok(()),
    };
    // The buttons were the question about its length already.
    process_link(&bot, link_msg, url, mode, LongVideo::Download, &pending, &config).await
}

/// Make an episode in the background, so a long download does not hold up the
/// user's other messages. Links sent meanwhile queue up behind it. `link` is
/// the message that stands for the link: it shows the progress.
pub fn spawn_job(
    bot: &Bot,
    (chat, link): (ChatId, MessageId),
    uid: UserId,
    url: String,
    podcasts: &Podcasts,
    config: &Arc<Config>,
) {
    let Some(folder) = podcasts.folder(uid).cloned() else { return };
    let (bot, config) = (bot.clone(), config.clone());
    tokio::spawn(async move {
        if let Err(e) = job(&bot, chat, link, &url, &folder, &config).await {
            error!("Could not report on podcast link {url}: {e}");
        }
    });
}

async fn job(
    bot: &Bot,
    chat: ChatId,
    link: MessageId,
    url: &str,
    folder: &Folder,
    config: &Config,
) -> ResponseResult<()> {
    let Some(podcast) = &config.podcast else { return Ok(()) };
    info!("Podcast link: {url}");
    react(bot, chat, link, Some(WORKING)).await;
    let result = match folder.jobs.acquire().await {
        Ok(_slot) => make_episode(url, folder, podcast, config).await,
        Err(e) => Err(e.into()),
    };
    match result {
        Ok(Outcome::Added(e)) => {
            if let Err(e) = bot.delete_message(chat, link).await {
                warn!("Could not delete the link message: {e}");
            }
            let listened = format!("{LISTENED}{}", e.added_at.timestamp_millis());
            bot.send_message(chat, format!("✅ Додато: {} ({})", e.title, hms(e.duration_secs)))
                .reply_markup(InlineKeyboardMarkup::new([[
                    InlineKeyboardButton::callback("🗑 Обриши", listened),
                ]]))
                .await?;
        }
        Ok(Outcome::Exists(e)) => {
            react(bot, chat, link, None).await;
            reply(bot, chat, link, format!("Већ постоји: {}", e.title)).await?;
        }
        Err(e) => {
            error!("Podcast episode failed for {url}: {e}");
            react(bot, chat, link, Some(FAILED)).await;
            reply(bot, chat, link, user_facing_error(&e.to_string())).await?;
        }
    }
    Ok(())
}

async fn reply(bot: &Bot, chat: ChatId, to: MessageId, text: String) -> ResponseResult<()> {
    bot.send_message(chat, text)
        // The link may have been deleted in the meantime.
        .reply_parameters(ReplyParameters::new(to).allow_sending_without_reply())
        .await?;
    Ok(())
}

/// Set the bot's reaction on a message, or clear it.
async fn react(bot: &Bot, chat: ChatId, msg: MessageId, emoji: Option<&str>) {
    let reaction = emoji.map(|e| ReactionType::Emoji { emoji: e.to_string() });
    if let Err(e) = bot.set_message_reaction(chat, msg).reaction(reaction).await {
        warn!("Could not set a reaction: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::podcast::store::tests::{add, episode};
    use crate::podcast::tests::podcasts;
    use axum::extract::{Path, State};
    use dashmap::DashMap;
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::sync::Mutex;
    use tempfile::TempDir;

    const MEMBER: u64 = 1;
    const STRANGER: u64 = 2;

    #[test]
    fn links_are_routed_by_access_and_mode() {
        use LinkAction::*;
        assert_eq!(link_action(true, None), Offer);
        assert_eq!(link_action(true, Some(Mode::Podcast)), Podcast);
        assert_eq!(link_action(true, Some(Mode::Video)), Send(Mode::Video));
        assert_eq!(link_action(true, Some(Mode::Audio)), Send(Mode::Audio));
        assert_eq!(link_action(false, None), Send(Mode::Video));
        assert_eq!(link_action(false, Some(Mode::Audio)), Send(Mode::Audio));
        assert_eq!(link_action(false, Some(Mode::Podcast)), Send(Mode::Video));
    }

    type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    /// The real dispatch tree, talking to a stand-in for the Bot API that
    /// records every call.
    struct Chat {
        bot: Bot,
        calls: Calls,
        modes: UserModes,
        podcasts: Arc<Podcasts>,
        config: Arc<Config>,
        _tools: TempDir,
    }

    impl Chat {
        /// Every link is to a video of `secs`.
        async fn with_videos_of(secs: u32, podcasts: Arc<Podcasts>) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let mut chat = Self::new(podcasts).await;
            let fake = chat._tools.path().join("yt-dlp");
            {
                let _exec = crate::exec_lock();
                let script = format!("#!/bin/sh\ncase \"$*\" in *'--print duration'*) echo {secs};; *) exit 1;; esac\n");
                std::fs::write(&fake, script).unwrap();
                std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            Arc::get_mut(&mut chat.config).unwrap().ytdlp_bin = fake;
            chat
        }

        async fn new(podcasts: Arc<Podcasts>) -> Self {
            let calls = Calls::default();
            let app = axum::Router::new()
                .route(
                    "/{token}/{method}",
                    axum::routing::post(
                        |State(calls): State<Calls>, Path((_, method)): Path<(String, String)>, body: String| async move {
                            let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                            // As on Telegram, buttons can be taken away only once.
                            if method == "EditMessageReplyMarkup" {
                                let gone = |(m, b): &(String, Value)| *m == method && b["message_id"] == body["message_id"];
                                if calls.lock().unwrap().iter().any(gone) {
                                    return axum::Json(json!({"ok": false, "error_code": 400,
                                        "description": "Bad Request: message is not modified"}));
                                }
                            }
                            let result = if method.starts_with("Send") || method.starts_with("EditMessage") {
                                let mut sent = message(MEMBER, "private", "");
                                sent["message_id"] = json!(8);
                                sent
                            } else {
                                json!(true)
                            };
                            // "Sending video…" comes from a side task, so whether it
                            // gets out before a download fails is down to timing.
                            if method != "SendChatAction" {
                                calls.lock().unwrap().push((method, body));
                            }
                            axum::Json(json!({"ok": true, "result": result}))
                        },
                    ),
                )
                .with_state(calls.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });

            let mut config = Config::from_env();
            // Every download fails at once instead of going to the network.
            config.ytdlp_bin = PathBuf::from("/usr/bin/false");
            config.cookies_auto = false;
            Self {
                bot: Bot::new("1:x").set_api_url(api.parse().unwrap()),
                calls,
                modes: Arc::new(DashMap::new()),
                podcasts,
                config: Arc::new(config),
                _tools: TempDir::new().unwrap(),
            }
        }

        /// Feed one update through the bot and return the API calls it made.
        async fn update(&self, update: Value) -> Vec<(String, Value)> {
            let update: Update = serde_json::from_str(&update.to_string()).unwrap();
            let shown = format!("{update:?}");
            let me: teloxide::types::Me = serde_json::from_value(json!({
                "id": 1, "is_bot": true, "first_name": "b", "username": "test_bot",
                "can_join_groups": true, "can_read_all_group_messages": true,
                "supports_inline_queries": false, "can_connect_to_business": false,
                "has_main_web_app": false,
            }))
            .unwrap();
            let pending: PendingDownloads = Arc::new(DashMap::new());
            let deps = dptree::deps![
                update, me, self.bot.clone(), self.modes.clone(), pending,
                self.podcasts.clone(), self.config.clone()
            ];
            match crate::schema().dispatch(deps).await {
                std::ops::ControlFlow::Break(result) => result.unwrap(),
                std::ops::ControlFlow::Continue(_) => panic!("not handled: {shown}"),
            }
            std::mem::take(&mut self.calls.lock().unwrap())
        }

        async fn text(&self, from: u64, text: &str) -> Vec<(String, Value)> {
            self.update(json!({"update_id": 1, "message": message(from, "private", text)})).await
        }

        async fn tap(&self, from: u64, data: &str) -> Vec<(String, Value)> {
            let mut buttons = message(from, "private", "?");
            buttons["reply_to_message"] = message(from, "private", LINK);
            self.update(json!({"update_id": 1, "callback_query": {
                "id": "1", "chat_instance": "1", "data": data, "message": buttons,
                "from": {"id": from, "is_bot": false, "first_name": "u"},
            }}))
            .await
        }
    }

    const LINK: &str = "https://youtu.be/dQw4w9WgXcQ";

    fn message(from: u64, chat: &str, text: &str) -> Value {
        let mut msg = json!({
            "message_id": 7, "date": 1700000000, "text": text,
            "from": {"id": from, "is_bot": false, "first_name": "u"},
            "chat": {"id": from, "type": chat, "first_name": "u"},
        });
        if chat != "private" {
            msg["chat"] = json!({"id": -100, "type": chat, "title": "g"});
        }
        if text.starts_with('/') {
            msg["entities"] = json!([{"type": "bot_command", "offset": 0, "length": text.split(' ').next().unwrap().len()}]);
        }
        msg
    }

    fn mentions_podcasts(calls: &[(String, Value)]) -> bool {
        let all = format!("{calls:?}").to_lowercase();
        ["подкаст", "podcast", "pod_", "/feed", "feed.xml", "епизод"].iter().any(|s| all.contains(s))
    }

    #[tokio::test]
    async fn strangers_get_exactly_the_old_behaviour() {
        let dir = TempDir::new().unwrap();
        let with = Chat::new(podcasts(dir.path(), &[(MEMBER, "Kolja")])).await;
        let without = Chat::new(Arc::new(Podcasts::default())).await;
        // Greetings are random, so compare which calls are made, not their text.
        let shape = |calls: &[(String, Value)]| -> Vec<(String, bool)> {
            calls.iter().map(|(m, b)| (m.clone(), b.get("reply_markup").is_some())).collect()
        };
        let audio_link = format!("/audio {LINK}");
        let podcast_link = format!("/podcast {LINK}");
        for text in [
            "/start", "/podcast", "/feed", "/remove", "/nonsense", "hello", LINK, "/video", LINK,
            "/audio", LINK, &audio_link, &podcast_link, "https://example.com/x",
        ] {
            let calls = with.text(STRANGER, text).await;
            assert!(!mentions_podcasts(&calls), "{text}: {calls:?}");
            assert!(!format!("{calls:?}").contains("inline_keyboard"), "{text}: {calls:?}");
            assert_eq!(shape(&calls), shape(&without.text(STRANGER, text).await), "{text}");
        }
        // /podcast must not have changed the mode either.
        with.modes.clear();
        with.text(STRANGER, "/podcast").await;
        assert!(with.modes.is_empty());
    }

    #[tokio::test]
    async fn forged_callbacks_do_nothing() {
        let dir = TempDir::new().unwrap();
        let podcasts = podcasts(dir.path(), &[(MEMBER, "Kolja")]);
        let folder = podcasts.folder(UserId(MEMBER)).unwrap().clone();
        folder.refresh().await.unwrap();
        add(&folder, episode("a", 0)).await;
        let remove = format!("{REMOVE}{}", episode("a", 0).added_at.timestamp_millis());

        let chat = Chat::new(podcasts).await;
        // Answered like any button the bot does not know: without a word.
        let unknown = chat.tap(STRANGER, "nonsense").await;
        assert_eq!(unknown, vec![("AnswerCallbackQuery".to_string(), json!({"callback_query_id": "1"}))]);
        let listened = remove.replace(REMOVE, LISTENED);
        for data in [PICK_PODCAST, PICK_VIDEO, PICK_AUDIO, &remove, &listened] {
            assert_eq!(chat.tap(STRANGER, data).await, unknown, "{data}");
        }
        assert_eq!(folder.episodes().unwrap().len(), 1);

        let calls = chat.tap(MEMBER, &remove).await;
        assert_eq!(calls.last().unwrap().1["text"], "🗑 Обрисано: Епизода a");
        assert!(folder.episodes().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_listened_episode_goes_with_its_message() {
        let dir = TempDir::new().unwrap();
        let podcasts = podcasts(dir.path(), &[(MEMBER, "Kolja")]);
        let folder = podcasts.folder(UserId(MEMBER)).unwrap().clone();
        folder.refresh().await.unwrap();
        add(&folder, episode("a", 0)).await;
        add(&folder, episode("b", 1)).await;
        let chat = Chat::new(podcasts).await;

        let button = format!("{LISTENED}{}", episode("a", 0).added_at.timestamp_millis());
        // Twice: a second tap finds nothing left and does no harm.
        for _ in 0..2 {
            let calls = chat.tap(MEMBER, &button).await;
            assert_eq!(steps(&calls), ["AnswerCallbackQuery", "DeleteMessage"]);
            let left: Vec<String> = folder.episodes().unwrap().into_iter().map(|e| e.id).collect();
            assert_eq!(left, ["b"]);
        }
    }

    #[tokio::test]
    async fn members_get_buttons_commands_and_their_feed() {
        let dir = TempDir::new().unwrap();
        let chat = Chat::with_videos_of(301, podcasts(dir.path(), &[(MEMBER, "Kolja")])).await;

        let calls = chat.text(MEMBER, LINK).await;
        assert_eq!(calls[0].1["reply_markup"]["inline_keyboard"][0][2]["callback_data"], PICK_PODCAST);

        let calls = chat.text(MEMBER, "/feed").await;
        let folder = chat.podcasts.folder(UserId(MEMBER)).unwrap();
        assert!(calls[0].1["text"].as_str().unwrap().contains(&folder.feed_url().await.unwrap()));

        // A chosen mode silences the buttons; /start brings them back.
        chat.text(MEMBER, "/video").await;
        assert!(!format!("{:?}", chat.text(MEMBER, LINK).await).contains(PICK_PODCAST));
        chat.text(MEMBER, "/podcast").await;
        assert!(!format!("{:?}", chat.text(MEMBER, LINK).await).contains("inline_keyboard"));
        chat.text(MEMBER, "/start").await;
        assert!(format!("{:?}", chat.text(MEMBER, LINK).await).contains("inline_keyboard"));
    }

    #[tokio::test]
    async fn members_can_still_ask_for_one_link_or_send_a_file() {
        let dir = TempDir::new().unwrap();
        let chat = Chat::new(podcasts(dir.path(), &[(MEMBER, "Kolja")])).await;
        chat.text(MEMBER, "/podcast").await;

        // "/audio <link>" fetches that link and leaves the mode alone.
        let calls = chat.text(MEMBER, &format!("/audio {LINK}")).await;
        assert!(calls.iter().any(|(m, _)| m == "SendMessage"), "{calls:?}");
        assert!(!format!("{calls:?}").contains("inline_keyboard"), "{calls:?}");
        assert_eq!(*chat.modes.get(&UserId(MEMBER)).unwrap(), Mode::Podcast);

        // A video file goes to the converter, not to the feed.
        let mut file = message(MEMBER, "private", "");
        file.as_object_mut().unwrap().remove("text");
        file["document"] = json!({
            "file_id": "f", "file_unique_id": "u", "file_size": 1000,
            "file_name": "clip.webm", "mime_type": "video/webm",
        });
        let calls = chat.update(json!({"update_id": 1, "message": file})).await;
        assert!(calls.iter().any(|(m, _)| m == "GetFile"), "{calls:?}");
        assert!(!mentions_podcasts(&calls), "{calls:?}");
    }

    /// The calls that post, change or delete messages, in order.
    fn steps(calls: &[(String, Value)]) -> Vec<&str> {
        calls.iter().map(|(m, _)| m.as_str()).collect()
    }

    #[tokio::test]
    async fn a_link_message_makes_way_for_a_small_one() {
        let dir = TempDir::new().unwrap();
        let chat = Chat::with_videos_of(301, podcasts(dir.path(), &[(MEMBER, "Kolja")])).await;

        // With buttons for a podcast user, without for anyone else; the last
        // message is the failure report, since downloads fail here.
        let offer = chat.text(MEMBER, LINK).await;
        assert_eq!(steps(&offer), ["SendMessage", "DeleteMessage"]);
        let plain = chat.text(STRANGER, LINK).await;
        assert_eq!(steps(&plain), ["SendMessage", "DeleteMessage", "SendMessage"]);
        let command = chat.text(STRANGER, &format!("/audio {LINK}")).await;
        assert_eq!(steps(&command), ["SendMessage", "DeleteMessage", "SendMessage"]);
        for calls in [&offer, &plain, &command] {
            assert_eq!(calls[0].1["text"], LINK);
            assert_eq!(calls[0].1["link_preview_options"]["is_disabled"], true);
            assert_eq!(calls[1].1["message_id"], 7);
        }

        // Tapping a button takes the buttons away and keeps the link.
        let calls = chat
            .update(json!({"update_id": 1, "callback_query": {
                "id": "1", "chat_instance": "1", "data": PICK_AUDIO,
                "message": message(MEMBER, "private", LINK),
                "from": {"id": MEMBER, "is_bot": false, "first_name": "u"},
            }}))
            .await;
        assert_eq!(steps(&calls), ["AnswerCallbackQuery", "EditMessageReplyMarkup", "SendMessage"]);
    }

    /// Everything that happens from sending `LINK` until well after PICK_AFTER,
    /// with `tap` pressed meanwhile.
    async fn wait_for_pick(chat: &Chat, tap: Option<&str>) -> Vec<(String, Value)> {
        let mut calls = chat.text(MEMBER, LINK).await;
        assert_eq!(steps(&calls), ["SendMessage", "DeleteMessage"]);
        assert_eq!(calls[0].1["reply_markup"]["inline_keyboard"][0][2]["callback_data"], PICK_PODCAST);
        chat.calls.lock().unwrap().clear();
        if let Some(data) = tap {
            let mut question = message(MEMBER, "private", LINK);
            question["message_id"] = json!(8);
            let update: Update = serde_json::from_str(
                &json!({"update_id": 1, "callback_query": {
                    "id": "1", "chat_instance": "1", "data": data, "message": question,
                    "from": {"id": MEMBER, "is_bot": false, "first_name": "u"},
                }})
                .to_string(),
            )
            .unwrap();
            let teloxide::types::UpdateKind::CallbackQuery(q) = update.kind else { panic!() };
            handle_callback(chat.bot.clone(), q, Arc::default(), chat.podcasts.clone(), chat.config.clone())
                .await
                .unwrap();
        }
        tokio::time::sleep(PICK_AFTER * 4).await;
        calls = std::mem::take(&mut chat.calls.lock().unwrap());
        calls
    }

    #[tokio::test]
    async fn a_short_video_is_picked_when_nobody_taps() {
        let dir = TempDir::new().unwrap();
        let podcasts = podcasts(dir.path(), &[(MEMBER, "Kolja")]);
        // Up to LONG_VIDEO_SECS, or of unknown length. The last message is the
        // failure report, since downloads fail here.
        for chat in [Chat::with_videos_of(300, podcasts.clone()).await, Chat::new(podcasts.clone()).await] {
            let calls = wait_for_pick(&chat, None).await;
            assert_eq!(steps(&calls), ["EditMessageReplyMarkup", "SendMessage"]);
            // It is no mode: the next link gets the buttons again.
            assert!(chat.modes.is_empty());
        }
        // A long one keeps its buttons.
        let chat = Chat::with_videos_of(301, podcasts).await;
        assert_eq!(wait_for_pick(&chat, None).await, vec![]);
    }

    #[tokio::test]
    async fn a_tap_beats_the_automatic_pick() {
        let dir = TempDir::new().unwrap();
        let chat = Chat::with_videos_of(20, podcasts(dir.path(), &[(MEMBER, "Kolja")])).await;
        let calls = wait_for_pick(&chat, Some(PICK_AUDIO)).await;
        // One failure report, so one download.
        assert_eq!(steps(&calls), ["AnswerCallbackQuery", "EditMessageReplyMarkup", "SendMessage"]);

        // Tapping "video" for a long one is the answer, not a new question.
        let chat = Chat::with_videos_of(3000, podcasts(dir.path(), &[(MEMBER, "Kolja")])).await;
        let calls = wait_for_pick(&chat, Some(PICK_VIDEO)).await;
        assert!(!format!("{calls:?}").contains("long_continue"), "{calls:?}");
    }

    #[tokio::test]
    async fn messages_with_more_than_one_link_are_kept() {
        let dir = TempDir::new().unwrap();
        let chat = Chat::new(podcasts(dir.path(), &[(MEMBER, "Kolja")])).await;

        let mut two_links = message(STRANGER, "private", &format!("{LINK} {LINK}"));
        two_links["entities"] = json!([
            {"type": "url", "offset": 0, "length": LINK.len()},
            {"type": "url", "offset": LINK.len() + 1, "length": LINK.len()},
        ]);
        let calls = chat.update(json!({"update_id": 1, "message": two_links})).await;
        assert_eq!(steps(&calls), ["SendMessage"], "only the failure report");

        let mut photo = message(STRANGER, "private", "");
        photo.as_object_mut().unwrap().remove("text");
        photo["photo"] = json!([{"file_id": "f", "file_unique_id": "u", "file_size": 1, "width": 1, "height": 1}]);
        photo["caption"] = json!(LINK);
        let calls = chat.update(json!({"update_id": 1, "message": photo})).await;
        assert_eq!(steps(&calls), ["SendMessage"], "only the failure report");
    }

    #[tokio::test]
    async fn nothing_shows_in_groups() {
        let dir = TempDir::new().unwrap();
        let chat = Chat::new(podcasts(dir.path(), &[(MEMBER, "Kolja")])).await;
        for text in ["/feed", "/podcast", "/remove", LINK] {
            let calls = chat.update(json!({"update_id": 1, "message": message(MEMBER, "supergroup", text)})).await;
            assert_eq!(calls, vec![], "{text}");
        }
    }
}
