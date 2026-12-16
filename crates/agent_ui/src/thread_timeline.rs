//! When each prompt of a thread was sent and when each of its turns stopped,
//! for the datetime dividers in the thread view.
//!
//! Neither the ACP transcript nor the native thread store carries message
//! times, so they are recorded here as the turns happen and persisted per
//! session in the key-value store. Prompts are keyed by their ordinal among
//! the thread's user messages and stops by the prompt count at the stop: both
//! are stable across history replay, so a reopened thread finds its times
//! again. Replayed history is never stamped, which keeps threads that predate
//! this record from showing the reopen time as their send time.

use std::collections::{BTreeMap, HashMap};

use acp_thread::{AcpThread, AcpThreadEvent, AgentThreadEntry, ThreadStatus};
use agent_client_protocol::schema::v2 as acp_v2;
use chrono::{DateTime, Local, Utc};
use db::kvp::KeyValueStore;
use gpui::{App, AppContext as _, Entity, Global};
use serde::{Deserialize, Serialize};
use util::ResultExt as _;

const KEY_PREFIX: &str = "agent_thread_timeline:";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ThreadTimeline {
    /// Send time of each prompt, by its ordinal among the user messages.
    #[serde(default)]
    prompts: BTreeMap<usize, DateTime<Utc>>,
    /// The latest stop of each turn, keyed by how many prompts the thread
    /// held when it stopped.
    #[serde(default)]
    stops: BTreeMap<usize, TurnStop>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnStop {
    pub at: DateTime<Utc>,
    /// Why the turn ended, when it was not an ordinary end of turn.
    #[serde(default)]
    pub reason: Option<String>,
}

impl ThreadTimeline {
    pub fn prompt_sent_at(&self, prompt_ordinal: usize) -> Option<DateTime<Utc>> {
        self.prompts.get(&prompt_ordinal).copied()
    }

    pub fn stop_after(&self, prompt_count: usize) -> Option<&TurnStop> {
        self.stops.get(&prompt_count)
    }

    /// A prompt keeps its first send time: a later status flip during the
    /// same turn must not move it.
    fn record_prompt(&mut self, prompt_ordinal: usize, at: DateTime<Utc>) -> bool {
        if self.prompts.contains_key(&prompt_ordinal) {
            return false;
        }
        self.prompts.insert(prompt_ordinal, at);
        true
    }

    fn record_stop(&mut self, prompt_count: usize, stop: TurnStop) -> bool {
        if self.stops.get(&prompt_count) == Some(&stop) {
            return false;
        }
        self.stops.insert(prompt_count, stop);
        true
    }

    /// A rewind removes prompts; their times must not attach to the prompts
    /// that later take the same ordinals.
    fn truncate(&mut self, prompt_count: usize) -> bool {
        let before = (self.prompts.len(), self.stops.len());
        self.prompts.retain(|&ordinal, _| ordinal < prompt_count);
        self.stops.retain(|&count, _| count <= prompt_count);
        before != (self.prompts.len(), self.stops.len())
    }
}

#[derive(Default)]
struct ThreadTimelines {
    timelines: HashMap<String, ThreadTimeline>,
}

impl Global for ThreadTimelines {}

/// Loads the session's persisted timeline once, so rendering can read it
/// without touching the database.
pub fn ensure_loaded(session_id: &acp_v2::SessionId, cx: &mut App) {
    let session = session_id.to_string();
    if cx
        .try_global::<ThreadTimelines>()
        .is_some_and(|store| store.timelines.contains_key(&session))
    {
        return;
    }
    let timeline = KeyValueStore::global(cx)
        .read_kvp(&format!("{KEY_PREFIX}{session}"))
        .log_err()
        .flatten()
        .and_then(|json| serde_json::from_str::<ThreadTimeline>(&json).log_err())
        .unwrap_or_default();
    cx.default_global::<ThreadTimelines>()
        .timelines
        .insert(session, timeline);
}

pub fn timeline<'a>(session_id: &acp_v2::SessionId, cx: &'a App) -> Option<&'a ThreadTimeline> {
    cx.try_global::<ThreadTimelines>()?
        .timelines
        .get(&session_id.to_string())
}

enum TimelineChange {
    Prompt(usize),
    Stop(TurnStop),
    Truncate,
}

/// Records prompt and stop times from a live thread's events.
pub fn observe_thread_event(thread: &Entity<AcpThread>, event: &AcpThreadEvent, cx: &mut App) {
    let thread = thread.read(cx);
    if thread.is_replaying_history() {
        return;
    }
    let session_id = thread.session_id().clone();
    let prompt_count = thread
        .entries()
        .iter()
        .filter(|entry| matches!(entry, AgentThreadEntry::UserMessage(_)))
        .count();
    let generating = thread.status() == ThreadStatus::Generating;
    let now = Utc::now();

    // Whichever arrives first — the prompt entry or the status flip — the
    // newest prompt is stamped once its turn is running.
    let change = match event {
        AcpThreadEvent::NewEntry | AcpThreadEvent::StatusChanged
            if generating && prompt_count > 0 =>
        {
            TimelineChange::Prompt(prompt_count - 1)
        }
        AcpThreadEvent::Stopped { stop_reason, .. } => TimelineChange::Stop(TurnStop {
            at: now,
            reason: stop_reason.as_ref().and_then(stop_reason_label),
        }),
        AcpThreadEvent::Error => TimelineChange::Stop(TurnStop {
            at: now,
            reason: Some("error".to_string()),
        }),
        AcpThreadEvent::EntriesRemoved(_) => TimelineChange::Truncate,
        _ => return,
    };

    ensure_loaded(&session_id, cx);
    let session = session_id.to_string();
    let Some(timeline) = cx
        .default_global::<ThreadTimelines>()
        .timelines
        .get_mut(&session)
    else {
        return;
    };
    let changed = match change {
        TimelineChange::Prompt(ordinal) => timeline.record_prompt(ordinal, now),
        TimelineChange::Stop(stop) => timeline.record_stop(prompt_count, stop),
        TimelineChange::Truncate => timeline.truncate(prompt_count),
    };
    if !changed {
        return;
    }
    let Some(json) = serde_json::to_string(timeline).log_err() else {
        return;
    };
    let store = KeyValueStore::global(cx);
    cx.background_spawn(async move {
        store
            .write_kvp(format!("{KEY_PREFIX}{session}"), json)
            .await
            .log_err();
    })
    .detach();
}

