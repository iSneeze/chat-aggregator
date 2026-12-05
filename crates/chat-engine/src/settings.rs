//! Applying settings while the engine runs.
//!
//! The engine owns the settings ([`Settings`]). Windows send a change as a
//! closure (`EngineHandle::edit_settings`), the actor runs it on the current
//! settings, and [`Controls::apply`] hands what changed to the running
//! parts. So one place decides what a change means (a new chat direction
//! reloads the overlays, a new port waits for the next start, …) and a
//! window only says what it wants changed, never touching what it doesn't
//! know about.

use std::path::PathBuf;
use std::sync::Arc;

use chat_core::Hub;
use chat_core::tiers::TipSettings;
use chat_reactions::ReactionSettings;
use chat_server::{ApiOrigins, OverlayConfig};
use tokio::sync::watch;

use crate::config_file::Settings;
use crate::emotes::EmoteRegistry;

/// The running parts that settings steer, besides the sources (the actor
/// restarts those itself). The server reads the other ends of these
/// channels (`ServerState`), the reactor its own (`reactions`).
pub(crate) struct Controls {
    pub(crate) hub: Arc<Hub>,
    pub(crate) overlay: watch::Sender<OverlayConfig>,
    pub(crate) reload: watch::Sender<u64>,
    pub(crate) api: watch::Sender<bool>,
    pub(crate) origins: Arc<ApiOrigins>,
    /// The chat reactions' rules and outputs: the reactor applies a change
    /// right away (and reconnects an output whose address changed).
    pub(crate) reactions: watch::Sender<ReactionSettings>,
    /// The tip settings: one channel for everything that reads them, the
    /// reactor's amount rules (the tip currency) and the tip sources
    /// (through the source factory, see `Engine::start`).
    pub(crate) tips: watch::Sender<TipSettings>,
    /// Shared 7TV emote registry (global emotes + active Twitch/YouTube channel
    /// sets for cross-platform mirroring and test messages).
    pub(crate) emotes: Arc<EmoteRegistry>,
    /// Where theme names in the settings are looked up.
    pub(crate) themes_dir: Option<PathBuf>,
}

/// Which source-affecting settings changed during [`Controls::apply`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceChanges {
    pub(crate) youtube: bool,
    pub(crate) emotes: bool,
}

impl Controls {
    /// Hands what changed from `old` to `new` to the running parts, and
    /// leaves everything else alone. Source-level changes (YouTube and emote
    /// settings) are the actor's business (they mean restarting sources):
    /// returns which ones changed.
    pub(crate) fn apply(&self, old: &Settings, new: &Settings) -> SourceChanges {
        let (was_server, now_server) = (&old.server, &new.server);
        if now_server.history != was_server.history {
            self.hub.set_history(now_server.history);
        }
        // Off also disconnects the connected clients.
        if now_server.api != was_server.api {
            self.api.send_replace(now_server.api);
        }
        // A removed site's clients are disconnected.
        if now_server.api_origins != was_server.api_origins {
            self.origins.set_allowed(now_server.api_origins.clone());
        }

        let (was_overlay, now_overlay) = (&old.profile.overlay, &new.profile.overlay);
        let stagger_changed = now_server.stagger() != was_server.stagger();
        let hide_changed = now_overlay.hide != was_overlay.hide;
        let newest_changed = now_overlay.newest != was_overlay.newest;
        let theme_changed = now_overlay.theme != was_overlay.theme;
        let options_changed = now_overlay.theme_options != was_overlay.theme_options;
        if stagger_changed || hide_changed || newest_changed || theme_changed || options_changed {
            self.overlay.send_replace(OverlayConfig {
                theme: now_overlay.theme_source(self.themes_dir.as_deref()),
                theme_options: now_overlay.theme_options.clone(),
                stagger: now_server.stagger(),
                newest: now_overlay.newest,
                hide: now_overlay.hide.clone(),
            });
        }
        // Theme and direction are picked up when an overlay connects/loads, so
        // changing either reloads connected overlays once (explicitly, after
        // the new `OverlayConfig` is published above). Pacing, `hide`, and
        // `theme_options` apply live without a reload.
        if theme_changed || newest_changed {
            self.reload_overlays();
        }

        let (was, now) = (&old.profile, &new.profile);
        if now.reactions != was.reactions {
            self.reactions.send_replace(now.reactions.clone());
        }
        // Read for the next message or tip: no restart of anything.
        if now.tips != was.tips {
            self.tips.send_replace(now.tips.clone());
        }
        // Cross-platform 7TV pooling applies live to the next message: no
        // source restart needed unless `seventv` itself switched on or off.
        self.emotes.apply(new.emotes.clone());
        // (A new port only applies at the next start: the server keeps its
        // socket until then.)
        SourceChanges {
            youtube: old.youtube != new.youtube,
            emotes: old.emotes.seventv != new.emotes.seventv,
        }
    }

