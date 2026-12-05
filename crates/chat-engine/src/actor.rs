//! The engine's control plane as an "actor": one task owns all source state
//! and the settings, everyone else sends it messages (see `EngineHandle`).
//! Since only this task ever changes the state, it needs no locks, and
//! commands can't interfere with each other: they're handled one after
//! another. (Two windows changing settings at the same moment both get their
//! change in: each runs on the settings the other one left.)

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::anyhow;
use chat_core::{Activity, ChatEvent, ChatSource, Hub, Reporter, SetupError};
use chat_reactions::ReactionStatus;
use chat_server::Connections;
use chat_youtube::oauth::OAuthApp;
use jiff::Timestamp;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::{info, warn};

use crate::config::{SourceConfig, YouTubeSettings};
use crate::config_file::{Settings, SourceEntry};
use crate::emotes::EmoteRegistry;
use crate::factory::{SourceFactory, is_login_required, needs_attention};
use crate::settings::Controls;
use crate::status::{SourceId, SourceState, SourceStatus, Status, label};
use crate::store::ProfileStore;

/// First retry after 2 s, doubling up to this.
const MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
const FIRST_BACKOFF: Duration = Duration::from_secs(2);
/// A source that ran at least this long before failing counts as having
/// worked: its retry count starts over.
const STABLE_AFTER: Duration = Duration::from_secs(60);

pub(crate) type Reply<T> = oneshot::Sender<anyhow::Result<T>>;

/// What `EngineHandle` asks for. Each carries a `oneshot` sender for the
/// answer: a channel that is used exactly once.
pub(crate) enum Command {
    /// The `bool`: start it right away.
    Add(SourceConfig, bool, Reply<SourceId>),
    /// Answers with the removed source's settings (to forget its secrets).
    Remove(SourceId, Reply<Option<SourceConfig>>),
    Start(SourceId, Reply<()>),
    Stop(SourceId, Reply<()>),
    Update(SourceId, SourceConfig, Reply<()>),
    AddManual(Reply<(SourceId, ManualInput)>),
    /// Runs the change on the current settings and applies what changed.
    EditSettings(SettingsChange, Reply<()>),
    /// The streamer's answer about a site waiting to use the JSON API.
    AnswerApiRequest {
        origin: String,
        allow: bool,
        reply: Reply<()>,
    },
    /// The stored YouTube logins changed (one made, moved or removed): the
    /// change brings the connected channels in the settings up to date.
    /// Answers whether they're saved.
    YouTubeLoginsChanged(SettingsChange, Reply<bool>),
    /// The OAuth client in the current settings (`SetupError`: none yet).
    YouTubeClient(Reply<OAuthApp>),
    /// Use this custom emoji export, and load it even if it's the file
    /// already set (a new export imported over the old one).
    UseYouTubeEmojis(PathBuf, Reply<()>),
    /// Saves, then makes another profile the active one: its settings and
    /// sources replace the current ones, and the overlays start over.
    SwitchProfile(String, Reply<()>),
    /// A new profile, empty or a copy of the active one (`copy`). Answers
    /// with its name, tidied up (`normalize_profile_name`).
    CreateProfile {
        name: String,
        copy: bool,
        reply: Reply<String>,
    },
    /// Answers with the new name, tidied up.
    RenameProfile {
        from: String,
        to: String,
        reply: Reply<String>,
    },
    /// Deletes a profile other than the active one. Answers with its
    /// sources' settings (to forget the secrets only they used).
    DeleteProfile(String, Reply<Vec<SourceConfig>>),
    /// Whether a source of any profile uses the secret with this name.
    SecretInUse(String, Reply<bool>),
}

/// How and where the actor saves, from `EngineConfig`.
pub(crate) struct Saving {
    /// `config.toml`, with the profiles' folder next to it. `None`:
    /// nothing is saved, and there are no other profiles.
    pub(crate) to: Option<PathBuf>,
    /// The active profile.
    pub(crate) profile: String,
    /// `config.toml` is still a file from before profiles.
    pub(crate) old_layout: bool,
}

/// A settings change: a closure that edits them. Every closure has a type
/// of its own, made up by the compiler and without a name, so an enum
/// variant can't hold "any closure" directly. Boxed as a trait object
/// (`dyn FnOnce`) it can. Here `dyn` is the right tool: unlike the sources
/// (`SourceSpec`), the set of types isn't known in advance.
pub(crate) type SettingsChange = Box<dyn FnOnce(&mut Settings) + Send>;

