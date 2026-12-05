use std::collections::HashSet;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use anyhow::Context;
use chat_7tv::{EmoteMap as SevenTvEmotes, Platform as SevenTvPlatform};
use chat_core::{
    Activity, Author, ChatEvent, ChatMessage, ChatPlatform, ChatSource, EmoteRef, MessageKind,
    Reporter,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use twitch_irc::login::StaticLoginCredentials;
use twitch_irc::message::{
    ClearChatAction, ClearChatMessage, Emote, IRCMessage, IRCPrefix, PrivmsgMessage, RGBColor,
    ServerMessage, UserNoticeEvent, UserNoticeMessage,
};
use twitch_irc::{ClientConfig, SecureTCPTransport, TwitchIRCClient};

mod badges;

use badges::BadgeMap;

pub use chat_7tv::SevenTvSink;

pub struct TwitchSource {
    pub channel: String,
    /// Fetch 7TV global and channel emotes from `api.7tv.app` (no login).
    pub seventv: bool,
    /// Optional sink notified with this channel's loaded 7TV emotes (used to
    /// mirror Twitch 7TV emotes onto other platforms).
    pub on_seventv: Option<SevenTvSink>,
}

/// Aborts all background metadata tasks when `TwitchSource::run` returns or
/// is cancelled.
struct BackgroundTasks(Vec<JoinHandle<()>>);

impl BackgroundTasks {
    fn push(&mut self, handle: JoinHandle<()>) {
        self.0.push(handle);
    }
}

impl Drop for BackgroundTasks {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

/// Turns what a user typed ("#Some_Channel ") into a valid Twitch login
/// ("some_channel"), or explains what's wrong with it. Checking this up
/// front matters: an invalid name can never work, so it shouldn't be
/// retried like a network problem.
pub fn normalize_channel(input: &str) -> Result<String, String> {
    let channel = input.trim().trim_start_matches('#').to_lowercase();
    twitch_irc::validate::validate_login(&channel)
        .map(|()| channel)
        .map_err(|e| format!("invalid Twitch channel name: {e}"))
}

/// Fetches a Twitch channel's 7TV emotes (global + channel set) by login name
/// without opening a Twitch IRC chat connection.
///
/// Used for configured-but-disabled Twitch sources so cross-platform mirroring
/// and test messages can still resolve that channel's 7TV emotes.
pub async fn fetch_seventv_for_channel(channel: &str) -> anyhow::Result<SevenTvEmotes> {
    let channel = normalize_channel(channel).map_err(anyhow::Error::msg)?;
    let Some(user_id) = BadgeMap::fetch_user_id(&channel).await? else {
        debug!(
            channel,
            "Twitch channel not found; skipping 7TV channel set"
        );
        return Ok(SevenTvEmotes::default());
    };
    let set = chat_7tv::fetch_for_channel(SevenTvPlatform::Twitch, &user_id).await?;
    debug!(
        channel,
        user_id,
        emote_set_id = ?set.emote_set_id,
        count = set.emotes.len(),
        "loaded 7TV emotes for disabled Twitch channel"
    );
    Ok(set.emotes)
}

impl ChatSource for TwitchSource {
    // `async fn` satisfies the trait's `impl Future + Send` as long as the
    // compiler can prove the future is Send; it checks this for us.
    async fn run(self, tx: mpsc::Sender<ChatEvent>, activity: Reporter) -> anyhow::Result<()> {
        activity.set(Activity::Connecting);
        let channel = self.channel.to_lowercase();
        let seventv_enabled = self.seventv;
        let on_seventv = self.on_seventv;
        let badge_map = Arc::new(RwLock::new(BadgeMap::builtin()));
        let seventv_map = Arc::new(RwLock::new(SevenTvEmotes::default()));
        let seventv_channel_started = Arc::new(AtomicBool::new(false));
        let mut bg = BackgroundTasks(Vec::new());

        bg.push(tokio::spawn({
            let channel = channel.clone();
            let badge_map = Arc::clone(&badge_map);
            let seventv_map = Arc::clone(&seventv_map);
            let seventv_channel_started = Arc::clone(&seventv_channel_started);
            let on_seventv = on_seventv.clone();
            async move {
                let user_id = match BadgeMap::fetch_for_channel(&channel).await {
                    Ok(meta) => {
                        debug!(
                            channel,
                            count = meta.badges.len(),
                            user_id = ?meta.user_id,
                            "loaded Twitch chat badges"
                        );
                        if let Ok(mut guard) = badge_map.write() {
                            *guard = meta.badges;
                        }
                        meta.user_id
                    }
                    Err(e) => {
                        warn!(
                            channel,
                            "couldn't load Twitch channel badges, using built-in icons: {e:#}"
                        );
                        None
                    }
                };
                if !seventv_enabled {
                    return;
                }
                if let Some(user_id) = user_id {
                    if !seventv_channel_started.swap(true, Ordering::AcqRel) {
                        load_seventv_for_channel(
                            &channel,
                            &user_id,
                            &seventv_map,
                            on_seventv.as_ref(),
                        )
                        .await;
                    }
                } else {
                    match chat_7tv::fetch_global_only().await {
                        Ok(global) => {
                            debug!(
                                channel,
                                count = global.len(),
                                "loaded 7TV global emotes (waiting for Twitch room-id for channel set)"
                            );
                            let mut applied = false;
                            if let Ok(mut guard) = seventv_map.write()
                                && guard.is_empty()
                            {
                                *guard = global.clone();
                                applied = true;
                            }
                            if applied
                                && let Some(sink) = &on_seventv
                            {
                                sink(global);
                            }
                        }
                        Err(e) => {
                            warn!(channel, "couldn't load 7TV global emotes: {e:#}");
                        }
                    }
                }
            }
        }));

        let config = ClientConfig::new_simple(StaticLoginCredentials::anonymous());
        let (mut incoming_messages, client) =
            TwitchIRCClient::<SecureTCPTransport, StaticLoginCredentials>::new(config);

        client
            .join(channel.clone())
            .context("failed to join Twitch channel")?;

        while let Some(message) = incoming_messages.recv().await {
            if seventv_enabled
                && !seventv_channel_started.load(Ordering::Acquire)
                && let Some(room_id) = irc_channel_id(&message)
                && !seventv_channel_started.swap(true, Ordering::AcqRel)
            {
                let channel = channel.clone();
                let room_id = room_id.to_owned();
                let seventv_map = Arc::clone(&seventv_map);
                let on_seventv = on_seventv.clone();
                bg.push(tokio::spawn(async move {
                    load_seventv_for_channel(&channel, &room_id, &seventv_map, on_seventv.as_ref())
                        .await;
                }));
            }
            match message {
                // Twitch confirms our (anonymous) join before any chat
                // arrives. A channel that doesn't exist never confirms, so
                // it stays "connecting", which is the right signal.
                ServerMessage::Join(_)
                | ServerMessage::Privmsg(_)
                | ServerMessage::UserNotice(_) => activity.set(Activity::Receiving),
                // Twitch asks clients to reconnect now and then; twitch-irc
                // does that by itself, and we'll see the join again.
                ServerMessage::Reconnect(_) => activity.set(Activity::Connecting),
                _ => {}
            }
            let event = {
                let badges = badge_map.read().unwrap_or_else(|e| e.into_inner());
                let seventv = seventv_map.read().unwrap_or_else(|e| e.into_inner());
                convert(message, &badges, &seventv)
            };
            let Some(event) = event else {
                continue;
            };
            // Receiver dropped -> nobody is listening anymore; shut down.
            if tx.send(event).await.is_err() {
                break;
            }
        }
        Ok(())
    }
}

async fn load_seventv_for_channel(
    channel: &str,
    user_id: &str,
    seventv_map: &RwLock<SevenTvEmotes>,
    on_seventv: Option<&SevenTvSink>,
) {
    match chat_7tv::fetch_for_channel(SevenTvPlatform::Twitch, user_id).await {
        Ok(set) => {
            debug!(
                channel,
                user_id,
                emote_set_id = ?set.emote_set_id,
                count = set.emotes.len(),
                "loaded 7TV emotes for Twitch channel"
            );
            if let Ok(mut guard) = seventv_map.write() {
                *guard = set.emotes.clone();
            }
            if let Some(sink) = on_seventv {
                sink(set.emotes);
            }
        }
        Err(e) => {
            warn!(channel, user_id, "couldn't load 7TV emotes: {e:#}");
        }
    }
}

fn irc_channel_id(message: &ServerMessage) -> Option<&str> {
    let id = match message {
        ServerMessage::RoomState(r) => r.channel_id.as_str(),
        ServerMessage::Privmsg(p) => p.channel_id.as_str(),
        ServerMessage::UserNotice(u) => u.channel_id.as_str(),
        _ => return None,
    };
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

fn rgb_to_hex(color: RGBColor) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b)
}

fn convert(
    message: ServerMessage,
    badges: &BadgeMap,
    seventv: &SevenTvEmotes,
) -> Option<ChatEvent> {
    match message {
        ServerMessage::Privmsg(p) => Some(ChatEvent::Message(convert_privmsg(p, badges, seventv))),
        ServerMessage::UserNotice(un) => {
            convert_user_notice(un, badges, seventv).map(ChatEvent::Message)
        }
        ServerMessage::ClearMsg(m) => Some(ChatEvent::Delete {
            platform: ChatPlatform::Twitch,
            message_id: m.message_id,
        }),
        ServerMessage::ClearChat(c) => Some(convert_clear_chat(c)),
        // When twitch-irc fails to strictly parse a PRIVMSG or USERNOTICE
        // (for instance a raid missing `msg-param-profileImageURL`, a shared
        // chat notice without `system-msg`, an empty `display-name=`, or a
        // Prediction `badge-info` containing a comma), it wraps the original
        // IRCMessage in `ServerMessage::Generic`. Recover it leniently so
        // raids, watch streaks, and chat aren't silently dropped.
        other => convert_raw_irc(&IRCMessage::from(other), badges, seventv),
    }
}

fn convert_clear_chat(c: ClearChatMessage) -> ChatEvent {
    match c.action {
        ClearChatAction::ChatCleared => ChatEvent::ClearAll {
            platform: ChatPlatform::Twitch,
        },
        // For display purposes a timeout is a ban: the user's messages go.
        ClearChatAction::UserBanned { user_id, .. }
        | ClearChatAction::UserTimedOut { user_id, .. } => ChatEvent::ClearUser {
            platform: ChatPlatform::Twitch,
            user_id,
        },
    }
}

fn twitch_emote_url(id: &str) -> String {
    format!("https://static-cdn.jtvnw.net/emoticons/v2/{id}/default/dark/2.0")
}

/// Unique emotes in first-occurrence order. The renderer replaces codes in
/// the text itself, so occurrence counts don't need to be stored here.
fn unique_emotes(emotes: &[Emote]) -> Vec<EmoteRef> {
    let mut seen = HashSet::new();
    emotes
        .iter()
        .filter(|e| seen.insert(e.code.as_str()))
        .map(|e| EmoteRef {
            code: e.code.clone(),
            url: twitch_emote_url(&e.id),
        })
        .collect()
}

/// Merges native Twitch emotes with matched 7TV emotes (native Twitch emotes
/// take precedence on code collision) and reports whether the message consists
/// solely of emotes and whitespace.
fn resolve_emotes(text: &str, native: &[Emote], seventv: &SevenTvEmotes) -> (Vec<EmoteRef>, bool) {
    let mut emotes = unique_emotes(native);
    let mut covered = twitch_emote_byte_ranges(text, native);
    if !seventv.is_empty() {
        let existing: HashSet<&str> = emotes.iter().map(|e| e.code.as_str()).collect();
        let scan = seventv.scan(text, &covered, &existing);
        emotes.extend(scan.emotes);
        covered.extend(scan.ranges);
    }
    let emote_only = chat_7tv::is_emote_only(text, &covered);
    (emotes, emote_only)
}

/// Converts Twitch's character-indexed emote ranges into byte ranges in `text`,
/// clamping out-of-bounds indices (Twitch sometimes sends ranges past the end
/// of the text, twitchdev/issues#104).
fn twitch_emote_byte_ranges(text: &str, emotes: &[Emote]) -> Vec<Range<usize>> {
    if emotes.is_empty() {
        return Vec::new();
    }
    let mut offsets: Vec<usize> = text.char_indices().map(|(b, _)| b).collect();
    offsets.push(text.len());
    let char_len = offsets.len() - 1;
    emotes
        .iter()
        .filter_map(|e| {
            let start = e.char_range.start.min(char_len);
            let end = e.char_range.end.min(char_len);
            (start < end).then(|| offsets[start]..offsets[end])
        })
        .collect()
}

fn convert_privmsg(p: PrivmsgMessage, badges: &BadgeMap, seventv: &SevenTvEmotes) -> ChatMessage {
    let (emotes, emote_only) = resolve_emotes(&p.message_text, &p.emotes, seventv);
    // Bits arrive as a normal chat message carrying a "bits" tag.
    let kind = match p.bits {
        Some(bits) => MessageKind::Donation {
            amount: format!("{bits} bits"),
            // On the scale every platform shares (YouTube's dollar steps
            // × 100), not Twitch's own cheer colours: so a reaction's
            // "tier 4 or more" means about the same everywhere.
            tier: Some(chat_core::tiers::bits_tier(bits)),
            value: Some(bits as f64),
            currency: None,
        },
        None if emote_only => MessageKind::EmoteOnly,
        None => MessageKind::Text,
    };

    let badge_urls = badges.resolve(&p.badges);

    ChatMessage {
        id: p.message_id,
        platform: ChatPlatform::Twitch,
        author: Author {
            id: p.sender.id,
            name: p.sender.name,
            color: p.name_color.map(rgb_to_hex),
            badges: p.badges.into_iter().map(|b| b.name).collect(),
            badge_urls,
            avatar_url: None,
        },
        emotes,
        text: p.message_text,
        timestamp: timestamp(p.server_timestamp.timestamp_millis()),
        kind,
    }
}

/// twitch-irc turns the `tmi-sent-ts` tag (milliseconds since 1970) into a
/// chrono time; chat-core uses jiff. Going through the milliseconds loses
/// nothing, since that's all the tag carries. Only a time beyond the year
/// 9999 could fail; "now" is a fine stand-in for such nonsense.
fn timestamp(millis: i64) -> jiff::Timestamp {
    jiff::Timestamp::from_millisecond(millis).unwrap_or_else(|_| jiff::Timestamp::now())
}

/// Individual `subgift` notices that belong to a community gift carry this
/// tag; a direct gift to one person does not.
const COMMUNITY_GIFT_TAG: &str = "msg-param-community-gift-id";

fn tag<'a>(irc: &'a IRCMessage, key: &str) -> Option<&'a str> {
    irc.tags
        .0
        .get(key)
        .map(String::as_str)
        .filter(|v| !v.is_empty())
}

