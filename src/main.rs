use std::sync::Arc;

use dashmap::DashMap;
use teloxide::dispatching::UpdateHandler;
use teloxide::prelude::*;
use teloxide::utils::command::BotCommands;
use tracing::{error, info, warn};

mod config;
mod download;
mod gallery;
mod handlers;
mod helpers;
mod podcast;
mod service;
mod types;

use config::Config;
use podcast::Podcasts;
use types::{Cmd, PendingDownloads, PodcastCmd, UserModes};

/// Which handler gets which update. The podcast branches come first and only
/// match for podcast users; everyone else falls through to the rest.
pub(crate) fn schema() -> UpdateHandler<teloxide::RequestError> {
    dptree::entry()
        .branch(
            Update::filter_message()
                .branch(
                    dptree::filter(|msg: Message, podcasts: Arc<Podcasts>| {
                        podcast::bot::allowed(&msg, &podcasts)
                    })
                    .filter_command::<PodcastCmd>()
                    .endpoint(podcast::bot::handle_command),
                )
                .branch(
                    dptree::entry()
                        .filter_command::<Cmd>()
                        .endpoint(handlers::handle_command),
                )
                .branch(dptree::entry().endpoint(handlers::handle_message)),
        )
        .branch(
            Update::filter_callback_query()
                .branch(
                    dptree::filter(|q: CallbackQuery, podcasts: Arc<Podcasts>| {
                        podcast::bot::callback_allowed(&q, &podcasts)
                    })
                    .endpoint(podcast::bot::handle_callback),
                )
                .endpoint(handlers::handle_callback),
        )
}

#[tokio::main]
async fn main() {
    // Handle `tgbot service <subcommand>` before starting the bot.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("service") {
        let code = service::run(&args[2..]);
        std::process::exit(if code == std::process::ExitCode::SUCCESS { 0 } else { 1 });
    }

    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("tgbot=info".parse().unwrap()),
        )
        .init();

    let token = std::env::var("TELEGRAM_BOT_TOKEN").expect("TELEGRAM_BOT_TOKEN must be set");

    let config = Arc::new(Config::from_env());
    info!(
        ytdlp = %config.ytdlp_bin.display(),
        ffmpeg = %config.ffmpeg_bin.display(),
        ffprobe = %config.ffprobe_bin.display(),
        gallery_dl = %config.gallery_dl_bin.display(),
        "Resolved tool paths"
    );
    if !config.gallery_dl_bin.is_file() {
        warn!("gallery-dl not found: photo posts will not work (see README, Requirements)");
    }

    let mut bot = Bot::new(&token);
    // A self-hosted Bot API server lifts the upload cap from 50 MB to 2000 MB.
    if let Some(api_url) = &config.telegram_api_url {
        match url::Url::parse(api_url) {
            Ok(u) => {
                info!("Using local Bot API server at {u}");
                bot = bot.set_api_url(u);
            }
            Err(e) => error!("Invalid TELEGRAM_API_URL {api_url}: {e}"),
        }
    }

    if let Err(e) = bot.set_my_commands(Cmd::bot_commands()).await {
        error!("Failed to set bot commands: {e}");
    }

    let podcasts = Arc::new(Podcasts::new(config.podcast.as_ref()));
    if let Some(podcast_config) = &config.podcast {
        podcast::start(&podcasts, podcast_config).await;
        podcast::bot::register_commands(&bot, &podcasts).await;
    }

    let modes: UserModes = Arc::new(DashMap::new());
    let pending: PendingDownloads = Arc::new(DashMap::new());

    Dispatcher::builder(bot, schema())
        .dependencies(dptree::deps![modes, pending, podcasts, config])
        .default_handler(|upd| async move {
            warn!("Unhandled update: {:?}", upd.id);
        })
        .error_handler(LoggingErrorHandler::with_custom_text("Handler error"))
        .build()
        .dispatch()
        .await;
}
