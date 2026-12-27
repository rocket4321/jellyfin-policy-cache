//! In-memory history of top-level operations, served by the status socket
//! `history` command. Entries are lost on restart and kept across reloads.
//!
//! An [`Operation`] is a cloneable handle. The entry is finalized when the last
//! clone is dropped, so work handed to another task (a snapshot refresh applied
//! by the main loop) keeps the entry `running` until that work ends.
//!
//! Code running inside an operation reports to it through the free functions in
//! this module, which do nothing outside an operation.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use jiff::{Timestamp, ZonedDateTime, tz::TimeZone};
use serde_json::{Map, Value, json};

/// Number of most recent operations retained.
pub const CAPACITY: usize = 100;
/// Longest reason shown in the text table; JSON carries the full reason.
const MAX_TEXT_NOTE: usize = 160;

pub const USAGE: &str = "usage: history [format=text|json] [count=1-100] \
[event=startup,reload,refresh,snapshot,reconcile,validate,master-activate,master-deactivate] \
[status=running,success,partial,failed,skipped,rejected,cancelled] \
[trigger=startup,socket,schedule,playback,manual_activation,manual_refresh,periodic_snapshot,read_activity,staging_copy,before_operation,on_read_miss,playback_match,episode_refresh_threshold,manual_deactivation,idle,after_operation] \
[since=<number>s|m|h|d]";

