//! Mirrors loaded 7TV emotes from active Twitch sources onto other platforms
//! (YouTube, Picarto, RPlay, tips) when `emotes.seventv_mirror_twitch` is on.
//!
//! Each running Twitch source registers a [`TwitchMirrorSlot`] through
//! [`EmoteMirror::twitch_sink`]. Dropping the source drops the slot and removes
//! its emotes automatically, so stopped sources or profile switches never leak
//! stale emotes.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use chat_7tv::EmoteMap;
use chat_core::ChatEvent;
use chat_twitch::SevenTvSink;

/// Shared registry of active Twitch sources' 7TV emotes for cross-platform
/// mirroring.
pub(crate) struct EmoteMirror {
    enabled: AtomicBool,
    next_slot: AtomicU64,
    sources: Mutex<BTreeMap<u64, EmoteMap>>,
    merged: RwLock<EmoteMap>,
}

impl EmoteMirror {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            next_slot: AtomicU64::new(1),
            sources: Mutex::new(BTreeMap::new()),
            merged: RwLock::new(EmoteMap::default()),
        }
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    /// Registers one Twitch source and returns a sink callback that updates
    /// its mirrored emotes. Dropping the sink removes the source's emotes.
    pub(crate) fn twitch_sink(self: &Arc<Self>) -> SevenTvSink {
        let slot = self.register();
        Arc::new(move |emotes| slot.update(emotes))
    }

    fn register(self: &Arc<Self>) -> TwitchMirrorSlot {
        let id = self.next_slot.fetch_add(1, Ordering::Relaxed);
        TwitchMirrorSlot {
            mirror: Arc::clone(self),
            id,
        }
    }

    /// Enriches a non-Twitch chat message with mirrored Twitch 7TV emotes if
    /// mirroring is currently enabled.
    pub(crate) fn enrich(&self, event: &mut ChatEvent) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        if let ChatEvent::Message(msg) = event {
            let guard = self.merged.read().unwrap_or_else(|e| e.into_inner());
            guard.enrich_message(msg);
        }
    }

    fn set_slot(&self, id: u64, emotes: EmoteMap) {
        let mut sources = self.sources.lock().unwrap_or_else(|e| e.into_inner());
        sources.insert(id, emotes);
        self.rebuild_locked(&sources);
    }

    fn remove_slot(&self, id: u64) {
        let mut sources = self.sources.lock().unwrap_or_else(|e| e.into_inner());
        if sources.remove(&id).is_some() {
            self.rebuild_locked(&sources);
        }
    }

    fn rebuild_locked(&self, sources: &BTreeMap<u64, EmoteMap>) {
        // Earlier-registered Twitch sources win on collision with later ones.
        let mut combined = EmoteMap::default();
        for map in sources.values().rev() {
            combined = combined.merged(map);
        }
        let mut guard = self.merged.write().unwrap_or_else(|e| e.into_inner());
        *guard = combined;
    }
}

struct TwitchMirrorSlot {
    mirror: Arc<EmoteMirror>,
    id: u64,
}

impl TwitchMirrorSlot {
    fn update(&self, emotes: EmoteMap) {
        self.mirror.set_slot(self.id, emotes);
    }
}

impl Drop for TwitchMirrorSlot {
    fn drop(&mut self) {
        self.mirror.remove_slot(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_7tv::SevenTvEmote;
    use chat_core::{ChatPlatform, MessageKind};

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

    fn youtube_msg(text: &str) -> ChatEvent {
        let mut msg = chat_core::demo::sample_messages(0).remove(0);
        msg.platform = ChatPlatform::YouTube;
        msg.text = text.into();
        msg.emotes.clear();
        msg.kind = MessageKind::Text;
        ChatEvent::Message(msg)
    }

    #[test]
    fn mirrors_while_enabled_and_clears_when_sink_drops() {
        let mirror = Arc::new(EmoteMirror::new(false));
        let sink = mirror.twitch_sink();
        sink(map_with("catJAM", "https://cdn.7tv.app/emote/01CAT/2x.webp"));

        // Off: messages pass through untouched.
        let mut off_event = youtube_msg("catJAM");
        mirror.enrich(&mut off_event);
        let ChatEvent::Message(msg) = off_event else {
            panic!("expected message");
        };
        assert!(msg.emotes.is_empty());

        // Switched on live: immediately enriches YouTube messages.
        mirror.set_enabled(true);
        let mut on_event = youtube_msg("catJAM");
        mirror.enrich(&mut on_event);
        let ChatEvent::Message(msg) = on_event else {
            panic!("expected message");
        };
        assert!(matches!(msg.kind, MessageKind::EmoteOnly));
        assert_eq!(msg.emotes.len(), 1);
        assert_eq!(msg.emotes[0].code, "catJAM");

        // Dropping the Twitch source's sink clears its emotes from the mirror.
        drop(sink);
        let mut after_drop = youtube_msg("catJAM");
        mirror.enrich(&mut after_drop);
        let ChatEvent::Message(msg) = after_drop else {
            panic!("expected message");
        };
        assert!(msg.emotes.is_empty());
    }
}
