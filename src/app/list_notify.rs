//! Bridges list-section provider `notify` entries (and action results) to
//! attached clients.
//!
//! A provider can report several events per poll, so entries are deduplicated
//! by `notify[].id` (a provider that keeps reporting the same event does not
//! re-notify) and queued as [`ListNotice`]s. The headless server drains the
//! queue after each list event and forwards the notices to client shells as
//! custom notifications; the client applies its own toast policy and queue.

use std::collections::{HashSet, VecDeque};

use super::App;
use crate::list_section::protocol::{NotifyLevel, ParsedNotify};

/// Cap on queued-but-not-yet-forwarded notices. The queue is drained after
/// every list event, so it only fills when one poll reports a burst.
const MAX_QUEUED_LIST_NOTICES: usize = 8;

/// Cap on remembered `notify[].id`s (finding: an unbounded `HashSet` here
/// retains one string per id forever -- at a ~10s cadence that's roughly
/// 8,640 polls/day, and any provider that ever mints a fresh id per poll
/// (even just for its own steady-state jobs, not only completions) grows
/// this without bound for the life of the process). 512 comfortably covers
/// the realistic case (the protocol caps a single poll at 2000 rows, and a
/// provider's own 10-minute linger window means any one id is at most
/// repeated across ~60 polls at the default 10s cadence) while bounding
/// memory for a session that runs for days.
const MAX_REMEMBERED_LIST_NOTIFY_IDS: usize = 512;

/// Insertion-ordered, capacity-bounded id set (design doc finding: "a
/// bounded LRU or prune once an id is no longer present for longer than the
/// provider's linger window"). Evicts the oldest-inserted id once `cap` is
/// exceeded, which is safe here specifically because the property this set
/// protects -- "don't re-toast an id the provider keeps repeating" -- only
/// needs to hold across a provider's own linger window, and eviction only
/// discards ids old enough that hundreds of newer ones have been seen since.
#[derive(Debug, Clone)]
pub struct BoundedIdSet {
    order: VecDeque<String>,
    members: HashSet<String>,
    cap: usize,
}

impl BoundedIdSet {
    pub fn new(cap: usize) -> Self {
        Self {
            order: VecDeque::new(),
            members: HashSet::new(),
            cap: cap.max(1),
        }
    }

    /// Inserts `id`, evicting the oldest entry first if already at capacity.
    /// Returns `true` if `id` was newly inserted (i.e. not already present).
    pub fn insert(&mut self, id: String) -> bool {
        if self.members.contains(&id) {
            return false;
        }
        if self.order.len() >= self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.members.remove(&oldest);
            }
        }
        self.order.push_back(id.clone());
        self.members.insert(id);
        true
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.order.len()
    }

    #[cfg(test)]
    pub fn contains(&self, id: &str) -> bool {
        self.members.contains(id)
    }
}

impl Default for BoundedIdSet {
    fn default() -> Self {
        Self::new(MAX_REMEMBERED_LIST_NOTIFY_IDS)
    }
}

/// A notice produced by the list section, ready to forward to clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListNotice {
    pub level: NotifyLevel,
    pub title: String,
    pub body: String,
}

impl ListNotice {
    pub(crate) fn from_notify(entry: &ParsedNotify) -> Self {
        Self {
            level: entry.level,
            title: notify_level_title(entry.level).to_string(),
            body: entry.text.clone(),
        }
    }
}

impl App {
    /// Queues newly seen `notify` entries from a completed poll. Entries whose
    /// id has already been queued or forwarded are skipped.
    pub(crate) fn enqueue_list_notifications(&mut self, notify: &[ParsedNotify]) {
        for entry in notify {
            if !self.state.list_notify_seen.insert(entry.id.clone()) {
                continue;
            }
            self.push_list_notice(ListNotice::from_notify(entry));
        }
    }

    /// Appends a notice, dropping the oldest when the queue is full.
    pub(crate) fn push_list_notice(&mut self, notice: ListNotice) {
        if self.list_notices.len() >= MAX_QUEUED_LIST_NOTICES {
            self.list_notices.remove(0);
        }
        self.list_notices.push(notice);
    }

