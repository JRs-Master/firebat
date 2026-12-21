//! Inbound webhook messages the AI could not answer, kept until it can.
//!
//! A webhook turn runs the AI once and answers through the module's reply action. When the AI
//! is down — the CLI model's usage window is spent, the provider is unreachable — that turn
//! fails, and before this queue the message was dropped with nothing but a log line (2026-12-21:
//! a Telegram reply carrying a Brand Connect link was lost to a 5-hour limit). Now the failed
//! message waits here, the sender is told so, and a loop tries again every fifteen minutes.
//!
//! Two limits keep a message from waiting forever or costing more than it is worth:
//! - a day after it arrived it is given up on, and the sender is told;
//! - a try that ran longer than a minute reached the model, which ran and still failed. That
//!   costs a full turn, so after three such tries the message is given up on even inside the day.
//!   A quick failure (the model never ran) costs nothing and does not count.
//!
//! The store is one JSON file under `FIREBAT_DATA_DIR`, so a restart keeps what is waiting.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// A message older than this is given up on.
pub const MAX_AGE_MS: u64 = 24 * 60 * 60 * 1000;
/// Time between tries.
pub const RETRY_EVERY_MS: u64 = 15 * 60 * 1000;
/// A try that took at least this long reached the model.
pub const RAN_MS: u64 = 60 * 1000;
/// Tries that reached the model and failed, after which the message is given up on.
pub const MAX_RAN_FAILURES: u32 = 3;
/// Characters of the message quoted when the sender is told it was given up on.
const EXCERPT_CHARS: usize = 60;

/// One message waiting for the AI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Waiting {
    pub id: String,
    /// The module whose webhook received it — its declaration names the reply action.
    pub module: String,
    /// What the parse action distilled for the AI.
    pub prompt: String,
    /// The parse action's `replyArgs`, spread into the reply when it goes out.
    #[serde(default)]
    pub reply_args: serde_json::Value,
    pub queued_at: u64,
    pub next_at: u64,
    #[serde(default)]
    pub tries: u32,
    #[serde(default)]
    pub ran_failures: u32,
    #[serde(default)]
    pub last_error: String,
}

impl Waiting {
    /// A message whose first try has just failed — it has not been counted yet; `after_failure` does.
    pub fn new(module: &str, prompt: &str, reply_args: serde_json::Value, now: u64) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        Self {
            id: format!("w{now}-{}", SEQ.fetch_add(1, Ordering::Relaxed)),
            module: module.to_string(),
            prompt: prompt.to_string(),
            reply_args,
            queued_at: now,
            next_at: now,
            tries: 0,
            ran_failures: 0,
            last_error: String::new(),
        }
    }
}

/// What happens to a message after a failed try.
#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// Try again at `next_at`.
    Retry(Waiting),
    /// Stop and tell the sender.
    GiveUp(Waiting),
}

/// Count a failed try that took `took_ms` and decide whether to try again.
pub fn after_failure(mut w: Waiting, now: u64, took_ms: u64, error: &str) -> Verdict {
    w.tries += 1;
    if took_ms >= RAN_MS {
        w.ran_failures += 1;
    }
    w.last_error = error.chars().take(300).collect();
    w.next_at = now + RETRY_EVERY_MS;
    if now.saturating_sub(w.queued_at) >= MAX_AGE_MS || w.ran_failures >= MAX_RAN_FAILURES {
        Verdict::GiveUp(w)
    } else {
        Verdict::Retry(w)
    }
}

/// The start of the message on one line — enough for the sender to know which one it was.
pub fn excerpt(prompt: &str) -> String {
    let flat = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= EXCERPT_CHARS {
        return flat;
    }
    let mut cut: String = flat.chars().take(EXCERPT_CHARS).collect();
    cut.push('…');
    cut
}

fn store_path() -> PathBuf {
    let dir = std::env::var("FIREBAT_DATA_DIR").unwrap_or_else(|_| "data".to_string());
    PathBuf::from(dir).join("webhook-queue.json")
}

