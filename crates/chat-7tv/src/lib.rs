//! 7TV emote lookup (global + per-channel sets) over the unauthenticated 7TV
//! REST API v3 (`https://api.7tv.app/v3`).
//!
//! No OAuth login or API key is required:
//! - Global emotes come from `GET /v3/emote-sets/global`.
//! - Channel emotes come from `GET /v3/users/{platform}/{platform_id}`, where
//!   `platform` is `"twitch"` (numeric Twitch user ID) or `"google"` (YouTube
//!   `UC…` channel ID — 7TV's v3 REST route names YouTube connections `google`
//!   even though the response's `platform` field is `"YOUTUBE"`). A `404`
//!   simply means that channel has no 7TV account (global emotes still apply).
//!
//! Matched emotes are emitted as standard [`chat_core::EmoteRef`] entries so
//! every overlay theme, widget, chat reaction, and JSON API client gets 7TV
//! support automatically.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use reqwest::StatusCode;
use serde::Deserialize;
use tracing::{debug, warn};

use chat_core::{ChatMessage, EmoteRef, MessageKind};

const DEFAULT_API_BASE: &str = "https://api.7tv.app/v3";
const ALLOWED_CDN_PREFIX: &str = "https://cdn.7tv.app/";
const USER_AGENT: &str = concat!("chat-aggregator/", env!("CARGO_PKG_VERSION"));

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// `ActiveEmoteFlags::ZeroWidth` (`1 << 0`) on a channel/global set entry.
const ACTIVE_ZERO_WIDTH_FLAG: u32 = 1 << 0;
/// `EmoteFlags::ZeroWidth` (`1 << 8`) on the underlying emote object.
const EMOTE_ZERO_WIDTH_FLAG: u32 = 1 << 8;

/// Streaming platforms whose channel IDs 7TV maps to emote sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Platform {
    Twitch,
    YouTube,
}

impl Platform {
    /// The path segment 7TV's `/v3/users/{platform}/{id}` route expects.
    ///
    /// Note that 7TV v3 routes YouTube channel IDs (`UC…`) under `"google"`
    /// (`/v3/users/youtube/…` returns `400 invalid platform`).
    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Twitch => "twitch",
            Platform::YouTube => "google",
        }
    }
}

/// One resolved 7TV emote ready for chat rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SevenTvEmote {
    /// Validated `https://cdn.7tv.app/…` image URL.
    pub url: String,
    /// True if 7TV marks this emote as a zero-width overlay emote.
    pub zero_width: bool,
}

/// Callback invoked whenever a chat source loads its 7TV emote map.
pub type SevenTvSink = Arc<dyn Fn(EmoteMap) + Send + Sync>;

/// Case-sensitive emote code → 7TV emote metadata.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EmoteMap {
    by_code: HashMap<String, SevenTvEmote>,
}

/// Result of fetching a channel's 7TV emotes (optionally merged with global).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChannelSet {
    /// The channel's active 7TV emote set ID, if the channel has one.
    pub emote_set_id: Option<String>,
    /// Resolved emotes (channel emotes override global ones on collision).
    pub emotes: EmoteMap,
}

/// Result of scanning one message's text against an [`EmoteMap`].
#[derive(Debug, Default, Clone)]
pub struct ScanResult {
    /// Unique matched 7TV emotes in first-occurrence order.
    pub emotes: Vec<EmoteRef>,
    /// Byte ranges in `text` of every matched 7TV emote occurrence.
    pub ranges: Vec<Range<usize>>,
}

impl EmoteMap {
    pub fn len(&self) -> usize {
        self.by_code.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_code.is_empty()
    }

    pub fn get(&self, code: &str) -> Option<&SevenTvEmote> {
        self.by_code.get(code)
    }

    /// Inserts or replaces one emote entry.
    pub fn insert(&mut self, code: String, emote: SevenTvEmote) {
        self.by_code.insert(code, emote);
    }

    /// Returns a new map containing `self`'s entries with `other`'s layered on
    /// top (`other` wins on code collision — e.g. channel over global).
    pub fn merged(&self, other: &EmoteMap) -> EmoteMap {
        let mut by_code = self.by_code.clone();
        by_code.extend(other.by_code.iter().map(|(k, v)| (k.clone(), v.clone())));
        EmoteMap { by_code }
    }

