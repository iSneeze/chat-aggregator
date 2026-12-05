//! Engine-level 7TV emote registry.
//!
//! Holds loaded 7TV emotes from every configured Twitch and YouTube channel:
//! 1. **Global emotes** (`api.7tv.app/v3/emote-sets/global`), fetched once in
//!    the background while `emotes.seventv` is on and cleared when switched off.
//! 2. **Active Twitch & YouTube channel sets**, registered by running sources
//!    through [`EmoteRegistry::twitch_sink`] and [`EmoteRegistry::youtube_sink`].
//! 3. **Background Twitch & YouTube channel sets**, synced by the actor via
//!    [`EmoteRegistry::sync_background_channels`] for disabled Twitch sources
//!    and configured YouTube channels (fetched without opening IRC or spending
//!    YouTube API quota).
//!
//! When `emotes.seventv_everywhere` is on, all loaded custom sets and globals
//! are applied across every platform (Twitch, YouTube, Picarto, RPlay, tips,
//! and test messages), deduplicated by emote code with each message's own
//! native and platform emotes keeping precedence.
//!
//! Dropping a source or removing a configured channel drops its sink and
//! removes its emotes automatically, so stopped sources or profile switches
//! never leak stale emotes.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use chat_7tv::{EmoteMap, Platform as SevenTvPlatform, SevenTvSink};
use chat_core::{ChatEvent, ChatMessage, ChatPlatform};
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};

use crate::config::SourceConfig;
use crate::config_file::EmoteSettings;
use crate::status::{SevenTvChannelStatus, SevenTvStatus};

/// Backoff delays before each attempt to load 7TV emotes in the background.
const FETCH_DELAYS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_secs(10),
    Duration::from_secs(60),
];

/// Shared registry of 7TV global and channel emotes used to enrich
/// cross-platform and test messages.
pub(crate) struct EmoteRegistry {
    seventv: AtomicBool,
    everywhere: AtomicBool,
    globals: RwLock<EmoteMap>,
    global_fetch: Mutex<GlobalFetch>,
    twitch: Arc<SourcePool>,
    twitch_background: BackgroundPool,
    youtube: Arc<SourcePool>,
    youtube_background: BackgroundPool,
    /// Bumped whenever loaded sets or loading state change, waking the actor
    /// so `Status::seventv` updates in Settings right away.
    changed: watch::Sender<u64>,
}

#[derive(Default)]
struct GlobalFetch {
    /// Bumped whenever fetching starts or is cancelled so a racing task from an
    /// older generation never writes stale emotes.
    generation: u64,
    /// True once globals have been loaded for the current enabled session.
    loaded: bool,
    /// Active background fetch task; dropping it aborts the fetch.
    task: Option<AbortOnDropHandle<()>>,
}

/// Manages background 7TV fetches for configured channels (disabled Twitch
/// sources, disabled/idle YouTube sources) backed by a [`SourcePool`].
struct BackgroundPool {
    pool: Arc<SourcePool>,
    entries: Mutex<BTreeMap<String, BackgroundChannel>>,
    changed: watch::Sender<u64>,
}

struct BackgroundChannel {
    label: String,
    /// Slot ID in `pool`, so status snapshots can read this channel's map.
    slot_id: u64,
    /// True once the background fetch has settled (loaded, empty, or retries
    /// exhausted) — `false` while still fetching.
    done: Arc<AtomicBool>,
    /// Keeps this channel's slot alive in `pool` until the channel is removed,
    /// superseded, profile-switched away, or 7TV is turned off.
    _sink: SevenTvSink,
    /// In-flight background fetch; aborted automatically on drop.
    _task: Option<AbortOnDropHandle<()>>,
}

impl BackgroundPool {
    fn new(changed: watch::Sender<u64>) -> Self {
        Self {
            pool: Arc::new(SourcePool::new(changed.clone())),
            entries: Mutex::new(BTreeMap::new()),
            changed,
        }
    }

