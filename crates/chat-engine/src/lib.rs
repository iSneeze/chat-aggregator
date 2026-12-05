//! Ties the pieces together and owns their lifetimes:
//!
//! ```text
//!                     ┌──────── actor (control plane) ────────┐
//!  EngineHandle ─────→│ commands: add/remove/start/stop/update │───→ watch<Status> ──→ UI
//!                     │ restarts failed sources with backoff   │
//!                     └───────────────┬────────────────────────┘
//!                                     │ starts / stops
//!  source ─→ forwarder (counts) ─→ Hub (broadcast + history) ─→ server (overlay SSE, JSON API)
//! ```
//!
//! The data plane (chat flowing into the hub) and the control plane (what
//! runs, and how it's doing) are separate: chat never passes through the
//! actor, so a busy chat can't slow down commands, and vice versa.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, anyhow};
use chat_core::Hub;
use chat_core::tiers::TipSettings;
use chat_reactions::ReactionRequest;
use chat_server::{ApiOrigins, Avatars, Connections, OverlayConfig, ServerState};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

mod actor;
mod config;
mod config_file;
mod emotes;
mod factory;
mod profiles;
mod reactions;
mod settings;
mod status;
mod store;
mod tokens;
mod youtube;

pub use chat_core::SetupError;
pub use chat_core::secrets::SecretStore;
pub use chat_reactions::{
    Action, Compare, Crowd, DEFAULT_OBS_URL, DEFAULT_WARUDO_URL, Guards, MAX_EFFECT_SECS,
    MAX_QUEUE_SECS, OBS_PASSWORD, ObsSettings, OutputState, OutputStatus, ReactionSettings,
    ReactionStatus, Role, Rule, RuleStatus, Target, Trigger, WarudoSettings,
};
pub use chat_server::{
    ANSWER_TIMEOUT, Builtin, Hide, Newest, Stagger, ThemeSource, theme_options, widgets,
};
pub use config::{SourceConfig, SourceToken, YouTubeChannel, YouTubeSettings};
pub use config_file::{
    AppSettings, Appearance, ConfigFile, DEFAULT_PROFILE, EmoteSettings, Loaded, OverlaySettings,
    ProfileFile, ProfileSettings, ServerSettings, Settings, SourceEntry, normalize_profile_name,
    same_name,
};
pub use status::{
    Health, SevenTvChannelStatus, SevenTvStatus, SourceId, SourceState, SourceStatus, Status,
};
pub use youtube::{YouTubeAccount, YouTubeAccounts, YouTubeLogin};
// For checking a custom emoji export before using it (the app's import).
pub use chat_youtube::EmojiMap;

pub use actor::ManualInput;
use actor::{Actor, Command, Reply, Saving};
use emotes::EmoteRegistry;
use factory::{Production, SourceFactory};
use settings::Controls;

pub const DEFAULT_PORT: u16 = 7878;
pub const DEFAULT_HISTORY: usize = 20;

pub struct EngineConfig {
    /// The settings to start with, usually from `config.toml` and the
    /// active profile's file (`Loaded::into_engine_config`). The engine
    /// owns them from then on: see `EngineHandle::edit_settings`.
    pub settings: Settings,
    /// The active profile's sources, added in this order: started right
    /// away, or listed as switched off (`enabled = false`).
    pub sources: Vec<SourceEntry>,
    /// The active profile's name: whose settings and sources these are.
    pub profile: String,
    /// `config.toml` is still a file from before profiles: the first save
    /// converts it (`config_file::save_all`).
    pub old_layout: bool,
    /// The folder of named themes (`themes/` next to `config.toml`): where
    /// the settings' theme name and overlay URLs' `?theme=<name>` are looked
    /// up. `None`: only built-in themes in overlay URLs.
    pub themes_dir: Option<PathBuf>,
    /// The folder of imported widgets (`widgets/` next to `config.toml`),
    /// served at `/widgets/<name>` after the built-in ones. `None`: only
    /// the built-in widgets.
    pub widgets_dir: Option<PathBuf>,
    /// The folder of imported font files (`fonts/` next to `config.toml`),
    /// served at `/fonts/<file>` for custom theme fonts. `None`: no imported
    /// font files served.
    pub fonts_dir: Option<PathBuf>,
    /// Whether other sites wait for the streamer's answer (the app shows
    /// the question, see `Status::api_requests`) or are refused right away
    /// (headless mode: nobody to ask).
    pub ask_api_origins: bool,
    /// Where YouTube sources keep the custom emoji they've learned, a file
    /// per channel (`youtube-emojis/` next to `config.toml`). `None`: no
    /// cache (tests).
    pub emoji_cache_dir: Option<PathBuf>,
    /// Where the engine saves the settings and sources after each change
    /// (`config.toml`; the profiles go in `profiles/` next to it). `None`:
    /// never written (headless mode, which leaves your files and their
    /// comments alone, and tests), and no other profiles to switch to.
    pub save_to: Option<PathBuf>,
    /// Where secrets are kept: the YouTube logins (one per channel), the
    /// OBS password (`OBS_PASSWORD`), the tip services' tokens. `None`:
    /// nowhere (tests).
    pub secrets: Option<SecretStore>,
}

// Written out rather than derived: a derived `Default` would leave the
// profile without a name.
impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            settings: Settings::default(),
            sources: Vec::new(),
            profile: DEFAULT_PROFILE.into(),
            old_layout: false,
            themes_dir: None,
            widgets_dir: None,
            fonts_dir: None,
            ask_api_origins: false,
            emoji_cache_dir: None,
            save_to: None,
            secrets: None,
        }
    }
}

/// Controls a running engine. Cheap to clone: the UI, headless mode and
/// tests each hold one. Most methods send a message to the actor and wait
/// for its answer.
#[derive(Clone)]
pub struct EngineHandle {
    commands: mpsc::Sender<Command>,
    status: watch::Receiver<Status>,
    settings: watch::Receiver<Settings>,
    /// Shared with the actor; used here only to reload the overlays, which
    /// changes nothing the actor owns.
    controls: Arc<Controls>,
    /// The engine's tokio runtime, for work that needs one (the YouTube
    /// login's local server, the keyring): callers may be on any executor,
    /// like the app's GPUI tasks.
    runtime: tokio::runtime::Handle,
    /// To the chat reactions: tests, nudges (`reactions.rs`).
    reactions: mpsc::Sender<ReactionRequest>,
    /// Where the YouTube logins, the OBS password and the tip services'
    /// tokens go (`EngineConfig::secrets`).
    secrets: Option<SecretStore>,
}

impl EngineHandle {
    /// Adds a source and starts it.
    pub async fn add_source(&self, config: SourceConfig) -> anyhow::Result<SourceId> {
        self.call(|reply| Command::Add(config, true, reply)).await
    }