/// Synthesizes a readable notice when Twitch sends an empty `system-msg`
/// (common on `/announce` and Shared Chat notices, and as a safety net for
/// raids and watch streaks).
fn fallback_notice_info(irc: &IRCMessage, event_id: &str, sender_name: &str) -> String {
    match event_id {
        "raid" => {
            let raider = tag(irc, "msg-param-displayName").unwrap_or(sender_name);
            match tag(irc, "msg-param-viewerCount").and_then(|v| v.parse::<u64>().ok()) {
                Some(count) => format!("{raider} is raiding with a party of {count}!"),
                None => format!("{raider} is raiding!"),
            }
        }
        "announcement" => {
            if sender_name.is_empty() {
                "Announcement".into()
            } else {
                format!("Announcement from {sender_name}")
            }
        }
        "viewermilestone" if tag(irc, "msg-param-category") == Some("watch-streak") => {
            match tag(irc, "msg-param-value").and_then(|v| v.parse::<u64>().ok()) {
                Some(count) => format!(
                    "{sender_name} watched {count} consecutive streams and sparked a watch streak!"
                ),
                None => format!("{sender_name} reached a watch streak milestone!"),
            }
        }
        "bitsbadgetier" => {
            match tag(irc, "msg-param-threshold").and_then(|v| v.parse::<u64>().ok()) {
                Some(threshold) => format!("{sender_name} earned the {threshold} bits badge!"),
                None => format!("{sender_name} earned a new bits badge!"),
            }
        }
        _ => String::new(),
    }
}

