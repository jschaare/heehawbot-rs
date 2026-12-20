use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as SyncMutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use poise::serenity_prelude as serenity;
use reqwest::Client as HttpClient;
use serenity::all::{
    Cache, ChannelId, ChannelType, ComponentInteraction, CreateEmbed, CreateInteractionResponse,
    CreateInteractionResponseFollowup, CreateMessage, EditMessage, GuildId, Http, HttpError,
    MessageFlags, MessageId, User, UserId,
};
use serenity::async_trait;
use songbird::error::{JoinError as VoiceError, PlayError};
use songbird::events::context_data::DisconnectReason;
use songbird::events::{
    CoreEvent, Event, EventContext, EventHandler as VoiceEventHandler, TrackEvent,
};
use songbird::input::AudioStreamError;
use songbird::tracks::{ControlError, PlayMode, Track, TrackHandle, TrackQueue};
use songbird::{Call, Driver, Songbird};
use tokio::sync::{Mutex, mpsc};
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::embed::{failed_embed, player_message};
use super::source::{self, REFRESH_LEAD, SharedLookup, SongSource, SourceError};
use crate::{Context, Result};

const DISCORD_TIMEOUT: Duration = Duration::from_secs(10);
/// songbird waits 10s for the gateway, then retries the voice server a few times
const JOIN_TIMEOUT: Duration = Duration::from_secs(30);
const LEAVE_TIMEOUT: Duration = Duration::from_secs(5);
/// `get_info()` never returns if the track dies at the wrong moment
const INFO_TIMEOUT: Duration = Duration::from_secs(1);
const SKIP_TIMEOUT: Duration = Duration::from_secs(1);
/// Discord confirms a disconnect with an event that would also cancel a newer connection
const LEFT_TIMEOUT: Duration = Duration::from_secs(2);
/// Lets a moved or dropped connection settle first
const RECONNECT_DELAY: Duration = Duration::from_secs(5);

const WATCHDOG_INTERVAL: Duration = Duration::from_secs(2);
const AUTO_LEAVE_INTERVAL: Duration = Duration::from_secs(60);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(30);
/// This many repairs within the window trigger a rebuild
const REPAIR_LIMIT: usize = 2;
const REPAIR_WINDOW: Duration = Duration::from_secs(30 * 60);
/// Unanswered watchdog checks before reconnecting
const SILENT_CHECKS: u32 = 15;

/// Metadata used to update the player message
#[derive(Debug)]
pub struct QueuedTrack {
    pub title: String,
    pub url: String,
    pub thumbnail: String,
    pub requester_name: String,
    pub requester_icon: String,
    duration: Option<Duration>,
    lookup: Arc<SharedLookup>,
    started: AtomicBool,
}

#[derive(Debug)]
pub enum JoinError {
    NotInVoice,
    StageChannel,
    /// Someone is listening in another channel
    Busy(ChannelId),
    TimedOut,
    Failed,
}

impl std::fmt::Display for JoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JoinError::NotInVoice => {
                write!(f, "You are not in a voice channel, please join one.")
            }
            JoinError::StageChannel => write!(f, "Stage channels are not supported."),
            JoinError::Busy(channel) => {
                write!(f, "Someone is already listening in <#{channel}>.")
            }
            JoinError::TimedOut => write!(
                f,
                "Discord did not let me join in time. Check that I can connect to your channel."
            ),
            JoinError::Failed => write!(f, "I could not connect to your voice channel."),
        }
    }
}

#[derive(Debug)]
pub enum EnqueueError {
    Lookup(SourceError),
    /// The bot left while the song was looked up
    PlayerClosed,
}

impl EnqueueError {
    pub fn user_message(&self) -> &'static str {
        match self {
            EnqueueError::Lookup(err) => err.user_message(),
            EnqueueError::PlayerClosed => "I left the voice channel before it was ready.",
        }
    }
}

pub enum Outcome {
    Done(String),
    NothingPlaying,
    /// The song was over but still queued; the next one was started
    AlreadyEnded,
}

/// Registry of live players, one per guild
#[derive(Default)]
pub struct Registry {
    players: SyncMutex<HashMap<GuildId, Arc<Player>>>,
    /// Held while joining, leaving or rebuilding
    guild_locks: SyncMutex<HashMap<GuildId, Arc<Mutex<()>>>>,
}

pub type Players = Arc<Registry>;

impl Registry {
    pub fn get(&self, guild_id: GuildId) -> Option<Arc<Player>> {
        lock(&self.players).get(&guild_id).cloned()
    }

    fn guild_lock(&self, guild_id: GuildId) -> Arc<Mutex<()>> {
        lock(&self.guild_locks).entry(guild_id).or_default().clone()
    }