    /// Adds a source switched off, e.g. one the user turned off last time:
    /// it's listed as stopped and doesn't connect until started.
    pub async fn add_stopped_source(&self, config: SourceConfig) -> anyhow::Result<SourceId> {
        self.call(|reply| Command::Add(config, false, reply)).await
    }

    /// Adds a source whose messages come from the returned `ManualInput`
    /// (the app's test window), and starts it. It ends when the input is
    /// dropped; remove it then.
    pub async fn add_manual_source(&self) -> anyhow::Result<(SourceId, ManualInput)> {
        self.call(Command::AddManual).await
    }

    /// Stops and forgets a source, and any secret only it used (a tip
    /// service's token).
    pub async fn remove_source(&self, id: SourceId) -> anyhow::Result<()> {
        let removed = self.call(|reply| Command::Remove(id, reply)).await?;
        if let Some(config) = removed {
            self.forget_secrets_of(&config).await;
        }
        Ok(())
    }

    /// Starts a stopped (or failed, or finished) source.
    pub async fn start_source(&self, id: SourceId) -> anyhow::Result<()> {
        self.call(|reply| Command::Start(id, reply)).await
    }

    /// Stops a source; it stays in the list as "stopped".
    pub async fn stop_source(&self, id: SourceId) -> anyhow::Result<()> {
        self.call(|reply| Command::Stop(id, reply)).await
    }

    /// Changes a source's settings and restarts it (unless it's stopped).
    /// The test window's source has none: that's an error. So is changing
    /// which token a source uses (a tip source's account or name, or the
    /// kind of source), a `SetupError`: the token is stored under it, so
    /// the old one would stay behind unused (remove the source and add it
    /// again instead).
    pub async fn update_source(&self, id: SourceId, config: SourceConfig) -> anyhow::Result<()> {
        self.call(|reply| Command::Update(id, config, reply)).await
    }

    /// The current settings. A `watch` receiver always holds the latest
    /// value; `changed().await` waits for the next change.
    pub fn settings(&self) -> watch::Receiver<Settings> {
        self.settings.clone()
    }

    /// Changes settings: `change` edits the current ones, and the engine
    /// applies whatever changed (overlays reload for a new theme or chat
    /// direction, YouTube sources restart for new YouTube settings, …) and
    /// saves them. When the returned future finishes, `settings()` has the
    /// result.
    ///
    /// A closure rather than the new settings: it runs on the newest
    /// settings inside the engine, so a window can't undo another one's
    /// change by sending back an older copy. Change only what you mean to.
    ///
    /// Not an `async fn`: the change is sent right away, when this is
    /// called, not when the future is first awaited. So a change made just
    /// before the app quits (the settings window's last edit) still reaches
    /// the engine, which handles it before shutting down. (`use<C>`: the
    /// future doesn't borrow `self`, so it can outlive this handle.)
    pub fn edit_settings<C>(&self, change: C) -> impl Future<Output = anyhow::Result<()>> + use<C>
    where
        C: FnOnce(&mut Settings) + Send + 'static,
    {
        self.call(|reply| Command::EditSettings(Box::new(change), reply))
    }

    /// Makes connected overlays reload, e.g. after editing the theme files.
    pub fn reload_overlays(&self) {
        self.controls.reload_overlays();
    }

    /// The streamer's answer to a site waiting in `Status::api_requests`.
    /// "Allow" lets it in now and adds it to the settings' allowed sites;
    /// "deny" refuses it until the engine restarts.
    pub async fn answer_api_request(&self, origin: &str, allow: bool) -> anyhow::Result<()> {
        let origin = origin.to_string();
        self.call(|reply| Command::AnswerApiRequest {
            origin,
            allow,
            reply,
        })
        .await
    }

    /// The live status. A `watch` receiver always holds the latest value;
    /// `changed().await` waits for the next update.
    pub fn status(&self) -> watch::Receiver<Status> {
        self.status.clone()
    }

    /// Sends a command with a fresh reply channel, and returns a future for
    /// the answer. `make` builds the command around the reply sender. The
    /// command goes out right away, not when the future is first awaited
    /// (see `edit_settings`), unless 32 commands are already waiting: then
    /// it's sent once the future gets its turn.
    fn call<T, M>(&self, make: M) -> impl Future<Output = anyhow::Result<T>> + use<T, M>
    where
        M: FnOnce(Reply<T>) -> Command,
    {
        let shut_down = || anyhow!("the engine has shut down");
        let (reply, answer) = oneshot::channel();
        let later = match self.commands.try_send(make(reply)) {
            Ok(()) => Ok(None),
            Err(mpsc::error::TrySendError::Full(command)) => {
                Ok(Some((self.commands.clone(), command)))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(shut_down()),
        };
        async move {
            if let Some((commands, command)) = later? {
                commands.send(command).await.map_err(|_| shut_down())?;
            }
            answer.await.map_err(|_| shut_down())?
        }
    }
}

pub struct Engine {
    handle: EngineHandle,
    hub: Arc<Hub>,
    addr: SocketAddr,
    shutdown: CancellationToken,
    // A JoinSet aborts all its tasks when dropped, so even an Engine that is
    // dropped without `shutdown()` doesn't leave tasks running.
    tasks: JoinSet<()>,
}

impl Engine {
    pub async fn start(config: EngineConfig) -> anyhow::Result<Self> {
        let youtube = config.settings.youtube.clone();
        let emotes = config.settings.emotes.clone();
        let emoji_cache = config.emoji_cache_dir.clone();
        let secrets = config.secrets.clone();
        // RPlay test builds: the raw chat capture goes next to
        // `config.toml`, like the log. Headless mode leaves that folder
        // alone (no `save_to`), so it captures nothing.
        #[cfg(feature = "rplay-capture")]
        let rplay_capture = config
            .save_to
            .as_deref()
            .and_then(std::path::Path::parent)
            .map(std::path::Path::to_path_buf);
        Self::start_with(config, |tips, emote_registry| {
            let factory =
                Production::new(youtube, emotes, emoji_cache, secrets, tips, emote_registry);
            #[cfg(feature = "rplay-capture")]
            let factory = factory.capturing_rplay(rplay_capture);
            factory
        })
        .await
    }

