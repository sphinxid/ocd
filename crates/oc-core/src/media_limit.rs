//! `MediaLimit` (`session/media-limit.ts`, 2.4.6 #68824): media caps learned from provider rejections.
//!
//! Explicit per-request count caps are shared per route (provider/model/base URL, as `ThinkingSignature` keys them),
//! for the life of the process. Fallback halving, per-turn and per-message caps, and payload byte caps stay scoped
//! to the session and route, so a model switch doesn't inherit another route's limit; compaction clears them.

use oc_ai::catalog::ResolvedModel;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use regex::Regex;
use std::collections::HashMap;

/// `MediaLimit.MediaKind`, in `KINDS` order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    Image,
    Pdf,
    Video,
    Audio,
}

pub const KINDS: [MediaKind; 4] = [MediaKind::Image, MediaKind::Pdf, MediaKind::Video, MediaKind::Audio];

impl MediaKind {
    pub fn index(self) -> usize {
        self as usize
    }
}

/// Counts per kind, indexed by [`MediaKind::index`].
pub type MediaCounts = [usize; 4];

/// `Window`: the trigger that starts a cut, and the target it cuts down to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub trigger: u64,
    pub target: u64,
}

/// `Bounds`: learned count caps per kind, and an inline byte cap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bounds {
    pub counts: Option<[Option<Window>; 4]>,
    pub total_bytes: Option<Window>,
}

static KIND_PATTERNS: Lazy<[(MediaKind, Regex); 4]> = Lazy::new(|| {
    [
        (MediaKind::Pdf, Regex::new(r"(?i)\bpdfs?\b|\bdocuments?\b|\btoo_many_pdfs\b").unwrap()),
        (MediaKind::Video, Regex::new(r"(?i)\bvideos?\b|\btoo_many_videos\b").unwrap()),
        (MediaKind::Audio, Regex::new(r"(?i)\baudios?\b|\btoo_many_audios\b").unwrap()),
        (MediaKind::Image, Regex::new(r"(?i)\bimages?\b|\btoo_many_images\b").unwrap()),
    ]
});

static MAX_COUNT_PATTERNS: Lazy<Vec<Regex>> = Lazy::new(|| {
    [
        r"(?i)\bmax(?:imum)?(?:\s+allowed)?(?:\s+(?:number\s+of\s+)?(?:images?|pdfs?|documents?|videos?|audios?))?(?:\s+for\s+model\s+\S+)?(?:\s+(?:of|is))?(?:\s*:\s*|\s*\(\s*|\s+)(\d+)\b",
        r"(?i)\bat most (\d+) (?:new )?(?:image|pdf|document|video|audio)(?:s|\(s\))?\b",
        r"(?i)\b(?:\d+|images?|pdfs?|documents?|pages?|videos?|audios?)\s*>\s*(\d+)\b",
        r"(?i)\blimit\s*(?:of\s+|\(\s*)(\d+)\b",
        r"(?i)\bmay include (one|\d+) (?:images?|pdfs?|documents?|videos?|audios?)\b",
    ]
    .iter()
    .map(|p| Regex::new(p).unwrap())
    .collect()
});

static SCOPED_CAP: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\bper (?:turn|message)\b").unwrap());

/// `parseMediaCountLimit`: which media kinds, and the numeric cap if any, a media-limit error reported.
pub fn parse_media_count_limit(message: &str) -> (Vec<MediaKind>, Option<u64>) {
    let matched: Vec<MediaKind> = KIND_PATTERNS.iter().filter(|(_, p)| p.is_match(message)).map(|(k, _)| *k).collect();
    let kinds = if matched.is_empty() { KINDS.to_vec() } else { matched };
    let raw = MAX_COUNT_PATTERNS.iter().find_map(|p| p.captures(message).map(|c| c[1].to_string()));
    let max = raw.map(|raw| if raw.eq_ignore_ascii_case("one") { 1 } else { raw.parse::<u64>().unwrap_or(u64::MAX) });
    (kinds, max)
}