    /// Counts entries in `self` that are not identical to `base` (e.g. custom
    /// channel emotes added on top of, or overriding, 7TV's global set).
    pub fn count_diff(&self, base: &EmoteMap) -> usize {
        self.by_code
            .iter()
            .filter(|(code, emote)| base.by_code.get(code.as_str()) != Some(*emote))
            .count()
    }

    /// Parses a `GET /v3/emote-sets/{id}` JSON response.
    pub fn parse_emote_set_json(body: &str) -> anyhow::Result<Self> {
        let set: ApiEmoteSet = serde_json::from_str(body).context("parsing 7TV emote set JSON")?;
        Ok(Self::from_api_set(set))
    }

    /// Parses a `GET /v3/users/{platform}/{id}` JSON response.
    pub fn parse_user_json(body: &str) -> anyhow::Result<ChannelSet> {
        let user: ApiUserConnection =
            serde_json::from_str(body).context("parsing 7TV user JSON")?;
        let Some(set) = user.emote_set else {
            return Ok(ChannelSet::default());
        };
        let emote_set_id = (!set.id.is_empty()).then(|| set.id.clone());
        let emotes = Self::from_api_set(set);
        Ok(ChannelSet {
            emote_set_id,
            emotes,
        })
    }

    fn from_api_set(set: ApiEmoteSet) -> Self {
        let mut by_code = HashMap::with_capacity(set.emotes.len());
        for active in set.emotes {
            let code = active.name;
            if code.is_empty() || code.chars().any(char::is_whitespace) {
                continue;
            }
            let Some(data) = active.data else {
                continue;
            };
            let Some(host) = data.host else {
                continue;
            };
            let Some(url) = build_cdn_url(&host) else {
                continue;
            };
            let zero_width = (active.flags & ACTIVE_ZERO_WIDTH_FLAG) != 0
                || (data.flags & EMOTE_ZERO_WIDTH_FLAG) != 0;
            by_code.insert(code, SevenTvEmote { url, zero_width });
        }
        Self { by_code }
    }

    /// Scans `text` for whitespace-delimited 7TV emote codes in O(words) time.
    ///
    /// Tokens whose byte span overlaps any range in `covered_bytes` or whose
    /// code is already in `existing_codes` are skipped so native platform
    /// emotes keep precedence and `ChatMessage.emotes` stays deduplicated.
    pub fn scan(
        &self,
        text: &str,
        covered_bytes: &[Range<usize>],
        existing_codes: &HashSet<&str>,
    ) -> ScanResult {
        if self.by_code.is_empty() || text.is_empty() {
            return ScanResult::default();
        }

        let mut emotes = Vec::new();
        let mut ranges = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();

        for (start, end) in word_spans(text) {
            if overlaps_any(start..end, covered_bytes) {
                continue;
            }
            let word = &text[start..end];
            if existing_codes.contains(word) {
                continue;
            }
            if let Some(emote) = self.by_code.get(word) {
                ranges.push(start..end);
                if seen.insert(word) {
                    emotes.push(EmoteRef {
                        code: word.to_owned(),
                        url: emote.url.clone(),
                    });
                }
            }
        }

        ScanResult { emotes, ranges }
    }

    /// Enriches an already-converted [`ChatMessage`] with any additional 7TV
    /// emotes found in `msg.text` (e.g. mirroring a Twitch channel's 7TV set
    /// onto YouTube, Picarto, or RPlay).
    ///
    /// Existing emotes in `msg.emotes` keep precedence on overlap or code
    /// collision. If `msg.kind` is [`MessageKind::Text`] and existing + newly
    /// matched emotes cover every non-whitespace character in `msg.text`,
    /// upgrades `msg.kind` to [`MessageKind::EmoteOnly`].
    pub fn enrich_message(&self, msg: &mut ChatMessage) {
        if self.by_code.is_empty() || msg.text.is_empty() {
            return;
        }
        let mut covered = existing_emote_ranges(&msg.text, &msg.emotes);
        let existing: HashSet<&str> = msg.emotes.iter().map(|e| e.code.as_str()).collect();
        let scan = self.scan(&msg.text, &covered, &existing);
        if scan.ranges.is_empty() {
            return;
        }
        msg.emotes.extend(scan.emotes);
        if matches!(msg.kind, MessageKind::Text) {
            covered.extend(scan.ranges);
            if is_emote_only(&msg.text, &covered) {
                msg.kind = MessageKind::EmoteOnly;
            }
        }
    }
}