/// Messages from the actor's own helper tasks back to it.
enum Internal {
    Ended {
        id: SourceId,
        generation: u64,
        result: anyhow::Result<()>,
        ran_for: Duration,
    },
    RetryDue {
        id: SourceId,
        generation: u64,
    },
    /// A source reported a new activity: publish the status now.
    ActivityChanged,
}

pub(crate) struct Actor<F> {
    factory: Arc<F>,
    /// The current settings: changed only here, watched by everyone else.
    settings: watch::Sender<Settings>,
    /// What the settings steer (overlays, the JSON API, the hub).
    controls: Arc<Controls>,
    /// Disk persistence, profile CRUD and legacy migration (`store.rs`).
    store: ProfileStore,
    /// Fixed for the engine's lifetime (`http://127.0.0.1:<port>/`).
    overlay_url: String,
    // A BTreeMap keeps sources ordered by id, i.e. in the order they were
    // added, so status lists don't jump around.
    slots: BTreeMap<SourceId, Slot>,
    next_id: u64,
    internal_tx: mpsc::UnboundedSender<Internal>,
    internal_rx: mpsc::UnboundedReceiver<Internal>,
    status: watch::Sender<Status>,
    connections: Arc<Connections>,
    /// Sites waiting for an answer (`ApiOrigins::requests`): shown in the
    /// status, and a change is published right away.
    api_requests: watch::Receiver<Vec<String>>,
    /// The reactor's report (outputs, counts): a change is published right
    /// away, like the sites waiting above.
    reactions: watch::Receiver<ReactionStatus>,
    /// Wakes whenever 7TV global or channel sets finish loading/changing so
    /// Settings shows the updated indicator right away.
    emotes_changed: watch::Receiver<u64>,
}

struct Slot {
    source: SlotSource,
    run: Run,
    /// Bumped on every start and stop. Messages from an older run (a late
    /// "ended", a retry timer) carry the old number and are ignored.
    generation: u64,
    stats: Arc<Stats>,
    /// How many times in a row it has failed; kept while it runs, since
    /// the next failure counts on from here (unless it ran long enough,
    /// see `STABLE_AFTER`).
    attempt: u32,
}

impl Slot {
    /// Added, not running yet.
    fn new(source: SlotSource) -> Self {
        Self {
            source,
            run: Run::Stopped,
            generation: 0,
            stats: Arc::default(),
            attempt: 0,
        }
    }

    /// What the status shows: the same states as [`Run`], with a running
    /// source's activity as it is right now.
    fn state(&self) -> SourceState {
        match &self.run {
            Run::Stopped => SourceState::Stopped,
            Run::Running { activity, .. } => SourceState::Running(activity.borrow().clone()),
            Run::Retrying { next_try, error } => SourceState::Retrying {
                attempt: self.attempt,
                next_try: *next_try,
                error: error.clone(),
            },
            Run::NeedsAttention { error } => SourceState::NeedsAttention {
                error: error.clone(),
            },
            Run::Finished => SourceState::Finished,
        }
    }

    /// Switched off by you (`enabled = false` in the file), as opposed to
    /// failed or ended: those are still meant to run.
    fn is_stopped(&self) -> bool {
        matches!(self.run, Run::Stopped)
    }

    /// Ends the current run, if there is one. Callers that only restart it
    /// call `Actor::start` right after.
    fn stop(&mut self) {
        // Invalidates pending retry timers and late "ended"s.
        self.generation += 1;
        // Assigning drops the old value: for a running source that's its
        // task handle, which aborts the task.
        self.run = Run::Stopped;
    }
}

/// Where a slot is in its life: the actor's own version of `SourceState`,
/// which is what it publishes (see [`Slot::state`]).
///
/// What only a running source has, its task and the activity it reports,
/// lives inside `Running`. So "stopped, but with a task still going" can't
/// be written down, and stopping is one assignment instead of three fields
/// to keep in step.
enum Run {
    /// Turned off by you.
    Stopped,
    Running {
        /// What the source says it's doing (its `Reporter`'s other end).
        activity: watch::Receiver<Activity>,
        /// Dropping the handle aborts the task. Never read, only held:
        /// the leading `_` tells the compiler that's on purpose.
        _task: AbortOnDropHandle<()>,
    },
    /// Failed; a timer starts it again at `next_try` (`Internal::RetryDue`).
    Retrying { next_try: Timestamp, error: String },
    /// Failed in a way only you can fix.
    NeedsAttention { error: String },
    /// Ended normally.
    Finished,
}

