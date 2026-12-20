pub mod callbacks;
pub mod commands;
pub mod components;
pub mod error;

use poise::serenity_prelude as serenity;
use reqwest::Client as HttpClient;
use serenity::{
    client::Client,
    prelude::{GatewayIntents, TypeMapKey},
};
use songbird::{SerenityInit, Songbird};
use std::{env, process::ExitCode, time::Duration};
use tokio::signal::unix::{SignalKind, signal};
use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;

use error::BotError;

pub struct Data {
    pub players: components::player::Players,
}
pub type Context<'a> = poise::Context<'a, Data, BotError>;
pub type Result<T> = std::result::Result<T, BotError>;
pub type CommandResult = Result<()>;

struct HttpKey;

impl TypeMapKey for HttpKey {
    type Value = HttpClient;
}

/// Docker kills the container 10s after asking it to stop
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(8);

pub async fn http_client(ctx: Context<'_>) -> HttpClient {
    let data = ctx.serenity_context().data.read().await;
    data.get::<HttpKey>()
        .cloned()
        .expect("Guaranteed to exist in the typemap.")
}

/// Applies a bare level in `RUST_LOG` to this bot and songbird's queue too (default: info)
fn log_directives(pkg_name: &str, rust_log: &str) -> String {
    let level = rust_log
        .split(',')
        .rev()
        .map(str::trim)
        // An empty string would parse as "error"
        .filter(|part| !part.is_empty())
        .find_map(|part| part.parse::<LevelFilter>().ok())
        .unwrap_or(LevelFilter::INFO);
    format!("warn,{pkg_name}={level},songbird::tracks::queue={level},{rust_log}")
}

async fn stop_signal() -> &'static str {
    let mut terminate = signal(SignalKind::terminate()).expect("Failed to handle SIGTERM");
    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            result.expect("Failed to handle SIGINT");
            "SIGINT"
        }
        _ = terminate.recv() => "SIGTERM",
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    dotenv::dotenv().ok();

    let token = env::var("DISCORD_TOKEN").expect("Expected a token in the environment");
    let intents = GatewayIntents::non_privileged()
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::GUILD_VOICE_STATES
        | GatewayIntents::MESSAGE_CONTENT;

    let pkg_name = env!("CARGO_PKG_NAME").replace('-', "_");
    let rust_log = env::var(EnvFilter::DEFAULT_ENV).unwrap_or_default();
    let filter = EnvFilter::builder().parse_lossy(log_directives(&pkg_name, &rust_log));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .compact()
        .init();

    tracing::info!("{} is starting", pkg_name);
    let manager = Songbird::serenity();
    let players = components::player::Players::default();
    let setup_players = players.clone();
    let framework = poise::Framework::builder()
        .options(poise::FrameworkOptions {
            commands: vec![
                commands::utils::age::age(),
                commands::utils::ping::ping(),
                commands::utils::updateplayer::updateplayer(),
                commands::music::join::join(),
                commands::music::leave::leave(),
                commands::music::play::play(),
                commands::music::skip::skip(),
                commands::music::pause::pause(),
                commands::music::resume::resume(),
                commands::music::clear::clear(),
                commands::music::queue::queue(),
                commands::games::chess::play_chess(),
            ],
            event_handler: |ctx, event, _framework, data| {
                Box::pin(async move {
                    match event {
                        serenity::FullEvent::InteractionCreate { interaction } => {
                            if let Some(component) = interaction.as_message_component()
                                && component.data.custom_id.starts_with("player:")
                            {
                                components::player::handle_component(ctx, component, &data.players)
                                    .await?;
                            }
                        }
                        serenity::FullEvent::VoiceStateUpdate { new, .. } => {
                            if new.channel_id.is_none()
                                && new.user_id == ctx.cache.current_user().id
                                && let Some(guild_id) = new.guild_id
                            {
                                data.players.handle_disconnected(guild_id).await;
                            }
                        }
                        _ => {}
                    }
                    Ok(())
                })
            },
            prefix_options: poise::PrefixFrameworkOptions {
                prefix: Some("!".into()),
                case_insensitive_commands: true,
                ..Default::default()
            },
            ..Default::default()
        })
        .setup(|ctx, ready, framework| {
            Box::pin(callbacks::on_ready(ctx, ready, framework, setup_players))
        })
        .build();

    // No total timeout, as songs are streamed for as long as they play
    let http_client = HttpClient::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()
        .expect("Error creating HTTP client");

    let mut client = Client::builder(&token, intents)
        .framework(framework)
        .register_songbird_with(manager.clone())
        .type_map_insert::<HttpKey>(http_client)
        .await
        .expect("Error creating serenity client");

    let shard_manager = client.shard_manager.clone();
    let mut running = tokio::spawn(async move { client.start().await });

    let reason = tokio::select! {
        result = &mut running => {
            tracing::error!("client terminated: {:?}", result);
            return ExitCode::FAILURE;
        }
        reason = stop_signal() => reason,
    };
    tracing::info!("received {}, {} is shutting down", reason, pkg_name);

    let cleanup = async {
        players.shutdown(&manager).await;
        shard_manager.shutdown_all().await;
    };
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, cleanup)
        .await
        .is_err()
    {
        tracing::warn!("shutdown did not finish in time");
    }
    ExitCode::SUCCESS
}