/// Leaves about 25% headroom below a learned count cap so following turns keep the provider's prompt cache warm.
fn to_window(trigger: u64) -> Window {
    Window { trigger, target: if trigger <= 1 { trigger } else { 1.max(trigger * 3 / 4) } }
}

fn merge_counts(route: Option<&[Option<Window>; 4]>, session: Option<&[Option<Window>; 4]>) -> Option<[Option<Window>; 4]> {
    match (route, session) {
        (None, session) => session.copied(),
        (route, None) => route.copied(),
        (Some(route), Some(session)) => {
            let mut merged = *route;
            for kind in KINDS {
                let i = kind.index();
                if let Some(sc) = session[i]
                    && merged[i].is_none_or(|m| sc.trigger < m.trigger)
                {
                    merged[i] = Some(sc);
                }
            }
            Some(merged)
        }
    }
}

enum Next {
    Reuse,
    Cap { explicit: bool, cap: u64 },
}

/// `nextCap`. `prev` is `u64::MAX` when nothing was learned yet.
fn next_cap(count: u64, max: Option<u64>, prev: u64) -> Option<Next> {
    // Another concurrent session may have already lowered the route cap below what this request sent.
    if prev < count && max.is_none_or(|max| max >= prev) {
        return Some(Next::Reuse);
    }
    if let Some(max) = max
        && max < count
        && max < prev
    {
        return Some(Next::Cap { explicit: true, cap: max });
    }
    let halved = if count <= 1 {
        (max == Some(0) && prev > 0).then_some(0)
    } else {
        Some(1.max(count.min(prev) / 2))
    };
    match halved {
        Some(halved) if halved < prev => Some(Next::Cap { explicit: false, cap: halved }),
        _ => None,
    }
}

fn route_key(resolved: &ResolvedModel) -> String {
    let base_url = resolved.language_model.route.endpoint.base_url.as_deref().unwrap_or("");
    format!("{}/{}/{base_url}", resolved.model.provider_id, resolved.model.id)
}

#[derive(Default)]
struct State {
    routes: HashMap<String, [Option<Window>; 4]>,
    sessions: HashMap<String, HashMap<String, Bounds>>,
}

static STATE: Lazy<Mutex<State>> = Lazy::new(|| Mutex::new(State::default()));

/// `bounds`: the learned per-route and per-session caps, or `None` when none apply.
pub fn bounds(session_id: &str, resolved: &ResolvedModel) -> Option<Bounds> {
    bounds_on(session_id, &route_key(resolved))
}

fn bounds_on(session_id: &str, key: &str) -> Option<Bounds> {
    let state = STATE.lock();
    let session = state.sessions.get(session_id).and_then(|routes| routes.get(key));
    let counts = merge_counts(state.routes.get(key), session.and_then(|s| s.counts.as_ref()));
    let total_bytes = session.and_then(|s| s.total_bytes);
    if counts.is_none() && total_bytes.is_none() {
        return None;
    }
    Some(Bounds { counts, total_bytes })
}

/// `recordCountFailure`: records a provider media-count rejection; returns whether the retry will send fewer items.
pub fn record_count_failure(session_id: &str, resolved: &ResolvedModel, message: &str, sent: MediaCounts) -> bool {
    record_count_failure_on(session_id, route_key(resolved), message, sent)
}

