//! Messages waiting for their turn.
//!
//! Each chat answers one message at a time, in order, while other chats carry
//! on. Quick bursts from one person are folded into a single turn.

use super::IncomingMessage;
use std::collections::{HashSet, VecDeque};
use std::time::Duration;
use tokio::time::Instant;

/// Longest a burst of messages may keep a turn waiting.
const BURST_MAX_WAIT: Duration = Duration::from_secs(20);
/// Most messages folded into one turn.
const BURST_MAX_MESSAGES: usize = 12;

#[derive(Default)]
pub(super) struct TurnQueue {
    waiting: VecDeque<Waiting>,
}

struct Waiting {
    message: IncomingMessage,
    merged: usize,
    /// More messages may still join.
    open: bool,
    /// When the sender has been quiet for long enough.
    ready_at: Instant,
    latest: Instant,
}

impl TurnQueue {
    /// Add a message, folding it into the sender's waiting burst if it belongs
    /// there. Each new message restarts the quiet `window`.
    pub fn push(&mut self, next: IncomingMessage, window: Duration, now: Instant) {
        let last = self
            .waiting
            .iter_mut()
            .rev()
            .find(|waiting| waiting.message.conversation_id == next.conversation_id);
        if let Some(last) = last {
            if last.open && last.merged < BURST_MAX_MESSAGES && can_join_burst(&last.message, &next)
            {
                merge_burst(&mut last.message, next);
                last.merged += 1;
                last.ready_at = (now + window).min(last.latest);
                return;
            }
            last.open = false;
            last.ready_at = now;
        }
        let open = !window.is_zero() && !is_standalone_message(&next);
        self.waiting.push_back(Waiting {
            message: next,
            merged: 1,
            open,
            ready_at: if open { now + window } else { now },
            latest: now + BURST_MAX_WAIT,
        });
    }

    /// Take the next message whose chat is free and whose sender is done typing.
    pub fn take_ready(
        &mut self,
        now: Instant,
        is_busy: impl Fn(&str) -> bool,
    ) -> Option<IncomingMessage> {
        let index = self
            .next_per_chat(is_busy)
            .find(|(_, waiting)| waiting.ready_at <= now)
            .map(|(index, _)| index)?;
        let taken = self.waiting.remove(index)?;
        if taken.merged > 1 {
            tracing::info!(
                "folded {} messages into one turn for {}",
                taken.merged,
                taken.message.conversation_id
            );
        }
        Some(taken.message)
    }

    /// When `take_ready` could next have something for a free chat.
    pub fn next_ready_at(&self, is_busy: impl Fn(&str) -> bool) -> Option<Instant> {
        self.next_per_chat(is_busy)
            .map(|(_, waiting)| waiting.ready_at)
            .min()
    }

    /// The oldest waiting message of every chat that is not busy.
    fn next_per_chat(
        &self,
        is_busy: impl Fn(&str) -> bool,
    ) -> impl Iterator<Item = (usize, &Waiting)> {
        let mut seen = HashSet::new();
        self.waiting.iter().enumerate().filter(move |(_, waiting)| {
            let chat = waiting.message.conversation_id.as_str();
            seen.insert(chat) && !is_busy(chat)
        })
    }

    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    /// Everything still waiting, oldest first.
    pub fn drain(&mut self) -> impl Iterator<Item = IncomingMessage> + '_ {
        self.waiting.drain(..).map(|waiting| waiting.message)
    }
}

/// Commands and confirmations are always handled on their own, never folded
/// into a burst: `YES <code>` must arrive as a direct, exact user message.
fn is_standalone_message(incoming: &IncomingMessage) -> bool {
    let text = incoming.text.trim_start();
    text.starts_with('/')
        || text
            .get(..4)
            .is_some_and(|head| head.eq_ignore_ascii_case("yes "))
        || text.eq_ignore_ascii_case("yes")
}

fn can_join_burst(current: &IncomingMessage, next: &IncomingMessage) -> bool {
    next.sender_id == current.sender_id
        && !is_standalone_message(next)
        && !(current.upload.is_some() && next.upload.is_some())
}

