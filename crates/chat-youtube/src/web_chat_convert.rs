//! Converts YouTube's unofficial web-chat (InnerTube `get_live_chat`) JSON
//! actions into [`chat_core::ChatEvent`]s, matching the official API's
//! [`crate::convert`] output as closely as InnerTube's payload allows.
//!
//! Only used when the official YouTube Data API v3 daily quota is exhausted and
//! the web-chat fallback setting is enabled.

use std::collections::{BTreeMap, HashMap};

use chat_7tv::EmoteMap as SevenTvEmotes;
use chat_core::{Author, BoundedIdSet, ChatEvent, ChatMessage, ChatPlatform, MessageKind};
use jiff::Timestamp;
use serde_json::Value;

use crate::convert::apply_emotes;
use crate::emoji::EmojiMap;
use crate::web_chat::is_code;

/// Converts every recognised action in a `liveChatRenderer` or
/// `liveChatContinuation` JSON object into [`ChatEvent`]s.
///
/// `cutoff`: when handing off mid-stream from the official API, messages with
/// `timestamp <= cutoff` are still recorded in `dedupe` (so later polls don't
/// re-emit them) but suppressed from output to avoid duplicating history the
/// official API already delivered. Moderation actions (`Delete`, `ClearUser`)
/// bypass `cutoff`.
pub(crate) fn convert_actions(
    chat: &Value,
    dedupe: &mut BoundedIdSet,
    emojis: &EmojiMap,
    seventv: &SevenTvEmotes,
    member_badges: &HashMap<String, String>,
    cutoff: Option<Timestamp>,
) -> Vec<ChatEvent> {
    let Some(actions) = chat.get("actions").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(actions.len());
    for action in actions {
        if let Some(event) = convert_action(action, dedupe, emojis, seventv, member_badges, cutoff)
        {
            out.push(event);
        }
    }
    out
}