    /// Takes the queued notices for forwarding to clients.
    pub(crate) fn take_list_notices(&mut self) -> Vec<ListNotice> {
        std::mem::take(&mut self.list_notices)
    }
}

pub(crate) fn notify_level_title(level: NotifyLevel) -> &'static str {
    match level {
        NotifyLevel::Fail => "job failed",
        NotifyLevel::Warn => "job warning",
        NotifyLevel::Ok => "job finished",
        NotifyLevel::Info => "jobs",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;

    fn test_app() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        )
    }

    fn notify(id: &str, level: NotifyLevel, text: &str) -> ParsedNotify {
        ParsedNotify {
            id: id.to_string(),
            level,
            text: text.to_string(),
        }
    }

    #[test]
    fn enqueue_produces_a_notice_titled_by_level() {
        let mut app = test_app();
        app.enqueue_list_notifications(&[notify("done-1", NotifyLevel::Ok, "1 finished")]);
        assert_eq!(
            app.take_list_notices(),
            vec![ListNotice {
                level: NotifyLevel::Ok,
                title: "job finished".to_string(),
                body: "1 finished".to_string(),
            }]
        );
        assert!(app.take_list_notices().is_empty());
    }

    #[test]
    fn duplicate_notify_id_does_not_renotify() {
        let mut app = test_app();
        app.enqueue_list_notifications(&[notify("done-1", NotifyLevel::Ok, "first")]);
        let _ = app.take_list_notices();
        app.enqueue_list_notifications(&[notify("done-1", NotifyLevel::Ok, "first again")]);
        assert!(app.take_list_notices().is_empty());
    }

    // -- BoundedIdSet ------------------------------------------------------

    #[test]
    fn bounded_id_set_reports_new_vs_already_seen() {
        let mut set = BoundedIdSet::new(4);
        assert!(set.insert("a".to_string()));
        assert!(!set.insert("a".to_string()));
        assert_eq!(set.len(), 1);
        assert!(set.contains("a"));
    }

    #[test]
    fn bounded_id_set_evicts_oldest_once_at_capacity() {
        let mut set = BoundedIdSet::new(3);
        for id in ["a", "b", "c"] {
            assert!(set.insert(id.to_string()));
        }
        assert_eq!(set.len(), 3);

        // Over capacity: "a" (oldest) is evicted to make room for "d".
        assert!(set.insert("d".to_string()));
        assert_eq!(set.len(), 3);
        assert!(!set.contains("a"));
        assert!(set.contains("b"));
        assert!(set.contains("c"));
        assert!(set.contains("d"));

        // Evicted ids are treated as new again -- a provider id that ages
        // out and is (implausibly) reused would toast once more, which is
        // an acceptable cosmetic cost for bounding memory.
        assert!(set.insert("a".to_string()));
    }

    #[test]
    fn list_notify_seen_stays_bounded_across_many_distinct_ids() {
        let mut app = test_app();
        let entries: Vec<ParsedNotify> = (0..MAX_REMEMBERED_LIST_NOTIFY_IDS + 200)
            .map(|i| notify(&format!("done-{i}"), NotifyLevel::Ok, "x"))
            .collect();
        app.enqueue_list_notifications(&entries);
        assert_eq!(
            app.state.list_notify_seen.len(),
            MAX_REMEMBERED_LIST_NOTIFY_IDS
        );
    }

    #[test]
    fn queue_drops_oldest_past_cap() {
        let mut app = test_app();
        let entries: Vec<ParsedNotify> = (0..MAX_QUEUED_LIST_NOTICES + 3)
            .map(|i| notify(&format!("done-{i}"), NotifyLevel::Info, &format!("n{i}")))
            .collect();
        app.enqueue_list_notifications(&entries);
        let notices = app.take_list_notices();
        assert_eq!(notices.len(), MAX_QUEUED_LIST_NOTICES);
        assert_eq!(notices.first().unwrap().body, "n3");
        assert_eq!(
            notices.last().unwrap().body,
            format!("n{}", MAX_QUEUED_LIST_NOTICES + 2)
        );
    }
}