    fn clear(&self) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if !entries.is_empty() {
            entries.clear();
            bump(&self.changed);
        }
    }

    fn enrich_message(&self, msg: &mut ChatMessage) {
        self.pool.enrich_message(msg);
    }

    fn sync_with<F, Fut>(
        &self,
        enabled: bool,
        channels: &BTreeMap<String, String>,
        platform_label: &'static str,
        fetch: F,
    ) where
        F: Fn(String) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = anyhow::Result<EmoteMap>> + Send + 'static,
    {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if !enabled {
            if !entries.is_empty() {
                entries.clear();
                bump(&self.changed);
            }
            return;
        }
        let before = entries.len();
        entries.retain(|channel, _| channels.contains_key(channel));
        let mut changed = entries.len() != before;
        let runtime = tokio::runtime::Handle::try_current().ok();
        for (channel, label) in channels {
            if let Some(existing) = entries.get_mut(channel) {
                if existing.label != *label {
                    existing.label = label.clone();
                    self.pool.rename_slot(existing.slot_id, label.clone());
                    changed = true;
                }
                continue;
            }
            let (slot_id, sink) = self.pool.sink_with_id(label.clone());
            let done = Arc::new(AtomicBool::new(runtime.is_none()));
            let task = runtime.as_ref().map(|handle| {
                let channel = channel.clone();
                let sink = Arc::clone(&sink);
                let done = Arc::clone(&done);
                let notify = self.changed.clone();
                let fetch = fetch.clone();
                AbortOnDropHandle::new(handle.spawn(async move {
                    for (attempt, delay) in FETCH_DELAYS.into_iter().enumerate() {
                        if !delay.is_zero() {
                            tokio::time::sleep(delay).await;
                        }
                        match fetch(channel.clone()).await {
                            Ok(map) => {
                                done.store(true, Ordering::Release);
                                sink(map);
                                return;
                            }
                            Err(err) => {
                                warn!(
                                    platform = platform_label,
                                    channel,
                                    attempt = attempt + 1,
                                    "couldn't load 7TV emotes for configured channel: {err:#}"
                                );
                            }
                        }
                    }
                    done.store(true, Ordering::Release);
                    bump(&notify);
                }))
            });
            entries.insert(
                channel.clone(),
                BackgroundChannel {
                    label: label.clone(),
                    slot_id,
                    done,
                    _sink: sink,
                    _task: task,
                },
            );
            changed = true;
        }
        if changed {
            bump(&self.changed);
        }
    }

    /// `(label, loaded, custom_emote_count)` for every tracked background channel.
    fn status_entries(&self, globals: &EmoteMap) -> Vec<(String, bool, usize)> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .values()
            .map(|entry| {
                let loaded = entry.done.load(Ordering::Acquire);
                let custom = self.pool.slot_custom_count(entry.slot_id, globals);
                (entry.label.clone(), loaded, custom)
            })
            .collect()
    }

    #[cfg(test)]
    fn insert_for_test(&self, channel: &str, label: String, emotes: EmoteMap) {
        let (slot_id, sink) = self.pool.sink_with_id(label.clone());
        sink(emotes);
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.insert(
            channel.to_owned(),
            BackgroundChannel {
                label,
                slot_id,
                done: Arc::new(AtomicBool::new(true)),
                _sink: sink,
                _task: None,
            },
        );
        bump(&self.changed);
    }
}

impl EmoteRegistry {
    pub(crate) fn new(settings: EmoteSettings) -> Arc<Self> {
        let (changed, _) = watch::channel(0u64);
        let registry = Arc::new(Self {
            seventv: AtomicBool::new(settings.seventv),
            everywhere: AtomicBool::new(settings.seventv_everywhere),
            globals: RwLock::new(EmoteMap::default()),
            global_fetch: Mutex::new(GlobalFetch::default()),
            twitch: Arc::new(SourcePool::new(changed.clone())),
            twitch_background: BackgroundPool::new(changed.clone()),
            youtube: Arc::new(SourcePool::new(changed.clone())),
            youtube_background: BackgroundPool::new(changed.clone()),
            changed,
        });
        registry.sync_globals(settings.seventv);
        registry
    }

    /// Wakes whenever 7TV loaded sets or loading state changes.
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Snapshot of loaded 7TV global and channel sets for `Status::seventv`.
    pub(crate) fn status(&self) -> SevenTvStatus {
        if !self.seventv.load(Ordering::Acquire) {
            return SevenTvStatus::default();
        }
        let globals = self.globals.read().unwrap_or_else(|e| e.into_inner());
        let global_loading = self
            .global_fetch
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .task
            .is_some();

        // Deduplicate by channel label so a running YouTube source waiting for
        // a broadcast (not yet loaded in `youtube`) merges cleanly with its
        // already-loaded `youtube_background` entry.
        let mut by_label: BTreeMap<String, (bool, usize)> = BTreeMap::new();
        let mut record = |(label, loaded, custom): (String, bool, usize)| {
            by_label
                .entry(label)
                .and_modify(|(prev_loaded, prev_custom)| {
                    if !*prev_loaded && loaded {
                        *prev_loaded = true;
                        *prev_custom = custom;
                    } else if *prev_loaded && loaded {
                        *prev_custom = (*prev_custom).max(custom);
                    }
                })
                .or_insert((loaded, custom));
        };
        for entry in self.twitch.status_entries(&globals) {
            record(entry);
        }
        for entry in self.youtube.status_entries(&globals) {
            record(entry);
        }
        for entry in self.twitch_background.status_entries(&globals) {
            record(entry);
        }
        for entry in self.youtube_background.status_entries(&globals) {
            record(entry);
        }

        let channels: Vec<SevenTvChannelStatus> = by_label
            .into_iter()
            .map(|(label, (loaded, custom_emotes))| SevenTvChannelStatus {
                label,
                loading: !loaded,
                custom_emotes,
            })
            .collect();
        let loading = global_loading || channels.iter().any(|c| c.loading);
        SevenTvStatus {
            enabled: true,
            loading,
            globals: globals.len(),
            channels,
        }
    }