fn stop_reason_label(reason: &acp_v2::StopReason) -> Option<String> {
    let label = match reason {
        acp_v2::StopReason::EndTurn => return None,
        acp_v2::StopReason::MaxTokens => "max tokens",
        acp_v2::StopReason::MaxTurnRequests => "max turn requests",
        acp_v2::StopReason::Refusal => "refused",
        acp_v2::StopReason::Cancelled => "cancelled",
        _ => "stopped",
    };
    Some(label.to_string())
}

/// Local wall-clock time, to the second, for the dividers.
pub fn format_divider_datetime(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// The divider text for a stopped turn: `Stopped 2026-12-16 08:45:12`, plus
/// the reason when the turn did not simply end.
pub fn stop_divider_label(stop: &TurnStop) -> String {
    let at = format_divider_datetime(stop.at);
    match &stop.reason {
        Some(reason) => format!("Stopped {at} \u{2022} {reason}"),
        None => format!("Stopped {at}"),
    }
}

/// A mail envelope's `sent_at` attribute (RFC 3339).
pub fn parse_sent_at(sent_at: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(sent_at.trim())
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    #[test]
    fn test_prompt_keeps_its_first_send_time() {
        let mut timeline = ThreadTimeline::default();
        assert!(timeline.record_prompt(0, at("2026-12-16T01:00:00Z")));
        assert!(!timeline.record_prompt(0, at("2026-12-16T01:05:00Z")));
        assert_eq!(timeline.prompt_sent_at(0), Some(at("2026-12-16T01:00:00Z")));
        assert_eq!(timeline.prompt_sent_at(1), None);
    }

    #[test]
    fn test_latest_stop_of_a_turn_wins() {
        let mut timeline = ThreadTimeline::default();
        let first = TurnStop {
            at: at("2026-12-16T01:10:00Z"),
            reason: None,
        };
        assert!(timeline.record_stop(1, first.clone()));
        assert!(!timeline.record_stop(1, first));
        assert!(timeline.record_stop(
            1,
            TurnStop {
                at: at("2026-12-16T01:11:00Z"),
                reason: Some("error".into()),
            }
        ));
        assert_eq!(
            timeline.stop_after(1).and_then(|stop| stop.reason.clone()),
            Some("error".to_string())
        );
    }

    #[test]
    fn test_truncate_forgets_rewound_prompts_and_their_stops() {
        let mut timeline = ThreadTimeline::default();
        for ordinal in 0..3 {
            timeline.record_prompt(ordinal, at("2026-12-16T01:00:00Z"));
            timeline.record_stop(
                ordinal + 1,
                TurnStop {
                    at: at("2026-12-16T01:01:00Z"),
                    reason: None,
                },
            );
        }
        assert!(timeline.truncate(1));
        assert!(timeline.prompt_sent_at(0).is_some());
        assert!(timeline.prompt_sent_at(1).is_none());
        assert!(timeline.stop_after(1).is_some());
        assert!(timeline.stop_after(2).is_none());
        assert!(!timeline.truncate(1));
    }

    #[test]
    fn test_timeline_roundtrips_and_tolerates_missing_fields() {
        let mut timeline = ThreadTimeline::default();
        timeline.record_prompt(0, at("2026-12-16T01:00:00Z"));
        timeline.record_stop(
            1,
            TurnStop {
                at: at("2026-12-16T01:02:00Z"),
                reason: Some("cancelled".into()),
            },
        );
        let json = serde_json::to_string(&timeline).unwrap();
        assert_eq!(
            serde_json::from_str::<ThreadTimeline>(&json).unwrap(),
            timeline
        );
        assert_eq!(
            serde_json::from_str::<ThreadTimeline>("{}").unwrap(),
            ThreadTimeline::default()
        );
    }

    #[test]
    fn test_stop_labels_and_sent_at() {
        let stop = TurnStop {
            at: at("2026-12-16T01:02:03Z"),
            reason: None,
        };
        assert!(stop_divider_label(&stop).starts_with("Stopped "));
        assert!(!stop_divider_label(&stop).contains('\u{2022}'));
        let cancelled = TurnStop {
            reason: Some("cancelled".into()),
            ..stop
        };
        assert!(stop_divider_label(&cancelled).ends_with("\u{2022} cancelled"));

        assert_eq!(stop_reason_label(&acp_v2::StopReason::EndTurn), None);
        assert_eq!(
            stop_reason_label(&acp_v2::StopReason::Cancelled).as_deref(),
            Some("cancelled")
        );

        assert_eq!(
            parse_sent_at("2026-12-16T01:34:31.324Z"),
            Some(at("2026-12-16T01:34:31.324Z"))
        );
        assert_eq!(parse_sent_at("t"), None);
    }
}