    /// `start` with any source factory; tests use scripted sources.
    /// `factory` builds it from the tip settings' channel and the 7TV emote
    /// registry, which only exist in here: the tip sources (through the
    /// factory) and the reactor's amount rules read the same one. An `FnOnce`
    /// closure, called once: it can move what it captured (`start`'s settings)
    /// into the factory instead of copying it.
    async fn start_with<F: SourceFactory>(
        config: EngineConfig,
        factory: impl FnOnce(watch::Receiver<TipSettings>, Arc<EmoteRegistry>) -> F,
    ) -> anyhow::Result<Self> {
        let server = &config.settings.server;
        let overlay = &config.settings.profile.overlay;
        // Localhost only: nothing else on the network can reach it. Bound
        // first: if the port is taken, fail before anything else runs.
        let bind = SocketAddr::from((Ipv4Addr::LOCALHOST, server.port));
        let listener = TcpListener::bind(bind)
            .await
            .with_context(|| format!("can't listen on {bind}"))?;
        let addr = listener.local_addr()?;

        let hub = Arc::new(Hub::new(server.history));
        let shutdown = CancellationToken::new();
        let mut tasks = JoinSet::new();

        // The server reads these; the actor changes them (`Controls`).
        let (overlay_tx, overlay_rx) = watch::channel(OverlayConfig {
            theme: overlay.theme_source(config.themes_dir.as_deref()),
            theme_options: overlay.theme_options.clone(),
            stagger: server.stagger(),
            newest: overlay.newest,
            hide: overlay.hide.clone(),
        });
        let (reload_tx, reload_rx) = watch::channel(0u64);
        let (api_tx, api_rx) = watch::channel(server.api);
        let origins = Arc::new(ApiOrigins::new(
            server.api_origins.clone(),
            config.ask_api_origins,
        ));
        let connections = Arc::new(Connections::default());
        // The reactor reads the rules; the actor changes them (`Controls`)
        // and shows the reactor's report in the status.
        let (reactions_tx, reactions_rx) =
            watch::channel(config.settings.profile.reactions.clone());
        // The tip settings: read by the tip sources and the reactor's
        // amount rules, changed by the actor (`Controls`).
        let (tips_tx, tips_rx) = watch::channel(config.settings.profile.tips.clone());
        let emotes = EmoteRegistry::new(config.settings.emotes.clone());
        let factory = factory(tips_rx.clone(), Arc::clone(&emotes));
        let (reaction_status_tx, reaction_status_rx) = watch::channel(Default::default());
        let state = ServerState {
            hub: hub.clone(),
            overlay: overlay_rx,
            reload: reload_rx,
            shutdown: shutdown.clone(),
            api: api_rx,
            themes_dir: config.themes_dir.clone(),
            widgets_dir: config.widgets_dir.clone(),
            fonts_dir: config.fonts_dir.clone(),
            connections: connections.clone(),
            origins: origins.clone(),
            avatars: Arc::new(Avatars::new()),
        };
        let controls = Arc::new(Controls {
            hub: hub.clone(),
            overlay: overlay_tx,
            reload: reload_tx,
            api: api_tx,
            origins,
            reactions: reactions_tx,
            tips: tips_tx,
            emotes,
            themes_dir: config.themes_dir,
        });

        let overlay_url = format!("http://{addr}/");
        let (status_tx, status_rx) = watch::channel(Status {
            overlay_url: overlay_url.clone(),
            overlays_connected: 0,
            api_clients: 0,
            widgets_connected: 0,
            api_requests: Vec::new(),
            save_error: None,
            profile: config.profile.clone(),
            profiles: Vec::new(),
            profile_switches: 0,
            converted_to_profiles: false,
            sources: Vec::new(),
            reactions: Default::default(),
            seventv: SevenTvStatus::default(),
        });
        let (settings_tx, settings_rx) = watch::channel(config.settings);
        let (commands_tx, commands_rx) = mpsc::channel(32);
        let mut actor = Actor::new(
            factory,
            settings_tx,
            controls.clone(),
            overlay_url,
            status_tx,
            connections,
            reaction_status_rx,
            Saving {
                to: config.save_to,
                profile: config.profile,
                old_layout: config.old_layout,
            },
        );
        actor.add_from_config(config.sources);
        tasks.spawn(actor.run(commands_rx, shutdown.clone()));
        tasks.spawn(async move {
            if let Err(e) = chat_server::serve(listener, state).await {
                error!("overlay server failed: {e}");
            }
        });
        // Chat reactions: one more reader of the hub. It ends at shutdown,
        // after its outputs have finished (OBS switches its timed effects
        // back off first), so `shutdown()` waits for that too.
        let (reaction_requests_tx, reaction_requests_rx) = mpsc::channel(8);
        tasks.spawn(chat_reactions::run(
            hub.clone(),
            reactions_rx,
            tips_rx,
            reaction_status_tx,
            config.secrets.clone(),
            reaction_requests_rx,
            shutdown.clone(),
        ));

        let handle = EngineHandle {
            commands: commands_tx,
            status: status_rx,
            settings: settings_rx,
            controls,
            // `start` runs on the engine's runtime: this is it.
            runtime: tokio::runtime::Handle::current(),
            reactions: reaction_requests_tx,
            secrets: config.secrets,
        };

        info!("overlay running at http://{addr}/");
        Ok(Self {
            handle,
            hub,
            addr,
            shutdown,
            tasks,
        })
    }

    pub fn handle(&self) -> EngineHandle {
        self.handle.clone()
    }