/// Where a slot's chat comes from. An enum rather than a `SourceConfig`
/// plus an optional receiver: each kind has exactly what it needs, so the
/// test window's source, which has no settings, can't get into the config
/// file by mistake (`SourceConfig` has no variant for it).
#[derive(Clone)]
enum SlotSource {
    /// A source built from its settings, anew on every (re)start.
    Configured(SourceConfig),
    /// The app's test window: its messages arrive here, sent through a
    /// `ManualInput`. Shared behind a Mutex so a stop/start can re-attach:
    /// the running task holds the lock, aborting it releases the lock for
    /// the next run.
    Manual(Arc<tokio::sync::Mutex<mpsc::Receiver<ChatEvent>>>),
}

impl SlotSource {
    /// Its settings; `None` for the test window's source.
    fn config(&self) -> Option<&SourceConfig> {
        match self {
            SlotSource::Configured(config) => Some(config),
            SlotSource::Manual(_) => None,
        }
    }

    /// For logs: without the settings, a YouTube account is its id.
    fn label(&self) -> String {
        label(self.config(), &YouTubeSettings::default())
    }
}

/// Sends messages into a manual source (the app's test window). The source
/// ends when this is dropped, e.g. when the window closes.
#[derive(Clone)]
pub struct ManualInput(mpsc::Sender<ChatEvent>);

impl ManualInput {
    pub async fn send(&self, event: ChatEvent) -> anyhow::Result<()> {
        self.0
            .send(event)
            .await
            .map_err(|_| anyhow!("the test source has been removed"))
    }
}

/// Counted by the forwarding task, read by the actor. Atomics instead of a
/// Mutex: two independent numbers, each updated in a single step.
#[derive(Default)]
struct Stats {
    messages: AtomicU64,
    /// Unix milliseconds; 0 = none yet.
    last_message_ms: AtomicI64,
}

impl Stats {
    fn record(&self, event: &ChatEvent) {
        if matches!(event, ChatEvent::Message(_)) {
            self.messages.fetch_add(1, Ordering::Relaxed);
            self.last_message_ms
                .store(Timestamp::now().as_millisecond(), Ordering::Relaxed);
        }
    }

    fn last_message(&self) -> Option<Timestamp> {
        match self.last_message_ms.load(Ordering::Relaxed) {
            0 => None,
            ms => Timestamp::from_millisecond(ms).ok(),
        }
    }
}