    /// Makes connected overlays reload, e.g. after editing a theme's files.
    pub(crate) fn reload_overlays(&self) {
        self.reload.send_modify(|n| *n += 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_server::{Builtin, Hide, Newest, Stagger, ThemeSource};

    /// Controls, and the receiving ends the server would hold.
    struct Server {
        overlay: watch::Receiver<OverlayConfig>,
        reload: watch::Receiver<u64>,
        api: watch::Receiver<bool>,
        reactions: watch::Receiver<ReactionSettings>,
        tips: watch::Receiver<TipSettings>,
    }

    fn controls() -> (Controls, Server) {
        let (overlay, overlay_rx) = watch::channel(OverlayConfig::default());
        let (reload, reload_rx) = watch::channel(0u64);
        let (api, api_rx) = watch::channel(false);
        let (reactions, reactions_rx) = watch::channel(ReactionSettings::default());
        let (tips, tips_rx) = watch::channel(TipSettings::default());
        let controls = Controls {
            hub: Arc::new(Hub::new(20)),
            overlay,
            reload,
            api,
            origins: Arc::new(ApiOrigins::new([], false)),
            reactions,
            tips,
            emotes: EmoteRegistry::new(crate::EmoteSettings::default()),
            themes_dir: None,
        };
        let server = Server {
            overlay: overlay_rx,
            reload: reload_rx,
            api: api_rx,
            reactions: reactions_rx,
            tips: tips_rx,
        };
        (controls, server)
    }

    fn changed<T>(rx: &watch::Receiver<T>) -> bool {
        rx.has_changed().unwrap()
    }

    #[test]
    fn live_settings_apply_without_reloading_overlays() {
        use crate::theme_options::{ThemeValue, ThemeValues};

        let (controls, server) = controls();
        for i in 0..5 {
            let mut msg = chat_core::demo::sample_messages(0).remove(0);
            msg.id = format!("m{i}");
            controls.hub.publish(chat_core::ChatEvent::Message(msg));
        }

        // Capped pacing written differently changes nothing.
        let mut capped = Settings::default();
        capped.server.stagger_max_ms = Stagger::MAX_DELAY_LIMIT.as_millis() as u64;
        let mut over = capped.clone();
        over.server.stagger_max_ms += 1000;
        assert_eq!(controls.apply(&capped, &over), SourceChanges::default());
        assert!(!changed(&server.overlay));
        assert!(!changed(&server.reload));

        let old = Settings::default();
        let mut new = old.clone();
        new.server.stagger_ms = 0;
        new.server.port = 9000;
        new.server.history = 2;
        new.server.api = true;
        new.app.appearance = crate::Appearance::Dark;
        new.profile.overlay.hide = vec![Hide::StreamElements];
        let mut opts = ThemeValues::new();
        opts.insert("text_color".into(), ThemeValue::Text("#ff00aa".into()));
        new.profile
            .overlay
            .theme_options
            .insert("default".into(), opts.clone());
        new.profile.reactions.paused = true;
        new.profile.tips.currency = "EUR".into();
        new.emotes.seventv_everywhere = true;

        assert_eq!(
            controls.apply(&old, &new),
            SourceChanges::default(),
            "YouTube and 7TV enabled flag unchanged; cross-platform pooling applies live"
        );
        assert!(changed(&server.overlay));
        assert!(server.overlay.borrow().stagger.is_off());
        assert_eq!(server.overlay.borrow().hide, [Hide::StreamElements]);
        assert_eq!(
            server.overlay.borrow().theme_options.get("default"),
            Some(&opts)
        );
        assert!(
            !changed(&server.reload),
            "live settings don't reload overlays"
        );
        assert!(*server.api.borrow());
        assert_eq!(controls.hub.subscribe().0.len(), 2);
        assert!(server.reactions.borrow().paused);
        assert_eq!(server.tips.borrow().currency(), Some("EUR"));
    }

    #[test]
    fn theme_direction_and_youtube_trigger_reload_or_restart() {
        let (controls, server) = controls();
        let old = Settings::default();
        let mut new = old.clone();
        new.profile.overlay.theme = Some("minimal".into());
        new.profile.overlay.newest = Newest::Top;
        new.youtube.api_key = Some("key".into());
        new.emotes.seventv = true;

        assert_eq!(
            controls.apply(&old, &new),
            SourceChanges {
                youtube: true,
                emotes: true,
            },
            "YouTube and emote changes ask the caller to restart"
        );
        assert_eq!(
            server.overlay.borrow().theme,
            ThemeSource::Builtin(Builtin::Minimal)
        );
        assert_eq!(server.overlay.borrow().newest, Newest::Top);
        assert_eq!(*server.reload.borrow(), 1, "reloaded once for both");
    }
}