    /// The address actually bound (useful with port 0).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// For in-process consumers, e.g. a preview in the UI later.
    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    /// Stops sources and the server, and waits until everything has ended.
    pub async fn shutdown(mut self) {
        self.shutdown.cancel();
        while self.tasks.join_next().await.is_some() {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_core::{Activity, ChatEvent, ChatPlatform, ChatSource, MessageKind, Reporter};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::time::{Instant, timeout};

    const WAIT: Duration = Duration::from_secs(5);

    /// Default settings on a free port: the OS picks one, so tests can run
    /// in parallel.
    fn local() -> Settings {
        let mut settings = Settings::default();
        settings.server.port = 0;
        settings
    }

    // ---- with the real sources ----

    async fn start_demo() -> Engine {
        Engine::start(EngineConfig {
            sources: vec![SourceConfig::Demo.into()],
            settings: local(),
            ..EngineConfig::default()
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn overlay_is_served_and_shutdown_finishes_while_connected() {
        let engine = start_demo().await;
        let base = format!("http://{}", engine.addr());

        let page = reqwest::get(&base).await.unwrap().text().await.unwrap();
        assert!(page.contains("EventSource"));

        // An open overlay connection must not block shutdown.
        let _overlay = reqwest::get(format!("{base}/events")).await.unwrap();
        timeout(WAIT, engine.shutdown())
            .await
            .expect("shutdown hung");
    }

    /// A web site connecting to the API waits; the status shows it, and the
    /// answer lets its connection through.
    #[tokio::test]
    async fn sites_waiting_for_an_answer_show_in_the_status() {
        const GAME: &str = "https://game.example";
        let mut settings = local();
        settings.server.api = true;
        let engine = Engine::start(EngineConfig {
            settings,
            ask_api_origins: true,
            ..EngineConfig::default()
        })
        .await
        .unwrap();
        // The WebSocket opening request, as a page on that site sends it.
        let url = format!("http://{}/api/v1/ws", engine.addr());
        let connecting = tokio::spawn(async move {
            reqwest::Client::new()
                .get(url)
                .header("connection", "upgrade")
                .header("upgrade", "websocket")
                .header("sec-websocket-version", "13")
                .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                .header("origin", GAME)
                .send()
                .await
                .unwrap()
                .status()
        });

        let handle = engine.handle();
        wait_for(&handle, |s| s.api_requests == [GAME]).await;
        handle.answer_api_request(GAME, true).await.unwrap();
        let status = timeout(WAIT, connecting).await.unwrap().unwrap();
        assert_eq!(status, reqwest::StatusCode::SWITCHING_PROTOCOLS);
        wait_for(&handle, |s| s.api_requests.is_empty()).await;
        // Allowed for good: it's in the settings now (once, however often
        // it's allowed).
        handle.answer_api_request(GAME, true).await.unwrap();
        assert_eq!(handle.settings().borrow().server.api_origins, [GAME]);
        engine.shutdown().await;
    }

    /// A chat command from the test window reaches Warudo, and the status
    /// shows the connection and the count. A setting changed while running
    /// (pausing) applies at once.
    #[tokio::test]
    async fn chat_reactions_reach_warudo() {
        use futures_util::StreamExt;
        // A stand-in Warudo that hands every message it gets to the test.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (got_tx, mut got) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(frame)) = ws.next().await {
                if let Ok(text) = frame.into_text() {
                    let _ = got_tx.send(text.to_string());
                }
            }
        });

        let mut settings = local();
        settings.profile.reactions.warudo.url = url;
        settings.profile.reactions.rules.push(Rule {
            name: "bonk".into(),
            enabled: true,
            trigger: Trigger::Command {
                command: "!bonk".into(),
            },
            guards: Guards::default(),
            action: Action::Warudo {
                action: "throw_item".into(),
            },
        });
        let engine = Engine::start(EngineConfig {
            settings,
            ..EngineConfig::default()
        })
        .await
        .unwrap();
        let handle = engine.handle();
        let status = wait_for(&handle, |s| {
            s.reactions
                .outputs
                .first()
                .is_some_and(|o| Health::from(&o.state) == Health::Ok)
        })
        .await;
        assert_eq!(status.reactions.outputs[0].target, Target::Warudo);
        assert_eq!(status.reactions.outputs[0].summary(), "connected");

        let (_id, input) = handle.add_manual_source().await.unwrap();
        let mut msg = chat_core::demo::sample_messages(0).remove(0);
        msg.id = "manual-1".into(); // the test window's, not a demo message
        msg.text = "!bonk".into();
        input.send(ChatEvent::Message(msg.clone())).await.unwrap();
        let sent = timeout(WAIT, got.recv()).await.unwrap().unwrap();
        assert_eq!(sent, r#"{"action":"throw_item"}"#);
        let fired = |s: &Status| {
            s.reactions
                .rules
                .iter()
                .map(|r| r.fired)
                .collect::<Vec<_>>()
        };
        wait_for(&handle, |s| fired(s) == [1]).await;

        handle
            .edit_settings(|s| s.profile.reactions.paused = true)
            .await
            .unwrap();
        msg.id = "manual-2".into();
        input.send(ChatEvent::Message(msg)).await.unwrap();
        // Give a wrongly sent reaction time to arrive.
        assert!(
            timeout(Duration::from_millis(300), got.recv())
                .await
                .is_err()
        );
        assert_eq!(fired(&handle.status().borrow()), [1]);

        // Paused, a test still fires (and isn't counted).
        handle.test_reaction("bonk").await.unwrap();
        let sent = timeout(WAIT, got.recv()).await.unwrap().unwrap();
        assert_eq!(sent, r#"{"action":"throw_item"}"#);
        assert_eq!(fired(&handle.status().borrow()), [1]);

        // Settings that `config.toml` couldn't load are refused, not saved.
        let duplicate = handle
            .edit_settings(|s| {
                s.profile
                    .reactions
                    .rules
                    .push(s.profile.reactions.rules[0].clone())
            })
            .await;
        assert!(duplicate.is_err());
        assert_eq!(handle.settings().borrow().profile.reactions.rules.len(), 1);
        engine.shutdown().await;
    }

    /// An amount rule counts a Super Chat only in the tip currency, and a
    /// new currency set while running reaches the reactor for the next
    /// message.
    #[tokio::test]
    async fn a_new_tip_currency_reaches_amount_rules() {
        use futures_util::StreamExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (got_tx, mut got) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(frame)) = ws.next().await {
                if let Ok(text) = frame.into_text() {
                    let _ = got_tx.send(text.to_string());
                }
            }
        });
        let mut settings = local();
        settings.profile.reactions.warudo.url = url;
        settings.profile.reactions.rules.push(Rule {
            name: "nice".into(),
            enabled: true,
            trigger: Trigger::PaidAmount {
                amount: chat_core::tiers::Amount::whole(69),
                compare: Compare::Exactly,
            },
            guards: Guards::default(),
            action: Action::Warudo {
                action: "nice".into(),
            },
        });
        let engine = Engine::start(EngineConfig {
            settings,
            ..EngineConfig::default()
        })
        .await
        .unwrap();
        let handle = engine.handle();
        wait_for(&handle, |s| {
            s.reactions
                .outputs
                .first()
                .is_some_and(|o| Health::from(&o.state) == Health::Ok)
        })
        .await;
        let (_id, input) = handle.add_manual_source().await.unwrap();
        let super_chat = |id: &str| {
            let mut msg = chat_core::demo::sample_messages(0).remove(0);
            msg.id = id.into();
            msg.platform = ChatPlatform::YouTube;
            msg.kind = MessageKind::Donation {
                amount: "€69.00".into(),
                tier: Some(6),
                value: Some(69.0),
                currency: Some("EUR".into()),
            };
            ChatEvent::Message(msg)
        };

        // No tip currency yet: a Super Chat's euros aren't compared.
        input.send(super_chat("manual-1")).await.unwrap();
        assert!(
            timeout(Duration::from_millis(300), got.recv())
                .await
                .is_err()
        );
        handle
            .edit_settings(|s| s.profile.tips.currency = "EUR".into())
            .await
            .unwrap();
        input.send(super_chat("manual-2")).await.unwrap();
        let sent = timeout(WAIT, got.recv()).await.unwrap().unwrap();
        assert_eq!(sent, r#"{"action":"nice"}"#);
        engine.shutdown().await;
    }

    // ---- with scripted sources ----

    /// Builds sources from a script in the Twitch channel name, e.g.
    /// `"fail-then-run:2"`, and counts builds per script.
    #[derive(Default)]
    struct Scripted {
        builds: Mutex<HashMap<String, usize>>,
    }

    enum Behaviour {
        /// Report `Receiving`, send this many messages, then run forever.
        Run(usize),
        /// Run this long, then fail.
        FailAfter(Duration),
        Panic,
    }

    impl ChatSource for Behaviour {
        async fn run(
            self,
            tx: tokio::sync::mpsc::Sender<ChatEvent>,
            activity: Reporter,
        ) -> anyhow::Result<()> {
            match self {
                Behaviour::Run(n) => {
                    activity.set(Activity::Receiving);
                    for msg in chat_core::demo::sample_messages(0).into_iter().take(n) {
                        tx.send(ChatEvent::Message(msg)).await?;
                    }
                    std::future::pending().await
                }
                Behaviour::FailAfter(after) => {
                    activity.set(Activity::Receiving);
                    tokio::time::sleep(after).await;
                    anyhow::bail!("connection lost")
                }
                Behaviour::Panic => panic!("oops"),
            }
        }
    }

    impl Scripted {
        fn builds(&self, script: &str) -> usize {
            self.builds
                .lock()
                .unwrap()
                .get(script)
                .copied()
                .unwrap_or(0)
        }
    }

    impl SourceFactory for Arc<Scripted> {
        type Source = Behaviour;

        async fn build(&self, config: &SourceConfig) -> anyhow::Result<Behaviour> {
            // YouTube configs stand for a source that just runs; counted
            // under "youtube".
            if let SourceConfig::YouTube { .. } = config {
                *self
                    .builds
                    .lock()
                    .unwrap()
                    .entry("youtube".into())
                    .or_default() += 1;
                return Ok(Behaviour::Run(0));
            }
            let SourceConfig::Twitch { channel: script } = config else {
                anyhow::bail!("scripted sources are Twitch or YouTube configs");
            };
            let build = {
                let mut builds = self.builds.lock().unwrap();
                let count = builds.entry(script.clone()).or_default();
                *count += 1;
                *count
            };
            let (name, arg) = script.split_once(':').unwrap_or((script, "0"));
            let arg: u64 = arg.parse().unwrap();
            match name {
                "fail-then-run" if build <= arg as usize => anyhow::bail!("not live yet"),
                "fail-then-run" | "emit" => Ok(Behaviour::Run(arg as usize)),
                "fail-after" => Ok(Behaviour::FailAfter(Duration::from_secs(arg))),
                "setup" => Err(SetupError("no channel set".into()).into()),
                "login" => Err(anyhow::Error::new(chat_youtube::oauth::LoginRequired::new(
                    "not logged in yet",
                ))
                .context("building the YouTube source")),
                "panic" => Ok(Behaviour::Panic),
                _ => panic!("unknown script {script}"),
            }
        }
    }

    fn script(s: &str) -> SourceConfig {
        SourceConfig::Twitch { channel: s.into() }
    }

    async fn start_scripted(sources: &[&str]) -> (Engine, Arc<Scripted>) {
        let factory = Arc::new(Scripted::default());
        let engine = Engine::start_with(
            EngineConfig {
                sources: sources.iter().map(|s| script(s).into()).collect(),
                settings: local(),
                ..EngineConfig::default()
            },
            |_, _| factory.clone(),
        )
        .await
        .unwrap();
        (engine, factory)
    }

    /// Waits until the status matches `condition`. With the paused clock,
    /// waiting for "the 3rd attempt" takes no real time.
    async fn wait_for(handle: &EngineHandle, condition: impl Fn(&Status) -> bool) -> Status {
        let mut status = handle.status();
        // Returning this directly only compiles since edition 2024: the
        // temporary borrow from `wait_for` is now dropped before `status`.
        status.wait_for(|s| condition(s)).await.unwrap().clone()
    }

    fn state(status: &Status) -> &SourceState {
        &status.sources[0].state
    }

    #[tokio::test(start_paused = true)]
    async fn failed_source_is_retried_with_growing_waits() {
        let started = Instant::now();
        let (engine, factory) = start_scripted(&["fail-then-run:2"]).await;
        let handle = engine.handle();

        // Build 1 fails → retry after 2 s → build 2 fails → retry after 4 s.
        let s = wait_for(&handle, |s| {
            matches!(state(s), SourceState::Retrying { attempt: 2, .. })
        })
        .await;
        assert_eq!(s.sources[0].health(), Health::Warning);
        assert!(s.sources[0].summary().contains("not live yet"));

        // Build 3 succeeds, 2 s + 4 s after the start.
        let s = wait_for(&handle, |s| {
            *state(s) == SourceState::Running(Activity::Receiving)
        })
        .await;
        assert_eq!(s.sources[0].health(), Health::Ok);
        assert_eq!(factory.builds("fail-then-run:2"), 3);
        assert_eq!(started.elapsed().as_secs(), 6);
        engine.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn attempts_start_over_after_a_stable_run() {
        let (engine, factory) = start_scripted(&["fail-after:120"]).await;
        let handle = engine.handle();
        // Ran 120 s (longer than a minute) before failing each time: always
        // the first attempt again, i.e. a 2 s wait, never more.
        wait_for(&handle, |_| factory.builds("fail-after:120") >= 3).await;
        let s = wait_for(&handle, |s| {
            matches!(state(s), SourceState::Retrying { .. })
        })
        .await;
        assert!(
            matches!(state(&s), SourceState::Retrying { attempt: 1, .. }),
            "{s:?}"
        );
        engine.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn needs_attention_is_not_retried() {
        let (engine, factory) = start_scripted(&["setup", "login"]).await;
        let handle = engine.handle();
        let s = wait_for(&handle, |s| {
            s.sources
                .iter()
                .all(|src| matches!(src.state, SourceState::NeedsAttention { .. }))
        })
        .await;
        assert_eq!(s.overall(), Health::Error);
        assert!(
            s.sources[1].summary().contains("login required"),
            "{}",
            s.sources[1].summary()
        );

        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(factory.builds("setup"), 1, "not rebuilt");
        assert_eq!(factory.builds("login"), 1, "not rebuilt");
        engine.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_source_is_retried() {
        let (engine, _) = start_scripted(&["panic"]).await;
        let s = wait_for(&engine.handle(), |s| {
            matches!(state(s), SourceState::Retrying { .. })
        })
        .await;
        assert!(
            s.sources[0].summary().contains("crashed"),
            "{}",
            s.sources[0].summary()
        );
        engine.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_cancels_a_pending_retry() {
        let (engine, factory) = start_scripted(&["fail-then-run:99"]).await;
        let handle = engine.handle();
        let s = wait_for(&handle, |s| {
            matches!(state(s), SourceState::Retrying { .. })
        })
        .await;
        handle.stop_source(s.sources[0].id).await.unwrap();

        tokio::time::sleep(Duration::from_secs(600)).await;
        let s = handle.status().borrow().clone();
        assert_eq!(*state(&s), SourceState::Stopped);
        assert_eq!(s.sources[0].health(), Health::Off);
        assert_eq!(
            factory.builds("fail-then-run:99"),
            1,
            "the retry timer was ignored"
        );

        handle.start_source(s.sources[0].id).await.unwrap();
        wait_for(&handle, |_| factory.builds("fail-then-run:99") == 2).await;
        engine.shutdown().await;
    }

    /// A change reaches the running parts, and `settings()` has it as soon
    /// as `edit_settings` returns.
    #[tokio::test]
    async fn settings_changes_reach_the_running_parts() {
        let (engine, _) = start_scripted(&[]).await;
        let handle = engine.handle();
        for i in 0..3 {
            let mut msg = chat_core::demo::sample_messages(0).remove(0);
            msg.id = format!("m{i}");
            engine.hub().publish(ChatEvent::Message(msg));
        }
        handle
            .edit_settings(|s| {
                s.server.history = 1;
                s.profile.overlay.newest = Newest::Top;
                s.profile.overlay.theme = Some("minimal".into());
            })
            .await
            .unwrap();
        assert_eq!(handle.settings().borrow().server.history, 1);
        let (history, _) = engine.hub().subscribe();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].id, "m2", "the newest one stays");

        // The direction lands in the overlay page, the theme in its CSS.
        let get = |path: &str| {
            let url = format!("http://{}{path}", engine.addr());
            async move { reqwest::get(url).await.unwrap().text().await.unwrap() }
        };
        assert!(get("/").await.contains(r#"data-newest="top""#));
        assert_eq!(get("/theme/overlay.css").await, Builtin::Minimal.css());
        engine.shutdown().await;
    }

    /// Two windows changing different settings at the same moment: both
    /// changes stick, since each runs on the settings the other one left.
    #[tokio::test(start_paused = true)]
    async fn changes_from_different_places_both_stick() {
        let (engine, _) = start_scripted(&[]).await;
        let (a, b) = (engine.handle(), engine.handle());
        let (first, second) = tokio::join!(
            a.edit_settings(|s| s.server.history = 5),
            b.edit_settings(|s| s.profile.overlay.newest = Newest::Top),
        );
        first.unwrap();
        second.unwrap();
        let settings = a.settings().borrow().clone();
        assert_eq!(settings.server.history, 5);
        assert_eq!(settings.profile.overlay.newest, Newest::Top);
        engine.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn update_restarts_with_the_new_config() {
        let (engine, factory) = start_scripted(&["setup"]).await;
        let handle = engine.handle();
        let s = wait_for(&handle, |s| {
            matches!(state(s), SourceState::NeedsAttention { .. })
        })
        .await;
        let id = s.sources[0].id;

        // Fixing the settings brings it back, without waiting for a retry.
        handle.update_source(id, script("emit:1")).await.unwrap();
        let s = wait_for(&handle, |s| s.sources[0].messages == 1).await;
        assert_eq!(s.sources[0].config, Some(script("emit:1")));
        assert_eq!(factory.builds("emit:1"), 1);
        engine.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn new_youtube_settings_or_login_restart_running_youtube_sources() {
        let factory = Arc::new(Scripted::default());
        let engine = Engine::start_with(
            EngineConfig {
                sources: vec![
                    SourceConfig::YouTube {
                        video_id: None,
                        account: None,
                    }
                    .into(),
                    SourceConfig::YouTube {
                        video_id: Some("off".into()),
                        account: None,
                    }
                    .into(),
                    script("emit:0").into(),
                ],
                settings: local(),
                ..EngineConfig::default()
            },
            |_, _| factory.clone(),
        )
        .await
        .unwrap();
        let handle = engine.handle();
        let s = wait_for(&handle, |_| factory.builds("youtube") == 2).await;
        handle.stop_source(s.sources[1].id).await.unwrap();

        handle
            .edit_settings(|s| s.youtube.api_key = Some("key".into()))
            .await
            .unwrap();
        wait_for(&handle, |_| factory.builds("youtube") == 3).await;
        // Settings that don't concern YouTube leave it alone.
        handle
            .edit_settings(|s| s.server.history = 5)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(
            factory.builds("youtube"),
            3,
            "the stopped one stays stopped, the others restart once"
        );
        assert_eq!(factory.builds("emit:0"), 1, "other sources aren't touched");

        // A login made (or removed) restarts them too...
        let saved = handle.youtube_logins_changed(|_| {}).await.unwrap();
        assert!(!saved, "this engine saves nothing");
        wait_for(&handle, |_| factory.builds("youtube") == 4).await;
        // ...once, also when it changes the settings (a new channel).
        handle
            .youtube_logins_changed(|youtube| {
                youtube.connect(YouTubeChannel {
                    channel_id: "UC_second".into(),
                    name: "your_second_channel".into(),
                })
            })
            .await
            .unwrap();
        wait_for(&handle, |_| factory.builds("youtube") == 5).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(factory.builds("youtube"), 5, "one restart per login");
        assert_eq!(handle.settings().borrow().youtube.accounts.len(), 1);

        // Re-importing over the same emoji file still restarts YouTube sources.
        let file = PathBuf::from("youtube-emojis.json");
        handle.use_youtube_emojis(file.clone()).await.unwrap();
        wait_for(&handle, |_| factory.builds("youtube") == 6).await;
        handle.use_youtube_emojis(file).await.unwrap();
        wait_for(&handle, |_| factory.builds("youtube") == 7).await;
        engine.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn manual_source_forwards_until_its_input_is_dropped() {
        let (engine, _) = start_scripted(&[]).await;
        let handle = engine.handle();
        let (_, mut hub) = engine.hub().subscribe();

        let (id, input) = handle.add_manual_source().await.unwrap();
        let s = wait_for(&handle, |s| {
            s.source(id).is_some_and(|s| s.health() == Health::Ok)
        })
        .await;
        assert_eq!(s.source(id).unwrap().label, "Test messages");
        assert_eq!(s.source(id).unwrap().config, None, "it has no settings");
        assert!(
            handle.update_source(id, SourceConfig::Demo).await.is_err(),
            "so there are none to change"
        );

        let msg = chat_core::demo::sample_messages(0).remove(0);
        input.send(ChatEvent::Message(msg.clone())).await.unwrap();
        match hub.recv().await.unwrap() {
            ChatEvent::Message(m) => assert_eq!(m.id, msg.id),
            other => panic!("expected the message, got {other:?}"),
        }
        wait_for(&handle, |s| s.source(id).unwrap().messages == 1).await;

        // Stopping and starting again re-attaches to the same input.
        handle.stop_source(id).await.unwrap();
        handle.start_source(id).await.unwrap();
        wait_for(&handle, |s| {
            matches!(s.source(id).unwrap().state, SourceState::Running(_))
        })
        .await;
        input.send(ChatEvent::Message(msg)).await.unwrap();
        wait_for(&handle, |s| s.source(id).unwrap().messages == 2).await;

        drop(input); // the window closed
        wait_for(&handle, |s| {
            s.source(id).unwrap().state == SourceState::Finished
        })
        .await;
        engine.shutdown().await;
    }

    // ---- saving config.toml ----

    /// Where a test's `config.toml` goes, in a fresh folder.
    fn temp_config(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("chat-engine-save-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("config.toml")
    }

    /// Changes to the settings and the sources are saved: the sources in
    /// the order they were added, each with its on/off switch. The test
    /// window's source has no settings and isn't saved. Starting saves
    /// nothing (a file nobody changed keeps its comments).
    #[tokio::test(start_paused = true)]
    async fn changes_are_saved_with_the_sources() {
        let path = temp_config("changes");
        let switched_off = SourceEntry {
            config: script("fail-then-run:99"),
            enabled: false,
        };
        let engine = Engine::start_with(
            EngineConfig {
                settings: local(),
                sources: vec![script("emit:0").into(), switched_off.clone()],
                save_to: Some(path.clone()),
                ..EngineConfig::default()
            },
            |_, _| Arc::new(Scripted::default()),
        )
        .await
        .unwrap();
        let handle = engine.handle();
        let s = wait_for(&handle, |s| s.sources.len() == 2).await;
        assert!(!path.exists(), "nothing changed, nothing written");

        let saved = || ConfigFile::load(&path, None).unwrap();
        handle
            .edit_settings(|s| s.profile.overlay.newest = Newest::Top)
            .await
            .unwrap();
        assert_eq!(saved().profile.overlay.newest, Newest::Top);
        assert_eq!(
            saved().profile.sources,
            [script("emit:0").into(), switched_off]
        );

        // Switched off and on: remembered.
        let (first, second) = (s.sources[0].id, s.sources[1].id);
        handle.stop_source(first).await.unwrap();
        handle.start_source(second).await.unwrap();
        let switches: Vec<bool> = saved().profile.sources.iter().map(|e| e.enabled).collect();
        assert_eq!(switches, [false, true], "on, even while it's failing");

        // Added at the end, removed, changed; the test window's never.
        let added = handle.add_source(script("emit:1")).await.unwrap();
        handle.remove_source(first).await.unwrap();
        handle.update_source(added, script("emit:2")).await.unwrap();
        let (_manual, _input) = handle.add_manual_source().await.unwrap();
        let configs: Vec<SourceConfig> = saved()
            .profile
            .sources
            .into_iter()
            .map(|e| e.config)
            .collect();
        assert_eq!(configs, [script("fail-then-run:99"), script("emit:2")]);

        engine.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// Saving can fail (here: a folder is where the file should go). The
    /// status says so, until a save works again.
    #[tokio::test]
    async fn a_failed_save_shows_in_the_status() {
        let path = temp_config("failed");
        std::fs::create_dir_all(&path).unwrap();
        let engine = Engine::start(EngineConfig {
            settings: local(),
            save_to: Some(path.clone()),
            ..EngineConfig::default()
        })
        .await
        .unwrap();
        let handle = engine.handle();

        handle
            .edit_settings(|s| s.server.history = 5)
            .await
            .unwrap();
        let status = wait_for(&handle, |s| s.save_error.is_some()).await;
        let error = status.save_error.unwrap();
        assert!(error.contains("config.toml"), "names the file: {error}");
        assert_eq!(
            handle.settings().borrow().server.history,
            5,
            "applied anyway"
        );

        std::fs::remove_dir(&path).unwrap();
        handle
            .edit_settings(|s| s.server.history = 6)
            .await
            .unwrap();
        wait_for(&handle, |s| s.save_error.is_none()).await;
        assert_eq!(
            ConfigFile::load(&path, None).unwrap().config.server.history,
            6
        );

        engine.shutdown().await;
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// A change sent right before the engine shuts down (the settings
    /// window's last edit, while the app quits) is still applied and saved,
    /// though nobody waited for the engine's answer.
    #[tokio::test]
    async fn a_change_sent_just_before_shutdown_is_saved() {
        let path = temp_config("shutdown");
        let engine = Engine::start(EngineConfig {
            settings: local(),
            save_to: Some(path.clone()),
            ..EngineConfig::default()
        })
        .await
        .unwrap();
        let _never_awaited = engine.handle().edit_settings(|s| s.server.history = 7);
        engine.shutdown().await;
        assert_eq!(
            ConfigFile::load(&path, None).unwrap().config.server.history,
            7
        );
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// Manual test messages enrich with 7TV emotes once `seventv` is enabled
    /// (even without an active source or `seventv_everywhere`), and tip
    /// platforms follow `seventv_everywhere`.
    #[tokio::test]
    async fn manual_messages_enrich_with_seventv_without_twitch_source() {
        let mut settings = local();
        assert!(!settings.emotes.seventv, "7TV is opt-in by default");
        assert!(!settings.emotes.seventv_everywhere);

        let engine = Engine::start(EngineConfig {
            settings: std::mem::take(&mut settings),
            ..EngineConfig::default()
        })
        .await
        .unwrap();
        let handle = engine.handle();
        let (_, mut hub) = engine.hub().subscribe();

        // Inject a global emote map so the test runs completely offline.
        let mut globals = chat_7tv::EmoteMap::default();
        globals.insert(
            "Clap".into(),
            chat_7tv::SevenTvEmote {
                url: "https://cdn.7tv.app/emote/01CLAP/2x.webp".into(),
                zero_width: false,
            },
        );
        handle.controls.emotes.set_globals(globals);

        let (_id, input) = handle.add_manual_source().await.unwrap();
        let send_text = |id: &str, platform: ChatPlatform, text: &str| {
            let mut msg = chat_core::demo::sample_messages(0).remove(0);
            msg.id = id.into();
            msg.platform = platform;
            msg.text = text.into();
            msg.emotes.clear();
            msg.kind = MessageKind::Text;
            ChatEvent::Message(msg)
        };

        // Default (7TV off): Twitch test message is not enriched.
        input
            .send(send_text("manual-1", ChatPlatform::Twitch, "Clap"))
            .await
            .unwrap();
        let ChatEvent::Message(m) = timeout(WAIT, hub.recv()).await.unwrap().unwrap() else {
            panic!("expected message");
        };
        assert!(m.emotes.is_empty());

        // Turn 7TV on (everywhere still off):
        // Twitch test message enriches immediately with globals; StreamElements does not.
        handle
            .edit_settings(|s| s.emotes.seventv = true)
            .await
            .unwrap();
        input
            .send(send_text("manual-2", ChatPlatform::Twitch, "Clap"))
            .await
            .unwrap();
        let ChatEvent::Message(m) = timeout(WAIT, hub.recv()).await.unwrap().unwrap() else {
            panic!("expected message");
        };
        assert_eq!(m.emotes.len(), 1);
        assert_eq!(m.emotes[0].code, "Clap");
        assert!(matches!(m.kind, MessageKind::EmoteOnly));

        input
            .send(send_text("manual-3", ChatPlatform::StreamElements, "Clap"))
            .await
            .unwrap();
        let ChatEvent::Message(m) = timeout(WAIT, hub.recv()).await.unwrap().unwrap() else {
            panic!("expected message");
        };
        assert!(m.emotes.is_empty());

        // Turn on everywhere: StreamElements test message enriches too.
        handle
            .edit_settings(|s| s.emotes.seventv_everywhere = true)
            .await
            .unwrap();
        input
            .send(send_text("manual-4", ChatPlatform::StreamElements, "Clap"))
            .await
            .unwrap();
        let ChatEvent::Message(m) = timeout(WAIT, hub.recv()).await.unwrap().unwrap() else {
            panic!("expected message");
        };
        assert_eq!(m.emotes.len(), 1);
        assert_eq!(m.emotes[0].code, "Clap");

        engine.shutdown().await;
    }

    /// Configured-but-disabled Twitch and YouTube sources both pool their 7TV
    /// emotes across every platform when `seventv_everywhere` is on, and
    /// removing a source clears its emotes immediately.
    #[tokio::test]
    async fn disabled_twitch_and_youtube_sources_pool_seventv_until_removed() {
        let engine = Engine::start(EngineConfig {
            settings: local(),
            ..EngineConfig::default()
        })
        .await
        .unwrap();
        let handle = engine.handle();
        let (_, mut hub) = engine.hub().subscribe();

        let twitch_id = handle
            .add_stopped_source(SourceConfig::Twitch {
                channel: "your_channel".into(),
            })
            .await
            .unwrap();
        let youtube_id = handle
            .add_stopped_source(SourceConfig::YouTube {
                video_id: None,
                account: Some("UC_your_channel".into()),
            })
            .await
            .unwrap();

        // Pre-populate globals and both disabled channels offline before
        // enabling 7TV so the actor's sync keeps them without touching the
        // network.
        handle
            .controls
            .emotes
            .set_globals(chat_7tv::EmoteMap::default());
        let mut twitch_emotes = chat_7tv::EmoteMap::default();
        twitch_emotes.insert(
            "catJAM".into(),
            chat_7tv::SevenTvEmote {
                url: "https://cdn.7tv.app/emote/01CAT/2x.webp".into(),
                zero_width: false,
            },
        );
        handle
            .controls
            .emotes
            .set_background_twitch("your_channel", twitch_emotes);
        let mut yt_emotes = chat_7tv::EmoteMap::default();
        yt_emotes.insert(
            "ytJam".into(),
            chat_7tv::SevenTvEmote {
                url: "https://cdn.7tv.app/emote/01YT/2x.webp".into(),
                zero_width: false,
            },
        );
        handle
            .controls
            .emotes
            .set_background_youtube("UC_your_channel", yt_emotes);

        handle
            .edit_settings(|s| {
                s.emotes.seventv = true;
                s.emotes.seventv_everywhere = true;
            })
            .await
            .unwrap();

        // Status immediately reports both loaded custom channel sets.
        let status = wait_for(&handle, |s| {
            s.seventv.enabled && !s.seventv.loading && s.seventv.channels.len() == 2
        })
        .await;
        assert_eq!(status.seventv.health(), Health::Ok);
        assert_eq!(status.seventv.headline(), "2 custom");
        let channel_summaries: Vec<String> = status
            .seventv
            .channels
            .iter()
            .map(SevenTvChannelStatus::summary)
            .collect();
        assert_eq!(
            channel_summaries,
            [
                "Twitch: your_channel — 1 custom",
                "YouTube: channel UC_your_channel — 1 custom",
            ]
        );

        let (_manual_id, input) = handle.add_manual_source().await.unwrap();
        let make_msg = |id: &str, platform: ChatPlatform, text: &str| {
            let mut msg = chat_core::demo::sample_messages(0).remove(0);
            msg.id = id.into();
            msg.platform = platform;
            msg.text = text.into();
            msg.emotes.clear();
            msg.kind = MessageKind::Text;
            ChatEvent::Message(msg)
        };

        // Twitch gets YouTube's emote, YouTube gets Twitch's, tips get both.
        input
            .send(make_msg(
                "manual-all-1",
                ChatPlatform::StreamElements,
                "catJAM ytJam",
            ))
            .await
            .unwrap();
        let ChatEvent::Message(m) = timeout(WAIT, hub.recv()).await.unwrap().unwrap() else {
            panic!("expected message");
        };
        let codes: Vec<&str> = m.emotes.iter().map(|e| e.code.as_str()).collect();
        assert_eq!(codes, ["catJAM", "ytJam"]);

        // Removing the disabled Twitch source clears only Twitch's emote;
        // YouTube's stays.
        handle.remove_source(twitch_id).await.unwrap();
        input
            .send(make_msg(
                "manual-all-2",
                ChatPlatform::StreamElements,
                "catJAM ytJam",
            ))
            .await
            .unwrap();
        let ChatEvent::Message(m) = timeout(WAIT, hub.recv()).await.unwrap().unwrap() else {
            panic!("expected message");
        };
        let codes: Vec<&str> = m.emotes.iter().map(|e| e.code.as_str()).collect();
        assert_eq!(codes, ["ytJam"]);

        // Removing the disabled YouTube source clears YouTube's emote too.
        handle.remove_source(youtube_id).await.unwrap();
        input
            .send(make_msg(
                "manual-all-3",
                ChatPlatform::StreamElements,
                "catJAM ytJam",
            ))
            .await
            .unwrap();
        let ChatEvent::Message(m) = timeout(WAIT, hub.recv()).await.unwrap().unwrap() else {
            panic!("expected message");
        };
        assert!(m.emotes.is_empty());

        engine.shutdown().await;
    }
}