impl<F: SourceFactory> Actor<F> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        factory: F,
        settings: watch::Sender<Settings>,
        controls: Arc<Controls>,
        overlay_url: String,
        status: watch::Sender<Status>,
        connections: Arc<Connections>,
        reactions: watch::Receiver<ReactionStatus>,
        saving: Saving,
    ) -> Self {
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        let api_requests = controls.origins.requests();
        let emotes_changed = controls.emotes.changes();
        Self {
            factory: Arc::new(factory),
            settings,
            controls,
            store: ProfileStore::new(saving),
            overlay_url,
            slots: BTreeMap::new(),
            next_id: 1,
            internal_tx,
            internal_rx,
            status,
            connections,
            api_requests,
            reactions,
            emotes_changed,
        }
    }

    /// Adds the sources from the config file, before the actor runs, so
    /// they're in the very first status. Not saved: nothing changed, and an
    /// untouched file keeps its comments.
    pub(crate) fn add_from_config(&mut self, sources: Vec<SourceEntry>) {
        for entry in sources {
            self.add(entry.config, entry.enabled);
        }
        self.sync_background_emotes();
        self.publish();
    }

    /// Handles commands until the engine shuts down.
    pub(crate) async fn run(
        mut self,
        mut commands: mpsc::Receiver<Command>,
        shutdown: CancellationToken,
    ) {
        // Counters and activities change without the actor noticing, so the
        // status is also refreshed once a second.
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => self.handle(command).await,
                    None => break, // every EngineHandle is gone
                },
                // `internal_tx` lives in `self`, so this channel never closes
                // while the actor runs: `Some` is guaranteed.
                Some(message) = self.internal_rx.recv() => self.internal(message),
                _ = tick.tick() => {}
                // A question for the streamer: show it now, not at the next
                // tick. (`Err` would mean the server is gone: shutting down.)
                Ok(()) = self.api_requests.changed() => {}
                // An output connected or lost its program, a rule fired.
                Ok(()) = self.reactions.changed() => {}
                // 7TV global or channel emotes finished loading or changed.
                Ok(()) = self.emotes_changed.changed() => {}
                () = shutdown.cancelled() => break,
            }
            self.publish();
        }
        // Commands sent before the shutdown still count, e.g. the settings
        // window's last change, sent while the app quits: it's applied and
        // saved. (A source one of them starts is stopped again right below.)
        while let Ok(command) = commands.try_recv() {
            self.handle(command).await;
        }
        // Returning drops `self` and with it every slot's task handle, which
        // aborts all running sources.
    }

    async fn handle(&mut self, command: Command) {
        match command {
            Command::Add(config, start, reply) => {
                let id = self.add(config, start);
                self.sync_background_emotes();
                self.save().await;
                let _ = reply.send(Ok(id));
            }
            Command::AddManual(reply) => {
                let id = SourceId(self.next_id);
                self.next_id += 1;
                let (tx, rx) = mpsc::channel(64);
                info!(%id, "test window source added");
                let input = Arc::new(tokio::sync::Mutex::new(rx));
                self.slots.insert(id, Slot::new(SlotSource::Manual(input)));
                self.start(id);
                let _ = reply.send(Ok((id, ManualInput(tx))));
            }
            Command::Remove(id, reply) => {
                let result = match self.slots.remove(&id) {
                    Some(slot) => {
                        info!(source = %slot.source.label(), "removed");
                        let config = slot.source.config().cloned();
                        self.sync_background_emotes();
                        if config.is_some() {
                            self.save().await;
                        }
                        Ok(config) // dropping the slot aborts its task
                    }
                    None => Err(unknown(id)),
                };
                let _ = reply.send(result);
            }
            Command::Start(id, reply) => {
                let result = match self.slots.get_mut(&id) {
                    None => Err(unknown(id)),
                    // Already running: nothing to do.
                    Some(slot) if matches!(slot.run, Run::Running { .. }) => Ok(()),
                    Some(slot) => {
                        // Switched on, rather than started again after a
                        // failure: that goes into the file.
                        let switched_on = slot.is_stopped() && slot.source.config().is_some();
                        slot.attempt = 0;
                        self.start(id);
                        self.sync_background_emotes();
                        if switched_on {
                            self.save().await;
                        }
                        Ok(())
                    }
                };
                let _ = reply.send(result);
            }
            Command::Stop(id, reply) => {
                let result = match self.slots.get_mut(&id) {
                    None => Err(unknown(id)),
                    Some(slot) => {
                        let switched_off = !slot.is_stopped() && slot.source.config().is_some();
                        slot.stop();
                        info!(source = %slot.source.label(), "stopped");
                        self.sync_background_emotes();
                        if switched_off {
                            self.save().await;
                        }
                        Ok(())
                    }
                };
                let _ = reply.send(result);
            }
            Command::EditSettings(change, reply) => {
                let _ = reply.send(self.edit_settings(change).await.map(drop));
            }
            Command::AnswerApiRequest {
                origin,
                allow,
                reply,
            } => {
                self.controls.origins.answer(&origin, allow);
                // "Allow" is for good: it goes into the settings. ("Deny"
                // only lasts until the engine restarts.)
                if allow {
                    // Can't be refused: tips and reactions are untouched.
                    let _ = self
                        .edit_settings(Box::new(move |settings| {
                            let allowed = &mut settings.server.api_origins;
                            if !allowed.contains(&origin) {
                                allowed.push(origin);
                            }
                        }))
                        .await;
                }
                let _ = reply.send(Ok(()));
            }
            Command::YouTubeLoginsChanged(change, reply) => {
                info!("YouTube logins changed");
                let result = self.edit_settings(change).await.map(|restarted| {
                    // A channel logged in again changes no setting, but
                    // it's a new login all the same.
                    if !restarted {
                        self.restart_youtube();
                    }
                    self.store.is_saved()
                });
                let _ = reply.send(result);
            }
            Command::YouTubeClient(reply) => {
                let app = self.settings.borrow().youtube.oauth_app();
                let _ = reply.send(app.map_err(Into::into));
            }
            Command::UseYouTubeEmojis(path, reply) => {
                // A different file is a settings change: that restarts the
                // YouTube sources by itself. The same file is news too, but
                // only in its contents, which the settings can't see.
                let same_file = self.settings.borrow().youtube.emojis.as_ref() == Some(&path);
                // Can't be refused: tips and reactions are untouched.
                let _ = self
                    .edit_settings(Box::new(move |settings| {
                        settings.youtube.emojis = Some(path);
                    }))
                    .await;
                if same_file {
                    info!("YouTube emoji file replaced");
                    self.restart_youtube();
                }
                let _ = reply.send(Ok(()));
            }
            Command::SwitchProfile(name, reply) => {
                let _ = reply.send(self.switch_profile(&name).await);
            }
            Command::CreateProfile { name, copy, reply } => {
                let copy_from =
                    copy.then(|| (self.settings.borrow().profile.clone(), self.sources()));
                let _ = reply.send(self.store.create(&name, copy_from).await);
            }
            Command::RenameProfile { from, to, reply } => {
                let current_settings = self.settings.borrow().clone();
                let current_sources = self.sources();
                let _ = reply.send(
                    self.store
                        .rename(&from, &to, current_settings, current_sources)
                        .await,
                );
            }
            Command::DeleteProfile(name, reply) => {
                let _ = reply.send(self.store.delete(&name).await);
            }
            Command::SecretInUse(name, reply) => {
                let _ = reply.send(Ok(self.secret_in_use(&name).await));
            }
            Command::Update(id, config, reply) => {
                let result = match self.slots.get_mut(&id) {
                    None => Err(unknown(id)),
                    Some(Slot {
                        source: SlotSource::Manual(_),
                        ..
                    }) => Err(anyhow!("the test messages source has no settings")),
                    // A tip service's token is stored under the account or
                    // name (`SourceConfig::token`). Settings with another
                    // one, or another kind of source, would leave the old
                    // token behind unused and find no token for the new.
                    Some(Slot {
                        source: SlotSource::Configured(old),
                        ..
                    }) if old.token().map(|token| token.secret_name)
                        != config.token().map(|token| token.secret_name) =>
                    {
                        Err(SetupError(
                            "a tip source's token is stored under its account or name, so those \
                             can't change: remove the source and add it again with its token"
                                .into(),
                        )
                        .into())
                    }
                    Some(slot) => {
                        let was_stopped = slot.is_stopped();
                        slot.stop();
                        slot.source = SlotSource::Configured(config);
                        slot.attempt = 0;
                        // New settings may fix whatever was wrong, so restart
                        // it; unless you had turned it off.
                        if !was_stopped {
                            self.start(id);
                        }
                        self.sync_background_emotes();
                        self.save().await;
                        Ok(())
                    }
                };
                let _ = reply.send(result);
            }
        }
    }

    /// Adds a source from its settings: started right away, or listed as
    /// switched off.
    fn add(&mut self, config: SourceConfig, start: bool) -> SourceId {
        let id = SourceId(self.next_id);
        self.next_id += 1;
        info!(source = %config.label(), %id, "added");
        self.slots
            .insert(id, Slot::new(SlotSource::Configured(config)));
        if start {
            self.start(id);
        }
        id
    }

    async fn save(&mut self) {
        let settings = self.settings.borrow().clone();
        let sources = self.sources();
        self.store.save(settings, sources).await;
    }

    /// The active profile's sources as they're saved: on unless you
    /// switched them off (a source that failed or ended is still meant to
    /// run next time).
    fn sources(&self) -> Vec<SourceEntry> {
        self.slots
            .values()
            .filter_map(|slot| {
                slot.source.config().map(|config| SourceEntry {
                    config: config.clone(),
                    enabled: !slot.is_stopped(),
                })
            })
            .collect()
    }

    async fn switch_profile(&mut self, name: &str) -> anyhow::Result<()> {
        let current_settings = self.settings.borrow().clone();
        let current_sources = self.sources();
        let Some((name, profile, sources)) = self
            .store
            .prepare_switch(name, current_settings, current_sources)
            .await?
        else {
            return Ok(());
        };
        // The profile's sources go (dropping a slot aborts its task); the
        // test window's stays: it belongs to no profile.
        self.slots.retain(|_, slot| slot.source.config().is_none());
        // The chat starts over: an overlay reloads into an empty history
        // (and the new profile's look).
        self.controls.hub.clear_history();
        let old = self.settings.borrow().clone();
        let new = Settings {
            profile,
            ..old.clone()
        };
        // The shared settings (YouTube's among them) stay: no restart.
        self.controls.apply(&old, &new);
        self.settings.send_replace(new);
        self.controls.reload_overlays();
        info!(profile = %name, "switched profile");
        self.store.commit_switch(name);
        for entry in sources {
            self.add(entry.config, entry.enabled);
        }
        self.sync_background_emotes();
        // `config.toml` names the new one now.
        self.save().await;
        Ok(())
    }

    /// Whether a source uses the secret `name`: one of the active
    /// profile's, or one in another profile's file. One that can't be
    /// read might: it counts as using it.
    async fn secret_in_use(&self, name: &str) -> bool {
        let uses = |config: &SourceConfig| {
            config
                .token()
                .is_some_and(|token| token.secret_name == name)
        };
        if self
            .slots
            .values()
            .any(|slot| slot.source.config().is_some_and(uses))
        {
            return true;
        }
        self.store.secret_in_use_in_other_profiles(name).await
    }

    /// Runs `change` on the current settings, hands what changed to the
    /// running parts and publishes the new settings.
    /// Applies `change`; refused (and nothing changes) if it makes the
    /// tips or chat reactions invalid, as `config.toml` would be refused at
    /// startup: the app's forms check most of it themselves, but the engine
    /// is what keeps the file loadable.
    /// Answers whether that restarted the YouTube sources (new YouTube
    /// settings do).
    async fn edit_settings(&mut self, change: SettingsChange) -> anyhow::Result<bool> {
        let old = self.settings.borrow().clone();
        let mut new = old.clone();
        change(&mut new);
        if new == old {
            return Ok(false);
        }
        let (was, now) = (&old.profile, &new.profile);
        if now.tips != was.tips {
            now.tips.check().map_err(|e| anyhow!(e))?;
        }
        if now.reactions != was.reactions {
            now.reactions.check().map_err(|e| anyhow!(e))?;
        }
        let changes = self.controls.apply(&old, &new);
        if changes.youtube {
            self.factory.set_youtube(new.youtube.clone());
        }
        if changes.emotes {
            self.factory.set_emotes(new.emotes.clone());
        }
        // Published (and saved) before the caller gets its answer: whoever
        // awaited the change finds it in `settings()` and in the file.
        self.settings.send_replace(new);
        if changes.youtube {
            info!("YouTube settings changed");
            self.restart_youtube();
        }
        if changes.emotes {
            info!("emote settings changed");
            self.restart_emote_sources(!changes.youtube);
        }
        if changes.emotes || changes.youtube {
            self.sync_background_emotes();
        }
        self.save().await;
        Ok(changes.youtube)
    }

    /// Keeps `EmoteRegistry` informed of every configured-but-disabled Twitch
    /// channel and every configured YouTube channel (`UC…` ID) in the active
    /// profile so 7TV pooling and test messages work without opening IRC or
    /// waiting for a live broadcast.
    fn sync_background_emotes(&self) {
        let youtube = self.settings.borrow().youtube.clone();
        let mut active_twitch = BTreeSet::new();
        let mut stopped_twitch = BTreeMap::new();
        let mut youtube_channels = BTreeMap::new();
        for slot in self.slots.values() {
            match &slot.source {
                SlotSource::Configured(SourceConfig::Twitch { channel }) => {
                    if let Ok(normalized) = chat_twitch::normalize_channel(channel) {
                        if slot.is_stopped() {
                            let label = format!("Twitch: {normalized}");
                            stopped_twitch.insert(normalized, label);
                        } else {
                            active_twitch.insert(normalized);
                        }
                    }
                }
                SlotSource::Configured(
                    config @ SourceConfig::YouTube {
                        video_id: None,
                        account,
                    },
                ) => {
                    let channel_id = youtube
                        .account_for(account.as_deref())
                        .map(|listed| listed.channel_id.clone())
                        .or_else(|| account.clone());
                    if let Some(id) = channel_id
                        && !id.trim().is_empty()
                    {
                        youtube_channels.insert(id, config.label_with(&youtube));
                    }
                }
                _ => {}
            }
        }
        // A channel that already has an active Twitch source doesn't need a
        // duplicate background lookup.
        stopped_twitch.retain(|ch, _| !active_twitch.contains(ch));
        self.controls
            .emotes
            .sync_background_channels(&stopped_twitch, &youtube_channels);
    }

    /// Restarts every source that resolves 7TV emotes (Twitch, and YouTube if
    /// `include_youtube` is true and it wasn't just restarted above).
    fn restart_emote_sources(&mut self, include_youtube: bool) {
        let affected: Vec<SourceId> = self
            .slots
            .iter()
            .filter(|(_, slot)| {
                let matches_source = match slot.source {
                    SlotSource::Configured(SourceConfig::Twitch { .. }) => true,
                    SlotSource::Configured(SourceConfig::YouTube { .. }) => include_youtube,
                    _ => false,
                };
                matches_source && !slot.is_stopped()
            })
            .map(|(id, _)| *id)
            .collect();
        for id in affected {
            if let Some(slot) = self.slots.get_mut(&id) {
                slot.stop();
                slot.attempt = 0;
            }
            self.start(id);
        }
    }

    /// Restarts every YouTube source that is meant to run, with a fresh
    /// login: after new settings (a different client, API key or emoji) or
    /// a login made or removed, the cached one is no longer the right one.
    /// So a red "login required" turns green without restarting the app.
    fn restart_youtube(&mut self) {
        self.factory.forget_login();
        let youtube: Vec<SourceId> = self
            .slots
            .iter()
            .filter(|(_, slot)| {
                matches!(
                    slot.source,
                    SlotSource::Configured(SourceConfig::YouTube { .. })
                ) && !slot.is_stopped()
            })
            .map(|(id, _)| *id)
            .collect();
        for id in youtube {
            if let Some(slot) = self.slots.get_mut(&id) {
                slot.stop();
                slot.attempt = 0;
            }
            self.start(id);
        }
    }

    /// Builds and runs a slot's source in a new task.
    fn start(&mut self, id: SourceId) {
        let Some(slot) = self.slots.get_mut(&id) else {
            return;
        };
        slot.generation += 1;
        let generation = slot.generation;
        let (reporter, activity) = Reporter::new();
        let mut activity_changes = activity.clone();

        let factory = self.factory.clone();
        let hub = self.controls.hub.clone();
        let emotes = self.controls.emotes.clone();
        let stats = slot.stats.clone();
        let source = slot.source.clone();
        let internal = self.internal_tx.clone();
        info!(source = %source.label(), "starting");
        let task = AbortOnDropHandle::new(tokio::spawn(async move {
            let started = Instant::now();
            // Wakes the actor whenever the source reports a new activity,
            // so the status light changes right away rather than at the next
            // 1 s tick. Once the source is done (its reporter dropped), it
            // just waits forever: only `run_source` ends the `select!`.
            let relay = async {
                while activity_changes.changed().await.is_ok() {
                    let _ = internal.send(Internal::ActivityChanged);
                }
                std::future::pending::<()>().await
            };
            let run = async {
                match &source {
                    SlotSource::Configured(config) => {
                        run_source(&*factory, config, &hub, &emotes, &stats, reporter).await
                    }
                    SlotSource::Manual(input) => {
                        run_manual(input, &hub, &emotes, &stats, reporter).await
                    }
                }
            };
            let result = tokio::select! {
                result = run => result,
                () = relay => unreachable!("the relay never finishes"),
            };
            let _ = internal.send(Internal::Ended {
                id,
                generation,
                result,
                ran_for: started.elapsed(),
            });
        }));
        slot.run = Run::Running {
            activity,
            _task: task,
        };
    }

    fn internal(&mut self, message: Internal) {
        match message {
            Internal::Ended {
                id,
                generation,
                result,
                ran_for,
            } => {
                let Some(slot) = self.slots.get_mut(&id) else {
                    return; // removed meanwhile
                };
                if slot.generation != generation {
                    return; // an older run; the slot has moved on
                }
                // The run is over either way: each arm below replaces
                // `Running` (and with it the finished task's handle).
                let label = slot.source.label();
                match result {
                    Ok(()) => {
                        info!(source = %label, "finished");
                        slot.run = Run::Finished;
                    }
                    Err(e) if needs_attention(&e) => {
                        warn!(source = %label, "needs attention: {e:#}");
                        if is_login_required(&e) {
                            self.factory.forget_login();
                        }
                        slot.run = Run::NeedsAttention {
                            error: format!("{e:#}"),
                        };
                    }
                    Err(e) => {
                        slot.attempt = if ran_for >= STABLE_AFTER {
                            1
                        } else {
                            slot.attempt + 1
                        };
                        let delay = backoff(slot.attempt);
                        warn!(source = %label, attempt = slot.attempt, ?delay, "failed, retrying: {e:#}");
                        slot.run = Run::Retrying {
                            // jiff adds a `std::time::Duration` directly;
                            // the backoff is capped, far from overflowing.
                            next_try: Timestamp::now() + delay,
                            error: format!("{e:#}"),
                        };
                        let internal = self.internal_tx.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(delay).await;
                            let _ = internal.send(Internal::RetryDue { id, generation });
                        });
                    }
                }
            }
            // Nothing to do: `run` publishes after every message.
            Internal::ActivityChanged => {}
            Internal::RetryDue { id, generation } => {
                let due = self.slots.get(&id).is_some_and(|slot| {
                    slot.generation == generation && matches!(slot.run, Run::Retrying { .. })
                });
                if due {
                    self.start(id);
                }
            }
        }
    }

    /// Sends the current status to watchers, but only if it changed: a
    /// watcher (the UI) is woken up only when there's something new to show.
    fn publish(&self) {
        let youtube = self.settings.borrow().youtube.clone();
        let sources = self
            .slots
            .iter()
            .map(|(id, slot)| SourceStatus {
                id: *id,
                label: label(slot.source.config(), &youtube),
                config: slot.source.config().cloned(),
                state: slot.state(),
                messages: slot.stats.messages.load(Ordering::Relaxed),
                last_message: slot.stats.last_message(),
            })
            .collect();
        let next = Status {
            overlay_url: self.overlay_url.clone(),
            overlays_connected: self.connections.overlays(),
            api_clients: self.connections.api_clients(),
            widgets_connected: self.connections.widgets(),
            api_requests: self.api_requests.borrow().clone(),
            save_error: self.store.save_error().map(str::to_owned),
            profile: self.store.profile().to_owned(),
            profiles: self.store.profiles().to_vec(),
            profile_switches: self.store.switches(),
            converted_to_profiles: self.store.converted(),
            sources,
            reactions: self.reactions.borrow().clone(),
            seventv: self.controls.emotes.status(),
        };
        self.status.send_if_modified(|status| {
            let changed = *status != next;
            *status = next;
            changed
        });
    }
}