fn convert_user_notice(
    un: UserNoticeMessage,
    badges: &BadgeMap,
    seventv: &SevenTvEmotes,
) -> Option<ChatMessage> {
    // Shared Chat notices wrap the original notice under `source-msg-id`.
    let effective_event_id = if un.event_id == "sharedchatnotice" {
        tag(&un.source, "source-msg-id").unwrap_or(un.event_id.as_str())
    } else {
        un.event_id.as_str()
    };

    let text = un.message_text.unwrap_or_default();
    let kind = match un.event {
        UserNoticeEvent::Raid { viewer_count, .. } => {
            let info = if un.system_message.is_empty() {
                format!(
                    "{} is raiding with a party of {viewer_count}!",
                    un.sender.name
                )
            } else {
                un.system_message
            };
            MessageKind::SystemNotice { info }
        }
        UserNoticeEvent::Announcement { .. } => {
            let info = if un.system_message.is_empty() {
                fallback_notice_info(&un.source, "announcement", &un.sender.name)
            } else {
                un.system_message
            };
            MessageKind::SystemNotice { info }
        }
        UserNoticeEvent::SubOrResub {
            is_resub,
            cumulative_months,
            ..
        } => MessageKind::MembershipJoin {
            info: un.system_message,
            // A first sub is a welcome, not a milestone: no month count.
            // (`try_from`: the tag is parsed as a u64; a count that doesn't
            // fit a u32 would be garbage, so it's dropped rather than cut.)
            months: if is_resub {
                u32::try_from(cumulative_months).ok()
            } else {
                None
            },
        },
        // A community gift of N subs arrives as one `submysterygift` (counted
        // below) followed by N per-recipient `subgift`s: skip those, or every
        // gift would be counted twice.
        UserNoticeEvent::SubGift { .. } if un.source.tags.0.contains_key(COMMUNITY_GIFT_TAG) => {
            return None;
        }
        UserNoticeEvent::SubGift { .. } => MessageKind::MembershipGift { count: 1 },
        UserNoticeEvent::SubMysteryGift {
            mass_gift_count, ..
        }
        | UserNoticeEvent::AnonSubMysteryGift {
            mass_gift_count, ..
        } => MessageKind::MembershipGift {
            count: mass_gift_count as usize,
        },
        // Its `system-msg` is only "bits badge tier notification".
        UserNoticeEvent::BitsBadgeTier { threshold } => MessageKind::SystemNotice {
            info: format!("{} earned the {threshold} bits badge!", un.sender.name),
        },
        // Everything else Twitch announces: watch streaks (`viewermilestone`),
        // Shared Chat notices (`sharedchatnotice`), new chatters, gift-sub
        // upgrades, and newer event types (`Unknown`).
        _ => classify_raw_user_notice(
            &un.source,
            effective_event_id,
            &un.sender.name,
            un.system_message,
            &text,
        )?,
    };

    let badge_urls = badges.resolve(&un.badges);
    let (emotes, _) = resolve_emotes(&text, &un.emotes, seventv);

    Some(ChatMessage {
        id: un.message_id,
        platform: ChatPlatform::Twitch,
        author: Author {
            id: un.sender.id,
            name: un.sender.name,
            color: un.name_color.map(rgb_to_hex),
            badges: un.badges.into_iter().map(|b| b.name).collect(),
            badge_urls,
            avatar_url: None,
        },
        // Resub & watch-streak messages can contain emotes, just like normal chat.
        emotes,
        // Only what the user typed; the system description is in `kind`.
        text,
        timestamp: timestamp(un.server_timestamp.timestamp_millis()),
        kind,
    })
}

