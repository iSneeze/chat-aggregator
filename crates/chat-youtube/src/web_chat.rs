//! Learns custom emoji (`:code:` → image) and custom membership badges
//! (`author_channel_id` → badge image) from YouTube's own web chat: the API
//! sends only `:code:` and `is_chat_sponsor: true`.
//!
//! The chat page (`/live_chat?v=<video id>`) and the requests it makes for
//! new messages (`youtubei/v1/live_chat/get_live_chat`) carry every
//! message's emoji with its codes and image, plus each member's custom loyalty
//! badge thumbnail. This reads them the way the page does, without a login,
//! and keeps only the emoji and member badges: the messages themselves still
//! come from the API. (Measured 2026-10-20.)
//!
//! Unofficial: YouTube can change any of it at any time. So everything here
//! is best effort: problems are logged and retried slowly, and never touch
//! the chat itself.

use std::collections::HashMap;
use std::sync::RwLock;
use std::time::Duration;

use anyhow::Context;
use chat_7tv::EmoteMap as SevenTvEmotes;
use chat_core::{Activity, BoundedIdSet, ChatEvent, Reporter};
use jiff::Timestamp;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, info, warn};

use crate::emoji_cache::BroadcastEmojis;
use crate::quota::{self, ResetDeadline};
use crate::web_chat_convert;

/// One learned mapping: `(:code:, url)` for an emoji or `(author_id, url)`
/// for a custom member badge.
pub type Learned = (String, String);

/// New emoji and custom member badges learned from one web-chat response.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LearnedBatch {
    pub emojis: Vec<Learned>,
    pub member_badges: Vec<Learned>,
}

impl LearnedBatch {
    fn is_empty(&self) -> bool {
        self.emojis.is_empty() && self.member_badges.is_empty()
    }
}

/// What `learn` has already sent on the channel, across page reloads.
#[derive(Default)]
struct Sent {
    emojis: HashMap<String, String>,
    member_badges: HashMap<String, String>,
}

pub(crate) const YOUTUBE: &str = "https://www.youtube.com";

/// YouTube answers anything that doesn't look like a browser with a stub
/// page without the chat (a short `Mozilla/5.0` isn't enough).
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:130.0) Gecko/20100101 Firefox/130.0";

/// Between polls, when YouTube doesn't say (it suggests 10 s).
const POLL_DEFAULT: Duration = Duration::from_secs(10);
/// Bounds for YouTube's suggestion: never hammer it, never fall far behind.
const POLL_MIN: Duration = Duration::from_secs(1);
const POLL_MAX: Duration = Duration::from_secs(30);
/// Tighter upper bound when web chat is delivering live messages (not just
/// passive emoji learning) so chat stays responsive without hammering YouTube.
const FALLBACK_POLL_MAX: Duration = Duration::from_secs(10);

/// After a failure in passive emoji learning, wait this long, doubling up to `RETRY_MAX`.
const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(10 * 60);

/// After a transient failure in active fallback mode, retry faster.
const FALLBACK_RETRY_FIRST: Duration = Duration::from_secs(5);
const FALLBACK_RETRY_MAX: Duration = Duration::from_secs(60);

/// The page has no chat for us: switched off, members-only (we're not
/// logged in), or over. Look again after a while; the API side decides
/// whether the source keeps running.
const NO_CHAT_RETRY: Duration = Duration::from_secs(5 * 60);

/// A running reader. Dropping it stops the reader.
pub(crate) struct Reader {
    learned: mpsc::Receiver<LearnedBatch>,
    // `AbortOnDropHandle`: the task is cancelled when this is dropped, so a
    // finished broadcast (or a stopped source) leaves nothing running.
    _task: AbortOnDropHandle<()>,
}

impl Reader {
    /// Starts reading the web chat of `video_id`.
    pub(crate) fn start(http: reqwest::Client, video_id: String) -> Self {
        let (tx, learned) = mpsc::channel(16);
        let task = tokio::spawn(learn(http, YOUTUBE.to_string(), video_id, tx));
        Self {
            learned,
            _task: AbortOnDropHandle::new(task),
        }
    }

    /// A reader fed by the test through the returned sender.
    #[cfg(test)]
    pub(crate) fn fake() -> (mpsc::Sender<LearnedBatch>, Self) {
        let (tx, learned) = mpsc::channel(16);
        let task = AbortOnDropHandle::new(tokio::spawn(async {}));
        (
            tx,
            Self {
                learned,
                _task: task,
            },
        )
    }

    /// Emoji and member badges learned since the last call, without waiting.
    pub(crate) fn try_recv(&mut self) -> Option<LearnedBatch> {
        self.learned.try_recv().ok()
    }
}