    /// Updates live 7TV flags and starts/stops background fetches to match.
    pub(crate) fn apply(self: &Arc<Self>, settings: EmoteSettings) {
        self.seventv.store(settings.seventv, Ordering::Release);
        self.everywhere
            .store(settings.seventv_everywhere, Ordering::Release);
        self.sync_globals(settings.seventv);
        if !settings.seventv {
            self.twitch_background.clear();
            self.youtube_background.clear();
        }
        bump(&self.changed);
    }

    /// Syncs background 7TV channel fetches for configured Twitch channels
    /// (disabled Twitch sources, `login -> label`) and configured YouTube
    /// channels (`channel_id -> label`, whether disabled or waiting for a
    /// broadcast).
    ///
    /// Channels no longer listed are dropped immediately (aborting any
    /// in-flight fetch and removing their emotes from the pool).
    pub(crate) fn sync_background_channels(
        &self,
        twitch_channels: &BTreeMap<String, String>,
        youtube_channels: &BTreeMap<String, String>,
    ) {
        let enabled = self.seventv.load(Ordering::Acquire);
        self.twitch_background.sync_with(
            enabled,
            twitch_channels,
            "twitch",
            |channel| async move { chat_twitch::fetch_seventv_for_channel(&channel).await },
        );
        self.youtube_background.sync_with(
            enabled,
            youtube_channels,
            "youtube",
            |channel_id| async move {
                let set =
                    chat_7tv::fetch_for_channel(SevenTvPlatform::YouTube, &channel_id).await?;
                debug!(
                    channel_id,
                    emote_set_id = ?set.emote_set_id,
                    count = set.emotes.len(),
                    "loaded 7TV emotes for configured YouTube channel"
                );
                Ok(set.emotes)
            },
        );
    }

    /// Registers one active Twitch source and returns a sink callback that
    /// updates its loaded emotes. Dropping the sink removes the source's emotes.
    pub(crate) fn twitch_sink(&self, label: String) -> SevenTvSink {
        self.twitch.sink(label)
    }

    /// Registers one active YouTube source and returns a sink callback that
    /// updates its loaded emotes. Dropping the sink removes the source's emotes.
    pub(crate) fn youtube_sink(&self, label: String) -> SevenTvSink {
        self.youtube.sink(label)
    }

    /// Enriches a message coming from a configured source.
    ///
    /// - Demo sample messages are left untouched.
    /// - When `seventv_everywhere` is off: Twitch and YouTube rely on their own
    ///   7TV sets (with cached globals as an immediate fallback on YouTube);
    ///   other platforms stay untouched.
    /// - When `seventv_everywhere` is on: every real platform (including Twitch
    ///   and YouTube) is enriched with the deduplicated pool of all configured
    ///   Twitch + YouTube channel sets and 7TV globals, while keeping the
    ///   message's own native and channel emotes at higher precedence.
    pub(crate) fn enrich_source(&self, config: &SourceConfig, event: &mut ChatEvent) {
        if !self.seventv.load(Ordering::Acquire) {
            return;
        }
        let ChatEvent::Message(msg) = event else {
            return;
        };
        let everywhere = self.everywhere.load(Ordering::Acquire);
        match config {
            SourceConfig::Demo => {}
            SourceConfig::Twitch { .. } => {
                if everywhere {
                    // Own Twitch channel already ran in `TwitchSource`; layer
                    // any other Twitch channels, then YouTube sets, then globals.
                    self.enrich_twitch(msg);
                    self.enrich_youtube(msg);
                    self.enrich_globals(msg);
                }
            }
            SourceConfig::YouTube { .. } => {
                if everywhere {
                    // Own YouTube channel already ran in `YouTubeSource`; layer
                    // any other YouTube channels, then Twitch sets.
                    self.enrich_youtube(msg);
                    self.enrich_twitch(msg);
                }
                self.enrich_globals(msg);
            }
            SourceConfig::Picarto { .. }
            | SourceConfig::Rplay { .. }
            | SourceConfig::StreamElements { .. }
            | SourceConfig::Streamlabs { .. } => {
                if everywhere {
                    self.enrich_all_custom(msg);
                    self.enrich_globals(msg);
                }
            }
        }
    }