/// Classifies a `USERNOTICE` from its raw IRC tags when `twitch-irc` either
/// produced `UserNoticeEvent::Unknown` (e.g. `viewermilestone`,
/// `sharedchatnotice`) or fell back to `ServerMessage::Generic`.
fn classify_raw_user_notice(
    irc: &IRCMessage,
    event_id: &str,
    sender_name: &str,
    system_message: String,
    text: &str,
) -> Option<MessageKind> {
    match event_id {
        "sub" | "resub" => {
            let months = (event_id == "resub")
                .then(|| {
                    tag(irc, "msg-param-cumulative-months").and_then(|v| v.parse::<u32>().ok())
                })
                .flatten();
            let info = if system_message.is_empty() {
                match months {
                    Some(m) => format!("{sender_name} subscribed for {m} months!"),
                    None => format!("{sender_name} subscribed!"),
                }
            } else {
                system_message
            };
            Some(MessageKind::MembershipJoin { info, months })
        }
        "subgift" | "anonsubgift" => {
            if irc.tags.0.contains_key(COMMUNITY_GIFT_TAG) {
                return None;
            }
            Some(MessageKind::MembershipGift { count: 1 })
        }
        "submysterygift" | "anonsubmysterygift" => {
            let count = tag(irc, "msg-param-mass-gift-count")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1);
            Some(MessageKind::MembershipGift { count })
        }
        "bitsbadgetier" => Some(MessageKind::SystemNotice {
            info: fallback_notice_info(irc, "bitsbadgetier", sender_name),
        }),
        _ => {
            let info = if system_message.is_empty() {
                fallback_notice_info(irc, event_id, sender_name)
            } else {
                system_message
            };
            if info.is_empty() && text.is_empty() {
                return None;
            }
            Some(MessageKind::SystemNotice { info })
        }
    }
}

/// Lenient fallback parser for `USERNOTICE` / `PRIVMSG` frames that
/// `twitch-irc` emitted as `ServerMessage::Generic` after a strict-tag parse
/// error.
fn convert_raw_irc(
    irc: &IRCMessage,
    badges: &BadgeMap,
    seventv: &SevenTvEmotes,
) -> Option<ChatEvent> {
    match irc.command.as_str() {
        "USERNOTICE" => convert_raw_user_notice(irc, badges, seventv).map(ChatEvent::Message),
        "PRIVMSG" => convert_raw_privmsg(irc, badges, seventv).map(ChatEvent::Message),
        _ => None,
    }
}

fn convert_raw_user_notice(
    irc: &IRCMessage,
    badges: &BadgeMap,
    seventv: &SevenTvEmotes,
) -> Option<ChatMessage> {
    let raw_event_id = tag(irc, "msg-id")?;
    let event_id = if raw_event_id == "sharedchatnotice" {
        tag(irc, "source-msg-id").unwrap_or(raw_event_id)
    } else {
        raw_event_id
    };

    let sender_name = raw_sender_name(irc);
    let text = irc.params.get(1).cloned().unwrap_or_default();
    let system_message = tag(irc, "system-msg").unwrap_or_default().to_owned();
    let kind = classify_raw_user_notice(irc, event_id, &sender_name, system_message, &text)?;

    let (badge_names, badge_urls) = parse_raw_badges(irc, badges);
    let native_emotes = parse_raw_emotes(irc, &text);
    let (emotes, _) = resolve_emotes(&text, &native_emotes, seventv);

    Some(ChatMessage {
        id: raw_message_id(irc),
        platform: ChatPlatform::Twitch,
        author: Author {
            id: tag(irc, "user-id").unwrap_or(&sender_name).to_owned(),
            name: sender_name,
            color: parse_raw_color(irc),
            badges: badge_names,
            badge_urls,
            avatar_url: None,
        },
        emotes,
        text,
        timestamp: parse_raw_timestamp(irc),
        kind,
    })
}