/// Byte ranges in `text` already matched by `emotes`, using the same token /
/// whole-word rules as `chat-render`.
fn existing_emote_ranges(text: &str, emotes: &[EmoteRef]) -> Vec<Range<usize>> {
    if emotes.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let matched = emotes
            .iter()
            .filter(|e| !e.code.is_empty() && rest.starts_with(e.code.as_str()))
            .filter(|e| is_token_code(&e.code) || is_whole_word(text, i, i + e.code.len()))
            .max_by_key(|e| e.code.len());
        if let Some(emote) = matched {
            let end = i + emote.code.len();
            ranges.push(i..end);
            i = end;
        } else {
            i += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    ranges
}

fn is_token_code(code: &str) -> bool {
    code.len() > 2 && code.starts_with(':') && code.ends_with(':')
}

fn is_whole_word(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    before.is_none_or(char::is_whitespace) && after.is_none_or(char::is_whitespace)
}

/// True if `text` has at least one emote range and every character outside
/// `covered_bytes` is whitespace.
pub fn is_emote_only(text: &str, covered_bytes: &[Range<usize>]) -> bool {
    if covered_bytes.is_empty() {
        return false;
    }
    let mut spans: Vec<Range<usize>> = covered_bytes
        .iter()
        .filter_map(|r| {
            let start = r.start.min(text.len());
            let end = r.end.min(text.len());
            (start < end && text.is_char_boundary(start) && text.is_char_boundary(end))
                .then_some(start..end)
        })
        .collect();
    if spans.is_empty() {
        return false;
    }
    spans.sort_unstable_by_key(|r| r.start);

    let mut cursor = 0;
    for span in spans {
        if span.start > cursor && !text[cursor..span.start].chars().all(char::is_whitespace) {
            return false;
        }
        cursor = cursor.max(span.end);
    }
    text[cursor..].chars().all(char::is_whitespace)
}

/// Builds a `reqwest::Client` configured with timeouts for 7TV API calls.
pub fn http_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("building HTTP client for 7TV")
}

/// Fetches 7TV's global emote set.
pub async fn fetch_global(client: &reqwest::Client) -> anyhow::Result<EmoteMap> {
    fetch_global_from(client, DEFAULT_API_BASE).await
}

/// Fetches 7TV's global emote set with a fresh HTTP client.
pub async fn fetch_global_only() -> anyhow::Result<EmoteMap> {
    let client = http_client()?;
    fetch_global(&client).await
}

/// Fetches a channel's 7TV emote set by platform and platform user/channel ID.
///
/// A `404 Not Found` (channel has no 7TV account) is returned as an empty
/// [`ChannelSet`], not an error.
pub async fn fetch_channel(
    client: &reqwest::Client,
    platform: Platform,
    platform_id: &str,
) -> anyhow::Result<ChannelSet> {
    fetch_channel_from(client, DEFAULT_API_BASE, platform, platform_id).await
}

/// Fetches both global and channel 7TV emotes concurrently and merges them
/// (channel emotes override global ones on code collision).
///
/// If one of the two requests fails, logs a warning and returns whichever half
/// succeeded; returns an error only if both fail.
pub async fn fetch_for_channel(
    platform: Platform,
    platform_id: &str,
) -> anyhow::Result<ChannelSet> {
    let client = http_client()?;
    fetch_for_channel_from(&client, DEFAULT_API_BASE, platform, platform_id).await
}

async fn fetch_global_from(client: &reqwest::Client, api_base: &str) -> anyhow::Result<EmoteMap> {
    let url = format!("{}/emote-sets/global", api_base.trim_end_matches('/'));
    let body = client
        .get(&url)
        .send()
        .await
        .context("requesting 7TV global emotes")?
        .error_for_status()
        .context("7TV global emotes endpoint returned an error")?
        .text()
        .await
        .context("reading 7TV global emotes response")?;
    EmoteMap::parse_emote_set_json(&body)
}