    /// Enriches a test message sent from the UI's manual window, matching how a
    /// real message on the chosen platform behaves under the current settings.
    pub(crate) fn enrich_manual(&self, event: &mut ChatEvent) {
        if !self.seventv.load(Ordering::Acquire) {
            return;
        }
        let ChatEvent::Message(msg) = event else {
            return;
        };
        let everywhere = self.everywhere.load(Ordering::Acquire);
        match msg.platform {
            ChatPlatform::Twitch => {
                self.enrich_twitch(msg);
                if everywhere {
                    self.enrich_youtube(msg);
                }
                self.enrich_globals(msg);
            }
            ChatPlatform::YouTube => {
                self.enrich_youtube(msg);
                if everywhere {
                    self.enrich_twitch(msg);
                }
                self.enrich_globals(msg);
            }
            ChatPlatform::Picarto
            | ChatPlatform::Rplay
            | ChatPlatform::StreamElements
            | ChatPlatform::Streamlabs => {
                if everywhere {
                    self.enrich_all_custom(msg);
                    self.enrich_globals(msg);
                }
            }
        }
    }

    fn enrich_twitch(&self, msg: &mut ChatMessage) {
        // Active Twitch sources take precedence over disabled ones on collision.
        self.twitch.enrich_message(msg);
        self.twitch_background.enrich_message(msg);
    }

    fn enrich_youtube(&self, msg: &mut ChatMessage) {
        // Live YouTube broadcasts take precedence over background channel sets.
        self.youtube.enrich_message(msg);
        self.youtube_background.enrich_message(msg);
    }

    /// Enriches with all loaded channel sets across Twitch and YouTube,
    /// preferring active sources over background/disabled ones.
    fn enrich_all_custom(&self, msg: &mut ChatMessage) {
        self.twitch.enrich_message(msg);
        self.youtube.enrich_message(msg);
        self.twitch_background.enrich_message(msg);
        self.youtube_background.enrich_message(msg);
    }

    fn enrich_globals(&self, msg: &mut ChatMessage) {
        let guard = self.globals.read().unwrap_or_else(|e| e.into_inner());
        guard.enrich_message(msg);
    }

    fn sync_globals(self: &Arc<Self>, enabled: bool) {
        let mut state = self.global_fetch.lock().unwrap_or_else(|e| e.into_inner());
        if !enabled {
            state.generation += 1;
            state.loaded = false;
            state.task = None; // aborts any in-flight fetch
            let mut globals = self.globals.write().unwrap_or_else(|e| e.into_inner());
            *globals = EmoteMap::default();
            return;
        }
        if state.loaded || state.task.is_some() {
            return;
        }
        // Unit tests calling `Controls::apply` outside a Tokio runtime simply
        // skip the background network fetch.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        state.generation += 1;
        let generation = state.generation;
        let registry = Arc::clone(self);
        state.task = Some(AbortOnDropHandle::new(handle.spawn(async move {
            for (attempt, delay) in FETCH_DELAYS.into_iter().enumerate() {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                match chat_7tv::fetch_global_only().await {
                    Ok(map) => {
                        let mut state = registry
                            .global_fetch
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if state.generation == generation {
                            debug!(count = map.len(), "loaded 7TV global emotes");
                            let mut globals =
                                registry.globals.write().unwrap_or_else(|e| e.into_inner());
                            *globals = map;
                            state.loaded = true;
                            state.task = None;
                            bump(&registry.changed);
                        }
                        return;
                    }
                    Err(err) => {
                        warn!(
                            attempt = attempt + 1,
                            "couldn't load 7TV global emotes: {err:#}"
                        );
                    }
                }
            }
            let mut state = registry
                .global_fetch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if state.generation == generation {
                state.task = None;
                bump(&registry.changed);
            }
        })));
    }