fn record_count_failure_on(session_id: &str, key: String, message: &str, sent: MediaCounts) -> bool {
    let (kinds, max) = parse_media_count_limit(message);
    let mut state = STATE.lock();
    let current_route = state.routes.get(&key).copied();
    let current_session = state.sessions.get(session_id).and_then(|r| r.get(&key)).and_then(|b| b.counts);
    let share_across_route = max.is_some() && !SCOPED_CAP.is_match(message);
    let mut next_route = current_route;
    let mut next_session = current_session;
    let mut will_shrink = false;
    for kind in kinds {
        let i = kind.index();
        let count = sent[i] as u64;
        if count == 0 {
            continue;
        }
        let prev = current_route.and_then(|r| r[i]).map_or(u64::MAX, |w| w.trigger).min(current_session.and_then(|s| s[i]).map_or(u64::MAX, |w| w.trigger));
        let Some(update) = next_cap(count, max, prev) else { continue };
        will_shrink = true;
        let Next::Cap { explicit, cap } = update else { continue };
        if explicit && share_across_route {
            next_route.get_or_insert([None; 4])[i] = Some(to_window(cap));
        } else {
            next_session.get_or_insert([None; 4])[i] = Some(to_window(cap));
        }
    }
    if !will_shrink {
        return false;
    }
    if next_route != current_route
        && let Some(route) = next_route
    {
        state.routes.insert(key.clone(), route);
    }
    if next_session != current_session
        && let Some(counts) = next_session
    {
        state.sessions.entry(session_id.to_string()).or_default().entry(key).or_default().counts = Some(counts);
    }
    true
}

/// `recordPayloadFailure`: tightens the session's inline media byte budget for this route after a
/// payload-too-large rejection.
pub fn record_payload_failure(session_id: &str, resolved: &ResolvedModel, sent_bytes: u64) -> bool {
    record_payload_failure_on(session_id, route_key(resolved), sent_bytes)
}

fn record_payload_failure_on(session_id: &str, key: String, sent_bytes: u64) -> bool {
    if sent_bytes == 0 {
        return false;
    }
    let mut state = STATE.lock();
    let bounds = state.sessions.entry(session_id.to_string()).or_default().entry(key).or_default();
    let trigger = match bounds.total_bytes {
        None => sent_bytes - 1,
        Some(prev) => match prev.trigger.checked_sub(1) {
            Some(prev) => prev.min(sent_bytes - 1),
            // `Math.min(-1, …)` is negative: nothing more to learn.
            None => return false,
        },
    };
    bounds.total_bytes = Some(Window { trigger, target: trigger / 2 });
    true
}