/// Fold `next` into `current`: texts are kept in order on separate lines, the
/// reply target becomes the newest message, and at most one upload is kept.
fn merge_burst(current: &mut IncomingMessage, next: IncomingMessage) {
    let next_text = next.text.trim();
    if !next_text.is_empty() {
        if current.text.trim().is_empty() {
            current.text = next_text.to_string();
        } else {
            current.text = format!("{}\n{}", current.text.trim_end(), next_text);
        }
    }
    current.reply_context = match (current.reply_context.take(), next.reply_context) {
        (Some(left), Some(right)) => Some(format!("{left}\n{right}")),
        (left, right) => left.or(right),
    };
    if next.upload.is_some() {
        current.upload = next.upload;
    }
    current.timestamp_ms = next.timestamp_ms;
    current.group_addressed = match (current.group_addressed, next.group_addressed) {
        (Some(left), Some(right)) => Some(left || right),
        (left, right) => left.or(right),
    };
    if next.reply.is_some() {
        current.reply = next.reply;
    }
    if next.reacted_to.is_some() {
        current.reacted_to = next.reacted_to;
    }
}

#[cfg(test)]
mod tests {
    use super::super::chat_message;
    use super::*;

    const WINDOW: Duration = Duration::from_millis(50);

    fn free(_: &str) -> bool {
        false
    }

    #[test]
    fn a_burst_from_one_chat_becomes_one_turn() {
        let mut queue = TurnQueue::default();
        let now = Instant::now();
        for (at, (chat, sender, text)) in [
            ("a", "owner", "first thought"),
            ("a", "owner", "also check the calendar"),
            ("b", "friend", "hello from b"),
            ("a", "owner", "and draft a reply"),
            ("a", "owner", "YES 123456"),
            ("a", "owner", "after the confirmation"),
        ]
        .into_iter()
        .enumerate()
        {
            queue.push(chat_message(chat, sender, text, at as u64), WINDOW, now);
        }

        // The confirmation closed the first burst, so it need not wait.
        let turn = queue.take_ready(now, free).expect("burst");
        assert_eq!(
            turn.text,
            "first thought\nalso check the calendar\nand draft a reply"
        );
        assert_eq!(turn.timestamp_ms, 3);
        let turn = queue.take_ready(now, free).expect("confirmation");
        assert_eq!(turn.text, "YES 123456", "always its own turn");
        assert!(queue.take_ready(now, free).is_none(), "still typing");

        let later = now + WINDOW;
        assert_eq!(queue.next_ready_at(free), Some(later));
        assert_eq!(
            queue.take_ready(later, free).expect("b").text,
            "hello from b"
        );
        assert_eq!(
            queue.take_ready(later, free).expect("a").text,
            "after the confirmation"
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn a_busy_chat_waits_without_holding_up_the_others() {
        let mut queue = TurnQueue::default();
        let now = Instant::now();
        queue.push(chat_message("a", "x", "one", 1), WINDOW, now);
        queue.push(chat_message("b", "y", "two", 2), WINDOW, now);
        let later = now + WINDOW;
        let a_busy = |chat: &str| chat == "a";
        assert_eq!(queue.take_ready(later, a_busy).expect("b").text, "two");
        assert!(queue.take_ready(later, a_busy).is_none());
        assert_eq!(queue.next_ready_at(a_busy), None);
        assert_eq!(queue.take_ready(later, free).expect("a").text, "one");
    }

    #[test]
    fn a_steady_stream_cannot_hold_a_turn_back_forever() {
        let mut queue = TurnQueue::default();
        let start = Instant::now();
        let window = Duration::from_secs(15);
        queue.push(chat_message("a", "x", "one", 1), window, start);
        let next = start + Duration::from_secs(14);
        queue.push(chat_message("a", "x", "two", 2), window, next);
        assert_eq!(queue.next_ready_at(free), Some(start + BURST_MAX_WAIT));
    }

    #[test]
    fn a_group_burst_is_addressed_if_any_message_was() {
        let mut queue = TurnQueue::default();
        let now = Instant::now();
        let mut first = chat_message("group", "alice", "Alice: lunch?", 1);
        first.group_addressed = Some(false);
        let mut second = chat_message("group", "alice", "Alice: @bot can you book it", 2);
        second.group_addressed = Some(true);
        queue.push(first, WINDOW, now);
        queue.push(second, WINDOW, now);
        let turn = queue.take_ready(now + WINDOW, free).expect("turn");
        assert_eq!(turn.group_addressed, Some(true));
        assert!(turn.text.ends_with("can you book it"));
    }

    #[test]
    fn no_window_answers_each_message() {
        let mut queue = TurnQueue::default();
        let now = Instant::now();
        for text in ["first", "second"] {
            queue.push(chat_message("a", "owner", text, 1), Duration::ZERO, now);
        }
        assert_eq!(queue.take_ready(now, free).expect("first").text, "first");
        assert_eq!(queue.take_ready(now, free).expect("second").text, "second");
    }
}