async fn fetch_channel_from(
    client: &reqwest::Client,
    api_base: &str,
    platform: Platform,
    platform_id: &str,
) -> anyhow::Result<ChannelSet> {
    if !is_safe_platform_id(platform_id) {
        bail!("invalid 7TV platform id: {platform_id:?}");
    }
    let url = format!(
        "{}/users/{}/{}",
        api_base.trim_end_matches('/'),
        platform.as_str(),
        platform_id
    );
    let resp = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("requesting 7TV {} user {platform_id}", platform.as_str()))?;
    if resp.status() == StatusCode::NOT_FOUND {
        debug!(
            platform = platform.as_str(),
            platform_id, "channel has no 7TV account"
        );
        return Ok(ChannelSet::default());
    }
    let body = resp
        .error_for_status()
        .with_context(|| {
            format!(
                "7TV {} user {platform_id} endpoint returned an error",
                platform.as_str()
            )
        })?
        .text()
        .await
        .context("reading 7TV user response")?;
    EmoteMap::parse_user_json(&body)
}

async fn fetch_for_channel_from(
    client: &reqwest::Client,
    api_base: &str,
    platform: Platform,
    platform_id: &str,
) -> anyhow::Result<ChannelSet> {
    let (global_res, channel_res) = tokio::join!(
        fetch_global_from(client, api_base),
        fetch_channel_from(client, api_base, platform, platform_id),
    );
    match (global_res, channel_res) {
        (Ok(global), Ok(channel)) => Ok(ChannelSet {
            emote_set_id: channel.emote_set_id,
            emotes: global.merged(&channel.emotes),
        }),
        (Ok(global), Err(err)) => {
            warn!(
                platform = platform.as_str(),
                platform_id, "couldn't load 7TV channel emotes, using global set only: {err:#}"
            );
            Ok(ChannelSet {
                emote_set_id: None,
                emotes: global,
            })
        }
        (Err(err), Ok(channel)) => {
            warn!(
                platform = platform.as_str(),
                platform_id, "couldn't load 7TV global emotes, using channel set only: {err:#}"
            );
            Ok(channel)
        }
        (Err(global_err), Err(channel_err)) => Err(channel_err).with_context(|| {
            format!("loading 7TV emotes failed (global also failed: {global_err:#})")
        }),
    }
}

fn is_safe_platform_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Builds and validates an HTTPS CDN URL from a 7TV `host` object.
///
/// Only URLs under `https://cdn.7tv.app/` are accepted.
fn build_cdn_url(host: &ApiHost) -> Option<String> {
    let base = host.url.trim().trim_end_matches('/');
    let https_base = if let Some(rest) = base.strip_prefix("//") {
        format!("https://{rest}")
    } else if base.starts_with("https://") {
        base.to_owned()
    } else {
        return None;
    };
    if !https_base.starts_with(ALLOWED_CDN_PREFIX)
        || https_base.contains("..")
        || https_base
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }

    let file = pick_best_file(&host.files)?;
    if file.is_empty()
        || file.contains('/')
        || file.contains('\\')
        || file.contains("..")
        || file.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }

    Some(format!("{https_base}/{file}"))
}

/// Picks the best image variant for overlay rendering: prefers `2x.webp`
/// (matching Twitch's 2x scale with broad OBS/browser animated WebP support),
/// falling back to other WebP sizes, then GIF/PNG, and finally AVIF.
fn pick_best_file(files: &[ApiHostFile]) -> Option<&str> {
    for preferred in ["2x.webp", "3x.webp", "1x.webp", "4x.webp"] {
        if let Some(file) = files.iter().find(|f| f.name == preferred) {
            return Some(&file.name);
        }
    }
    if let Some(file) = files.iter().find(|f| {
        (f.format.eq_ignore_ascii_case("WEBP") || f.name.ends_with(".webp"))
            && !f.name.contains("_static")
    }) {
        return Some(&file.name);
    }
    if let Some(file) = files
        .iter()
        .find(|f| f.format.eq_ignore_ascii_case("WEBP") || f.name.ends_with(".webp"))
    {
        return Some(&file.name);
    }
    for preferred in ["2x.gif", "2x.png", "1x.gif", "1x.png"] {
        if let Some(file) = files.iter().find(|f| f.name == preferred) {
            return Some(&file.name);
        }
    }
    if let Some(file) = files
        .iter()
        .find(|f| !f.format.eq_ignore_ascii_case("AVIF") && !f.name.ends_with(".avif"))
    {
        return Some(&file.name);
    }
    for preferred in ["2x.avif", "3x.avif", "1x.avif", "4x.avif"] {
        if let Some(file) = files.iter().find(|f| f.name == preferred) {
            return Some(&file.name);
        }
    }
    files.first().map(|f| f.name.as_str())
}