fn convert_raw_privmsg(
    irc: &IRCMessage,
    badges: &BadgeMap,
    seventv: &SevenTvEmotes,
) -> Option<ChatMessage> {
    let raw_text = irc.params.get(1)?;
    let text = raw_text
        .strip_prefix("\u{0001}ACTION ")
        .and_then(|s| s.strip_suffix('\u{0001}'))
        .unwrap_or(raw_text)
        .to_owned();

    let native_emotes = parse_raw_emotes(irc, &text);
    let (emotes, emote_only) = resolve_emotes(&text, &native_emotes, seventv);
    let bits = tag(irc, "bits").and_then(|v| v.parse::<u64>().ok());
    let kind = match bits {
        Some(bits) => MessageKind::Donation {
            amount: format!("{bits} bits"),
            tier: Some(chat_core::tiers::bits_tier(bits)),
            value: Some(bits as f64),
            currency: None,
        },
        None if emote_only => MessageKind::EmoteOnly,
        None => MessageKind::Text,
    };

    let sender_name = raw_sender_name(irc);
    let (badge_names, badge_urls) = parse_raw_badges(irc, badges);

    Some(ChatMessage {
        id: raw_message_id(irc),
        platform: ChatPlatform::Twitch,
        author: Author {
            id: tag(irc, "user-id").unwrap_or(&sender_name).to_owned(),
            name: sender_name,
            color: parse_raw_color(irc),
            badges: badge_names,
            badge_urls,
            avatar_url: None,
        },
        emotes,
        text,
        timestamp: parse_raw_timestamp(irc),
        kind,
    })
}

fn raw_sender_name(irc: &IRCMessage) -> String {
    if let Some(name) = tag(irc, "display-name")
        .or_else(|| tag(irc, "msg-param-displayName"))
        .or_else(|| tag(irc, "login"))
        .or_else(|| tag(irc, "msg-param-login"))
    {
        return name.to_owned();
    }
    if let Some(IRCPrefix::Full { nick, .. }) = &irc.prefix {
        return nick.clone();
    }
    String::new()
}

fn raw_message_id(irc: &IRCMessage) -> String {
    if let Some(id) = tag(irc, "id").or_else(|| tag(irc, "source-id")) {
        return id.to_owned();
    }
    let ts = tag(irc, "tmi-sent-ts").unwrap_or("0");
    format!("twitch-{ts}")
}

fn parse_raw_color(irc: &IRCMessage) -> Option<String> {
    let raw = tag(irc, "color")?;
    let hex = raw.strip_prefix('#')?;
    (hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit())).then(|| raw.to_ascii_lowercase())
}

fn parse_raw_timestamp(irc: &IRCMessage) -> jiff::Timestamp {
    tag(irc, "tmi-sent-ts")
        .and_then(|v| v.parse::<i64>().ok())
        .map(timestamp)
        .unwrap_or_else(jiff::Timestamp::now)
}

fn parse_raw_badges(
    irc: &IRCMessage,
    badges: &BadgeMap,
) -> (Vec<String>, std::collections::BTreeMap<String, String>) {
    let Some(raw) = tag(irc, "badges") else {
        return (Vec::new(), std::collections::BTreeMap::new());
    };
    let pairs: Vec<(&str, &str)> = raw
        .split(',')
        .filter_map(|entry| entry.split_once('/'))
        .filter(|(name, version)| !name.is_empty() && !version.is_empty())
        .collect();
    let names = pairs.iter().map(|(name, _)| (*name).to_owned()).collect();
    let urls = badges.resolve_pairs(pairs);
    (names, urls)
}