/// Follows the web chat until `learned` closes, sending emoji and member
/// badges not sent before. `base`: YouTube's address (a local server in tests).
pub async fn learn(
    http: reqwest::Client,
    base: String,
    video_id: String,
    learned: mpsc::Sender<LearnedBatch>,
) {
    let mut sent = Sent::default();
    let mut retry = RETRY_FIRST;
    let mut said_no_chat = false;
    loop {
        let wait = match follow(&http, &base, &video_id, &mut sent, &learned).await {
            Ok(Stop::ReceiverGone) => return,
            Ok(Stop::Reload) => {
                debug!("web chat asks for a reload");
                retry = RETRY_FIRST;
                POLL_DEFAULT
            }
            Ok(Stop::NoChat) => {
                if !said_no_chat {
                    info!(
                        video_id,
                        "no web chat to learn emoji/badges from (members-only or chat off?)"
                    );
                    said_no_chat = true;
                }
                NO_CHAT_RETRY
            }
            Err(e) => {
                warn!(?retry, "learning emoji/badges from the web chat: {e:#}");
                let wait = retry;
                retry = (retry * 2).min(RETRY_MAX);
                wait
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// Why `follow` stopped (when it didn't fail).
#[derive(Debug, PartialEq)]
enum Stop {
    /// Nobody listens anymore: the broadcast or the source is over.
    ReceiverGone,
    /// YouTube wants the page loaded again (the position went stale).
    Reload,
    /// No chat to follow (see `NO_CHAT_RETRY`).
    NoChat,
}

/// Fetches `/live_chat?v=<video_id>` and parses its client version and
/// `liveChatRenderer` (if chat is present).
async fn fetch_chat_page(
    http: &reqwest::Client,
    base: &str,
    video_id: &str,
) -> anyhow::Result<Option<(String, Value)>> {
    // `parse_with_params` percent-encodes the id, so it can't add
    // parameters of its own.
    let url = reqwest::Url::parse_with_params(&format!("{base}/live_chat"), [("v", video_id)])?;
    let html = http
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .await
        .context("loading the chat page")?
        .error_for_status()?
        .text()
        .await?;
    let (client_version, mut data) = parse_page(&html)?;
    let chat = data
        .pointer_mut("/contents/liveChatRenderer")
        .map(Value::take);
    Ok(chat.map(|c| (client_version, c)))
}

/// Polls `youtubei/v1/live_chat/get_live_chat` for one continuation batch.
async fn poll_continuation(
    http: &reqwest::Client,
    base: &str,
    client_version: &str,
    continuation: &str,
) -> anyhow::Result<Option<Value>> {
    // What the page itself sends: who's asking, and where it left off.
    let body = serde_json::json!({
        "context": { "client": { "clientName": "WEB", "clientVersion": client_version } },
        "continuation": continuation,
    });
    let mut answer: Value = http
        .post(format!(
            "{base}/youtubei/v1/live_chat/get_live_chat?prettyPrint=false"
        ))
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .json(&body)
        .send()
        .await
        .context("polling the web chat")?
        .error_for_status()?
        .json()
        .await
        .context("the web chat answered with something other than JSON")?;
    Ok(answer
        .pointer_mut("/continuationContents/liveChatContinuation")
        .map(Value::take))
}

/// Loads the chat page, then polls for new messages until something
/// interrupts that.
async fn follow(
    http: &reqwest::Client,
    base: &str,
    video_id: &str,
    sent: &mut Sent,
    learned: &mpsc::Sender<LearnedBatch>,
) -> anyhow::Result<Stop> {
    let Some((client_version, chat)) = fetch_chat_page(http, base, video_id).await? else {
        return Ok(Stop::NoChat);
    };
    if !send_new(&chat, sent, learned).await {
        return Ok(Stop::ReceiverGone);
    }

    let mut next = next_poll(&chat, POLL_MAX);
    loop {
        let (continuation, wait) = match next {
            Next::Poll { continuation, wait } => (continuation, wait),
            Next::Reload => return Ok(Stop::Reload),
            Next::Ended => return Ok(Stop::NoChat),
        };
        tokio::time::sleep(wait).await;
        let Some(chat) = poll_continuation(http, base, &client_version, &continuation).await?
        else {
            return Ok(Stop::NoChat);
        };
        if !send_new(&chat, sent, learned).await {
            return Ok(Stop::ReceiverGone);
        }
        next = next_poll(&chat, POLL_MAX);
    }
}

/// Why [`run_fallback`] returned.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FallbackEnd {
    /// Daily quota reset time was reached: switch back to the official API.
    ResetReached {
        /// Latest message timestamp delivered during fallback, used as a
        /// cutoff when re-attaching to gRPC so history replays don't duplicate.
        last_message_at: Option<Timestamp>,
    },
    /// The broadcast's chat ended after we had successfully attached.
    BroadcastEnded,
    /// The web chat page had no chat on initial attach (e.g. members-only
    /// stream or chat switched off — logged-out InnerTube can't read it).
    Unavailable,
    /// Downstream receiver is gone: the server is shutting down.
    ReceiverGone,
}

/// Runs InnerTube web chat as an active message source for `video_id`,
/// delivering [`ChatEvent`]s on `tx` and continuing to learn custom emoji and
/// member badges into `emojis`.
///
/// When `deadline` is `Some`, stops cleanly once the daily quota reset time is
/// reached so the caller can return to the official API.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_fallback(
    http: &reqwest::Client,
    video_id: &str,
    deadline: Option<&ResetDeadline>,
    cutoff: Option<Timestamp>,
    emojis: &mut BroadcastEmojis,
    seventv: &RwLock<SevenTvEmotes>,
    tx: &mpsc::Sender<ChatEvent>,
    activity: &Reporter,
) -> FallbackEnd {
    run_fallback_at(
        http, YOUTUBE, video_id, deadline, cutoff, emojis, seventv, tx, activity,
    )
    .await
}

/// Standalone InnerTube live-chat reader for `video_id` (used by the
/// `listen_youtube --web-chat` CLI example for live smoke testing).
pub async fn read_live_chat(
    http: reqwest::Client,
    video_id: String,
    tx: mpsc::Sender<ChatEvent>,
    activity: Reporter,
) {
    let mut emojis = BroadcastEmojis::new(crate::EmojiMap::default(), None, None, None);
    let seventv = RwLock::new(SevenTvEmotes::default());
    let _ = run_fallback(
        &http, &video_id, None, None, &mut emojis, &seventv, &tx, &activity,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_fallback_at(
    http: &reqwest::Client,
    base: &str,
    video_id: &str,
    deadline: Option<&ResetDeadline>,
    initial_cutoff: Option<Timestamp>,
    emojis: &mut BroadcastEmojis,
    seventv: &RwLock<SevenTvEmotes>,
    tx: &mpsc::Sender<ChatEvent>,
    activity: &Reporter,
) -> FallbackEnd {
    let mut sent = Sent::default();
    let mut dedupe = BoundedIdSet::new(2048);
    let mut attached = false;
    let mut last_message_at = initial_cutoff;
    let mut retry = FALLBACK_RETRY_FIRST;

    loop {
        if deadline.is_some_and(ResetDeadline::is_reached) {
            return FallbackEnd::ResetReached { last_message_at };
        }
        // On a page reload after we already delivered messages, use the latest
        // delivered timestamp as cutoff so reload snapshots don't replay old
        // chat even if `dedupe` rolled over.
        let cutoff = last_message_at.or(initial_cutoff);
        match follow_fallback(
            http,
            base,
            video_id,
            deadline,
            cutoff,
            &mut attached,
            &mut last_message_at,
            &mut sent,
            &mut dedupe,
            emojis,
            seventv,
            tx,
            activity,
        )
        .await
        {
            Ok(FallbackStep::End(end)) => return end,
            Ok(FallbackStep::Reload) => {
                debug!("web chat fallback asks for a reload");
                retry = FALLBACK_RETRY_FIRST;
                if sleep_step(POLL_MIN, deadline).await {
                    return FallbackEnd::ResetReached { last_message_at };
                }
            }
            Err(e) => {
                let status_msg = match deadline {
                    Some(d) => format!(
                        "YouTube web chat fallback error, retrying in {} s (quota resets at {})",
                        retry.as_secs(),
                        d.label
                    ),
                    None => format!(
                        "YouTube web chat error, retrying in {} s",
                        retry.as_secs()
                    ),
                };
                activity.set(Activity::Degraded(status_msg));
                warn!(?retry, "YouTube web chat fallback failed: {e:#}");
                let wait = retry;
                retry = (retry * 2).min(FALLBACK_RETRY_MAX);
                if sleep_step(wait, deadline).await {
                    return FallbackEnd::ResetReached { last_message_at };
                }
            }
        }
    }
}

enum FallbackStep {
    End(FallbackEnd),
    Reload,
}

#[allow(clippy::too_many_arguments)]
async fn follow_fallback(
    http: &reqwest::Client,
    base: &str,
    video_id: &str,
    deadline: Option<&ResetDeadline>,
    cutoff: Option<Timestamp>,
    attached: &mut bool,
    last_message_at: &mut Option<Timestamp>,
    sent: &mut Sent,
    dedupe: &mut BoundedIdSet,
    emojis: &mut BroadcastEmojis,
    seventv: &RwLock<SevenTvEmotes>,
    tx: &mpsc::Sender<ChatEvent>,
    activity: &Reporter,
) -> anyhow::Result<FallbackStep> {
    let Some((client_version, page_chat)) = fetch_chat_page(http, base, video_id).await? else {
        return Ok(FallbackStep::End(if *attached {
            FallbackEnd::BroadcastEnded
        } else {
            FallbackEnd::Unavailable
        }));
    };

    *attached = true;
    set_fallback_active(deadline, activity);
    learn_into(&page_chat, sent, emojis);

    // `/live_chat` defaults to YouTube's filtered "Top chat". Switch to
    // unfiltered "Live chat" via `viewSelector` if available so fallback
    // doesn't silently drop messages.
    let mut next = if let Some(live_cont) = live_chat_continuation(&page_chat) {
        debug!("switching web chat fallback from Top chat to Live chat");
        match poll_continuation(http, base, &client_version, &live_cont).await? {
            Some(live_chat) => {
                learn_into(&live_chat, sent, emojis);
                if !emit_actions(
                    &live_chat,
                    dedupe,
                    emojis,
                    seventv,
                    cutoff,
                    last_message_at,
                    tx,
                )
                .await
                {
                    return Ok(FallbackStep::End(FallbackEnd::ReceiverGone));
                }
                next_poll(&live_chat, FALLBACK_POLL_MAX)
            }
            None => {
                if !emit_actions(
                    &page_chat,
                    dedupe,
                    emojis,
                    seventv,
                    cutoff,
                    last_message_at,
                    tx,
                )
                .await
                {
                    return Ok(FallbackStep::End(FallbackEnd::ReceiverGone));
                }
                next_poll(&page_chat, FALLBACK_POLL_MAX)
            }
        }
    } else {
        if !emit_actions(
            &page_chat,
            dedupe,
            emojis,
            seventv,
            cutoff,
            last_message_at,
            tx,
        )
        .await
        {
            return Ok(FallbackStep::End(FallbackEnd::ReceiverGone));
        }
        next_poll(&page_chat, FALLBACK_POLL_MAX)
    };

    loop {
        let (continuation, wait) = match next {
            Next::Poll { continuation, wait } => (continuation, wait),
            Next::Reload => return Ok(FallbackStep::Reload),
            Next::Ended => return Ok(FallbackStep::End(FallbackEnd::BroadcastEnded)),
        };
        if sleep_step(wait, deadline).await {
            return Ok(FallbackStep::End(FallbackEnd::ResetReached {
                last_message_at: *last_message_at,
            }));
        }
        let Some(chat) = poll_continuation(http, base, &client_version, &continuation).await?
        else {
            return Ok(FallbackStep::End(FallbackEnd::BroadcastEnded));
        };
        set_fallback_active(deadline, activity);
        learn_into(&chat, sent, emojis);
        if !emit_actions(&chat, dedupe, emojis, seventv, cutoff, last_message_at, tx).await {
            return Ok(FallbackStep::End(FallbackEnd::ReceiverGone));
        }
        next = next_poll(&chat, FALLBACK_POLL_MAX);
    }
}

fn set_fallback_active(deadline: Option<&ResetDeadline>, activity: &Reporter) {
    match deadline {
        Some(d) => activity.set(Activity::Degraded(format!(
            "YouTube quota used up; using web chat fallback until {}",
            d.label
        ))),
        None => activity.set(Activity::Receiving),
    }
}

async fn sleep_step(wait: Duration, deadline: Option<&ResetDeadline>) -> bool {
    match deadline {
        Some(d) => quota::sleep_or_deadline(wait, d.at).await,
        None => {
            tokio::time::sleep(wait).await;
            false
        }
    }
}

fn learn_into(value: &Value, sent: &mut Sent, emojis: &mut BroadcastEmojis) {
    let batch = collect_new_learned(value, sent);
    if !batch.is_empty() {
        debug!(
            emojis = batch.emojis.len(),
            member_badges = batch.member_badges.len(),
            "learned from the web chat fallback"
        );
        emojis.ingest_learned(batch);
    }
}

async fn emit_actions(
    chat: &Value,
    dedupe: &mut BoundedIdSet,
    emojis: &BroadcastEmojis,
    seventv: &RwLock<SevenTvEmotes>,
    cutoff: Option<Timestamp>,
    last_message_at: &mut Option<Timestamp>,
    tx: &mpsc::Sender<ChatEvent>,
) -> bool {
    let events = {
        let seventv = seventv.read().unwrap_or_else(|e| e.into_inner());
        web_chat_convert::convert_actions(
            chat,
            dedupe,
            emojis.map(),
            &seventv,
            emojis.member_badges(),
            cutoff,
        )
    };
    for event in events {
        if let ChatEvent::Message(msg) = &event {
            *last_message_at = Some(match *last_message_at {
                Some(prev) => prev.max(msg.timestamp),
                None => msg.timestamp,
            });
        }
        if tx.send(event).await.is_err() {
            return false;
        }
    }
    true
}

/// Finds the continuation token for YouTube's unfiltered "Live chat" view in
/// the initial `liveChatRenderer` header (index 1 of `subMenuItems`, where
/// index 0 is "Top chat"). Returns `None` if already selected or unavailable.
fn live_chat_continuation(renderer: &Value) -> Option<String> {
    let items = renderer
        .pointer("/header/liveChatHeaderRenderer/viewSelector/sortFilterSubMenuRenderer/subMenuItems")
        .and_then(Value::as_array)?;
    let live_item = items.get(1)?;
    if live_item.get("selected").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    live_item
        .pointer("/continuation/reloadContinuationData/continuation")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Discovers the current public live stream's video ID for `channel_id`
/// without using the YouTube Data API (fetches `/channel/<id>/live` and
/// inspects `ytInitialPlayerResponse`).
///
/// Only finds **public** live streams; returns `Ok(None)` when the channel is
/// offline, upcoming, or streaming unlisted/members-only.
pub(crate) async fn discover_live_video_id(
    http: &reqwest::Client,
    base: &str,
    channel_id: &str,
) -> anyhow::Result<Option<String>> {
    let mut url = reqwest::Url::parse(base).context("invalid YouTube base URL")?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|()| anyhow::anyhow!("YouTube base URL cannot be a base"))?;
        segments.extend(["channel", channel_id, "live"]);
    }
    let html = http
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .await
        .context("checking YouTube channel live page")?
        .error_for_status()?
        .text()
        .await?;
    Ok(parse_live_channel_video_id(&html))
}

fn parse_live_channel_video_id(html: &str) -> Option<String> {
    let player = parse_json_after(html, "ytInitialPlayerResponse").ok()?;
    let details = player.get("videoDetails")?;
    if details.get("isLive").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    details
        .get("videoId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// Collects emoji and member badges from `value` that haven't been seen yet
/// (or whose image URL changed).
fn collect_new_learned(value: &Value, sent: &mut Sent) -> LearnedBatch {
    let mut batch = LearnedBatch::default();
    emojis_in(value, &mut batch.emojis);
    member_badges_in(value, &mut batch.member_badges);
    // `insert` hands back the URL it replaced: new unless that was this
    // same URL. (Also drops repeats within one batch.)
    batch
        .emojis
        .retain(|(code, url)| sent.emojis.insert(code.clone(), url.clone()).as_ref() != Some(url));
    batch.member_badges.retain(|(author_id, url)| {
        sent.member_badges
            .insert(author_id.clone(), url.clone())
            .as_ref()
            != Some(url)
    });
    batch
}

/// Sends the emoji and custom member badges in `value` that weren't sent
/// before (or whose image changed). `false` if nobody listens anymore.
async fn send_new(value: &Value, sent: &mut Sent, learned: &mpsc::Sender<LearnedBatch>) -> bool {
    let batch = collect_new_learned(value, sent);
    if batch.is_empty() {
        return !learned.is_closed();
    }
    debug!(
        emojis = batch.emojis.len(),
        member_badges = batch.member_badges.len(),
        "learned from the web chat"
    );
    learned.send(batch).await.is_ok()
}

/// The client version and the embedded data (`ytInitialData`) of the chat
/// page. The page script sets them as JavaScript: the data is a JSON
/// object right after its name, followed by more script.
fn parse_page(html: &str) -> anyhow::Result<(String, Value)> {
    const VERSION_KEY: &str = r#""INNERTUBE_CONTEXT_CLIENT_VERSION":""#;
    let version = html
        .split_once(VERSION_KEY)
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(version, _)| version.to_string())
        .context("no client version in the chat page")?;

    let data = parse_json_after(html, "ytInitialData")?;
    Ok((version, data))
}

fn parse_json_after(html: &str, marker: &str) -> anyhow::Result<Value> {
    let after_name = html
        .split_once(marker)
        .with_context(|| format!("no {marker} in the YouTube page"))?
        .1;
    let start = after_name
        .find('{')
        .with_context(|| format!("no {marker} object in the YouTube page"))?;
    // A stream deserializer reads one JSON value and stops there, ignoring
    // the script that follows (`from_str` would call that an error).
    serde_json::Deserializer::from_str(&after_name[start..])
        .into_iter::<Value>()
        .next()
        .with_context(|| format!("no {marker} object in the YouTube page"))?
        .with_context(|| format!("{marker} isn't valid JSON"))
}

/// What to do after a page or poll answer.
#[derive(Debug, PartialEq)]
enum Next {
    /// Ask again with this `continuation` (YouTube's "where you left off")
    /// after `wait`.
    Poll {
        continuation: String,
        wait: Duration,
    },
    /// The position is stale: load the page again.
    Reload,
    /// Nothing to continue with: the chat is over.
    Ended,
}

/// Reads `continuations` of a chat (`liveChatRenderer` from the page, or
/// `liveChatContinuation` from a poll). Its one entry is named after the
/// kind (`invalidationContinuationData`, `timedContinuationData`, …); all
/// but the reload kind are polled the same way.
fn next_poll(chat: &Value, max_poll: Duration) -> Next {
    let Some(Value::Object(entry)) = chat.pointer("/continuations/0") else {
        return Next::Ended;
    };
    if entry.contains_key("reloadContinuationData") {
        return Next::Reload;
    }
    let Some(data) = entry.values().next() else {
        return Next::Ended;
    };
    let Some(continuation) = data.get("continuation").and_then(Value::as_str) else {
        return Next::Ended;
    };
    let wait = data
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .map_or(POLL_DEFAULT, Duration::from_millis)
        .clamp(POLL_MIN, max_poll);
    Next::Poll {
        continuation: continuation.to_string(),
        wait,
    }
}

/// Every custom emoji anywhere in `value`. Searching the whole answer
/// rather than following a path: emoji appear in messages, Super Chats,
/// membership notes and the ticker, and paths change more often than the
/// emoji objects do.
fn emojis_in(value: &Value, out: &mut Vec<Learned>) {
    match value {
        Value::Object(map) => {
            if let Some(emoji) = map.get("emoji") {
                custom_emoji(emoji, out);
            }
            for inner in map.values() {
                emojis_in(inner, out);
            }
        }
        Value::Array(items) => {
            for inner in items {
                emojis_in(inner, out);
            }
        }
        _ => {}
    }
}

/// One emoji object: `{ "isCustomEmoji": true, "shortcuts": [":_hype:", …],
/// "image": { "thumbnails": [{ "url", "width" }, …] } }`. Unicode emoji
/// (no `isCustomEmoji`) need no mapping: they arrive as characters.
fn custom_emoji(emoji: &Value, out: &mut Vec<Learned>) {
    if emoji.get("isCustomEmoji").and_then(Value::as_bool) != Some(true) {
        return;
    }
    // The largest picture: overlays often show emoji bigger than chat does.
    let url = emoji
        .pointer("/image/thumbnails")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .max_by_key(|t| t.get("width").and_then(Value::as_u64).unwrap_or(0))
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str);
    // Only https: the overlay's CSP allows no other images, and it keeps
    // `javascript:` and the like out for good.
    let Some(url) = url.filter(|u| u.starts_with("https://")) else {
        return;
    };
    // A channel emoji has several codes (`:_hypeWave:`, `:hypeWave:`, …)
    // for one picture; any of them can show up in a message.
    let codes = emoji
        .get("shortcuts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|code| is_code(code));
    for code in codes {
        out.push((code.to_string(), url.to_string()));
    }
}

/// `:something:` with no colons or spaces inside: what `EmojiMap` matches.
pub(crate) fn is_code(code: &str) -> bool {
    code.len() > 2
        && code.starts_with(':')
        && code.ends_with(':')
        && !code[1..code.len() - 1].contains(|c: char| c == ':' || c.is_whitespace())
}

/// Every `(author_channel_id, custom_badge_url)` pair anywhere in `value`.
/// Walks the tree rather than hardcoding renderer names so text messages,
/// Super Chats, membership milestones, and future renderers all work.
fn member_badges_in(value: &Value, out: &mut Vec<Learned>) {
    match value {
        Value::Object(map) => {
            if let Some(author_id) = map
                .get("authorExternalChannelId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                && let Some(badges) = map.get("authorBadges").and_then(Value::as_array)
                && let Some(url) = custom_member_badge_url(badges)
            {
                out.push((author_id.to_owned(), url.to_owned()));
            }
            for inner in map.values() {
                member_badges_in(inner, out);
            }
        }
        Value::Array(items) => {
            for inner in items {
                member_badges_in(inner, out);
            }
        }
        _ => {}
    }
}

/// Picks the largest HTTPS `customThumbnail` URL from a message renderer's
/// `authorBadges` array (ignoring system vector icons like `MODERATOR` or
/// `VERIFIED`, which use `icon.iconType` instead of `customThumbnail`).
fn custom_member_badge_url(badges: &[Value]) -> Option<&str> {
    badges.iter().find_map(|badge| {
        let thumbnails = badge
            .pointer("/liveChatAuthorBadgeRenderer/customThumbnail/thumbnails")
            .and_then(Value::as_array)?;
        thumbnails
            .iter()
            .max_by_key(|t| t.get("width").and_then(Value::as_u64).unwrap_or(0))
            .and_then(|t| t.get("url"))
            .and_then(Value::as_str)
            .filter(|u| u.starts_with("https://"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A custom emoji as YouTube sends it.
    fn emoji(codes: &[&str], image: &str) -> Value {
        json!({
            "emojiId": format!("UC_channel/{image}"),
            "shortcuts": codes,
            "searchTerms": [],
            "image": { "thumbnails": [
                { "url": format!("https://yt3.ggpht.com/{image}=w24-h24"), "width": 24, "height": 24 },
                { "url": format!("https://yt3.ggpht.com/{image}=w48-h48"), "width": 48, "height": 48 }
            ] },
            "isCustomEmoji": true
        })
    }

    /// A text message whose runs hold `emoji`.
    fn message(emoji: Value) -> Value {
        json!({ "addChatItemAction": { "item": { "liveChatTextMessageRenderer": {
            "message": { "runs": [ { "text": "hi " }, { "emoji": emoji } ] },
            "authorName": { "simpleText": "Viewer42" }
        } } } })
    }

    fn continuation(kind: &str, token: &str) -> Value {
        json!([{ kind: { "continuation": token, "timeoutMs": 1000 } }])
    }

    fn page(chat: Value) -> String {
        format!(
            r#"<html><script>var ytcfg = {{"INNERTUBE_CONTEXT_CLIENT_VERSION":"2.20261019.01.00"}};</script>
            <script>window["ytInitialData"] = {};</script><script>if (window.x) {{ y(); }}</script></html>"#,
            json!({ "contents": { "liveChatRenderer": chat } })
        )
    }

    #[test]
    fn custom_emoji_are_found_with_every_code_and_the_largest_image() {
        let answer = json!({ "actions": [
            message(emoji(&[":_hypeWave:", ":hypeWave:"], "hype")),
            // A unicode emoji: arrives as a character, nothing to learn.
            message(json!({ "emojiId": "😀", "shortcuts": [":grinning:"],
                "image": { "thumbnails": [{ "url": "https://www.youtube.com/s/x.svg" }] } })),
        ] });
        let mut found = Vec::new();
        emojis_in(&answer, &mut found);
        assert_eq!(
            found,
            [
                (
                    ":_hypeWave:".to_string(),
                    "https://yt3.ggpht.com/hype=w48-h48".to_string()
                ),
                (
                    ":hypeWave:".to_string(),
                    "https://yt3.ggpht.com/hype=w48-h48".to_string()
                ),
            ]
        );
    }

    #[test]
    fn odd_codes_and_non_https_images_are_skipped() {
        let mut odd = emoji(&[":ok:", "plain", "::", ":two words:", ":a:b:"], "x");
        let mut found = Vec::new();
        custom_emoji(&odd, &mut found);
        assert_eq!(found.len(), 1, "only :ok: is a code: {found:?}");

        odd["image"]["thumbnails"] = json!([{ "url": "javascript:alert(1)", "width": 48 }]);
        found.clear();
        custom_emoji(&odd, &mut found);
        assert!(found.is_empty());
    }

    #[test]
    fn continuations_poll_reload_or_end() {
        let chat = |c: Value| json!({ "continuations": c });
        assert_eq!(
            next_poll(&chat(continuation("reloadContinuationData", "r")), POLL_MAX),
            Next::Reload
        );
        assert_eq!(next_poll(&json!({}), POLL_MAX), Next::Ended);
        // No hint: the default; a silly one: within bounds.
        let timed = |ms: Option<u64>| {
            let mut c = json!([{ "timedContinuationData": { "continuation": "t" } }]);
            if let Some(ms) = ms {
                c[0]["timedContinuationData"]["timeoutMs"] = json!(ms);
            }
            match next_poll(&chat(c), POLL_MAX) {
                Next::Poll { wait, .. } => wait,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(timed(None), POLL_DEFAULT);
        assert_eq!(timed(Some(0)), POLL_MIN);
        assert_eq!(timed(Some(3_600_000)), POLL_MAX);
    }

    #[test]
    fn custom_member_badges_are_extracted_with_largest_https_thumbnail() {
        let answer = json!({
            "actions": [
                {
                    "addChatItemAction": {
                        "item": {
                            "liveChatTextMessageRenderer": {
                                "authorExternalChannelId": "UC_member_1",
                                "authorBadges": [
                                    {
                                        "liveChatAuthorBadgeRenderer": {
                                            "icon": { "iconType": "MODERATOR" },
                                            "tooltip": "Moderator"
                                        }
                                    },
                                    {
                                        "liveChatAuthorBadgeRenderer": {
                                            "customThumbnail": {
                                                "thumbnails": [
                                                    { "url": "https://yt3.ggpht.com/badge16=s16-c-k", "width": 16, "height": 16 },
                                                    { "url": "https://yt3.ggpht.com/badge32=s32-c-k", "width": 32, "height": 32 }
                                                ]
                                            },
                                            "tooltip": "Member (1 year)"
                                        }
                                    }
                                ]
                            }
                        }
                    }
                },
                {
                    "addChatItemAction": {
                        "item": {
                            "liveChatTextMessageRenderer": {
                                "authorExternalChannelId": "UC_unsafe",
                                "authorBadges": [
                                    {
                                        "liveChatAuthorBadgeRenderer": {
                                            "customThumbnail": {
                                                "thumbnails": [
                                                    { "url": "javascript:alert(1)", "width": 32 }
                                                ]
                                            }
                                        }
                                    }
                                ]
                            }
                        }
                    }
                }
            ]
        });
        let mut found = Vec::new();
        member_badges_in(&answer, &mut found);
        assert_eq!(
            found,
            [(
                "UC_member_1".to_string(),
                "https://yt3.ggpht.com/badge32=s32-c-k".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn each_emoji_and_badge_is_sent_once() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut sent = Sent::default();
        let member_msg = |url: &str| {
            json!({ "addChatItemAction": { "item": { "liveChatTextMessageRenderer": {
                "authorExternalChannelId": "UC_m1",
                "authorBadges": [{ "liveChatAuthorBadgeRenderer": {
                    "customThumbnail": { "thumbnails": [{ "url": url, "width": 32 }] }
                } }]
            } } } })
        };
        let answer = json!([
            message(emoji(&[":_hypeWave:"], "hype")),
            message(emoji(&[":_hypeWave:"], "hype")),
            member_msg("https://yt3.ggpht.com/b1"),
            member_msg("https://yt3.ggpht.com/b1"),
        ]);
        assert!(send_new(&answer, &mut sent, &tx).await);
        let first = rx.try_recv().unwrap();
        assert_eq!(first.emojis.len(), 1, "repeats in one answer");
        assert_eq!(first.member_badges.len(), 1, "badge repeats in one answer");
        assert!(send_new(&answer, &mut sent, &tx).await);
        assert!(rx.try_recv().is_err(), "nothing new: nothing sent");
        let changed = json!([
            message(emoji(&[":_hypeWave:"], "hype-v2")),
            member_msg("https://yt3.ggpht.com/b2"),
        ]);
        assert!(send_new(&changed, &mut sent, &tx).await);
        let second = rx.try_recv().unwrap();
        assert_eq!(second.emojis.len(), 1, "a new emoji picture is sent");
        assert_eq!(second.member_badges.len(), 1, "a new badge tier is sent");
        drop(rx);
        assert!(!send_new(&answer, &mut sent, &tx).await, "nobody listens");
    }

    /// The whole round against a stand-in for YouTube: page, one poll that
    /// brings a new emoji and member badge, then a stale position.
    #[tokio::test]
    async fn follows_the_page_and_its_polls() {
        use axum::routing::{get, post};
        let html = page(json!({
            "actions": [message(emoji(&[":_hypeWave:"], "hype"))],
            "continuations": continuation("invalidationContinuationData", "next-1"),
        }));
        let polls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = polls.clone();
        let router = axum::Router::new()
            .route(
                "/live_chat",
                get(
                    |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| async move {
                        assert_eq!(q["v"], "video-1");
                        axum::response::Html(html)
                    },
                ),
            )
            .route(
                "/youtubei/v1/live_chat/get_live_chat",
                post(move |axum::Json(body): axum::Json<Value>| async move {
                    seen.lock().unwrap().push(body);
                    axum::Json(json!({ "continuationContents": { "liveChatContinuation": {
                        "actions": [
                            message(emoji(&[":_wave:"], "wave")),
                            { "addChatItemAction": { "item": { "liveChatTextMessageRenderer": {
                                "authorExternalChannelId": "UC_m1",
                                "authorBadges": [{ "liveChatAuthorBadgeRenderer": {
                                    "customThumbnail": { "thumbnails": [{ "url": "https://yt3.ggpht.com/b1", "width": 32 }] }
                                } }]
                            } } } }
                        ],
                        "continuations": continuation("reloadContinuationData", "r"),
                    } } }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });

        let (tx, mut rx) = mpsc::channel(4);
        let stop = follow(
            &reqwest::Client::new(),
            &base,
            "video-1",
            &mut Sent::default(),
            &tx,
        )
        .await
        .unwrap();

        assert_eq!(stop, Stop::Reload);
        assert_eq!(
            rx.recv().await.unwrap().emojis[0].0,
            ":_hypeWave:",
            "from the page"
        );
        let poll_batch = rx.recv().await.unwrap();
        assert_eq!(poll_batch.emojis[0].0, ":_wave:", "from the poll");
        assert_eq!(
            poll_batch.member_badges[0],
            ("UC_m1".into(), "https://yt3.ggpht.com/b1".into()),
            "member badge from the poll"
        );
        let polls = polls.lock().unwrap();
        assert_eq!(polls.len(), 1);
        assert_eq!(polls[0]["continuation"], "next-1");
        assert_eq!(
            polls[0]["context"]["client"]["clientVersion"],
            "2.20261019.01.00"
        );
    }

    #[test]
    fn picks_live_chat_continuation_when_top_chat_is_selected() {
        let renderer = json!({
            "header": {
                "liveChatHeaderRenderer": {
                    "viewSelector": {
                        "sortFilterSubMenuRenderer": {
                            "subMenuItems": [
                                {
                                    "title": "Top chat",
                                    "selected": true,
                                    "continuation": { "reloadContinuationData": { "continuation": "top-tok" } }
                                },
                                {
                                    "title": "Live chat",
                                    "selected": false,
                                    "continuation": { "reloadContinuationData": { "continuation": "live-tok" } }
                                }
                            ]
                        }
                    }
                }
            }
        });
        assert_eq!(
            live_chat_continuation(&renderer).as_deref(),
            Some("live-tok")
        );

        let mut already_live = renderer;
        already_live["header"]["liveChatHeaderRenderer"]["viewSelector"]
            ["sortFilterSubMenuRenderer"]["subMenuItems"][1]["selected"] = json!(true);
        assert_eq!(live_chat_continuation(&already_live), None);
    }

    #[tokio::test]
    async fn discovers_public_live_video_id_from_channel_page() {
        use axum::routing::get;
        let router = axum::Router::new()
            .route(
                "/channel/UC_live/live",
                get(|| async {
                    axum::response::Html(
                        r#"<html><script>var ytInitialPlayerResponse = {"videoDetails":{"videoId":"vid123","isLive":true}};</script></html>"#,
                    )
                }),
            )
            .route(
                "/channel/UC_offline/live",
                get(|| async {
                    axum::response::Html(
                        r#"<html><script>var ytInitialPlayerResponse = {"videoDetails":{"videoId":"old123","isLive":false}};</script></html>"#,
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });

        let http = reqwest::Client::new();
        assert_eq!(
            discover_live_video_id(&http, &base, "UC_live")
                .await
                .unwrap()
                .as_deref(),
            Some("vid123")
        );
        assert_eq!(
            discover_live_video_id(&http, &base, "UC_offline")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn fallback_switches_to_live_chat_learns_emoji_and_delivers_messages() {
        use axum::routing::{get, post};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let html = page(json!({
            "header": {
                "liveChatHeaderRenderer": {
                    "viewSelector": {
                        "sortFilterSubMenuRenderer": {
                            "subMenuItems": [
                                { "title": "Top chat", "selected": true, "continuation": { "reloadContinuationData": { "continuation": "top-c" } } },
                                { "title": "Live chat", "selected": false, "continuation": { "reloadContinuationData": { "continuation": "live-c" } } }
                            ]
                        }
                    }
                }
            },
            "actions": [],
            "continuations": continuation("invalidationContinuationData", "top-next"),
        }));
        let step = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let step_c = step.clone();
        let seen_c = seen.clone();

        let router = axum::Router::new()
            .route("/live_chat", get(move || async move { axum::response::Html(html.clone()) }))
            .route(
                "/youtubei/v1/live_chat/get_live_chat",
                post(move |axum::Json(body): axum::Json<Value>| {
                    let step = step_c.clone();
                    let seen = seen_c.clone();
                    async move {
                        let cont = body["continuation"].as_str().unwrap_or("").to_string();
                        seen.lock().unwrap().push(cont);
                        let n = step.fetch_add(1, Ordering::Relaxed);
                        if n == 0 {
                            // Live chat switch answer: carries an old message (filtered by cutoff)
                            // and a fresh message with a brand-new custom emoji.
                            axum::Json(json!({
                                "continuationContents": {
                                    "liveChatContinuation": {
                                        "actions": [
                                            {
                                                "addChatItemAction": {
                                                    "item": {
                                                        "liveChatTextMessageRenderer": {
                                                            "id": "m-old",
                                                            "timestampUsec": "1760000000000000",
                                                            "authorExternalChannelId": "UC_a",
                                                            "authorName": { "simpleText": "Old" },
                                                            "message": { "runs": [{ "text": "before handoff" }] }
                                                        }
                                                    }
                                                }
                                            },
                                            {
                                                "addChatItemAction": {
                                                    "item": {
                                                        "liveChatTextMessageRenderer": {
                                                            "id": "m-new",
                                                            "timestampUsec": "1760000010000000",
                                                            "authorExternalChannelId": "UC_b",
                                                            "authorName": { "simpleText": "Fresh" },
                                                            "message": { "runs": [
                                                                { "text": "hi " },
                                                                { "emoji": emoji(&[":_hype:"], "hype") }
                                                            ]}
                                                        }
                                                    }
                                                }
                                            }
                                        ],
                                        "continuations": []
                                    }
                                }
                            }))
                        } else {
                            axum::Json(json!({}))
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });

        let (tx, mut rx) = mpsc::channel(8);
        let (activity, activity_rx) = Reporter::new();
        let mut emojis = BroadcastEmojis::fixed(crate::EmojiMap::default());
        let seventv = RwLock::new(SevenTvEmotes::default());
        let deadline = ResetDeadline {
            at: Timestamp::now() + Duration::from_secs(3600),
            wait: Duration::from_secs(3600),
            label: "09:01".into(),
        };
        let cutoff = Some(Timestamp::from_microsecond(1_760_000_005_000_000).unwrap());

        let end = run_fallback_at(
            &reqwest::Client::new(),
            &base,
            "vid1",
            Some(&deadline),
            cutoff,
            &mut emojis,
            &seventv,
            &tx,
            &activity,
        )
        .await;

        assert_eq!(end, FallbackEnd::BroadcastEnded);
        assert_eq!(*seen.lock().unwrap(), ["live-c"]);
        assert!(matches!(
            &*activity_rx.borrow(),
            Activity::Degraded(s) if s.contains("09:01")
        ));

        let ev = rx.try_recv().unwrap();
        let ChatEvent::Message(msg) = ev else {
            panic!("expected chat message");
        };
        assert_eq!(msg.id, "m-new");
        assert_eq!(msg.text, "hi :_hype:");
        assert_eq!(msg.emotes.len(), 1, "custom emoji learned before converting");
        assert_eq!(msg.emotes[0].url, "https://yt3.ggpht.com/hype=w48-h48");
        assert!(rx.try_recv().is_err(), "old message before cutoff was skipped");
    }

    #[tokio::test]
    async fn fallback_reports_unavailable_when_initial_page_has_no_chat() {
        use axum::routing::get;
        let router = axum::Router::new().route(
            "/live_chat",
            get(|| async {
                axum::response::Html(
                    r#"<html><script>var ytcfg={"INNERTUBE_CONTEXT_CLIENT_VERSION":"2.1"};</script><script>window["ytInitialData"]={"contents":{}};</script></html>"#,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });

        let (tx, _rx) = mpsc::channel(4);
        let mut emojis = BroadcastEmojis::fixed(crate::EmojiMap::default());
        let seventv = RwLock::new(SevenTvEmotes::default());
        let end = run_fallback_at(
            &reqwest::Client::new(),
            &base,
            "members-only",
            None,
            None,
            &mut emojis,
            &seventv,
            &tx,
            &Reporter::detached(),
        )
        .await;
        assert_eq!(end, FallbackEnd::Unavailable);
    }
}