    pub async fn handle_disconnected(&self, guild_id: GuildId) {
        let guild_lock = self.guild_lock(guild_id);
        let _guard = guild_lock.lock().await;
        let Some(player) = self.get(guild_id) else {
            return;
        };
        // Our own reconnects finish under the lock, so this is not a kick
        if player.call.lock().await.current_channel().is_some() {
            return;
        }
        info!("guild={guild_id} bot was disconnected from voice, cleaning up");
        player.close().await.ok();
    }

    pub async fn shutdown(&self, manager: &Songbird) {
        let players: Vec<_> = lock(&self.players).values().cloned().collect();
        let mut closing = tokio::task::JoinSet::new();
        for player in players {
            closing.spawn(async move { player.leave().await });
        }
        closing.join_all().await;

        let orphans: Vec<_> = manager.iter().map(|(guild_id, _)| guild_id).collect();
        for guild_id in orphans {
            manager.remove(guild_id).await.ok();
        }
    }
}

fn lock<T>(mutex: &SyncMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

enum PlayerEvent {
    Post(ChannelId),
    Started,
    Refresh,
    Failed(Arc<QueuedTrack>, &'static str),
    CheckListeners,
    ConnectionLost,
}

pub struct Player {
    guild_id: GuildId,
    call: Arc<Mutex<Call>>,
    message: Mutex<Option<(ChannelId, MessageId)>>,
    manager: Arc<Songbird>,
    registry: Players,
    http: Arc<Http>,
    cache: Arc<Cache>,
    http_client: HttpClient,
    events: mpsc::UnboundedSender<PlayerEvent>,
    /// Keeps songs in the order they were requested
    enqueue_lock: Mutex<()>,
    /// Makes rapid skips each skip a different song
    skip_lock: Mutex<()>,
    heartbeat: Arc<SyncMutex<Instant>>,
    closed: AtomicBool,
}

fn voice_channel_of(cache: &Cache, guild_id: GuildId, user_id: UserId) -> Option<ChannelId> {
    cache
        .guild(guild_id)?
        .voice_states
        .get(&user_id)?
        .channel_id
}

/// Excludes bots. `None` if the guild is not cached.
fn listeners(cache: &Cache, guild_id: GuildId, channel_id: ChannelId) -> Option<usize> {
    let guild = cache.guild(guild_id)?;
    let count = guild
        .voice_states
        .values()
        .filter(|state| state.channel_id == Some(channel_id))
        .filter(|state| {
            let member = state
                .member
                .as_ref()
                .or_else(|| guild.members.get(&state.user_id));
            !member.is_some_and(|member| member.user.bot)
        })
        .count();
    Some(count)
}

async fn songbird_manager(ctx: &serenity::Context) -> Arc<Songbird> {
    songbird::get(ctx)
        .await
        .expect("Songbird Voice client placed in at initialisation.")
}

async fn bot_channel(manager: &Songbird, guild_id: GuildId) -> Option<ChannelId> {
    let call = manager.get(guild_id)?;
    let channel = call.lock().await.current_channel()?;
    Some(ChannelId::new(channel.0.get()))
}

/// True if the bot is not in voice at all
async fn shares_channel(
    manager: &Songbird,
    cache: &Cache,
    guild_id: GuildId,
    user_id: UserId,
) -> bool {
    match bot_channel(manager, guild_id).await {
        Some(channel) => voice_channel_of(cache, guild_id, user_id) == Some(channel),
        None => true,
    }
}

const WRONG_CHANNEL: &str = "You need to be in my voice channel to do that.";

/// Returns the author's channel unless people are listening to the bot in another one.
pub async fn check_join(ctx: Context<'_>) -> std::result::Result<ChannelId, JoinError> {
    let guild_id = ctx.guild_id().ok_or(JoinError::NotInVoice)?;
    let cache = &ctx.serenity_context().cache;
    let target = voice_channel_of(cache, guild_id, ctx.author().id).ok_or(JoinError::NotInVoice)?;

    let is_stage = cache.guild(guild_id).is_some_and(|guild| {
        guild
            .channels
            .get(&target)
            .is_some_and(|channel| channel.kind == ChannelType::Stage)
    });
    if is_stage {
        return Err(JoinError::StageChannel);
    }

    let manager = songbird_manager(ctx.serenity_context()).await;
    match bot_channel(&manager, guild_id).await {
        Some(current)
            if current != target
                && listeners(cache, guild_id, current).is_some_and(|count| count > 0) =>
        {
            Err(JoinError::Busy(current))
        }
        _ => Ok(target),
    }
}

/// Leaves a call that has no player, returning whether there was one
pub async fn leave_orphaned_call(ctx: Context<'_>) -> std::result::Result<bool, VoiceError> {
    let Some(guild_id) = ctx.guild_id() else {
        return Ok(false);
    };
    let guild_lock = ctx.data().players.guild_lock(guild_id);
    let _guard = guild_lock.lock().await;

    let manager = songbird_manager(ctx.serenity_context()).await;
    if manager.get(guild_id).is_none() {
        return Ok(false);
    }
    remove_call(&manager, guild_id).await?;
    info!("guild={guild_id} left voice channel without a player");
    Ok(true)
}

async fn remove_call(manager: &Songbird, guild_id: GuildId) -> std::result::Result<(), VoiceError> {
    match timeout(LEAVE_TIMEOUT, manager.remove(guild_id)).await {
        Ok(Ok(()) | Err(VoiceError::NoCall)) => Ok(()),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(VoiceError::TimedOut),
    }
}

impl Player {
    pub fn get(ctx: Context<'_>) -> Option<Arc<Player>> {
        ctx.data().players.get(ctx.guild_id()?)
    }

    /// The error is the reply to show the author
    pub async fn controlled_by(ctx: Context<'_>) -> std::result::Result<Arc<Player>, &'static str> {
        let player = Player::get(ctx).ok_or("Nothing is playing")?;
        if !player.accepts(ctx.author().id).await {
            return Err(WRONG_CHANNEL);
        }
        info!(
            "guild={} user(name=\"{}\",id={}) used command={}",
            player.guild_id,
            ctx.author().name,
            ctx.author().id,
            ctx.command().name
        );
        Ok(player)
    }

    async fn accepts(&self, user_id: UserId) -> bool {
        shares_channel(&self.manager, &self.cache, self.guild_id, user_id).await
    }

    /// Joins the author's voice channel, or reconnects there if the connection was lost
    pub async fn join(
        ctx: Context<'_>,
        http_client: HttpClient,
    ) -> std::result::Result<Arc<Player>, JoinError> {
        let guild_id = ctx.guild_id().ok_or(JoinError::NotInVoice)?;
        let serenity_ctx = ctx.serenity_context();
        let registry = ctx.data().players.clone();

        let guild_lock = registry.guild_lock(guild_id);
        let _guard = guild_lock.lock().await;
        // Another command may have moved the bot before we got the lock
        let channel_id = check_join(ctx).await?;
        let manager = songbird_manager(serenity_ctx).await;
        let existing = registry.get(guild_id);

        let failure = match timeout(JOIN_TIMEOUT, manager.join(guild_id, channel_id)).await {
            Ok(Ok(call)) => {
                if let Some(player) = existing {
                    if Arc::ptr_eq(&player.call, &call) {
                        return Ok(player);
                    }
                    player.detach().await;
                }
                info!(
                    "guild={guild_id} user(name=\"{}\",id={}) connected bot to voicechannel={channel_id}",
                    ctx.author().name,
                    ctx.author().id,
                );
                let player =
                    Player::start(guild_id, call, manager, registry, serenity_ctx, http_client);
                player.install_handlers(&mut *player.call.lock().await);
                return Ok(player);
            }
            Ok(Err(err)) => {
                error!("guild={guild_id} failed to join voicechannel={channel_id}: {err}");
                match err {
                    VoiceError::TimedOut => JoinError::TimedOut,
                    _ => JoinError::Failed,
                }
            }
            Err(_) => {
                error!("guild={guild_id} timed out joining voicechannel={channel_id}");
                JoinError::TimedOut
            }
        };

        // Don't leave a half-open call behind for the next attempt
        if let Err(err) = remove_call(&manager, guild_id).await {
            warn!("guild={guild_id} failed to clean up after joining: {err}");
        }
        if let Some(player) = existing {
            player.detach().await;
        }
        Err(failure)
    }

    fn start(
        guild_id: GuildId,
        call: Arc<Mutex<Call>>,
        manager: Arc<Songbird>,
        registry: Players,
        serenity_ctx: &serenity::Context,
        http_client: HttpClient,
    ) -> Arc<Player> {
        let (events, receiver) = mpsc::unbounded_channel();
        let player = Arc::new(Player {
            guild_id,
            call,
            message: Mutex::new(None),
            manager,
            registry,
            http: serenity_ctx.http.clone(),
            cache: serenity_ctx.cache.clone(),
            http_client,
            events,
            enqueue_lock: Mutex::new(()),
            skip_lock: Mutex::new(()),
            heartbeat: Arc::new(SyncMutex::new(Instant::now())),
            closed: AtomicBool::new(false),
        });

        // Weak pointers to avoid dependency cycles
        tokio::spawn(run_worker(Arc::downgrade(&player), receiver));
        tokio::spawn(run_watchdog(Arc::downgrade(&player)));
        lock(&player.registry.players).insert(guild_id, player.clone());
        player
    }

    /// These run on the task that advances songbird's queue, so they must never block
    fn install_handlers(&self, driver: &mut Driver) {
        *lock(&self.heartbeat) = Instant::now();
        let heartbeat = self.heartbeat.clone();
        driver.add_global_event(
            Event::Periodic(HEARTBEAT_INTERVAL, None),
            Heartbeat(heartbeat),
        );
        for event in [
            Event::Track(TrackEvent::Play),
            Event::Track(TrackEvent::End),
            Event::Core(CoreEvent::DriverDisconnect),
        ] {
            let notifier = Notifier {
                guild_id: self.guild_id,
                queue: driver.queue().clone(),
                events: self.events.clone(),
                ended: event == Event::Track(TrackEvent::End),
            };
            driver.add_global_event(event, notifier);
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn send(&self, event: PlayerEvent) {
        self.events.send(event).ok();
    }

    pub fn post_to(&self, channel_id: ChannelId) {
        self.send(PlayerEvent::Post(channel_id));
    }

    pub fn refresh(&self) {
        self.send(PlayerEvent::Refresh);
    }

    /// Resolve the posted track and add to queue if possible
    pub async fn enqueue(
        &self,
        query: &str,
        requester: &User,
    ) -> std::result::Result<Arc<QueuedTrack>, EnqueueError> {
        // Lookups run in parallel, but songs queue in request order
        let (lookup, _turn) = tokio::join!(source::lookup(query), self.enqueue_lock.lock());
        let lookup = lookup.map_err(EnqueueError::Lookup)?;

        let track = Arc::new(QueuedTrack {
            title: lookup.title().to_string(),
            url: lookup.page_url().to_string(),
            thumbnail: lookup.thumbnail().to_string(),
            requester_name: requester
                .global_name
                .clone()
                .unwrap_or_else(|| requester.name.clone()),
            requester_icon: requester.face(),
            duration: lookup.duration(),
            lookup: Arc::new(SharedLookup::new(lookup)),
            started: AtomicBool::new(false),
        });

        let mut call = self.call.lock().await;
        if self.is_closed() {
            return Err(EnqueueError::PlayerClosed);
        }
        let uuid = self.add_to(&mut call, track.clone());
        info!(
            "guild={} user(name=\"{}\",id={}) queued track={uuid} title=\"{}\" url=({}) queue={}",
            self.guild_id,
            requester.name,
            requester.id,
            track.title,
            track.url,
            call.queue().len()
        );
        Ok(track)
    }

    /// Queues without preloading: if a song ends in the same tick as the preload of the next one
    /// fails, songbird 0.6 loses track of which events belong to which song.
    fn add_to(&self, driver: &mut Driver, track: Arc<QueuedTrack>) -> Uuid {
        let uuid = Uuid::new_v4();
        let label = format!(
            "guild={} track={uuid} title=\"{}\"",
            self.guild_id, track.title
        );
        let source = SongSource::new(self.http_client.clone(), track.lookup.clone(), label);
        driver.enqueue_with_preload(
            Track::new_with_uuid_and_data(source.into(), uuid, track),
            None,
        );
        uuid
    }

    async fn songbird_queue(&self) -> TrackQueue {
        self.call.lock().await.queue().clone()
    }

    /// Recovers when songbird did not remove a finished track
    async fn drop_dead_head(&self, dead: Uuid) -> bool {
        let queue = self.songbird_queue().await;
        let removed = advance(&queue, dead);
        if removed {
            warn!(
                "guild={} removed finished track={dead} stuck in queue, queue={}",
                self.guild_id,
                queue.len()
            );
            self.refresh();
        }
        removed
    }

    async fn control(
        &self,
        name: &str,
        action: impl FnOnce(&TrackHandle) -> std::result::Result<(), ControlError>,
    ) -> Outcome {
        let Some(head) = self.songbird_queue().await.current() else {
            return Outcome::NothingPlaying;
        };
        let title = head.data::<QueuedTrack>().title.clone();
        match action(&head) {
            Ok(()) => {
                info!(
                    "guild={} {name} track={} title=\"{title}\"",
                    self.guild_id,
                    head.uuid()
                );
                self.refresh();
                Outcome::Done(title)
            }
            Err(err) => {
                warn!(
                    "guild={} failed to {name} track={}: {err}",
                    self.guild_id,
                    head.uuid()
                );
                self.drop_dead_head(head.uuid()).await;
                Outcome::AlreadyEnded
            }
        }
    }

    pub async fn pause(&self) -> Outcome {
        self.control("pause", TrackHandle::pause).await
    }

    pub async fn resume(&self) -> Outcome {
        self.control("resume", TrackHandle::play).await
    }

    pub async fn skip(&self) -> Outcome {
        let _guard = self.skip_lock.lock().await;
        let queue = self.songbird_queue().await;
        let Some(head) = queue.current() else {
            return Outcome::NothingPlaying;
        };
        let title = head.data::<QueuedTrack>().title.clone();

        let outcome = self.control("skip", TrackHandle::stop).await;
        if matches!(outcome, Outcome::AlreadyEnded) {
            return Outcome::Done(title);
        }

        // Hold the lock until the queue moves on
        let moved_on = timeout(SKIP_TIMEOUT, async {
            while queue.current().is_some_and(|now| now.uuid() == head.uuid()) {
                sleep(Duration::from_millis(20)).await;
            }
        });
        if moved_on.await.is_err() {
            warn!(
                "guild={} queue did not move on after skipping track={}",
                self.guild_id,
                head.uuid()
            );
            if matches!(probe(&head).await, HeadState::Finished(_)) {
                self.drop_dead_head(head.uuid()).await;
            }
        }
        outcome
    }

    pub async fn clear(&self) -> usize {
        let removed = clear_driver(&mut *self.call.lock().await);
        info!("guild={} cleared {removed} songs", self.guild_id);
        self.refresh();
        removed
    }

    pub async fn leave(&self) -> std::result::Result<(), VoiceError> {
        let guild_lock = self.registry.guild_lock(self.guild_id);
        let _guard = guild_lock.lock().await;
        if self.is_closed() {
            return Ok(());
        }
        self.close().await
    }

    /// The guild lock must be held
    async fn close(&self) -> std::result::Result<(), VoiceError> {
        {
            // Songs are added under this lock
            let _call = self.call.lock().await;
            self.closed.store(true, Ordering::Release);
        }
        if let Err(err) = remove_call(&self.manager, self.guild_id).await {
            error!("guild={} failed to leave: {err}", self.guild_id);
            self.closed.store(false, Ordering::Release);
            return Err(err);
        }
        info!("guild={} left voice channel", self.guild_id);
        self.detach().await;

        let bot_id = self.cache.current_user().id;
        let left = timeout(LEFT_TIMEOUT, async {
            while voice_channel_of(&self.cache, self.guild_id, bot_id).is_some() {
                sleep(Duration::from_millis(50)).await;
            }
        });
        if left.await.is_err() {
            debug!("guild={} no confirmation of leaving voice", self.guild_id);
        }
        Ok(())
    }

    /// Unregisters a player whose call is gone
    async fn detach(&self) {
        {
            let mut call = self.call.lock().await;
            self.closed.store(true, Ordering::Release);
            clear_driver(&mut call);
            call.remove_all_global_events();
        }
        {
            let mut players = lock(&self.registry.players);
            if players
                .get(&self.guild_id)
                .is_some_and(|current| std::ptr::eq(current.as_ref(), self))
            {
                players.remove(&self.guild_id);
            }
        }
        let message = self.message.lock().await.take();
        if let Some(message) = message {
            self.delete_message(message).await;
        }
    }

    async fn discord<T>(
        &self,
        action: &str,
        request: impl Future<Output = serenity::Result<T>>,
    ) -> Option<serenity::Result<T>> {
        match timeout(DISCORD_TIMEOUT, request).await {
            Ok(result) => {
                if let Err(err) = &result {
                    warn!("guild={} failed to {action}: {err}", self.guild_id);
                }
                Some(result)
            }
            Err(_) => {
                warn!("guild={} timed out trying to {action}", self.guild_id);
                None
            }
        }
    }

    async fn delete_message(&self, (channel_id, message_id): (ChannelId, MessageId)) {
        let request = channel_id.delete_message(&self.http, message_id);
        self.discord("delete old player message", request).await;
    }

    async fn post(&self, channel_id: ChannelId) {
        let (embed, components) = self.render().await;
        let message = CreateMessage::new()
            .embed(embed)
            .components(components)
            .flags(MessageFlags::SUPPRESS_NOTIFICATIONS);
        let request = channel_id.send_message(&self.http, message);
        let Some(Ok(posted)) = self.discord("post player message", request).await else {
            return;
        };

        let posted = (channel_id, posted.id);
        let outdated = {
            let mut current = self.message.lock().await;
            if self.is_closed() {
                Some(posted)
            } else {
                current.replace(posted)
            }
        };
        if let Some(outdated) = outdated {
            self.delete_message(outdated).await;
        }
    }

    /// Redraws the player message, posting it again only if it was deleted
    async fn redraw(&self) {
        let Some((channel_id, message_id)) = *self.message.lock().await else {
            return;
        };
        let (embed, components) = self.render().await;
        let edit = EditMessage::new().embed(embed).components(components);
        let request = channel_id.edit_message(&self.http, message_id, edit);
        if let Some(Err(err)) = self.discord("update player message", request).await
            && is_unknown_message(&err)
        {
            self.post(channel_id).await;
        }
    }

    async fn render(&self) -> (CreateEmbed, Vec<serenity::CreateActionRow>) {
        let queue = self.songbird_queue().await.current_queue();
        let paused = match queue.first() {
            Some(head) => matches!(
                timeout(INFO_TIMEOUT, head.get_info()).await,
                Ok(Ok(state)) if state.playing == PlayMode::Pause
            ),
            None => false,
        };
        let tracks: Vec<_> = queue.iter().map(|handle| handle.data()).collect();
        player_message(&tracks, paused)
    }

    async fn announce_failure(&self, track: &QueuedTrack, reason: &str) {
        let Some((channel_id, _)) = *self.message.lock().await else {
            return;
        };
        let message = CreateMessage::new()
            .embed(failed_embed(track, reason))
            .flags(MessageFlags::SUPPRESS_NOTIFICATIONS);
        let request = channel_id.send_message(&self.http, message);
        self.discord("announce skipped song", request).await;
    }

    /// Disconnects once only bots are left
    async fn leave_if_alone(&self) {
        let guild_lock = self.registry.guild_lock(self.guild_id);
        let _guard = guild_lock.lock().await;
        if self.is_closed() {
            return;
        }
        let Some(channel_id) = bot_channel(&self.manager, self.guild_id).await else {
            return;
        };
        if listeners(&self.cache, self.guild_id, channel_id) == Some(0) {
            info!("guild={} nobody is listening, leaving", self.guild_id);
            self.close().await.ok();
        }
    }

    async fn reconnect(&self) {
        let guild_lock = self.registry.guild_lock(self.guild_id);
        let _guard = guild_lock.lock().await;
        if self.is_closed() {
            return;
        }
        // Being kicked is handled by `Registry::handle_disconnected`
        let Some(channel_id) = bot_channel(&self.manager, self.guild_id).await else {
            return;
        };
        let join = self.manager.join(self.guild_id, channel_id);
        match timeout(JOIN_TIMEOUT, join).await {
            Ok(Ok(_)) => info!("guild={} voice connection is up", self.guild_id),
            result => {
                let reason = match result {
                    Ok(Err(err)) => err.to_string(),
                    _ => "timed out".to_string(),
                };
                error!("guild={} could not reconnect: {reason}", self.guild_id);
                self.close().await.ok();
            }
        }
    }

    /// Replaces songbird's driver but keeps the songs and the voice session
    async fn rebuild(&self, reason: &str) {
        let guild_lock = self.registry.guild_lock(self.guild_id);
        let _guard = guild_lock.lock().await;
        if self.is_closed() {
            return;
        }

        let mut call = self.call.lock().await;
        let Some(connection) = call.current_connection().cloned() else {
            return;
        };
        let tracks: Vec<Arc<QueuedTrack>> = call
            .queue()
            .current_queue()
            .iter()
            .map(|handle| handle.data())
            .collect();
        warn!(
            "guild={} rebuilding voice driver ({reason}), keeping {} songs",
            self.guild_id,
            tracks.len()
        );

        let mut driver = Driver::new(call.config().clone());
        self.install_handlers(&mut driver);
        for track in tracks {
            self.add_to(&mut driver, track);
        }
        let connecting = driver.connect(connection);
        **call = driver;
        drop(call);

        let failure = match timeout(JOIN_TIMEOUT, connecting).await {
            Ok(Ok(())) => {
                info!("guild={} voice driver rebuilt", self.guild_id);
                self.refresh();
                return;
            }
            Ok(Err(err)) => err.to_string(),
            Err(_) => "timed out".to_string(),
        };
        error!(
            "guild={} could not connect rebuilt driver: {failure}",
            self.guild_id
        );
        self.close().await.ok();
    }
}

fn ends_soon(position: Duration, duration: Option<Duration>) -> bool {
    duration.is_some_and(|duration| duration.saturating_sub(position) <= REFRESH_LEAD)
}

/// Only refreshes the URL. Loading the track early can stall the queue, see `Player::add_to`.
async fn prepare_next(guild_id: GuildId, queue: &TrackQueue, prepared: &mut Option<Uuid>) {
    let tracks = queue.current_queue();
    let [head, next, ..] = tracks.as_slice() else {
        return;
    };
    if *prepared == Some(next.uuid()) {
        return;
    }
    let Ok(Ok(state)) = timeout(INFO_TIMEOUT, head.get_info()).await else {
        return;
    };
    if state.playing != PlayMode::Play
        || !ends_soon(state.position, head.data::<QueuedTrack>().duration)
    {
        return;
    }

    *prepared = Some(next.uuid());
    let track = next.data::<QueuedTrack>();
    let label = format!(
        "guild={guild_id} track={} title=\"{}\"",
        next.uuid(),
        track.title
    );
    tokio::spawn(async move { track.lookup.refresh(&label).await });
}

/// Removes `dead` if it is at the head of the queue and starts the next playable track
fn advance(queue: &TrackQueue, dead: Uuid) -> bool {
    queue.modify_queue(|tracks| {
        if tracks.front().is_none_or(|head| head.uuid() != dead) {
            return false;
        }
        tracks.pop_front();
        while tracks.front().is_some_and(|next| next.play().is_err()) {
            tracks.pop_front();
        }
        true
    })
}

/// Unlike `TrackQueue::stop`, this also resets songbird's event task if its tracks got mixed up
fn clear_driver(driver: &mut Driver) -> usize {
    let removed = driver
        .queue()
        .modify_queue(|tracks| tracks.drain(..).count());
    driver.stop();
    removed
}

fn is_unknown_message(err: &serenity::Error) -> bool {
    const UNKNOWN_MESSAGE: isize = 10008;
    matches!(
        err,
        serenity::Error::Http(HttpError::UnsuccessfulRequest(response))
            if response.error.code == UNKNOWN_MESSAGE
    )
}

/// Handles the player embed's buttons.
pub async fn handle_component(
    ctx: &serenity::Context,
    interaction: &ComponentInteraction,
    players: &Players,
) -> Result<()> {
    // Acknowledge the interaction then build the response
    interaction
        .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
        .await?;

    if let Some(problem) = press_button(interaction, players).await {
        interaction
            .create_followup(
                &ctx.http,
                CreateInteractionResponseFollowup::new()
                    .content(problem)
                    .ephemeral(true),
            )
            .await?;
    }
    Ok(())
}

/// Returns an error message for the user
async fn press_button(
    interaction: &ComponentInteraction,
    players: &Players,
) -> Option<&'static str> {
    let Some(player) = players.get(interaction.guild_id?) else {
        return Some("Nothing is playing");
    };
    let user = &interaction.user;
    if !player.accepts(user.id).await {
        return Some(WRONG_CHANNEL);
    }
    let button = interaction.data.custom_id.as_str();
    info!(
        "guild={} user(name=\"{}\",id={}) pressed button={button}",
        player.guild_id, user.name, user.id
    );

    let outcome = match button {
        "player:pause" => player.pause().await,
        "player:play" => player.resume().await,
        "player:skip" => player.skip().await,
        "player:clear" => {
            player.clear().await;
            return None;
        }
        other => {
            warn!("unknown player button: {other}");
            return None;
        }
    };
    match outcome {
        Outcome::Done(_) => None,
        Outcome::NothingPlaying => {
            player.refresh();
            Some("Nothing is playing")
        }
        Outcome::AlreadyEnded => Some("That song had already ended"),
    }
}

struct Heartbeat(Arc<SyncMutex<Instant>>);

#[async_trait]
impl VoiceEventHandler for Heartbeat {
    async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
        *lock(&self.0) = Instant::now();
        None
    }
}

struct Notifier {
    guild_id: GuildId,
    queue: TrackQueue,
    events: mpsc::UnboundedSender<PlayerEvent>,
    ended: bool,
}

impl Notifier {
    fn track_started(&self, handle: &TrackHandle) -> PlayerEvent {
        let track = handle.data::<QueuedTrack>();
        // Also fires when a paused song is resumed
        if track.started.swap(true, Ordering::Relaxed) {
            return PlayerEvent::Refresh;
        }
        info!(
            "guild={} started track={} title=\"{}\" queue={}",
            self.guild_id,
            handle.uuid(),
            track.title,
            self.queue.len()
        );
        PlayerEvent::Started
    }

    fn track_ended(&self, handle: &TrackHandle, mode: &PlayMode) -> PlayerEvent {
        let track = handle.data::<QueuedTrack>();
        let (uuid, title, left) = (handle.uuid(), &track.title, self.queue.len());
        let guild_id = self.guild_id;
        match mode {
            PlayMode::Errored(err) => {
                error!(
                    "guild={guild_id} failed track={uuid} title=\"{title}\" queue={left}: {err}"
                );
                PlayerEvent::Failed(track, failure_reason(err))
            }
            _ => {
                info!(
                    "guild={guild_id} ended track={uuid} title=\"{title}\" queue={left} ({mode:?})"
                );
                PlayerEvent::Refresh
            }
        }
    }
}

#[async_trait]
impl VoiceEventHandler for Notifier {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        match ctx {
            EventContext::Track(tracks) => {
                for (state, handle) in *tracks {
                    let event = if self.ended {
                        self.track_ended(handle, &state.playing)
                    } else {
                        self.track_started(handle)
                    };
                    self.events.send(event).ok();
                }
            }
            EventContext::DriverDisconnect(data) => {
                // `None` and `Requested` are our own doing, or a kick
                if let Some(reason) = data.reason
                    && reason != DisconnectReason::Requested
                {
                    warn!(
                        "guild={} voice connection lost: {:?} ({reason:?})",
                        self.guild_id, data.kind
                    );
                    self.events.send(PlayerEvent::ConnectionLost).ok();
                }
            }
            _ => {}
        }
        None
    }
}

fn failure_reason(err: &PlayError) -> &'static str {
    if let PlayError::Create(err) = err
        && let AudioStreamError::Fail(err) = err.as_ref()
        && let Some(err) = err.downcast_ref::<SourceError>()
    {
        return err.user_message();
    }
    "Its audio could not be played."
}

/// Keeps Discord requests off songbird's event task
async fn run_worker(player: Weak<Player>, mut receiver: mpsc::UnboundedReceiver<PlayerEvent>) {
    while let Some(first) = receiver.recv().await {
        let Some(player) = player.upgrade() else {
            return;
        };
        if player.is_closed() {
            continue;
        }

        let mut post_in = None;
        let mut started = false;
        let mut refresh = false;
        let mut next = Some(first);
        while let Some(event) = next {
            match event {
                PlayerEvent::Post(channel_id) => post_in = Some(channel_id),
                PlayerEvent::Started => started = true,
                PlayerEvent::Refresh => refresh = true,
                PlayerEvent::Failed(track, reason) => {
                    player.announce_failure(&track, reason).await;
                    refresh = true;
                }
                PlayerEvent::CheckListeners => player.leave_if_alone().await,
                PlayerEvent::ConnectionLost => {
                    let player = player.clone();
                    tokio::spawn(async move {
                        sleep(RECONNECT_DELAY).await;
                        player.reconnect().await;
                    });
                }
            }
            next = receiver.try_recv().ok();
        }
        if player.is_closed() {
            continue;
        }

        // A new song moves the message to the bottom of its channel
        if started && post_in.is_none() {
            post_in = player
                .message
                .lock()
                .await
                .map(|(channel_id, _)| channel_id);
        }
        match post_in {
            Some(channel_id) => player.post(channel_id).await,
            None if refresh => player.redraw().await,
            None => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeadState {
    Empty,
    Alive,
    /// Over, but still in the queue
    Finished(Uuid),
    Silent,
}

async fn probe(head: &TrackHandle) -> HeadState {
    match timeout(INFO_TIMEOUT, head.get_info()).await {
        Ok(Ok(state)) if state.playing.is_done() => HeadState::Finished(head.uuid()),
        Ok(Ok(_)) => HeadState::Alive,
        Ok(Err(_)) => HeadState::Finished(head.uuid()),
        Err(_) => HeadState::Silent,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Repair {
    Advance(Uuid),
    Reconnect,
    Rebuild(&'static str),
}

/// Detects a stuck queue without relying on songbird's events
#[derive(Default)]
struct Watchdog {
    suspect: Option<Uuid>,
    silent_checks: u32,
    repairs: Vec<Instant>,
}

impl Watchdog {
    fn check(&mut self, head: HeadState, heartbeat_age: Duration, now: Instant) -> Vec<Repair> {
        let suspect = self.suspect.take();
        if head != HeadState::Silent {
            self.silent_checks = 0;
        }
        let events_dead = heartbeat_age > HEARTBEAT_TIMEOUT;

        match head {
            // Don't interrupt a playing song to rebuild
            HeadState::Alive => vec![],
            HeadState::Empty if events_dead => vec![Repair::Rebuild("event task stopped")],
            HeadState::Empty => vec![],
            // songbird normally removes it within a tick
            HeadState::Finished(uuid) if suspect != Some(uuid) => {
                self.suspect = Some(uuid);
                vec![]
            }
            HeadState::Finished(uuid) => {
                let mut repairs = vec![Repair::Advance(uuid)];
                self.repairs
                    .retain(|&at| now.duration_since(at) < REPAIR_WINDOW);
                self.repairs.push(now);
                if events_dead {
                    self.repairs.clear();
                    repairs.push(Repair::Rebuild("event task stopped"));
                } else if self.repairs.len() >= REPAIR_LIMIT {
                    self.repairs.clear();
                    repairs.push(Repair::Rebuild("queue got stuck repeatedly"));
                }
                repairs
            }
            HeadState::Silent => {
                self.silent_checks += 1;
                if self.silent_checks == SILENT_CHECKS {
                    vec![Repair::Reconnect]
                } else if self.silent_checks >= 2 * SILENT_CHECKS {
                    self.silent_checks = 0;
                    vec![Repair::Rebuild("driver stopped responding")]
                } else {
                    vec![]
                }
            }
        }
    }
}

async fn run_watchdog(player: Weak<Player>) {
    let mut watchdog = Watchdog::default();
    let mut prepared = None;
    let mut last_listener_check = Instant::now();
    let mut ticks = interval(WATCHDOG_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        ticks.tick().await;
        let Some(player) = player.upgrade() else {
            return;
        };
        if player.is_closed() {
            // Reopened if leaving fails
            continue;
        }

        if last_listener_check.elapsed() >= AUTO_LEAVE_INTERVAL {
            last_listener_check = Instant::now();
            player.send(PlayerEvent::CheckListeners);
        }

        let queue = player.songbird_queue().await;
        prepare_next(player.guild_id, &queue, &mut prepared).await;
        let head = match queue.current() {
            Some(head) => probe(&head).await,
            None => HeadState::Empty,
        };
        let heartbeat_age = lock(&player.heartbeat).elapsed();
        for repair in watchdog.check(head, heartbeat_age, Instant::now()) {
            warn!("guild={} watchdog: {repair:?}", player.guild_id);
            match repair {
                Repair::Advance(uuid) => {
                    player.drop_dead_head(uuid).await;
                }
                Repair::Reconnect => player.reconnect().await,
                Repair::Rebuild(reason) => player.rebuild(reason).await,
            }
        }
    }
}