    /// Injects a global emote map directly for offline tests without hitting
    /// `api.7tv.app`.
    #[cfg(test)]
    pub(crate) fn set_globals(&self, emotes: EmoteMap) {
        let mut state = self.global_fetch.lock().unwrap_or_else(|e| e.into_inner());
        state.generation += 1;
        state.loaded = true;
        state.task = None;
        let mut globals = self.globals.write().unwrap_or_else(|e| e.into_inner());
        *globals = emotes;
        bump(&self.changed);
    }

    /// Injects a background Twitch channel's emote map directly for offline
    /// tests without hitting Twitch GQL or `api.7tv.app`.
    #[cfg(test)]
    pub(crate) fn set_background_twitch(&self, channel: &str, emotes: EmoteMap) {
        self.twitch_background
            .insert_for_test(channel, format!("Twitch: {channel}"), emotes);
    }

    /// Injects a background YouTube channel's emote map directly for offline
    /// tests without hitting `api.7tv.app`.
    #[cfg(test)]
    pub(crate) fn set_background_youtube(&self, channel_id: &str, emotes: EmoteMap) {
        self.youtube_background.insert_for_test(
            channel_id,
            format!("YouTube: channel {channel_id}"),
            emotes,
        );
    }
}

fn bump(tx: &watch::Sender<u64>) {
    tx.send_modify(|n| *n = n.wrapping_add(1));
}

struct SlotEntry {
    label: String,
    loaded: bool,
    emotes: EmoteMap,
}

/// Active per-platform 7TV emote maps merged in registration order (earlier
/// sources win on code collision).
struct SourcePool {
    next_slot: AtomicU64,
    sources: Mutex<BTreeMap<u64, SlotEntry>>,
    merged: RwLock<EmoteMap>,
    changed: watch::Sender<u64>,
}

impl SourcePool {
    fn new(changed: watch::Sender<u64>) -> Self {
        Self {
            next_slot: AtomicU64::new(0),
            sources: Mutex::new(BTreeMap::new()),
            merged: RwLock::new(EmoteMap::default()),
            changed,
        }
    }

    fn sink(self: &Arc<Self>, label: String) -> SevenTvSink {
        self.sink_with_id(label).1
    }

    fn sink_with_id(self: &Arc<Self>, label: String) -> (u64, SevenTvSink) {
        let id = self.next_slot.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut sources = self.sources.lock().unwrap_or_else(|e| e.into_inner());
            sources.insert(
                id,
                SlotEntry {
                    label,
                    loaded: false,
                    emotes: EmoteMap::default(),
                },
            );
        }
        bump(&self.changed);
        let slot = SourceSlot {
            pool: Arc::clone(self),
            id,
        };
        (id, Arc::new(move |emotes| slot.update(emotes)))
    }

    fn rename_slot(&self, id: u64, label: String) {
        let mut sources = self.sources.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = sources.get_mut(&id) {
            entry.label = label;
        }
    }

    fn slot_custom_count(&self, id: u64, globals: &EmoteMap) -> usize {
        let sources = self.sources.lock().unwrap_or_else(|e| e.into_inner());
        sources
            .get(&id)
            .map_or(0, |entry| entry.emotes.count_diff(globals))
    }

    fn status_entries(&self, globals: &EmoteMap) -> Vec<(String, bool, usize)> {
        let sources = self.sources.lock().unwrap_or_else(|e| e.into_inner());
        sources
            .values()
            .map(|entry| {
                (
                    entry.label.clone(),
                    entry.loaded,
                    entry.emotes.count_diff(globals),
                )
            })
            .collect()
    }

    fn enrich_message(&self, msg: &mut ChatMessage) {
        let guard = self.merged.read().unwrap_or_else(|e| e.into_inner());
        guard.enrich_message(msg);
    }

    fn set_slot(&self, id: u64, emotes: EmoteMap) {
        let mut sources = self.sources.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = sources.get_mut(&id) {
            entry.loaded = true;
            entry.emotes = emotes;
            self.rebuild_locked(&sources);
        }
        drop(sources);
        bump(&self.changed);
    }

    fn remove_slot(&self, id: u64) {
        let mut sources = self.sources.lock().unwrap_or_else(|e| e.into_inner());
        if sources.remove(&id).is_some() {
            self.rebuild_locked(&sources);
            drop(sources);
            bump(&self.changed);
        }
    }

    fn rebuild_locked(&self, sources: &BTreeMap<u64, SlotEntry>) {
        // Earlier-registered sources win on collision with later ones.
        let mut combined = EmoteMap::default();
        for entry in sources.values().rev() {
            combined = combined.merged(&entry.emotes);
        }
        let mut guard = self.merged.write().unwrap_or_else(|e| e.into_inner());
        *guard = combined;
    }
}