/// `clearSession`: drops a session's learned caps after compaction shrinks its history.
pub fn clear_session(session_id: &str) {
    STATE.lock().sessions.remove(session_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// media-limit.test.ts: "extracts media kind and numeric cap across provider wordings".
    #[test]
    fn extracts_media_kind_and_numeric_cap_across_provider_wordings() {
        use MediaKind::*;
        let cases: &[(&str, &[MediaKind], Option<u64>)] = &[
            ("Invalid data for image - reason too many images in request (max 32)", &[Image], Some(32)),
            ("Too many images in request: 35 > 30", &[Image], Some(30)),
            ("[invalid_request_error] request contains 52 images, exceeding the maximum of 50 allowed per request", &[Image], Some(50)),
            ("Total number of images exceeds the maximum allowed of 20.", &[Image], Some(20)),
            ("too many images: maximum allowed for model gemini-4-neon is 10, got 12", &[Image], Some(10)),
            ("At most 8 image(s) may be provided in one prompt.", &[Image], Some(8)),
            ("[invalid_parameter] Image count exceeds limit: 101 (max: 100)", &[Image], Some(100)),
            ("Exceeded maximum number of images (50) allowed in the request.", &[Image], Some(50)),
            (".messages[24]: Too many images: max 600 images per request, got 601", &[Image], Some(600)),
            ("The request failed because the number of the input image (54) exceeds the limit (50).", &[Image], Some(50)),
            ("This turn adds 111 images; this model takes at most 4 new images per turn.", &[Image], Some(4)),
            ("At most 8 images per request (MAX_IMAGES).", &[Image], Some(8)),
            ("Too many PDFs in request: 6 > 3", &[Pdf], Some(3)),
            ("[too_many_videos] A request may include one video, earlier messages included.", &[Video], Some(1)),
            ("Too much media: 0 document pages + 102 images > 100", &[Pdf, Image], Some(100)),
            ("too many images and documents: 104 + 1 > 100", &[Pdf, Image], Some(100)),
            ("Too many images in request. Max is 10.", &[Image], Some(10)),
            ("Too many images<h1>413</h1>", &[Image], None),
            ("Request contains too many images", &[Image], None),
            ("too much media", &[Image, Pdf, Video, Audio], None),
        ];
        for (message, kinds, max) in cases {
            assert_eq!(parse_media_count_limit(message), (kinds.to_vec(), *max), "{message}");
        }
    }

    fn images(n: usize) -> MediaCounts {
        [n, 0, 0, 0]
    }

    /// media-limit.test.ts: "shares explicit request caps across the route, while keeping unnumbered halving and
    /// per-turn caps per session".
    #[test]
    fn shares_explicit_request_caps_across_the_route_and_keeps_halving_and_per_turn_caps_per_session() {
        let route = "gateway/vision/https://gateway.test/v1".to_string();
        let other = "other/vision-2/https://other.test/v1".to_string();
        let (s1, s2) = ("ses_media_test_1", "ses_media_test_2");
        let image = |session: &str, key: &str| bounds_on(session, key).and_then(|b| b.counts).and_then(|c| c[0]);
        // Unnumbered rejection halves only for s1 and clears on compaction.
        assert!(record_count_failure_on(s1, route.clone(), "Request contains too many images", images(10)));
        assert_eq!(image(s1, &route), Some(Window { trigger: 5, target: 3 }));
        assert_eq!(bounds_on(s2, &route), None);
        // An explicit per-turn cap also stays scoped to s1.
        assert!(record_count_failure_on(s1, route.clone(), "this model takes at most 4 new images per turn", images(5)));
        assert_eq!(image(s1, &route), Some(Window { trigger: 4, target: 3 }));
        assert_eq!(bounds_on(s2, &route), None);
        clear_session(s1);
        assert_eq!(bounds_on(s1, &route), None);
        // An explicit per-message cap stays scoped to (session, route) and does not leak across models.
        assert!(record_count_failure_on(s1, route.clone(), "at most 2 images per message", images(3)));
        assert_eq!(image(s1, &route), Some(Window { trigger: 2, target: 1 }));
        assert_eq!(bounds_on(s1, &other), None);
        clear_session(s1);
        // An explicit per-request cap is shared by both sessions on the route; a second session in flight that sent
        // 33 images retries against 32 instead of halving again to 16.
        assert!(record_count_failure_on(s1, route.clone(), "too many images in request (max 32)", images(33)));
        assert!(record_count_failure_on(s2, route.clone(), "too many images in request (max 32)", images(33)));
        assert_eq!(image(s2, &route), Some(Window { trigger: 32, target: 24 }));
        clear_session(s1);
        assert_eq!(image(s1, &route), Some(Window { trigger: 32, target: 24 }));
        // Session payload byte caps are scoped per route too, so switching models clears them at once.
        assert!(record_payload_failure_on(s1, route.clone(), 1000));
        assert_eq!(bounds_on(s1, &route).and_then(|b| b.total_bytes), Some(Window { trigger: 999, target: 499 }));
        assert_eq!(bounds_on(s1, &other), None);
        assert!(record_payload_failure_on(s1, route.clone(), 5000));
        assert_eq!(bounds_on(s1, &route).and_then(|b| b.total_bytes), Some(Window { trigger: 998, target: 499 }));
        assert!(!record_payload_failure_on(s1, route.clone(), 0));
        // Nothing to shrink: a kind that wasn't sent, or a cap already below what was sent.
        assert!(!record_count_failure_on(s2, route, "too many videos", images(3)));
    }

    #[test]
    fn windows_and_caps() {
        assert_eq!(to_window(1), Window { trigger: 1, target: 1 });
        assert_eq!(to_window(4), Window { trigger: 4, target: 3 });
        assert_eq!(to_window(2), Window { trigger: 2, target: 1 });
        assert_eq!(to_window(0), Window { trigger: 0, target: 0 });
    }
}