fn convert_action(
    action: &Value,
    dedupe: &mut BoundedIdSet,
    emojis: &EmojiMap,
    seventv: &SevenTvEmotes,
    member_badges: &HashMap<String, String>,
    cutoff: Option<Timestamp>,
) -> Option<ChatEvent> {
    // Moderation actions bypass dedupe and cutoff: deleting a message sent
    // before handoff (or deleting twice) should still take effect.
    if let Some(deleted) = action.get("markChatItemAsDeletedAction") {
        let message_id = deleted
            .get("targetItemId")
            .or_else(|| deleted.get("targetChatItemId"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())?;
        return Some(ChatEvent::Delete {
            platform: ChatPlatform::YouTube,
            message_id: message_id.to_owned(),
        });
    }

    if let Some(banned) = action.get("markChatItemsByAuthorAsDeletedAction") {
        let user_id = banned
            .get("externalChannelId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())?;
        return Some(ChatEvent::ClearUser {
            platform: ChatPlatform::YouTube,
            user_id: user_id.to_owned(),
        });
    }

    let item = action.pointer("/addChatItemAction/item")?;

    if let Some(r) = item.get("liveChatTextMessageRenderer") {
        return convert_text_message(r, dedupe, emojis, seventv, member_badges, cutoff);
    }
    if let Some(r) = item.get("liveChatPaidMessageRenderer") {
        return convert_paid_message(r, dedupe, emojis, seventv, member_badges, cutoff);
    }
    if let Some(r) = item.get("liveChatPaidStickerRenderer") {
        return convert_paid_sticker(r, dedupe, member_badges, cutoff);
    }
    if let Some(r) = item.get("liveChatMembershipItemRenderer") {
        return convert_membership(r, dedupe, emojis, seventv, member_badges, cutoff);
    }
    if let Some(r) = item.get("liveChatSponsorshipsGiftPurchaseAnnouncementRenderer") {
        return convert_gift_purchase(r, dedupe, member_badges, cutoff);
    }

    // Per-recipient redemption announcements (`liveChatSponsorshipsGiftRedemptionAnnouncementRenderer`),
    // viewer engagement notices, mode changes, placeholders, etc. are skipped
    // (matching the official converter in `convert.rs`).
    None
}

fn convert_text_message(
    r: &Value,
    dedupe: &mut BoundedIdSet,
    emojis: &EmojiMap,
    seventv: &SevenTvEmotes,
    member_badges: &HashMap<String, String>,
    cutoff: Option<Timestamp>,
) -> Option<ChatEvent> {
    let (id, timestamp) = accept_item(r, dedupe, cutoff)?;
    let text = render_runs(r.get("message"));
    let (kind, emotes) = apply_emotes(&text, MessageKind::Text, emojis, seventv);
    let author = parse_author(r, None, member_badges);
    Some(ChatEvent::Message(ChatMessage {
        id,
        platform: ChatPlatform::YouTube,
        author,
        text,
        emotes,
        timestamp,
        kind,
    }))
}

fn convert_paid_message(
    r: &Value,
    dedupe: &mut BoundedIdSet,
    emojis: &EmojiMap,
    seventv: &SevenTvEmotes,
    member_badges: &HashMap<String, String>,
    cutoff: Option<Timestamp>,
) -> Option<ChatEvent> {
    let (id, timestamp) = accept_item(r, dedupe, cutoff)?;
    let amount = text_of(r.get("purchaseAmountText"));
    let tier = superchat_tier(
        r.get("bodyBackgroundColor")
            .or_else(|| r.get("headerBackgroundColor")),
    );
    let (value, currency) = parse_purchase_amount(&amount);
    let text = render_runs(r.get("message"));
    let kind = MessageKind::Donation {
        amount,
        tier,
        value,
        currency,
    };
    let (kind, emotes) = apply_emotes(&text, kind, emojis, seventv);
    let author = parse_author(r, None, member_badges);
    Some(ChatEvent::Message(ChatMessage {
        id,
        platform: ChatPlatform::YouTube,
        author,
        text,
        emotes,
        timestamp,
        kind,
    }))
}

fn convert_paid_sticker(
    r: &Value,
    dedupe: &mut BoundedIdSet,
    member_badges: &HashMap<String, String>,
    cutoff: Option<Timestamp>,
) -> Option<ChatEvent> {
    let (id, timestamp) = accept_item(r, dedupe, cutoff)?;
    let amount_text = text_of(r.get("purchaseAmountText"));
    let (value, currency) = parse_purchase_amount(&amount_text);
    let amount = (!amount_text.is_empty()).then_some(amount_text);
    let tier = superchat_tier(
        r.get("backgroundColor")
            .or_else(|| r.get("moneyChipBackgroundColor")),
    );
    let image_url = largest_https_thumbnail(r.pointer("/sticker/thumbnails"));
    let info = r
        .pointer("/sticker/accessibility/accessibilityData/label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let author = parse_author(r, None, member_badges);
    Some(ChatEvent::Message(ChatMessage {
        id,
        platform: ChatPlatform::YouTube,
        author,
        text: String::new(),
        emotes: Vec::new(),
        timestamp,
        kind: MessageKind::Special {
            image_url,
            amount,
            info,
            tier,
            value,
            currency,
        },
    }))
}

fn convert_membership(
    r: &Value,
    dedupe: &mut BoundedIdSet,
    emojis: &EmojiMap,
    seventv: &SevenTvEmotes,
    member_badges: &HashMap<String, String>,
    cutoff: Option<Timestamp>,
) -> Option<ChatEvent> {
    let (id, timestamp) = accept_item(r, dedupe, cutoff)?;
    let primary = text_of(r.get("headerPrimaryText"));
    let subtext = text_of(r.get("headerSubtext"));
    let (info, months) = if !primary.is_empty() {
        // Milestone: e.g. "Member for 6 months".
        let months = extract_first_u32(&primary);
        (primary, months)
    } else if !subtext.is_empty() {
        // New member: e.g. "Welcome to <Tier>!".
        (subtext, None)
    } else {
        ("New member".to_owned(), None)
    };
    let text = render_runs(r.get("message"));
    let kind = MessageKind::MembershipJoin { info, months };
    let (kind, emotes) = apply_emotes(&text, kind, emojis, seventv);
    let author = parse_author(r, None, member_badges);
    Some(ChatEvent::Message(ChatMessage {
        id,
        platform: ChatPlatform::YouTube,
        author,
        text,
        emotes,
        timestamp,
        kind,
    }))
}

fn convert_gift_purchase(
    r: &Value,
    dedupe: &mut BoundedIdSet,
    member_badges: &HashMap<String, String>,
    cutoff: Option<Timestamp>,
) -> Option<ChatEvent> {
    let (id, timestamp) = accept_item(r, dedupe, cutoff)?;
    let header = r.pointer("/header/liveChatSponsorshipsHeaderRenderer")?;
    let primary = text_of(header.get("primaryText"));
    let count = extract_first_u32(&primary).unwrap_or(1) as usize;
    let fallback_author_id = r.get("authorExternalChannelId").and_then(Value::as_str);
    let author = parse_author(header, fallback_author_id, member_badges);
    Some(ChatEvent::Message(ChatMessage {
        id,
        platform: ChatPlatform::YouTube,
        author,
        text: String::new(),
        emotes: Vec::new(),
        timestamp,
        kind: MessageKind::MembershipGift { count },
    }))
}

/// Checks deduplication and `cutoff` for a chat item renderer.
///
/// Inserts `id` into `dedupe` even when `timestamp <= cutoff`, so replayed
/// history from before a mid-stream handoff stays marked as seen.
fn accept_item(
    r: &Value,
    dedupe: &mut BoundedIdSet,
    cutoff: Option<Timestamp>,
) -> Option<(String, Timestamp)> {
    let id = r
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if !id.is_empty() && !dedupe.insert(id.clone()) {
        return None;
    }
    let timestamp = parse_timestamp_usec(r.get("timestampUsec")).unwrap_or_else(Timestamp::now);
    if cutoff.is_some_and(|c| timestamp <= c) {
        return None;
    }
    Some((id, timestamp))
}

fn parse_timestamp_usec(value: Option<&Value>) -> Option<Timestamp> {
    let usec: i64 = match value? {
        Value::String(s) => s.parse().ok()?,
        Value::Number(n) => n.as_i64()?,
        _ => return None,
    };
    Timestamp::from_microsecond(usec).ok()
}

fn parse_author(
    r: &Value,
    fallback_id: Option<&str>,
    member_badges: &HashMap<String, String>,
) -> Author {
    let id = r
        .get("authorExternalChannelId")
        .and_then(Value::as_str)
        .or(fallback_id)
        .unwrap_or_default()
        .to_owned();
    let name = text_of(r.get("authorName"))
        .trim_start_matches('@')
        .to_owned();
    let avatar_url = largest_https_thumbnail(r.pointer("/authorPhoto/thumbnails"));

    let mut badges: Vec<String> = Vec::new();
    let mut badge_urls: BTreeMap<String, String> = BTreeMap::new();
    let mut push_badge = |name: &str| {
        if !badges.iter().any(|b| b == name) {
            badges.push(name.to_owned());
        }
    };

    if let Some(items) = r.get("authorBadges").and_then(Value::as_array) {
        for badge in items {
            let Some(br) = badge.get("liveChatAuthorBadgeRenderer") else {
                continue;
            };
            if let Some(icon_type) = br.pointer("/icon/iconType").and_then(Value::as_str) {
                match icon_type {
                    "OWNER" => push_badge("owner"),
                    "MODERATOR" => push_badge("moderator"),
                    "VERIFIED" => push_badge("verified"),
                    "MEMBER" => push_badge("member"),
                    _ => {}
                }
            }
            if let Some(url) =
                largest_https_thumbnail(br.pointer("/customThumbnail/thumbnails"))
            {
                push_badge("member");
                badge_urls.insert("member".to_owned(), url);
            }
        }
    }

    if badges.iter().any(|b| b == "member")
        && !badge_urls.contains_key("member")
        && let Some(url) = member_badges.get(&id)
    {
        badge_urls.insert("member".to_owned(), url.clone());
    }

    Author {
        id,
        name,
        color: None,
        badges,
        badge_urls,
        avatar_url,
    }
}

/// Flattens a YouTube text object (`{ "simpleText": "…" }` or `{ "runs": […] }`)
/// into plain text, preserving Unicode emoji and custom emoji `:code:` tokens.
fn render_runs(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if let Some(simple) = value.get("simpleText").and_then(Value::as_str) {
        return simple.to_owned();
    }
    let Some(runs) = value.get("runs").and_then(Value::as_array) else {
        return String::new();
    };
    let mut out = String::new();
    for run in runs {
        if let Some(t) = run.get("text").and_then(Value::as_str) {
            out.push_str(t);
        } else if let Some(emoji) = run.get("emoji") {
            let is_custom = emoji.get("isCustomEmoji").and_then(Value::as_bool) == Some(true);
            if is_custom {
                let code = emoji
                    .get("shortcuts")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .find(|c| is_code(c));
                if let Some(code) = code {
                    out.push_str(code);
                }
            } else if let Some(ch) = emoji
                .get("emojiId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                out.push_str(ch);
            } else if let Some(shortcut) = emoji
                .pointer("/shortcuts/0")
                .and_then(Value::as_str)
            {
                out.push_str(shortcut);
            }
        }
    }
    out
}

fn text_of(value: Option<&Value>) -> String {
    render_runs(value)
}

/// Picks the largest HTTPS thumbnail URL from a `thumbnails` JSON array.
/// Non-HTTPS URLs are ignored (overlay CSP & XSS protection).
pub(crate) fn largest_https_thumbnail(thumbnails: Option<&Value>) -> Option<String> {
    thumbnails
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|t| {
            let url = t
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| u.starts_with("https://"))?;
            let width = t.get("width").and_then(Value::as_u64).unwrap_or(0);
            Some((width, url))
        })
        .max_by_key(|(width, _)| *width)
        .map(|(_, url)| url.to_owned())
}

/// Maps YouTube's Super Chat / Super Sticker ARGB color integer to its tier
/// (1–7), matching the official Data API's `tier` field.
///
/// Compares the lower 24-bit RGB value so both unsigned (`0xFF1E88E5`) and
/// signed 32-bit representations match cleanly.
fn superchat_tier(color: Option<&Value>) -> Option<u32> {
    let raw = color?;
    let rgb = if let Some(u) = raw.as_u64() {
        (u & 0x00FF_FFFF) as u32
    } else {
        let i = raw.as_i64()?;
        (i as u64 & 0x00FF_FFFF) as u32
    };
    match rgb {
        // Tier 1 — Blue (body / header)
        0x1E88E5 | 0x1565C0 => Some(1),
        // Tier 2 — Light blue / Cyan
        0x00E5FF | 0x00B8D4 => Some(2),
        // Tier 3 — Teal / Green
        0x1DE9B6 | 0x00BFA5 => Some(3),
        // Tier 4 — Yellow
        0xFFCA28 | 0xFFB300 => Some(4),
        // Tier 5 — Orange
        0xF57C00 | 0xE65100 => Some(5),
        // Tier 6 — Magenta
        0xE91E63 | 0xC2185B => Some(6),
        // Tier 7 — Red
        0xE62117 | 0xD00000 => Some(7),
        _ => None,
    }
}

/// Extracts the first contiguous base-10 integer in `s` (e.g. `"Member for 6
/// months"` → `Some(6)`, `"Gifted 5 channel memberships"` → `Some(5)`).
fn extract_first_u32(s: &str) -> Option<u32> {
    let start = s.find(|c: char| c.is_ascii_digit())?;
    let digits: String = s[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// Best-effort extraction of numeric `value` and ISO `currency` from YouTube's
/// formatted `purchaseAmountText` (e.g. `"$5.00"`, `"CA$10.00"`, `"€2.00"`,
/// `"¥1,000"`, `"CHF 5.00"`). Returns `(None, None)` if unrecognized; overlay
/// styling and tier reactions rely on `tier` rather than parsed text.
fn parse_purchase_amount(text: &str) -> (Option<f64>, Option<String>) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return (None, None);
    }

    // Split leading currency prefix from numeric portion.
    let Some(first_digit) = trimmed.find(|c: char| c.is_ascii_digit()) else {
        return (None, None);
    };
    let prefix = trimmed[..first_digit].trim();
    let rest = &trimmed[first_digit..];
    let num_end = rest
        .find(|c: char| !c.is_ascii_digit() && c != ',' && c != '.' && !c.is_whitespace())
        .unwrap_or(rest.len());
    let num_str = rest[..num_end].trim();
    let suffix = rest[num_end..].trim();

    let currency_token = if !prefix.is_empty() { prefix } else { suffix };
    let currency = match currency_token {
        "$" | "US$" => Some("USD"),
        "CA$" => Some("CAD"),
        "A$" | "AU$" => Some("AUD"),
        "NZ$" => Some("NZD"),
        "HK$" => Some("HKD"),
        "NT$" => Some("TWD"),
        "MX$" => Some("MXN"),
        "R$" => Some("BRL"),
        "€" => Some("EUR"),
        "£" => Some("GBP"),
        "¥" | "￥" => Some("JPY"),
        "₩" => Some("KRW"),
        "₹" => Some("INR"),
        "₱" => Some("PHP"),
        "zł" => Some("PLN"),
        other if other.len() == 3 && other.bytes().all(|b| b.is_ascii_uppercase()) => Some(other),
        _ => None,
    }
    .map(str::to_owned);

    let value = parse_localized_number(num_str);
    (value, currency)
}

/// Parses `"1,234.56"`, `"1.234,56"`, `"2,00"`, `"500"`, or `"1 000,50"`.
fn parse_localized_number(s: &str) -> Option<f64> {
    let compact: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return None;
    }
    let normalized = match (compact.rfind('.'), compact.rfind(',')) {
        // Both present: whichever comes last is the decimal separator.
        (Some(dot), Some(comma)) if dot > comma => compact.replace(',', ""),
        (Some(_), Some(_)) => compact.replace('.', "").replace(',', "."),
        // Only comma: decimal if followed by 1–2 digits (e.g. "2,00"), else thousands ("1,000").
        (None, Some(comma)) => {
            let after = compact.len() - comma - 1;
            if after == 1 || after == 2 {
                compact.replace(',', ".")
            } else {
                compact.replace(',', "")
            }
        }
        // Only dot or plain digits.
        _ => compact,
    };
    normalized.parse::<f64>().ok().filter(|v| v.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn empty_state() -> (BoundedIdSet, EmojiMap, SevenTvEmotes, HashMap<String, String>) {
        (
            BoundedIdSet::new(64),
            EmojiMap::default(),
            SevenTvEmotes::default(),
            HashMap::new(),
        )
    }

    #[test]
    fn converts_text_message_with_unicode_custom_emoji_and_7tv() {
        let (mut dedupe, mut emojis, mut seventv, badges) = empty_state();
        emojis.insert(
            ":_hype:".into(),
            "https://yt3.ggpht.com/hype=w48-h48".into(),
        );
        seventv.insert(
            "CatJam".into(),
            chat_7tv::SevenTvEmote {
                url: "https://cdn.7tv.app/emote/1/2x.webp".into(),
                zero_width: false,
            },
        );

        let chat = json!({
            "actions": [{
                "addChatItemAction": {
                    "item": {
                        "liveChatTextMessageRenderer": {
                            "id": "ChwKGk1zZzE",
                            "timestampUsec": "1760000000123456",
                            "authorExternalChannelId": "UC_viewer",
                            "authorName": { "simpleText": "@Viewer42" },
                            "authorPhoto": { "thumbnails": [
                                { "url": "https://yt3.ggpht.com/a32", "width": 32 },
                                { "url": "https://yt3.ggpht.com/a64", "width": 64 }
                            ]},
                            "authorBadges": [
                                { "liveChatAuthorBadgeRenderer": {
                                    "icon": { "iconType": "MODERATOR" },
                                    "tooltip": "Moderator"
                                }},
                                { "liveChatAuthorBadgeRenderer": {
                                    "customThumbnail": { "thumbnails": [
                                        { "url": "https://yt3.ggpht.com/b32", "width": 32 }
                                    ]},
                                    "tooltip": "Member (1 year)"
                                }}
                            ],
                            "message": { "runs": [
                                { "text": "hello " },
                                { "emoji": { "emojiId": "😀", "shortcuts": [":grinning:"] } },
                                { "text": " " },
                                { "emoji": {
                                    "isCustomEmoji": true,
                                    "shortcuts": [":_hype:", ":hype:"],
                                    "image": { "thumbnails": [{ "url": "https://yt3.ggpht.com/hype=w48-h48", "width": 48 }] }
                                }},
                                { "text": " CatJam" }
                            ]}
                        }
                    }
                }
            }]
        });

        let events = convert_actions(&chat, &mut dedupe, &emojis, &seventv, &badges, None);
        assert_eq!(events.len(), 1);
        let ChatEvent::Message(msg) = &events[0] else {
            panic!("expected message");
        };
        assert_eq!(msg.id, "ChwKGk1zZzE");
        assert_eq!(msg.author.id, "UC_viewer");
        assert_eq!(msg.author.name, "Viewer42");
        assert_eq!(msg.author.avatar_url.as_deref(), Some("https://yt3.ggpht.com/a64"));
        assert_eq!(msg.author.badges, ["moderator", "member"]);
        assert_eq!(
            msg.author.badge_urls.get("member").map(String::as_str),
            Some("https://yt3.ggpht.com/b32")
        );
        assert_eq!(msg.text, "hello 😀 :_hype: CatJam");
        assert_eq!(msg.emotes.len(), 2);
        assert_eq!(msg.emotes[0].code, ":_hype:");
        assert_eq!(msg.emotes[1].code, "CatJam");
        assert!(matches!(msg.kind, MessageKind::Text));
        assert_eq!(
            msg.timestamp,
            Timestamp::from_microsecond(1_760_000_000_123_456).unwrap()
        );

        // Emote-only message upgrades to EmoteOnly.
        let emote_only_chat = json!({
            "actions": [{
                "addChatItemAction": {
                    "item": {
                        "liveChatTextMessageRenderer": {
                            "id": "ChwKGk1zZzI",
                            "timestampUsec": "1760000001000000",
                            "authorExternalChannelId": "UC_viewer",
                            "authorName": { "simpleText": "Viewer42" },
                            "message": { "runs": [
                                { "emoji": {
                                    "isCustomEmoji": true,
                                    "shortcuts": [":_hype:"]
                                }},
                                { "text": " CatJam" }
                            ]}
                        }
                    }
                }
            }]
        });
        let events = convert_actions(
            &emote_only_chat,
            &mut dedupe,
            &emojis,
            &seventv,
            &badges,
            None,
        );
        let ChatEvent::Message(msg) = &events[0] else {
            panic!("expected message");
        };
        assert!(matches!(msg.kind, MessageKind::EmoteOnly));
    }

    #[test]
    fn converts_super_chat_tiers_and_super_sticker() {
        let (mut dedupe, emojis, seventv, badges) = empty_state();
        let tier_colors: [(u64, u32); 7] = [
            (4280191205, 1),
            (4278248959, 2),
            (4280150454, 3),
            (4294953512, 4),
            (4294278144, 5),
            (4293467747, 6),
            (4293271831, 7),
        ];
        for (idx, (color, expected_tier)) in tier_colors.iter().enumerate() {
            let chat = json!({
                "actions": [{
                    "addChatItemAction": {
                        "item": {
                            "liveChatPaidMessageRenderer": {
                                "id": format!("sc-{idx}"),
                                "timestampUsec": "1760000000000000",
                                "authorExternalChannelId": "UC_donor",
                                "authorName": { "simpleText": "Generous" },
                                "purchaseAmountText": { "simpleText": "$10.00" },
                                "bodyBackgroundColor": color,
                                "message": { "runs": [{ "text": "nice stream!" }] }
                            }
                        }
                    }
                }]
            });
            let events = convert_actions(&chat, &mut dedupe, &emojis, &seventv, &badges, None);
            let ChatEvent::Message(msg) = &events[0] else {
                panic!("expected super chat");
            };
            let MessageKind::Donation {
                amount,
                tier,
                value,
                currency,
            } = &msg.kind
            else {
                panic!("expected donation, got {:?}", msg.kind);
            };
            assert_eq!(amount, "$10.00");
            assert_eq!(*tier, Some(*expected_tier));
            assert_eq!(*value, Some(10.0));
            assert_eq!(currency.as_deref(), Some("USD"));
            assert_eq!(msg.text, "nice stream!");
        }

        // Super Sticker with image URL and accessibility label.
        let sticker = json!({
            "actions": [{
                "addChatItemAction": {
                    "item": {
                        "liveChatPaidStickerRenderer": {
                            "id": "stk-1",
                            "timestampUsec": "1760000000000000",
                            "authorExternalChannelId": "UC_donor",
                            "authorName": { "simpleText": "StickerFan" },
                            "purchaseAmountText": { "simpleText": "¥500" },
                            "backgroundColor": 4280150454u64,
                            "sticker": {
                                "thumbnails": [
                                    { "url": "https://lh3.googleusercontent.com/s72", "width": 72 },
                                    { "url": "https://lh3.googleusercontent.com/s144", "width": 144 }
                                ],
                                "accessibility": { "accessibilityData": { "label": "Cheering pear" } }
                            }
                        }
                    }
                }
            }]
        });
        let events = convert_actions(&sticker, &mut dedupe, &emojis, &seventv, &badges, None);
        let ChatEvent::Message(msg) = &events[0] else {
            panic!("expected sticker");
        };
        let MessageKind::Special {
            image_url,
            amount,
            info,
            tier,
            value,
            currency,
        } = &msg.kind
        else {
            panic!("expected special, got {:?}", msg.kind);
        };
        assert_eq!(
            image_url.as_deref(),
            Some("https://lh3.googleusercontent.com/s144")
        );
        assert_eq!(amount.as_deref(), Some("¥500"));
        assert_eq!(info.as_deref(), Some("Cheering pear"));
        assert_eq!(*tier, Some(3));
        assert_eq!(*value, Some(500.0));
        assert_eq!(currency.as_deref(), Some("JPY"));
    }

    #[test]
    fn converts_memberships_milestones_gifts_and_skips_redemptions() {
        let (mut dedupe, emojis, seventv, badges) = empty_state();
        let chat = json!({
            "actions": [
                {
                    "addChatItemAction": {
                        "item": {
                            "liveChatMembershipItemRenderer": {
                                "id": "mem-new",
                                "timestampUsec": "1760000000000000",
                                "authorExternalChannelId": "UC_m1",
                                "authorName": { "simpleText": "NewFan" },
                                "headerSubtext": { "runs": [{ "text": "Welcome to " }, { "text": "Gold" }, { "text": "!" }] }
                            }
                        }
                    }
                },
                {
                    "addChatItemAction": {
                        "item": {
                            "liveChatMembershipItemRenderer": {
                                "id": "mem-mile",
                                "timestampUsec": "1760000001000000",
                                "authorExternalChannelId": "UC_m2",
                                "authorName": { "simpleText": "VetFan" },
                                "headerPrimaryText": { "runs": [{ "text": "Member for 12 months" }] },
                                "headerSubtext": { "simpleText": "Gold" },
                                "message": { "runs": [{ "text": "happy 1 year!" }] }
                            }
                        }
                    }
                },
                {
                    "addChatItemAction": {
                        "item": {
                            "liveChatSponsorshipsGiftPurchaseAnnouncementRenderer": {
                                "id": "gift-1",
                                "timestampUsec": "1760000002000000",
                                "authorExternalChannelId": "UC_gifter",
                                "header": {
                                    "liveChatSponsorshipsHeaderRenderer": {
                                        "authorName": { "simpleText": "BigGifter" },
                                        "primaryText": { "runs": [
                                            { "text": "Gifted " },
                                            { "text": "5" },
                                            { "text": " memberships" }
                                        ]}
                                    }
                                }
                            }
                        }
                    }
                },
                {
                    "addChatItemAction": {
                        "item": {
                            "liveChatSponsorshipsGiftRedemptionAnnouncementRenderer": {
                                "id": "redeem-1",
                                "timestampUsec": "1760000003000000"
                            }
                        }
                    }
                }
            ]
        });

        let events = convert_actions(&chat, &mut dedupe, &emojis, &seventv, &badges, None);
        assert_eq!(events.len(), 3, "redemption echo must be skipped");

        let ChatEvent::Message(new_mem) = &events[0] else {
            panic!("expected new member");
        };
        let MessageKind::MembershipJoin { info, months } = &new_mem.kind else {
            panic!("expected membership join");
        };
        assert_eq!(info, "Welcome to Gold!");
        assert_eq!(*months, None);

        let ChatEvent::Message(mile) = &events[1] else {
            panic!("expected milestone");
        };
        let MessageKind::MembershipJoin { info, months } = &mile.kind else {
            panic!("expected milestone join");
        };
        assert_eq!(info, "Member for 12 months");
        assert_eq!(*months, Some(12));
        assert_eq!(mile.text, "happy 1 year!");

        let ChatEvent::Message(gift) = &events[2] else {
            panic!("expected gift");
        };
        assert_eq!(gift.author.id, "UC_gifter");
        assert_eq!(gift.author.name, "BigGifter");
        assert!(matches!(gift.kind, MessageKind::MembershipGift { count: 5 }));
    }

    #[test]
    fn moderation_and_cutoff_work_correctly() {
        let (mut dedupe, emojis, seventv, badges) = empty_state();
        let cutoff = Timestamp::from_microsecond(1_760_000_005_000_000).unwrap();

        let chat = json!({
            "actions": [
                {
                    "addChatItemAction": {
                        "item": {
                            "liveChatTextMessageRenderer": {
                                "id": "old-msg",
                                "timestampUsec": "1760000005000000",
                                "authorExternalChannelId": "UC_1",
                                "authorName": { "simpleText": "A" },
                                "message": { "runs": [{ "text": "already seen" }] }
                            }
                        }
                    }
                },
                {
                    "addChatItemAction": {
                        "item": {
                            "liveChatTextMessageRenderer": {
                                "id": "new-msg",
                                "timestampUsec": "1760000006000000",
                                "authorExternalChannelId": "UC_2",
                                "authorName": { "simpleText": "B" },
                                "message": { "runs": [{ "text": "fresh!" }] }
                            }
                        }
                    }
                },
                {
                    "markChatItemAsDeletedAction": {
                        "targetItemId": "old-msg"
                    }
                },
                {
                    "markChatItemsByAuthorAsDeletedAction": {
                        "externalChannelId": "UC_troll"
                    }
                }
            ]
        });

        let events = convert_actions(&chat, &mut dedupe, &emojis, &seventv, &badges, Some(cutoff));
        assert_eq!(events.len(), 3);
        assert!(matches!(&events[0], ChatEvent::Message(m) if m.id == "new-msg"));
        assert!(matches!(
            &events[1],
            ChatEvent::Delete {
                platform: ChatPlatform::YouTube,
                message_id,
            } if message_id == "old-msg"
        ));
        assert!(matches!(
            &events[2],
            ChatEvent::ClearUser {
                platform: ChatPlatform::YouTube,
                user_id,
            } if user_id == "UC_troll"
        ));

        // Even with cutoff removed later, old-msg was recorded in dedupe.
        let replay = convert_actions(&chat, &mut dedupe, &emojis, &seventv, &badges, None);
        assert_eq!(
            replay.len(),
            2,
            "only the two moderation actions bypass dedupe"
        );
    }

    #[test]
    fn parses_various_currency_formats() {
        assert_eq!(
            parse_purchase_amount("$5.00"),
            (Some(5.0), Some("USD".into()))
        );
        assert_eq!(
            parse_purchase_amount("CA$12.50"),
            (Some(12.5), Some("CAD".into()))
        );
        assert_eq!(
            parse_purchase_amount("€2,00"),
            (Some(2.0), Some("EUR".into()))
        );
        assert_eq!(
            parse_purchase_amount("¥1,000"),
            (Some(1000.0), Some("JPY".into()))
        );
        assert_eq!(
            parse_purchase_amount("CHF 25.00"),
            (Some(25.0), Some("CHF".into()))
        );
        assert_eq!(
            parse_purchase_amount("10,50 €"),
            (Some(10.5), Some("EUR".into()))
        );
    }

    #[test]
    fn skips_non_https_avatar_and_badge_urls() {
        let (mut dedupe, emojis, seventv, badges) = empty_state();
        let chat = json!({
            "actions": [{
                "addChatItemAction": {
                    "item": {
                        "liveChatTextMessageRenderer": {
                            "id": "unsafe-1",
                            "timestampUsec": "1760000000000000",
                            "authorExternalChannelId": "UC_x",
                            "authorName": { "simpleText": "X" },
                            "authorPhoto": { "thumbnails": [{ "url": "javascript:alert(1)", "width": 64 }] },
                            "authorBadges": [{
                                "liveChatAuthorBadgeRenderer": {
                                    "customThumbnail": { "thumbnails": [{ "url": "http://insecure.example/b.png", "width": 32 }] }
                                }
                            }],
                            "message": { "runs": [{ "text": "hi" }] }
                        }
                    }
                }
            }]
        });
        let events = convert_actions(&chat, &mut dedupe, &emojis, &seventv, &badges, None);
        let ChatEvent::Message(msg) = &events[0] else {
            panic!("expected message");
        };
        assert_eq!(msg.author.avatar_url, None);
        assert!(msg.author.badge_urls.is_empty());
    }
}