struct SourceSlot {
    pool: Arc<SourcePool>,
    id: u64,
}

impl SourceSlot {
    fn update(&self, emotes: EmoteMap) {
        self.pool.set_slot(self.id, emotes);
    }
}

impl Drop for SourceSlot {
    fn drop(&mut self) {
        self.pool.remove_slot(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::Health;
    use chat_7tv::SevenTvEmote;
    use chat_core::MessageKind;

    fn map_with(code: &str, url: &str) -> EmoteMap {
        let mut map = EmoteMap::default();
        map.insert(
            code.into(),
            SevenTvEmote {
                url: url.into(),
                zero_width: false,
            },
        );
        map
    }

    fn msg(platform: ChatPlatform, text: &str) -> ChatEvent {
        let mut m = chat_core::demo::sample_messages(0).remove(0);
        m.platform = platform;
        m.text = text.into();
        m.emotes.clear();
        m.kind = MessageKind::Text;
        ChatEvent::Message(m)
    }

    fn emotes_of(event: &ChatEvent) -> Vec<(&str, &str)> {
        let ChatEvent::Message(m) = event else {
            panic!("expected message");
        };
        m.emotes
            .iter()
            .map(|e| (e.code.as_str(), e.url.as_str()))
            .collect()
    }

    #[test]
    fn everywhere_pools_twitch_youtube_and_globals_across_all_platforms_without_duplicates() {
        let registry = EmoteRegistry::new(EmoteSettings {
            seventv: true,
            seventv_everywhere: false,
        });
        registry.set_globals(map_with("Clap", "https://cdn.7tv.app/emote/01CLAP/2x.webp"));
        let twitch_sink = registry.twitch_sink("Twitch: your_channel".into());
        twitch_sink(map_with(
            "catJAM",
            "https://cdn.7tv.app/emote/01TWITCH_CAT/2x.webp",
        ));
        let yt_sink = registry.youtube_sink("YouTube: MyChannel".into());
        yt_sink(map_with(
            "ytJam",
            "https://cdn.7tv.app/emote/01YT_JAM/2x.webp",
        ));

        let twitch = SourceConfig::Twitch {
            channel: "your_channel".into(),
        };
        let youtube = SourceConfig::YouTube {
            video_id: None,
            account: None,
        };
        let picarto = SourceConfig::Picarto {
            channel: "artist".into(),
        };

        // Everywhere off: platforms don't borrow each other's sets, and Picarto gets nothing.
        let mut twitch_off = msg(ChatPlatform::Twitch, "ytJam");
        registry.enrich_source(&twitch, &mut twitch_off);
        assert!(emotes_of(&twitch_off).is_empty());

        let mut yt_off = msg(ChatPlatform::YouTube, "catJAM");
        registry.enrich_source(&youtube, &mut yt_off);
        assert!(emotes_of(&yt_off).is_empty());

        let mut picarto_off = msg(ChatPlatform::Picarto, "Clap catJAM ytJam");
        registry.enrich_source(&picarto, &mut picarto_off);
        assert!(emotes_of(&picarto_off).is_empty());

        // Turn everywhere on: Twitch gets YouTube's set, YouTube gets Twitch's set,
        // Picarto gets Twitch + YouTube + globals.
        registry.apply(EmoteSettings {
            seventv: true,
            seventv_everywhere: true,
        });

        let mut twitch_on = msg(ChatPlatform::Twitch, "ytJam");
        registry.enrich_source(&twitch, &mut twitch_on);
        assert_eq!(
            emotes_of(&twitch_on),
            [("ytJam", "https://cdn.7tv.app/emote/01YT_JAM/2x.webp")]
        );

        let mut yt_on = msg(ChatPlatform::YouTube, "catJAM");
        registry.enrich_source(&youtube, &mut yt_on);
        assert_eq!(
            emotes_of(&yt_on),
            [("catJAM", "https://cdn.7tv.app/emote/01TWITCH_CAT/2x.webp")]
        );
        assert!(matches!(
            yt_on,
            ChatEvent::Message(ref m) if matches!(m.kind, MessageKind::EmoteOnly)
        ));

        let mut picarto_on = msg(ChatPlatform::Picarto, "Clap catJAM ytJam catJAM");
        registry.enrich_source(&picarto, &mut picarto_on);
        assert_eq!(
            emotes_of(&picarto_on),
            [
                ("catJAM", "https://cdn.7tv.app/emote/01TWITCH_CAT/2x.webp"),
                ("ytJam", "https://cdn.7tv.app/emote/01YT_JAM/2x.webp"),
                ("Clap", "https://cdn.7tv.app/emote/01CLAP/2x.webp"),
            ]
        );

        // Demo messages are never enriched.
        let mut demo = msg(ChatPlatform::Twitch, "Clap catJAM ytJam");
        registry.enrich_source(&SourceConfig::Demo, &mut demo);
        assert!(emotes_of(&demo).is_empty());

        // Dropping sinks removes their emotes; globals still work on Picarto.
        drop(twitch_sink);
        drop(yt_sink);
        let mut globals_only = msg(ChatPlatform::Picarto, "Clap catJAM ytJam");
        registry.enrich_source(&picarto, &mut globals_only);
        assert_eq!(
            emotes_of(&globals_only),
            [("Clap", "https://cdn.7tv.app/emote/01CLAP/2x.webp")]
        );
    }

    #[test]
    fn background_twitch_and_youtube_sources_pool_and_clear_on_sync_or_disable() {
        let registry = EmoteRegistry::new(EmoteSettings {
            seventv: true,
            seventv_everywhere: true,
        });
        registry.set_background_twitch(
            "your_channel",
            map_with("catJAM", "https://cdn.7tv.app/emote/01STOPPED_CAT/2x.webp"),
        );
        registry.set_background_youtube(
            "UC_your_channel",
            map_with("ytJam", "https://cdn.7tv.app/emote/01STOPPED_YT/2x.webp"),
        );

        let picarto = SourceConfig::Picarto {
            channel: "artist".into(),
        };

        // Both disabled Twitch and configured YouTube sets enrich Picarto.
        let mut event = msg(ChatPlatform::Picarto, "catJAM ytJam");
        registry.enrich_source(&picarto, &mut event);
        assert_eq!(
            emotes_of(&event),
            [
                ("catJAM", "https://cdn.7tv.app/emote/01STOPPED_CAT/2x.webp"),
                ("ytJam", "https://cdn.7tv.app/emote/01STOPPED_YT/2x.webp"),
            ]
        );

        // Active source takes precedence over background/disabled set on collision.
        let active_sink = registry.twitch_sink("Twitch: your_channel".into());
        active_sink(map_with(
            "catJAM",
            "https://cdn.7tv.app/emote/01ACTIVE_CAT/2x.webp",
        ));
        let mut collided = msg(ChatPlatform::Picarto, "catJAM");
        registry.enrich_source(&picarto, &mut collided);
        assert_eq!(
            emotes_of(&collided),
            [("catJAM", "https://cdn.7tv.app/emote/01ACTIVE_CAT/2x.webp")]
        );
        drop(active_sink);

        // Syncing with empty sets clears both background pools.
        registry.sync_background_channels(&BTreeMap::new(), &BTreeMap::new());
        let mut after_sync = msg(ChatPlatform::Picarto, "catJAM ytJam");
        registry.enrich_source(&picarto, &mut after_sync);
        assert!(emotes_of(&after_sync).is_empty());

        // Turning off master 7TV also clears background entries.
        registry.set_background_youtube(
            "UC_your_channel",
            map_with("ytJam", "https://cdn.7tv.app/emote/01STOPPED_YT/2x.webp"),
        );
        registry.apply(EmoteSettings::default());
        registry.apply(EmoteSettings {
            seventv: true,
            seventv_everywhere: true,
        });
        let mut after_toggle = msg(ChatPlatform::Picarto, "ytJam");
        registry.enrich_source(&picarto, &mut after_toggle);
        assert!(emotes_of(&after_toggle).is_empty());
    }

    #[test]
    fn manual_messages_follow_platform_and_everywhere_setting() {
        let registry = EmoteRegistry::new(EmoteSettings::default());
        registry.set_globals(map_with("Clap", "https://cdn.7tv.app/emote/01CLAP/2x.webp"));
        registry.set_background_twitch(
            "your_channel",
            map_with("catJAM", "https://cdn.7tv.app/emote/01TWITCH_CAT/2x.webp"),
        );
        registry.set_background_youtube(
            "UC_your_channel",
            map_with("ytJam", "https://cdn.7tv.app/emote/01YT_JAM/2x.webp"),
        );

        // 7TV off: manual messages stay untouched.
        let mut off = msg(ChatPlatform::Twitch, "Clap catJAM ytJam");
        registry.enrich_manual(&mut off);
        assert!(emotes_of(&off).is_empty());

        // 7TV on, everywhere off: Twitch gets Twitch + globals, YouTube gets YouTube + globals,
        // tips get nothing.
        registry.apply(EmoteSettings {
            seventv: true,
            seventv_everywhere: false,
        });

        let mut twitch = msg(ChatPlatform::Twitch, "Clap catJAM ytJam");
        registry.enrich_manual(&mut twitch);
        assert_eq!(
            emotes_of(&twitch),
            [
                ("catJAM", "https://cdn.7tv.app/emote/01TWITCH_CAT/2x.webp"),
                ("Clap", "https://cdn.7tv.app/emote/01CLAP/2x.webp"),
            ]
        );

        let mut yt = msg(ChatPlatform::YouTube, "Clap catJAM ytJam");
        registry.enrich_manual(&mut yt);
        assert_eq!(
            emotes_of(&yt),
            [
                ("ytJam", "https://cdn.7tv.app/emote/01YT_JAM/2x.webp"),
                ("Clap", "https://cdn.7tv.app/emote/01CLAP/2x.webp"),
            ]
        );

        let mut tip_off = msg(ChatPlatform::StreamElements, "Clap catJAM ytJam");
        registry.enrich_manual(&mut tip_off);
        assert!(emotes_of(&tip_off).is_empty());

        // Everywhere on: every platform (including Twitch, YouTube, and tips) gets all sets + globals.
        registry.apply(EmoteSettings {
            seventv: true,
            seventv_everywhere: true,
        });

        let mut twitch_all = msg(ChatPlatform::Twitch, "Clap catJAM ytJam");
        registry.enrich_manual(&mut twitch_all);
        assert_eq!(
            emotes_of(&twitch_all),
            [
                ("catJAM", "https://cdn.7tv.app/emote/01TWITCH_CAT/2x.webp"),
                ("ytJam", "https://cdn.7tv.app/emote/01YT_JAM/2x.webp"),
                ("Clap", "https://cdn.7tv.app/emote/01CLAP/2x.webp"),
            ]
        );

        let mut tip_all = msg(ChatPlatform::StreamElements, "Clap catJAM ytJam");
        registry.enrich_manual(&mut tip_all);
        assert_eq!(
            emotes_of(&tip_all),
            [
                ("catJAM", "https://cdn.7tv.app/emote/01TWITCH_CAT/2x.webp"),
                ("ytJam", "https://cdn.7tv.app/emote/01YT_JAM/2x.webp"),
                ("Clap", "https://cdn.7tv.app/emote/01CLAP/2x.webp"),
            ]
        );
    }

    #[test]
    fn status_reports_globals_custom_counts_loading_and_deduplicates_by_label() {
        let registry = EmoteRegistry::new(EmoteSettings::default());
        assert_eq!(registry.status().health(), Health::Off);
        assert_eq!(registry.status().headline(), "Off");

        registry.apply(EmoteSettings {
            seventv: true,
            seventv_everywhere: false,
        });
        let globals = map_with("Clap", "https://cdn.7tv.app/emote/01CLAP/2x.webp");
        registry.set_globals(globals.clone());

        // Register an active Twitch sink (not loaded yet → loading).
        let twitch_sink = registry.twitch_sink("Twitch: your_channel".into());
        let loading = registry.status();
        assert!(loading.loading);
        assert_eq!(loading.health(), Health::Warning);
        assert_eq!(loading.channels.len(), 1);
        assert_eq!(
            loading.channels[0].summary(),
            "Twitch: your_channel — loading…"
        );

        // Once the sink delivers globals + 1 custom emote, only the custom
        // emote is counted against the channel.
        let channel_map = globals.merged(&map_with(
            "catJAM",
            "https://cdn.7tv.app/emote/01CAT/2x.webp",
        ));
        twitch_sink(channel_map);

        // An active YouTube sink waiting for a broadcast (`loaded: false`)
        // merges with an already-loaded background YouTube entry of the same
        // label so the status doesn't stay stuck on "loading…".
        let _idle_yt = registry.youtube_sink("YouTube: channel UC_your_channel".into());
        registry.set_background_youtube("UC_your_channel", globals.clone());

        let ready = registry.status();
        assert!(!ready.loading);
        assert_eq!(ready.health(), Health::Ok);
        assert_eq!(ready.headline(), "1 global · 1 custom");
        assert_eq!(ready.channels.len(), 2);
        assert_eq!(
            ready.channels[0].summary(),
            "Twitch: your_channel — 1 custom"
        );
        assert_eq!(
            ready.channels[1].summary(),
            "YouTube: channel UC_your_channel — no set"
        );
    }
}