/// Builds the source, runs it in its own task and forwards its events into
/// the hub, counting them on the way.
async fn run_source<F: SourceFactory>(
    factory: &F,
    config: &SourceConfig,
    hub: &Hub,
    emotes: &EmoteRegistry,
    stats: &Stats,
    activity: Reporter,
) -> anyhow::Result<()> {
    let source = factory.build(config).await?;
    let (tx, mut rx) = mpsc::channel(256);
    // Its own task, so a panic inside the source becomes an error here
    // instead of silently taking this task down with it. Abort-on-drop, so
    // aborting this task (stop, shutdown) also stops the source.
    let run = AbortOnDropHandle::new(tokio::spawn(source.run(tx, activity)));
    // Ends when the source drops its sender, i.e. when it has finished.
    while let Some(mut event) = rx.recv().await {
        emotes.enrich_source(config, &mut event);
        stats.record(&event);
        hub.publish(event);
    }
    match run.await {
        Ok(result) => result,
        Err(e) => Err(anyhow!("the source crashed: {e}")),
    }
}

/// A manual source: forwards what the test window sends until the window's
/// `ManualInput` is dropped (then it ends normally).
async fn run_manual(
    input: &tokio::sync::Mutex<mpsc::Receiver<ChatEvent>>,
    hub: &Hub,
    emotes: &EmoteRegistry,
    stats: &Stats,
    activity: Reporter,
) -> anyhow::Result<()> {
    let mut input = input.lock().await;
    activity.set(Activity::Receiving);
    while let Some(mut event) = input.recv().await {
        emotes.enrich_manual(&mut event);
        stats.record(&event);
        hub.publish(event);
    }
    Ok(())
}

fn backoff(attempt: u32) -> Duration {
    // 2 s, 4 s, 8 s, ... `saturating_pow`/`min` keep this from overflowing
    // after many attempts.
    FIRST_BACKOFF
        .saturating_mul(2u32.saturating_pow(attempt.saturating_sub(1)))
        .min(MAX_BACKOFF)
}

fn unknown(id: SourceId) -> anyhow::Error {
    anyhow!("no source {id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_five_minutes() {
        let secs: Vec<_> = (1..=10).map(|a| backoff(a).as_secs()).collect();
        assert_eq!(secs, [2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
        assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
    }
}