fn store_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn load() -> Vec<Waiting> {
    std::fs::read_to_string(store_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save(list: &[Waiting]) {
    let path = store_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(raw) = serde_json::to_string_pretty(list) else {
        return;
    };
    // Write beside and rename, so a crash mid-write never leaves half a file to read at boot.
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, raw).is_ok() {
        if let Err(e) = std::fs::rename(&tmp, &path) {
            tracing::warn!(error = %e, "webhook queue: could not save");
        }
    }
}

fn edit<R>(f: impl FnOnce(&mut Vec<Waiting>) -> R) -> R {
    let _guard = store_lock().lock().unwrap_or_else(|p| p.into_inner());
    let mut list = load();
    let out = f(&mut list);
    save(&list);
    out
}

/// Keep a message until the AI can answer it.
pub fn push(w: Waiting) {
    edit(|list| list.push(w));
}

/// Messages whose next try is due, oldest first.
pub fn due(now: u64) -> Vec<Waiting> {
    let _guard = store_lock().lock().unwrap_or_else(|p| p.into_inner());
    let mut list: Vec<Waiting> = load().into_iter().filter(|w| w.next_at <= now).collect();
    list.sort_by_key(|w| w.queued_at);
    list
}

/// Store a message's new state after a try.
pub fn replace(w: Waiting) {
    edit(|list| {
        if let Some(slot) = list.iter_mut().find(|x| x.id == w.id) {
            *slot = w;
        }
    });
}

/// Drop a message — answered, or given up on.
pub fn remove(id: &str) {
    edit(|list| list.retain(|x| x.id != id));
}

/// Move every due message to `until` — when one try fails without reaching the model, the
/// others would fail the same way.
pub fn postpone_due(now: u64, until: u64) {
    edit(|list| {
        for w in list.iter_mut().filter(|w| w.next_at <= now) {
            w.next_at = until;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh(now: u64) -> Waiting {
        Waiting::new(
            "telegram",
            "> notice\n\nhello",
            serde_json::json!({"chatId": "1"}),
            now,
        )
    }

    #[test]
    fn a_quick_failure_waits_fifteen_minutes_and_does_not_count_as_a_run() {
        let Verdict::Retry(w) = after_failure(fresh(1_000), 1_000, 2_000, "limit") else {
            panic!("a first quick failure must be retried");
        };
        assert_eq!(w.tries, 1);
        assert_eq!(w.ran_failures, 0);
        assert_eq!(w.next_at, 1_000 + RETRY_EVERY_MS);
        assert_eq!(w.last_error, "limit");
    }

    #[test]
    fn quick_failures_keep_a_message_for_the_whole_day_and_no_longer() {
        let mut w = fresh(0);
        let mut now = 0;
        while now < MAX_AGE_MS - RETRY_EVERY_MS {
            now += RETRY_EVERY_MS;
            match after_failure(w, now, 1_000, "limit") {
                Verdict::Retry(next) => w = next,
                Verdict::GiveUp(_) => panic!("given up after {now} ms, inside the day"),
            }
        }
        assert!(matches!(
            after_failure(w, MAX_AGE_MS, 1_000, "limit"),
            Verdict::GiveUp(_)
        ));
    }

    #[test]
    fn three_tries_that_reached_the_model_give_up_inside_the_day() {
        let mut w = fresh(0);
        for i in 1..MAX_RAN_FAILURES {
            match after_failure(w, u64::from(i) * RETRY_EVERY_MS, RAN_MS, "model error") {
                Verdict::Retry(next) => w = next,
                Verdict::GiveUp(_) => panic!("given up after {i} ran failures"),
            }
        }
        assert!(matches!(
            after_failure(w, 3 * RETRY_EVERY_MS, RAN_MS, "model error"),
            Verdict::GiveUp(_)
        ));
    }

    #[test]
    fn the_excerpt_is_one_line_and_short() {
        assert_eq!(excerpt("> a\n\n  b   c"), "> a b c");
        let long = "가".repeat(EXCERPT_CHARS + 5);
        let cut = excerpt(&long);
        assert_eq!(cut.chars().count(), EXCERPT_CHARS + 1);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn ids_differ_within_the_same_millisecond() {
        assert_ne!(fresh(5).id, fresh(5).id);
    }
}