/// Yields `(start, end)` byte spans of whitespace-delimited words in `text`.
fn word_spans(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut i = 0;
    std::iter::from_fn(move || {
        let rest = &text[i..];
        let leading = rest
            .char_indices()
            .find(|(_, c)| !c.is_whitespace())
            .map(|(offset, _)| offset)?;
        let start = i + leading;
        let tail = &text[start..];
        let len = tail
            .char_indices()
            .find(|(_, c)| c.is_whitespace())
            .map_or(tail.len(), |(offset, _)| offset);
        let end = start + len;
        i = end;
        Some((start, end))
    })
}

fn overlaps_any(span: Range<usize>, covered: &[Range<usize>]) -> bool {
    covered
        .iter()
        .any(|other| other.start < span.end && span.start < other.end)
}

#[derive(Deserialize)]
struct ApiUserConnection {
    #[serde(default)]
    emote_set: Option<ApiEmoteSet>,
}

#[derive(Deserialize)]
struct ApiEmoteSet {
    #[serde(default)]
    id: String,
    #[serde(default)]
    emotes: Vec<ApiActiveEmote>,
}

#[derive(Deserialize)]
struct ApiActiveEmote {
    #[serde(default)]
    name: String,
    #[serde(default)]
    flags: u32,
    #[serde(default)]
    data: Option<ApiEmoteData>,
}

#[derive(Deserialize)]
struct ApiEmoteData {
    #[serde(default)]
    flags: u32,
    #[serde(default)]
    host: Option<ApiHost>,
}

#[derive(Deserialize)]
struct ApiHost {
    #[serde(default)]
    url: String,
    #[serde(default)]
    files: Vec<ApiHostFile>,
}

#[derive(Deserialize)]
struct ApiHostFile {
    #[serde(default)]
    name: String,
    #[serde(default)]
    format: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::http::StatusCode;
    use axum::routing::get;
    use tokio::net::TcpListener;