macro_rules! named_enum {
    ($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }

            fn parse(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

named_enum!(Event {
    Startup => "startup",
    Reload => "reload",
    Refresh => "refresh",
    Snapshot => "snapshot",
    Reconcile => "reconcile",
    Validate => "validate",
    MasterActivate => "master-activate",
    MasterDeactivate => "master-deactivate",
});

named_enum!(Trigger {
    Startup => "startup",
    Socket => "socket",
    Schedule => "schedule",
    Playback => "playback",
    ManualActivation => "manual_activation",
    ManualRefresh => "manual_refresh",
    PeriodicSnapshot => "periodic_snapshot",
    ReadActivity => "read_activity",
    StagingCopy => "staging_copy",
    BeforeOperation => "before_operation",
    OnReadMiss => "on_read_miss",
    PlaybackMatch => "playback_match",
    EpisodeRefreshThreshold => "episode_refresh_threshold",
    ManualDeactivation => "manual_deactivation",
    Idle => "idle",
    AfterOperation => "after_operation",
});

named_enum!(Status {
    Running => "running",
    Success => "success",
    Partial => "partial",
    Failed => "failed",
    Skipped => "skipped",
    Rejected => "rejected",
    Cancelled => "cancelled",
});

#[derive(Debug, Clone)]
struct Step {
    name: String,
    target: Option<String>,
    status: Status,
    started: Instant,
    duration: Option<Duration>,
    note: Option<String>,
}

#[derive(Debug, Clone)]
struct Entry {
    id: u64,
    event: Event,
    trigger: Trigger,
    target: Option<String>,
    started_at: Timestamp,
    started: Instant,
    duration: Option<Duration>,
    status: Status,
    /// A status that overrides the one derived from the recorded results.
    verdict: Option<Status>,
    notes: Vec<String>,
    /// `(files copied, files failed)`; absent when copying does not apply.
    copies: Option<(u64, u64)>,
    parts_succeeded: u64,
    parts_failed: u64,
    parts_skipped: u64,
    steps: Vec<Step>,
    /// Master that newly recorded steps belong to.
    step_target: Option<String>,
    completed: bool,
    awaiting_apply: bool,
}

impl Entry {
    fn add_note(&mut self, note: &str) {
        let note = note.split_whitespace().collect::<Vec<_>>().join(" ");
        if !note.is_empty() && !self.notes.contains(&note) {
            self.notes.push(note);
        }
    }

    fn step(&mut self, name: &str) -> Option<&mut Step> {
        let target = self.step_target.clone();
        self.steps.iter_mut().rev().find(|step| {
            step.name == name && step.target == target && step.status == Status::Running
        })
    }

    fn finalize(&mut self) {
        let interrupted = !self.completed || self.awaiting_apply;
        let status = if let Some(verdict) = self.verdict {
            verdict
        } else if interrupted {
            Status::Cancelled
        } else if self.parts_failed > 0 && self.parts_succeeded == 0 {
            Status::Failed
        } else if self.parts_failed > 0
            || self.copies.is_some_and(|(_, failed)| failed > 0)
            || self
                .steps
                .iter()
                .any(|step| matches!(step.status, Status::Failed | Status::Partial))
        {
            Status::Partial
        } else if self.parts_skipped > 0 && self.parts_succeeded == 0 {
            Status::Skipped
        } else {
            Status::Success
        };

        if status == Status::Partial && self.notes.is_empty() {
            let failed_steps = self
                .steps
                .iter()
                .filter(|step| matches!(step.status, Status::Failed | Status::Partial))
                .map(|step| step.name.clone())
                .collect::<Vec<_>>();
            if !failed_steps.is_empty() {
                self.add_note(&format!("failed step: {}", failed_steps.join(", ")));
            } else if let Some((_, failed)) = self.copies {
                self.add_note(&format!("{failed} file(s) failed"));
            }
        }

        for step in &mut self.steps {
            if step.status == Status::Running {
                step.status = Status::Cancelled;
                step.duration = Some(step.started.elapsed());
            }
        }

        self.status = status;
        self.duration.get_or_insert_with(|| self.started.elapsed());
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Log {
    last_id: u64,
    entries: VecDeque<Arc<Mutex<Entry>>>,
}

#[derive(Default)]
pub struct History {
    log: Mutex<Log>,
}

pub fn global() -> &'static History {
    static HISTORY: OnceLock<History> = OnceLock::new();
    HISTORY.get_or_init(History::default)
}

struct Handle {
    entry: Arc<Mutex<Entry>>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        lock(&self.entry).finalize();
    }
}

#[derive(Clone)]
pub struct Operation {
    handle: Arc<Handle>,
}

tokio::task_local! {
    static CURRENT: Option<Operation>;
}

impl History {
    pub fn begin(&self, event: Event, trigger: Trigger) -> Operation {
        let mut log = lock(&self.log);
        log.last_id += 1;
        let entry = Arc::new(Mutex::new(Entry {
            id: log.last_id,
            event,
            trigger,
            target: None,
            started_at: Timestamp::now(),
            started: Instant::now(),
            duration: None,
            status: Status::Running,
            verdict: None,
            notes: Vec::new(),
            copies: None,
            parts_succeeded: 0,
            parts_failed: 0,
            parts_skipped: 0,
            steps: Vec::new(),
            step_target: None,
            completed: false,
            awaiting_apply: false,
        }));

        if log.entries.len() == CAPACITY {
            log.entries.pop_front();
        }
        log.entries.push_back(Arc::clone(&entry));

        Operation {
            handle: Arc::new(Handle { entry }),
        }
    }

    /// Records a completed master lifecycle transition independently of the
    /// current task-local operation. A deactivation duration represents the
    /// preceding active period.
    pub fn record_lifecycle(
        &self,
        event: Event,
        trigger: crate::config::MasterTrigger,
        master: &str,
        duration: Option<Duration>,
    ) {
        tracing::info!(
            event = event.as_str(),
            trigger = trigger.as_str(),
            master_id = master,
            "Master lifecycle transition recorded"
        );
        let operation = self.begin(event, trigger.history_trigger());
        operation.update(|entry| {
            entry.target = Some(master.to_string());
            entry.duration = duration;
            entry.completed = true;
        });
    }

    /// Records a request that was refused without running.
    pub fn record_skipped(&self, event: Event, trigger: Trigger, reason: &str) {
        let operation = self.begin(event, trigger);
        operation.update(|entry| {
            entry.verdict = Some(Status::Skipped);
            entry.add_note(reason);
        });
    }

    /// Matching entries, newest first.
    fn select(&self, query: &Query, now: Instant) -> Vec<Entry> {
        let entries = lock(&self.log)
            .entries
            .iter()
            .rev()
            .cloned()
            .collect::<Vec<_>>();

        entries
            .iter()
            .map(|entry| lock(entry).clone())
            .filter(|entry| query.matches(entry, now))
            .take(query.count)
            .collect()
    }

    pub fn respond(&self, query: &Query) -> String {
        let entries = self.select(query, Instant::now());
        let zone = TimeZone::system();
        match query.format {
            Format::Text => render_text(&entries, &zone),
            Format::Json => render_json(&entries, &zone),
        }
    }
}

impl Operation {
    fn update(&self, apply: impl FnOnce(&mut Entry)) {
        apply(&mut lock(&self.handle.entry));
    }

    /// Makes this the current operation while `future` runs.
    pub async fn run<F: Future>(&self, future: F) -> F::Output {
        CURRENT.scope(Some(self.clone()), future).await
    }

    /// Marks the operation's own work as finished. An operation dropped without
    /// this is reported as cancelled.
    pub fn complete(&self) {
        self.update(|entry| entry.completed = true);
    }
}

/// The operation the calling code is running in, if any.
pub fn current() -> Option<Operation> {
    CURRENT.try_with(Clone::clone).ok().flatten()
}

/// Runs `future` as part of `operation`.
pub async fn run_in<F: Future>(operation: Option<Operation>, future: F) -> F::Output {
    CURRENT.scope(operation, future).await
}

/// Runs blocking work as part of `operation`.
pub fn run_blocking<T>(operation: Option<Operation>, work: impl FnOnce() -> T) -> T {
    CURRENT.sync_scope(operation, work)
}

fn with_current(apply: impl FnOnce(&mut Entry)) {
    let _ = CURRENT.try_with(|operation| {
        if let Some(operation) = operation {
            operation.update(apply);
        }
    });
}

pub fn set_target(target: &str) {
    with_current(|entry| entry.target = Some(target.to_string()));
}

pub fn set_step_target(target: &str) {
    with_current(|entry| entry.step_target = Some(target.to_string()));
}

pub fn note(note: &str) {
    with_current(|entry| entry.add_note(note));
}

/// One part of the operation succeeded.
pub fn succeeded() {
    with_current(|entry| entry.parts_succeeded += 1);
}

/// One part of the operation failed; others may still succeed.
pub fn problem(reason: &str) {
    with_current(|entry| {
        entry.parts_failed += 1;
        entry.parts_succeeded = entry.parts_succeeded.max(1);
        entry.add_note(reason);
    });
}

/// One independent part failed. The operation fails if every part does.
pub fn part_failed(reason: &str) {
    with_current(|entry| {
        entry.parts_failed += 1;
        entry.add_note(reason);
    });
}

pub fn part_skipped(reason: &str) {
    with_current(|entry| {
        entry.parts_skipped += 1;
        entry.add_note(reason);
    });
}

fn verdict(status: Status, reason: &str) {
    with_current(|entry| {
        entry.verdict = Some(status);
        entry.add_note(reason);
    });
}

pub fn failed(reason: &str) {
    verdict(Status::Failed, reason);
}

pub fn rejected(reason: &str) {
    verdict(Status::Rejected, reason);
}

pub fn skipped(reason: &str) {
    verdict(Status::Skipped, reason);
}

pub fn cancelled(reason: &str) {
    verdict(Status::Cancelled, reason);
}

/// Another task must still apply the results; see [`applied`].
pub fn expect_apply() {
    with_current(|entry| entry.awaiting_apply = true);
}

pub fn applied() {
    with_current(|entry| entry.awaiting_apply = false);
}

pub fn add_copies(copied: u64, failed: u64) {
    with_current(|entry| {
        let copies = entry.copies.get_or_insert((0, 0));
        copies.0 += copied;
        copies.1 += failed;
    });
}

pub fn step_started(name: &str) {
    with_current(|entry| {
        if entry.step(name).is_none() {
            let step = Step {
                name: name.to_string(),
                target: entry.step_target.clone(),
                status: Status::Running,
                started: Instant::now(),
                duration: None,
                note: None,
            };
            entry.steps.push(step);
        }
    });
}

/// Finishes a step, adding it first if it never started (a skipped step).
pub fn step_finished(name: &str, outcome: &str, note: Option<&str>) {
    let status = match outcome {
        "succeeded" | "success" => Status::Success,
        "partial" => Status::Partial,
        "skipped" => Status::Skipped,
        "interrupted" | "cancelled" => Status::Cancelled,
        _ => Status::Failed,
    };
    let note = note.map(|note| note.split_whitespace().collect::<Vec<_>>().join(" "));

    with_current(|entry| {
        if let Some(step) = entry.step(name) {
            step.status = status;
            step.duration = Some(step.started.elapsed());
            step.note = note;
        } else {
            let step = Step {
                name: name.to_string(),
                target: entry.step_target.clone(),
                status,
                started: Instant::now(),
                duration: None,
                note,
            };
            entry.steps.push(step);
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Text,
    Json,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    format: Format,
    count: usize,
    events: Vec<Event>,
    statuses: Vec<Status>,
    triggers: Vec<Trigger>,
    since: Option<Duration>,
}

impl Query {
    fn matches(&self, entry: &Entry, now: Instant) -> bool {
        (self.events.is_empty() || self.events.contains(&entry.event))
            && (self.statuses.is_empty() || self.statuses.contains(&entry.status))
            && (self.triggers.is_empty() || self.triggers.contains(&entry.trigger))
            && self
                .since
                .is_none_or(|age| now.saturating_duration_since(entry.started) <= age)
    }
}

fn parse_list<T>(value: &str, parse: impl Fn(&str) -> Option<T>) -> Option<Vec<T>> {
    value.split(',').map(parse).collect()
}

fn parse_age(value: &str) -> Option<Duration> {
    let unit = value.chars().last()?;
    let number = value.strip_suffix(unit)?.parse::<u64>().ok()?;
    let seconds = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3_600,
        'd' => 86_400,
        _ => return None,
    };
    number.checked_mul(seconds).map(Duration::from_secs)
}

/// `None` when `request` is not a `history` command.
pub fn parse_command(request: &str) -> Option<Result<Query, String>> {
    let mut tokens = request.split_whitespace();
    if tokens.next()? != "history" {
        return None;
    }

    let mut query = Query {
        format: Format::Text,
        count: CAPACITY,
        events: Vec::new(),
        statuses: Vec::new(),
        triggers: Vec::new(),
        since: None,
    };
    let mut seen = Vec::new();

    for token in tokens {
        let error = |problem: &str| Some(Err(format!("{problem} '{token}'\n{USAGE}")));
        let Some((key, value)) = token.split_once('=') else {
            return error("expected key=value, got");
        };
        if seen.contains(&key) {
            return error("repeated parameter");
        }
        seen.push(key);

        let lower = value.to_ascii_lowercase();
        let valid = match key {
            "format" => match lower.as_str() {
                "text" => true,
                "json" => {
                    query.format = Format::Json;
                    true
                }
                _ => false,
            },
            "count" => match lower.parse::<usize>() {
                Ok(count) if (1..=CAPACITY).contains(&count) => {
                    query.count = count;
                    true
                }
                _ => false,
            },
            "event" => parse_list(&lower, Event::parse)
                .map(|events| query.events = events)
                .is_some(),
            "status" => parse_list(&lower, Status::parse)
                .map(|statuses| query.statuses = statuses)
                .is_some(),
            "trigger" => parse_list(&lower, Trigger::parse)
                .map(|triggers| query.triggers = triggers)
                .is_some(),
            "since" => parse_age(&lower)
                .map(|age| query.since = Some(age))
                .is_some(),
            _ => return error("unknown parameter"),
        };

        if !valid {
            return error("invalid value in");
        }
    }

    Some(Ok(query))
}

fn local_time(timestamp: Timestamp, zone: &TimeZone) -> ZonedDateTime {
    timestamp.to_zoned_datetime(zone.clone())
}

fn utc_text(timestamp: Timestamp) -> String {
    timestamp.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn duration_text(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{:.1}s", duration.as_secs_f64())
    } else if seconds < 3_600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}m", seconds / 3_600, seconds % 3_600 / 60)
    }
}

fn shortened(note: &str) -> String {
    if note.chars().count() <= MAX_TEXT_NOTE {
        note.to_string()
    } else {
        let start = note.chars().take(MAX_TEXT_NOTE).collect::<String>();
        format!("{start}...")
    }
}

fn render_text(entries: &[Entry], zone: &TimeZone) -> String {
    let mut text = format!(
        "{:<5} {:<25}  {:<20}  {:<9}  {:<13}  {:>8}  {:<9}  {:>6}  {:>6}  NOTE\n",
        "ID",
        "LOCAL START",
        "UTC START",
        "EVENT",
        "TRIGGER",
        "DURATION",
        "STATUS",
        "COPIED",
        "FAILED"
    );

    if entries.is_empty() {
        text.push_str("no matching events\n");
    }

    for entry in entries {
        let (copied, failed) = entry.copies.map_or_else(
            || ("-".to_string(), "-".to_string()),
            |(copied, failed)| (copied.to_string(), failed.to_string()),
        );
        let mut note = entry.notes.join("; ");
        if let Some(target) = &entry.target {
            note = if note.is_empty() {
                format!("master={target}")
            } else {
                format!("master={target}: {note}")
            };
        }
        let line = format!(
            "{:<5} {:<25}  {:<20}  {:<9}  {:<13}  {:>8}  {:<9}  {:>6}  {:>6}  {}",
            entry.id,
            local_time(entry.started_at, zone)
                .strftime("%Y-%m-%d %H:%M:%S %z")
                .to_string(),
            utc_text(entry.started_at),
            entry.event.as_str(),
            entry.trigger.as_str(),
            duration_text(entry.duration.unwrap_or_else(|| entry.started.elapsed())),
            entry.status.as_str(),
            copied,
            failed,
            shortened(&note)
        );
        let _ = writeln!(text, "{}", line.trim_end());

        for step in &entry.steps {
            let name = match &step.target {
                Some(target) if entry.target.as_ref() != Some(target) => {
                    format!("{} [{target}]", step.name)
                }
                _ => step.name.clone(),
            };
            let duration = match (step.duration, step.status) {
                (Some(duration), _) => duration_text(duration),
                (None, Status::Running) => duration_text(step.started.elapsed()),
                (None, _) => "-".to_string(),
            };
            let line = format!(
                "      + {:<60}  {:>8}  {:<9}  {}",
                name,
                duration,
                step.status.as_str(),
                shortened(step.note.as_deref().unwrap_or_default())
            );
            let _ = writeln!(text, "{}", line.trim_end());
        }
    }

    text
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn render_json(entries: &[Entry], zone: &TimeZone) -> String {
    let mut text = String::new();

    for entry in entries {
        let mut object = Map::new();
        object.insert("id".into(), json!(entry.id));
        object.insert("event".into(), json!(entry.event.as_str()));
        object.insert("trigger".into(), json!({ "type": entry.trigger.as_str() }));
        if let Some(target) = &entry.target {
            object.insert("master".into(), json!(target));
        }
        object.insert("start_utc".into(), json!(utc_text(entry.started_at)));
        object.insert(
            "start_local".into(),
            json!(
                local_time(entry.started_at, zone)
                    .strftime("%Y-%m-%dT%H:%M:%S%:z")
                    .to_string()
            ),
        );
        object.insert(
            "duration_ms".into(),
            json!(millis(
                entry.duration.unwrap_or_else(|| entry.started.elapsed())
            )),
        );
        object.insert("status".into(), json!(entry.status.as_str()));
        if !entry.notes.is_empty() {
            object.insert("reason".into(), json!(entry.notes.join("; ")));
        }
        if let Some((copied, failed)) = entry.copies {
            object.insert(
                "metrics".into(),
                json!({ "files_copied": copied, "files_failed": failed }),
            );
        }
        if !entry.steps.is_empty() {
            let steps = entry
                .steps
                .iter()
                .map(|step| {
                    let mut value = Map::new();
                    value.insert("name".into(), json!(step.name));
                    if let Some(target) = &step.target {
                        value.insert("master".into(), json!(target));
                    }
                    value.insert("status".into(), json!(step.status.as_str()));
                    if let Some(duration) = step.duration {
                        value.insert("duration_ms".into(), json!(millis(duration)));
                    }
                    if let Some(note) = &step.note {
                        value.insert("reason".into(), json!(note));
                    }
                    Value::Object(value)
                })
                .collect::<Vec<_>>();
            object.insert("steps".into(), Value::Array(steps));
        }

        let _ = writeln!(text, "{}", Value::Object(object));
    }

    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(request: &str) -> Query {
        parse_command(request)
            .expect("history command")
            .expect("valid query")
    }

    fn select(history: &History, request: &str) -> Vec<Entry> {
        history.select(&query(request), Instant::now())
    }

    async fn run(history: &History, event: Event, work: impl FnOnce()) {
        let operation = history.begin(event, Trigger::Socket);
        operation.run(async { work() }).await;
        operation.complete();
    }

    #[test]
    fn parses_parameters_in_any_order() {
        let parsed = query("history since=24h status=failed,partial count=20 format=JSON");
        assert_eq!(parsed.format, Format::Json);
        assert_eq!(parsed.count, 20);
        assert_eq!(parsed.statuses, [Status::Failed, Status::Partial]);
        assert_eq!(parsed.since, Some(Duration::from_secs(86_400)));
        assert_eq!(query("history").count, CAPACITY);
        assert!(parse_command("historyx").is_none());
        assert!(parse_command("status").is_none());
    }

    #[test]
    fn rejects_unknown_invalid_and_repeated_parameters() {
        for request in [
            "history evnt=refresh",
            "history count=0",
            "history count=101",
            "history event=refresh,",
            "history status=ok",
            "history since=10",
            "history since=h",
            "history json",
            "history count=1 count=2",
        ] {
            let error = parse_command(request)
                .expect("history command")
                .expect_err(request);
            assert!(error.contains(USAGE), "{request}: {error}");
        }
    }

    #[test]
    fn retains_only_the_newest_entries_with_increasing_ids() {
        let history = History::default();
        for _ in 0..CAPACITY + 5 {
            history.begin(Event::Refresh, Trigger::Schedule).complete();
        }

        let entries = select(&history, "history");
        assert_eq!(entries.len(), CAPACITY);
        assert_eq!(entries[0].id, 105);
        assert_eq!(entries[CAPACITY - 1].id, 6);
    }

    #[test]
    fn filters_before_applying_count() {
        let history = History::default();
        history.begin(Event::Reload, Trigger::Socket).complete();
        history.begin(Event::Refresh, Trigger::Socket).complete();
        history.record_skipped(Event::Refresh, Trigger::Socket, "busy");

        let entries = select(&history, "history event=reload count=1");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, 1);
        assert_eq!(select(&history, "history status=skipped")[0].id, 3);
    }

    #[test]
    fn stays_running_until_the_last_handle_is_dropped() {
        let history = History::default();
        let operation = history.begin(Event::Snapshot, Trigger::Schedule);
        let handed_off = operation.clone();
        operation.complete();
        drop(operation);
        assert_eq!(select(&history, "history")[0].status, Status::Running);

        drop(handed_off);
        assert_eq!(select(&history, "history")[0].status, Status::Success);
    }

    #[tokio::test]
    async fn unfinished_and_unapplied_operations_are_cancelled() {
        let history = History::default();
        drop(history.begin(Event::Refresh, Trigger::Socket));
        run(&history, Event::Snapshot, expect_apply).await;

        for entry in select(&history, "history") {
            assert_eq!(entry.status, Status::Cancelled);
        }
    }

    #[tokio::test]
    async fn derives_status_from_recorded_results() {
        let history = History::default();
        run(&history, Event::Refresh, || add_copies(17, 2)).await;
        run(&history, Event::Validate, || part_failed("cache a")).await;
        run(&history, Event::Validate, || part_skipped("offline")).await;
        run(&history, Event::Validate, || {
            succeeded();
            part_failed("cache b");
        })
        .await;
        run(&history, Event::Reload, || rejected("bad config")).await;

        let statuses = select(&history, "history")
            .iter()
            .map(|entry| entry.status)
            .collect::<Vec<_>>();
        assert_eq!(
            statuses,
            [
                Status::Rejected,
                Status::Partial,
                Status::Skipped,
                Status::Failed,
                Status::Partial,
            ]
        );
    }

    #[tokio::test]
    async fn failed_step_makes_the_operation_partial_but_skipped_does_not() {
        let history = History::default();
        run(&history, Event::Refresh, || {
            step_finished("scan", "skipped", Some("locked\nout"));
        })
        .await;
        run(&history, Event::Refresh, || {
            step_started("scan");
            step_finished("scan", "failed", None);
        })
        .await;

        let entries = select(&history, "history");
        assert_eq!(entries[0].status, Status::Partial);
        assert_eq!(entries[0].notes, ["failed step: scan"]);
        assert_eq!(entries[0].steps.len(), 1);
        assert_eq!(entries[1].status, Status::Success);
        assert_eq!(entries[1].steps[0].note.as_deref(), Some("locked out"));
    }

    #[test]
    fn records_and_filters_master_lifecycle_events() {
        let history = History::default();
        history.record_lifecycle(
            Event::MasterActivate,
            crate::config::MasterTrigger::PlaybackMatch,
            "jellyfin_main",
            Some(Duration::from_millis(1250)),
        );
        history.record_lifecycle(
            Event::MasterDeactivate,
            crate::config::MasterTrigger::Idle,
            "jellyfin_main",
            Some(Duration::from_secs(90)),
        );

        let activation = select(
            &history,
            "history event=master-activate trigger=playback_match count=1",
        );
        assert_eq!(activation.len(), 1);
        assert_eq!(activation[0].status, Status::Success);
        assert_eq!(activation[0].target.as_deref(), Some("jellyfin_main"));
        assert_eq!(activation[0].duration, Some(Duration::from_millis(1250)));

        let deactivation = select(
            &history,
            "history event=master-deactivate trigger=idle count=1",
        );
        assert_eq!(deactivation.len(), 1);
        assert_eq!(deactivation[0].duration, Some(Duration::from_secs(90)));

        let json = history.respond(&query("history event=master-deactivate format=json"));
        let value: Value = serde_json::from_str(json.trim()).unwrap();
        assert_eq!(value["event"], "master-deactivate");
        assert_eq!(value["master"], "jellyfin_main");
        assert_eq!(value["duration_ms"], 90_000);
    }

    #[tokio::test]
    async fn renders_one_line_per_event_and_step() {
        let history = History::default();
        run(&history, Event::Refresh, || {
            add_copies(3, 0);
            step_finished("jellyfin library scan", "succeeded", None);
        })
        .await;

        let text = history.respond(&query("history"));
        assert_eq!(text.lines().count(), 3, "{text}");

        let json = history.respond(&query("history format=json"));
        assert_eq!(json.lines().count(), 1);
        let value: Value = serde_json::from_str(json.trim()).unwrap();
        assert_eq!(value["metrics"]["files_copied"], 3);
        assert_eq!(value["steps"][0]["status"], "success");

        let empty = History::default();
        assert!(
            empty
                .respond(&query("history"))
                .ends_with("no matching events\n")
        );
        assert_eq!(empty.respond(&query("history format=json")), "");
    }
}