fn parse_raw_emotes(irc: &IRCMessage, message_text: &str) -> Vec<Emote> {
    let Some(raw) = tag(irc, "emotes") else {
        return Vec::new();
    };
    let mut emotes = Vec::new();
    for entry in raw.split('/') {
        let Some((id, ranges)) = entry.split_once(':') else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        for span in ranges.split(',') {
            let Some((start, end)) = span.split_once('-') else {
                continue;
            };
            let (Ok(start), Ok(end_incl)) = (start.parse::<usize>(), end.parse::<usize>()) else {
                continue;
            };
            let Some(end) = end_incl.checked_add(1) else {
                continue;
            };
            if start >= end {
                continue;
            }
            let code: String = message_text.chars().skip(start).take(end - start).collect();
            emotes.push(Emote {
                id: id.to_owned(),
                char_range: start..end,
                code,
            });
        }
    }
    emotes.sort_unstable_by_key(|e| e.char_range.start);
    emotes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> ServerMessage {
        ServerMessage::try_from(IRCMessage::parse(raw).unwrap()).unwrap()
    }

    /// Converts and unwraps a `ChatEvent::Message`.
    fn convert_msg(raw: &str) -> ChatMessage {
        convert_msg_with(raw, &SevenTvEmotes::default())
    }

    fn convert_msg_with(raw: &str, seventv: &SevenTvEmotes) -> ChatMessage {
        match convert(parse(raw), &BadgeMap::builtin(), seventv) {
            Some(ChatEvent::Message(m)) => m,
            other => panic!("expected a message, got {other:?}"),
        }
    }

    #[test]
    fn channel_names_are_normalized_and_validated() {
        assert_eq!(
            normalize_channel(" #Your_Channel ").unwrap(),
            "your_channel"
        );
        assert!(normalize_channel("").is_err());
        assert!(normalize_channel("has space").is_err());
        assert!(normalize_channel("a_name_that_is_way_too_long_for_twitch").is_err());
    }

    #[test]
    fn privmsg_and_bits_convert_with_badge_icons() {
        let out = convert_msg(
            "@badge-info=;badges=moderator/1;color=#7F5AF0;display-name=Alice;emotes=;id=abc;mod=1;room-id=123;subscriber=0;tmi-sent-ts=1700000000000;turbo=0;user-id=42;user-type=mod :alice!alice@alice.tmi.twitch.tv PRIVMSG #somechannel :hello world",
        );
        assert_eq!(out.id, "abc");
        assert_eq!(out.author.name, "Alice");
        assert_eq!(out.author.color.as_deref(), Some("#7f5af0"));
        assert_eq!(out.author.badges, vec!["moderator".to_string()]);
        assert!(
            out.author
                .badge_urls
                .get("moderator")
                .is_some_and(|u| u.starts_with("https://static-cdn.jtvnw.net/badges/v1/"))
        );
        assert_eq!(out.text, "hello world");
        assert!(matches!(out.kind, MessageKind::Text));

        let bits = convert_msg(
            "@badge-info=;badges=;bits=100;color=;display-name=Bob;emotes=;id=def;mod=0;room-id=123;subscriber=0;tmi-sent-ts=1700000000000;turbo=0;user-id=43;user-type= :bob!bob@bob.tmi.twitch.tv PRIVMSG #somechannel :Cheer100 hey!",
        );
        // 100 bits: tier 1 (below 200), counted as a number for amount rules.
        assert!(matches!(
            bits.kind,
            MessageKind::Donation {
                tier: Some(1),
                value: Some(100.0),
                currency: None,
                ..
            }
        ));
    }

    #[test]
    fn emote_only_message_and_out_of_bounds_ranges() {
        let out = convert_msg(
            "@badge-info=;badges=;color=;display-name=Cara;emotes=25:0-4,6-10;id=ghi;mod=0;room-id=123;subscriber=0;tmi-sent-ts=1700000000000;turbo=0;user-id=44;user-type= :cara!cara@cara.tmi.twitch.tv PRIVMSG #somechannel :Kappa Kappa",
        );
        assert!(matches!(out.kind, MessageKind::EmoteOnly));
        // Two occurrences, one unique emote.
        assert_eq!(out.emotes.len(), 1);
        assert_eq!(out.emotes[0].code, "Kappa");

        // Range 0-9 on a 5-char message: the Twitch bug twitch-irc passes through.
        let oob = convert_msg(
            "@badge-info=;badges=;color=;display-name=Dan;emotes=25:0-9;id=jkl;mod=0;room-id=123;subscriber=0;tmi-sent-ts=1700000000000;turbo=0;user-id=45;user-type= :dan!dan@dan.tmi.twitch.tv PRIVMSG #somechannel :Kappa",
        );
        assert!(matches!(oob.kind, MessageKind::EmoteOnly));
    }

    #[test]
    fn moderation_events_convert() {
        let event = convert(
            parse(
                "@login=alazymeme;room-id=;target-msg-id=3c92014f-340a-4dc3-a9c9-e5cf182f4a84;tmi-sent-ts=1594561955611 :tmi.twitch.tv CLEARMSG #pajlada :bye",
            ),
            &BadgeMap::builtin(),
            &SevenTvEmotes::default(),
        );
        match event {
            Some(ChatEvent::Delete { message_id, .. }) => {
                assert_eq!(message_id, "3c92014f-340a-4dc3-a9c9-e5cf182f4a84")
            }
            other => panic!("expected Delete, got {other:?}"),
        }

        for raw in [
            // timeout (has ban-duration)
            "@ban-duration=1;room-id=11148817;target-user-id=148973258;tmi-sent-ts=1594553828245 :tmi.twitch.tv CLEARCHAT #pajlada :fabzeef",
            // permanent ban
            "@room-id=11148817;target-user-id=148973258;tmi-sent-ts=1594561360331 :tmi.twitch.tv CLEARCHAT #pajlada :fabzeef",
        ] {
            match convert(parse(raw), &BadgeMap::builtin(), &SevenTvEmotes::default()) {
                Some(ChatEvent::ClearUser { user_id, .. }) => assert_eq!(user_id, "148973258"),
                other => panic!("expected ClearUser, got {other:?}"),
            }
        }

        let clear_all = convert(
            parse("@room-id=40286300;tmi-sent-ts=1594561392337 :tmi.twitch.tv CLEARCHAT #randers"),
            &BadgeMap::builtin(),
            &SevenTvEmotes::default(),
        );
        assert!(matches!(clear_all, Some(ChatEvent::ClearAll { .. })));
    }

    const SUBGIFT: &str = "@badge-info=;badges=;color=;display-name=Gifter;emotes=;flags=;id=g1;login=gifter;mod=0;msg-id=subgift;msg-param-gift-months=1;msg-param-months=2;msg-param-recipient-display-name=Lucky;msg-param-recipient-id=99;msg-param-recipient-user-name=lucky;msg-param-sub-plan-name=Sub;msg-param-sub-plan=1000;room-id=123;subscriber=0;system-msg=Gifter\\sgifted\\sa\\ssub;tmi-sent-ts=1700000000000;user-id=46;user-type= :tmi.twitch.tv USERNOTICE #somechannel";

    #[test]
    fn sub_gifts_handle_direct_community_and_mystery_gifts() {
        let out = convert_msg(SUBGIFT);
        assert!(matches!(out.kind, MessageKind::MembershipGift { count: 1 }));

        let community = SUBGIFT.replacen(
            "msg-id=subgift;",
            "msg-id=subgift;msg-param-community-gift-id=777;",
            1,
        );
        assert!(
            convert(
                parse(&community),
                &BadgeMap::builtin(),
                &SevenTvEmotes::default()
            )
            .is_none()
        );

        let mystery = convert_msg(
            "@badge-info=;badges=;color=;display-name=Gifter;emotes=;flags=;id=g0;login=gifter;mod=0;msg-id=submysterygift;msg-param-mass-gift-count=5;msg-param-origin-id=abc;msg-param-sender-count=5;msg-param-sub-plan=1000;room-id=123;subscriber=0;system-msg=Gifter\\sis\\sgifting\\s5\\ssubs;tmi-sent-ts=1700000000000;user-id=46;user-type= :tmi.twitch.tv USERNOTICE #somechannel",
        );
        assert!(matches!(
            mystery.kind,
            MessageKind::MembershipGift { count: 5 }
        ));
    }

    const RESUB: &str = "@badge-info=subscriber/12;badges=subscriber/12;color=;display-name=Viewer42;emotes=;flags=;id=r1;login=viewer42;mod=0;msg-id=resub;msg-param-cumulative-months=12;msg-param-should-share-streak=0;msg-param-sub-plan-name=Sub;msg-param-sub-plan=1000;room-id=123;subscriber=1;system-msg=Viewer42\\ssubscribed\\sat\\sTier\\s1.\\sThey've\\ssubscribed\\sfor\\s12\\smonths!;tmi-sent-ts=1700000000000;user-id=47;user-type= :viewer42!viewer42@viewer42.tmi.twitch.tv USERNOTICE #somechannel :time flies";

    #[test]
    fn sub_and_resub_handle_months() {
        let out = convert_msg(RESUB);
        match out.kind {
            MessageKind::MembershipJoin { info, months } => {
                assert_eq!(
                    info,
                    "Viewer42 subscribed at Tier 1. They've subscribed for 12 months!"
                );
                assert_eq!(months, Some(12));
            }
            other => panic!("expected MembershipJoin, got {other:?}"),
        }
        assert_eq!(out.text, "time flies");

        let first = RESUB.replacen("msg-id=resub;", "msg-id=sub;", 1).replacen(
            "msg-param-cumulative-months=12;",
            "msg-param-cumulative-months=1;",
            1,
        );
        let first_out = convert_msg(&first);
        assert!(matches!(
            first_out.kind,
            MessageKind::MembershipJoin { months: None, .. }
        ));
    }

    /// A watch streak, which twitch-irc doesn't know (`Unknown`): shape as
    /// seen live, names and ids replaced.
    const WATCH_STREAK: &str = "@badge-info=;badges=;color=;display-name=Viewer42;emotes=emotesv2_0000:10-20;flags=;id=w1;login=viewer42;mod=0;msg-id=viewermilestone;msg-param-category=watch-streak;msg-param-copoReward=450;msg-param-id=w0;msg-param-value=5;room-id=123;subscriber=0;system-msg=Viewer42\\swatched\\s5\\sconsecutive\\sstreams\\sand\\ssparked\\sa\\swatch\\sstreak!;tmi-sent-ts=1700000000000;user-id=47;user-type= :tmi.twitch.tv USERNOTICE #your_channel :5 yippee! :_hypeWave:";

    #[test]
    fn user_notices_convert_to_system_notices() {
        let out = convert_msg(WATCH_STREAK);
        match out.kind {
            MessageKind::SystemNotice { info } => assert_eq!(
                info,
                "Viewer42 watched 5 consecutive streams and sparked a watch streak!"
            ),
            other => panic!("expected SystemNotice, got {other:?}"),
        }
        assert_eq!(out.author.name, "Viewer42");
        assert_eq!(out.text, "5 yippee! :_hypeWave:");
        assert_eq!(out.emotes.len(), 1);
        assert_eq!(out.emotes[0].code, ":_hypeWave:");

        let bits_badge = WATCH_STREAK
            .replacen(
                "msg-id=viewermilestone;",
                "msg-id=bitsbadgetier;msg-param-threshold=1000;",
                1,
            )
            .replacen(
                "Viewer42\\swatched\\s5\\sconsecutive\\sstreams\\sand\\ssparked\\sa\\swatch\\sstreak!",
                "bits\\sbadge\\stier\\snotification",
                1,
            );
        assert!(matches!(
            convert_msg(&bits_badge).kind,
            MessageKind::SystemNotice { info } if info == "Viewer42 earned the 1000 bits badge!"
        ));

        let ann = "@badge-info=;badges=moderator/1;color=#7F5AF0;display-name=Alice;emotes=;flags=;id=ann-1;login=alice;mod=1;msg-id=announcement;msg-param-color=PURPLE;room-id=123;subscriber=0;system-msg=;tmi-sent-ts=1700000000000;user-id=42;user-type=mod :tmi.twitch.tv USERNOTICE #somechannel :Stream starts in 5 minutes!";
        let ann_out = convert_msg(ann);
        assert!(matches!(
            ann_out.kind,
            MessageKind::SystemNotice { info } if info == "Announcement from Alice"
        ));
        assert_eq!(ann_out.text, "Stream starts in 5 minutes!");
    }

    #[test]
    fn raid_missing_profile_image_is_recovered_from_raw_irc() {
        // twitch-irc strictly requires `msg-param-profileImageURL` on raids;
        // when Twitch omits it, twitch-irc emits `ServerMessage::Generic`.
        let raw = "@badge-info=;badges=partner/1;color=#FF69B4;display-name=Kim;emotes=;flags=;id=raid-1;login=kim;mod=0;msg-id=raid;msg-param-displayName=Kim;msg-param-login=kim;msg-param-viewerCount=42;room-id=123;subscriber=0;system-msg=42\\sraiders\\sfrom\\sKim\\shave\\sjoined!;tmi-sent-ts=1700000000000;user-id=99;user-type= :tmi.twitch.tv USERNOTICE #somechannel";
        let irc = IRCMessage::parse(raw).unwrap();
        assert!(ServerMessage::try_from(irc.clone()).is_err());

        let Some(ChatEvent::Message(out)) =
            convert_raw_irc(&irc, &BadgeMap::builtin(), &SevenTvEmotes::default())
        else {
            panic!("expected recovered raid message");
        };
        assert_eq!(out.id, "raid-1");
        assert_eq!(out.author.name, "Kim");
        assert!(out.author.badge_urls.contains_key("partner"));
        assert!(matches!(
            out.kind,
            MessageKind::SystemNotice { info } if info == "42 raiders from Kim have joined!"
        ));
    }

    #[test]
    fn raid_and_watch_streak_synthesize_info_when_system_msg_is_missing() {
        let raid = IRCMessage::parse(
            "@badges=;color=;display-name=Kim;id=r2;login=kim;msg-id=raid;msg-param-displayName=Kim;msg-param-viewerCount=17;room-id=123;tmi-sent-ts=1700000000000;user-id=99 :tmi.twitch.tv USERNOTICE #somechannel",
        )
        .unwrap();
        let Some(ChatEvent::Message(out)) =
            convert_raw_irc(&raid, &BadgeMap::builtin(), &SevenTvEmotes::default())
        else {
            panic!("expected raid notice");
        };
        assert!(matches!(
            out.kind,
            MessageKind::SystemNotice { info } if info == "Kim is raiding with a party of 17!"
        ));

        let streak = IRCMessage::parse(
            "@badges=subscriber/12;color=;display-name=Viewer42;emotes=25:0-4;id=w2;login=viewer42;msg-id=viewermilestone;msg-param-category=watch-streak;msg-param-value=7;room-id=123;tmi-sent-ts=1700000000000;user-id=47 :tmi.twitch.tv USERNOTICE #somechannel :Kappa nice!",
        )
        .unwrap();
        let Some(ChatEvent::Message(out)) =
            convert_raw_irc(&streak, &BadgeMap::builtin(), &SevenTvEmotes::default())
        else {
            panic!("expected watch streak notice");
        };
        assert!(matches!(
            out.kind,
            MessageKind::SystemNotice { info }
                if info == "Viewer42 watched 7 consecutive streams and sparked a watch streak!"
        ));
        assert_eq!(out.text, "Kappa nice!");
        assert_eq!(out.emotes.len(), 1);
        assert_eq!(out.emotes[0].code, "Kappa");

        let shared_raid = "@badge-info=;badges=;color=;display-name=Kim;emotes=;flags=;id=sc-1;login=kim;mod=0;msg-id=sharedchatnotice;msg-param-displayName=Kim;msg-param-viewerCount=25;room-id=123;source-msg-id=raid;subscriber=0;system-msg=;tmi-sent-ts=1700000000000;user-id=99;user-type= :tmi.twitch.tv USERNOTICE #somechannel";
        let shared_out = convert_msg(shared_raid);
        assert!(matches!(
            shared_out.kind,
            MessageKind::SystemNotice { info } if info == "Kim is raiding with a party of 25!"
        ));
    }

    #[test]
    fn privmsg_with_comma_in_badge_info_is_recovered_from_raw_irc() {
        // Prediction titles containing a comma break twitch-irc's badge-info
        // parser, emitting ServerMessage::Generic.
        let raw = "@badge-info=predictions/Yes,\\sdefinitely!;badges=predictions/blue-1,vip/1;color=#00FF00;display-name=Eva;emotes=;id=p-comma;mod=0;room-id=123;subscriber=0;tmi-sent-ts=1700000000000;turbo=0;user-id=88;user-type= :eva!eva@eva.tmi.twitch.tv PRIVMSG #somechannel :let's go!";
        let irc = IRCMessage::parse(raw).unwrap();
        assert!(ServerMessage::try_from(irc.clone()).is_err());

        let Some(ChatEvent::Message(out)) =
            convert_raw_irc(&irc, &BadgeMap::builtin(), &SevenTvEmotes::default())
        else {
            panic!("expected recovered privmsg");
        };
        assert_eq!(out.author.name, "Eva");
        assert_eq!(out.author.badges, vec!["predictions", "vip"]);
        assert!(out.author.badge_urls.contains_key("vip"));
        assert!(out.author.badge_urls.contains_key("predictions"));
        assert_eq!(out.text, "let's go!");
    }

    #[test]
    fn seventv_emotes_resolve_with_native_precedence_and_emote_only() {
        let mut seventv = SevenTvEmotes::default();
        seventv.insert(
            "catJAM".into(),
            chat_7tv::SevenTvEmote {
                url: "https://cdn.7tv.app/emote/01CAT/2x.webp".into(),
                zero_width: false,
            },
        );
        seventv.insert(
            "Kappa".into(),
            chat_7tv::SevenTvEmote {
                url: "https://cdn.7tv.app/emote/01FAKEKAPPA/2x.webp".into(),
                zero_width: false,
            },
        );

        // Mixed native Twitch + 7TV emote-only message; native Twitch wins on `Kappa`.
        let mixed = convert_msg_with(
            "@badge-info=;badges=;color=;display-name=Cara;emotes=25:0-4;id=s1;mod=0;room-id=123;subscriber=0;tmi-sent-ts=1700000000000;turbo=0;user-id=44;user-type= :cara!cara@cara.tmi.twitch.tv PRIVMSG #somechannel :Kappa catJAM",
            &seventv,
        );
        assert!(matches!(mixed.kind, MessageKind::EmoteOnly));
        assert_eq!(mixed.emotes.len(), 2);
        assert_eq!(mixed.emotes[0].code, "Kappa");
        assert!(
            mixed.emotes[0]
                .url
                .starts_with("https://static-cdn.jtvnw.net/")
        );
        assert_eq!(mixed.emotes[1].code, "catJAM");
        assert_eq!(
            mixed.emotes[1].url,
            "https://cdn.7tv.app/emote/01CAT/2x.webp"
        );

        // Pure 7TV emote-only message.
        let pure = convert_msg_with(
            "@badge-info=;badges=;color=;display-name=Cara;emotes=;id=s2;mod=0;room-id=123;subscriber=0;tmi-sent-ts=1700000000000;turbo=0;user-id=44;user-type= :cara!cara@cara.tmi.twitch.tv PRIVMSG #somechannel :catJAM catJAM",
            &seventv,
        );
        assert!(matches!(pure.kind, MessageKind::EmoteOnly));
        assert_eq!(pure.emotes.len(), 1);
        assert_eq!(pure.emotes[0].code, "catJAM");
    }
}