    const SAMPLE_GLOBAL_JSON: &str = r#"{
        "id": "global",
        "name": "Global Emotes",
        "emotes": [
            {
                "id": "01GLOBAL1",
                "name": "KEKW",
                "flags": 0,
                "data": {
                    "id": "01GLOBAL1",
                    "name": "KEKW",
                    "flags": 0,
                    "host": {
                        "url": "//cdn.7tv.app/emote/01GLOBAL1",
                        "files": [
                            { "name": "1x.avif", "format": "AVIF" },
                            { "name": "1x.webp", "format": "WEBP" },
                            { "name": "2x.webp", "format": "WEBP" },
                            { "name": "4x.webp", "format": "WEBP" }
                        ]
                    }
                }
            },
            {
                "id": "01GLOBAL2",
                "name": "cvHazmat",
                "flags": 0,
                "data": {
                    "id": "01GLOBAL2",
                    "name": "cvHazmat",
                    "flags": 256,
                    "host": {
                        "url": "//cdn.7tv.app/emote/01GLOBAL2",
                        "files": [
                            { "name": "1x.webp", "format": "WEBP" }
                        ]
                    }
                }
            },
            {
                "id": "01EVIL",
                "name": "EvilEmote",
                "flags": 0,
                "data": {
                    "flags": 0,
                    "host": {
                        "url": "//evil.example/emote/01EVIL",
                        "files": [{ "name": "2x.webp", "format": "WEBP" }]
                    }
                }
            }
        ]
    }"#;

    const SAMPLE_USER_JSON: &str = r#"{
        "id": "12345",
        "platform": "TWITCH",
        "username": "streamer",
        "emote_set": {
            "id": "01SET123",
            "name": "Main Set",
            "emotes": [
                {
                    "id": "01CHAN1",
                    "name": "catJAM",
                    "flags": 0,
                    "data": {
                        "name": "originalCatJAM",
                        "flags": 0,
                        "host": {
                            "url": "//cdn.7tv.app/emote/01CHAN1",
                            "files": [
                                { "name": "2x.webp", "format": "WEBP" }
                            ]
                        }
                    }
                },
                {
                    "id": "01CHAN2",
                    "name": "KEKW",
                    "flags": 1,
                    "data": {
                        "name": "KEKW_custom",
                        "flags": 0,
                        "host": {
                            "url": "https://cdn.7tv.app/emote/01CHAN2",
                            "files": [
                                { "name": "2x.webp", "format": "WEBP" }
                            ]
                        }
                    }
                }
            ]
        }
    }"#;

    #[test]
    fn parses_emote_set_prefers_2x_webp_rejects_offsite_and_detects_zero_width() {
        let map = EmoteMap::parse_emote_set_json(SAMPLE_GLOBAL_JSON).unwrap();
        assert_eq!(map.len(), 2);

        let kekw = map.get("KEKW").unwrap();
        assert_eq!(kekw.url, "https://cdn.7tv.app/emote/01GLOBAL1/2x.webp");
        assert!(!kekw.zero_width);

        // Data-level ZeroWidth (1 << 8 = 256) and fallback to 1x.webp when 2x is absent.
        let hazmat = map.get("cvHazmat").unwrap();
        assert_eq!(hazmat.url, "https://cdn.7tv.app/emote/01GLOBAL2/1x.webp");
        assert!(hazmat.zero_width);

        // Non-7TV CDN host is dropped.
        assert_eq!(map.get("EvilEmote"), None);
    }

    #[test]
    fn parses_user_aliases_active_zero_width_and_merges_channel_over_global() {
        let global = EmoteMap::parse_emote_set_json(SAMPLE_GLOBAL_JSON).unwrap();
        let channel = EmoteMap::parse_user_json(SAMPLE_USER_JSON).unwrap();
        assert_eq!(channel.emote_set_id.as_deref(), Some("01SET123"));

        // Channel alias `catJAM` is used, not `originalCatJAM`.
        assert!(channel.emotes.get("catJAM").is_some());
        assert!(channel.emotes.get("originalCatJAM").is_none());

        // Active-level ZeroWidth (1 << 0 = 1) is detected.
        assert!(channel.emotes.get("KEKW").unwrap().zero_width);

        let merged = global.merged(&channel.emotes);
        assert_eq!(merged.len(), 3);
        assert_eq!(
            merged.get("KEKW").unwrap().url,
            "https://cdn.7tv.app/emote/01CHAN2/2x.webp",
            "channel emote overrides global"
        );
        assert!(merged.get("cvHazmat").is_some());
        assert!(merged.get("catJAM").is_some());
    }

    #[test]
    fn scans_words_respects_covered_ranges_and_existing_codes() {
        let global = EmoteMap::parse_emote_set_json(SAMPLE_GLOBAL_JSON).unwrap();
        let channel = EmoteMap::parse_user_json(SAMPLE_USER_JSON).unwrap();
        let map = global.merged(&channel.emotes);

        // Partial word `catJAMs` must not match; case-sensitive `kekw` must not match.
        let existing = HashSet::from(["KEKW"]);
        let text = "hi catJAM catJAMs kekw KEKW cvHazmat catJAM";
        let res = map.scan(text, &[], &existing);
        let codes: Vec<&str> = res.emotes.iter().map(|e| e.code.as_str()).collect();
        assert_eq!(codes, ["catJAM", "cvHazmat"]);
        // Two occurrences of `catJAM` + one of `cvHazmat`.
        assert_eq!(res.ranges.len(), 3);

        // Covered native range skips the overlapping token.
        let text2 = "catJAM cvHazmat";
        let res2 = map.scan(text2, std::slice::from_ref(&(0..6)), &HashSet::new());
        let codes2: Vec<&str> = res2.emotes.iter().map(|e| e.code.as_str()).collect();
        assert_eq!(codes2, ["cvHazmat"]);
    }

    #[test]
    fn detects_emote_only_with_mixed_native_and_7tv_ranges() {
        let text = "  Kappa  catJAM\t";
        assert!(is_emote_only(text, &[2..7, 9..15]));
        assert!(!is_emote_only("Kappa hi catJAM", &[0..5, 9..15]));
        assert!(!is_emote_only("   ", &[]));
        // Multibyte text outside emote span.
        assert!(!is_emote_only(
            "日本語 catJAM",
            std::slice::from_ref(&(10..16))
        ));
        // Out-of-bounds native range clamped safely.
        assert!(is_emote_only("Kappa", std::slice::from_ref(&(0..99))));
    }

    #[tokio::test]
    async fn fetches_global_and_channel_and_treats_404_as_global_only() {
        let app = Router::new()
            .route("/emote-sets/global", get(|| async { SAMPLE_GLOBAL_JSON }))
            .route("/users/twitch/12345", get(|| async { SAMPLE_USER_JSON }))
            .route(
                "/users/google/UCmissing",
                get(|| async { StatusCode::NOT_FOUND }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = http_client().unwrap();

        let twitch = fetch_for_channel_from(&client, &base, Platform::Twitch, "12345")
            .await
            .unwrap();
        assert_eq!(twitch.emote_set_id.as_deref(), Some("01SET123"));
        assert_eq!(twitch.emotes.len(), 3);
        assert_eq!(
            twitch.emotes.get("KEKW").unwrap().url,
            "https://cdn.7tv.app/emote/01CHAN2/2x.webp"
        );

        let yt_missing = fetch_for_channel_from(&client, &base, Platform::YouTube, "UCmissing")
            .await
            .unwrap();
        assert_eq!(yt_missing.emote_set_id, None);
        assert_eq!(yt_missing.emotes.len(), 2);

        server.abort();
    }

    #[test]
    fn enriches_messages_preserving_existing_emotes_and_upgrading_emote_only() {
        let mut map = EmoteMap::default();
        map.insert(
            "catJAM".into(),
            SevenTvEmote {
                url: "https://cdn.7tv.app/emote/01CAT/2x.webp".into(),
                zero_width: false,
            },
        );
        map.insert(
            "KEKW".into(),
            SevenTvEmote {
                url: "https://cdn.7tv.app/emote/01TWITCH_KEKW/2x.webp".into(),
                zero_width: false,
            },
        );

        let mut msg = chat_core::demo::sample_messages(0).remove(0);
        msg.text = ":yt: KEKW catJAM".into();
        msg.kind = MessageKind::Text;
        msg.emotes = vec![
            EmoteRef {
                code: ":yt:".into(),
                url: "https://yt3.ggpht.com/yt".into(),
            },
            EmoteRef {
                code: "KEKW".into(),
                url: "https://cdn.7tv.app/emote/01YT_KEKW/2x.webp".into(),
            },
        ];

        map.enrich_message(&mut msg);
        assert!(matches!(msg.kind, MessageKind::EmoteOnly));
        assert_eq!(msg.emotes.len(), 3);
        // Existing YouTube KEKW was not overwritten.
        assert_eq!(
            msg.emotes[1].url,
            "https://cdn.7tv.app/emote/01YT_KEKW/2x.webp"
        );
        assert_eq!(msg.emotes[2].code, "catJAM");
        assert_eq!(msg.emotes[2].url, "https://cdn.7tv.app/emote/01CAT/2x.webp");

        // Text with non-emote words stays `MessageKind::Text`.
        let mut text_msg = chat_core::demo::sample_messages(0).remove(0);
        text_msg.text = "hello catJAM".into();
        text_msg.kind = MessageKind::Text;
        text_msg.emotes = Vec::new();
        map.enrich_message(&mut text_msg);
        assert!(matches!(text_msg.kind, MessageKind::Text));
        assert_eq!(text_msg.emotes.len(), 1);
    }

    #[test]
    fn rejects_unsafe_platform_ids_and_filenames() {
        assert!(!is_safe_platform_id(""));
        assert!(!is_safe_platform_id("../global"));
        assert!(!is_safe_platform_id("123/456"));
        assert!(is_safe_platform_id("12345678"));
        assert!(is_safe_platform_id("UC_x5XG1OV2P6uZZ5FSM9Ttw"));

        let bad_file = ApiHost {
            url: "//cdn.7tv.app/emote/01ABC".into(),
            files: vec![ApiHostFile {
                name: "../secret.webp".into(),
                format: "WEBP".into(),
            }],
        };
        assert_eq!(build_cdn_url(&bad_file), None);
    }
}
