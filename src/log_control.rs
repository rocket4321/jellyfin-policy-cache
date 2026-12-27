//! Runtime log-level control for the status socket.
//!
//! The console (stderr) sink and the optional `--log-file` sink each have their
//! own reloadable level filter, so an operator can raise detail on one sink
//! (typically the file) while the other stays quiet, and can do so on a running
//! process without a restart, a configuration reload or any change to program
//! flow. A change can carry a duration after which the level returns to its
//! startup value, so a diagnostic level is not left on by accident.
//!
//! Levels are applied only to this crate's own events (`jellyfin_policy_cache`),
//! exactly as the startup `--log-level` is.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tracing::level_filters::LevelFilter;
use tracing_subscriber::filter::Targets;

const LOG_TARGET: &str = "jellyfin_policy_cache";

/// The filter used for both sinks: this crate's events at `level`, nothing else.
pub(crate) fn app_targets(level: LevelFilter) -> Targets {
    Targets::new().with_target(LOG_TARGET, level)
}

/// Replaces a sink's level filter.
pub(crate) type LevelSetter = Box<dyn Fn(LevelFilter) -> Result<(), String> + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Sink {
    Console,
    File,
    All,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Which {
    Console,
    File,
}

impl Which {
    fn name(self) -> &'static str {
        match self {
            Which::Console => "console",
            Which::File => "file",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LogCommand {
    Show,
    Set {
        level: LevelFilter,
        sink: Sink,
        revert_after: Option<Duration>,
    },
    Reset {
        sink: Sink,
    },
}

pub(crate) const LOG_USAGE: &str = "\
usage: log level                                   show current levels
       log level <level> [console|file|all] [for]  set a level; <for> is a duration (e.g. 10m)
       log level reset [console|file|all]          return to the startup level
levels: error, warn, info, debug, trace";

fn parse_level(word: &str) -> Option<LevelFilter> {
    match word.to_ascii_lowercase().as_str() {
        "error" => Some(LevelFilter::ERROR),
        "warn" => Some(LevelFilter::WARN),
        "info" => Some(LevelFilter::INFO),
        "debug" => Some(LevelFilter::DEBUG),
        "trace" => Some(LevelFilter::TRACE),
        _ => None,
    }
}

fn parse_sink(word: &str) -> Option<Sink> {
    match word.to_ascii_lowercase().as_str() {
        "console" | "stderr" => Some(Sink::Console),
        "file" => Some(Sink::File),
        "all" | "both" => Some(Sink::All),
        _ => None,
    }
}

/// Returns `None` when `request` is not a `log` command at all.
pub(crate) fn parse_log_command(request: &str) -> Option<Result<LogCommand, String>> {
    let mut tokens = request.split_whitespace();
    if tokens.next()? != "log" {
        return None;
    }

    let usage = || Err(LOG_USAGE.to_owned());
    match tokens.next() {
        None => return Some(Ok(LogCommand::Show)),
        Some("level") => {}
        Some(_) => return Some(usage()),
    }

    let rest: Vec<&str> = tokens.collect();
    let Some((&first, args)) = rest.split_first() else {
        return Some(Ok(LogCommand::Show));
    };

    if first.eq_ignore_ascii_case("reset") {
        return Some(match args {
            [] => Ok(LogCommand::Reset { sink: Sink::All }),
            [word] => parse_sink(word)
                .map(|sink| LogCommand::Reset { sink })
                .ok_or_else(|| LOG_USAGE.to_owned()),
            _ => usage(),
        });
    }

    let Some(level) = parse_level(first) else {
        return Some(Err(format!("unknown log level '{first}'\n{LOG_USAGE}")));
    };

    let mut sink = None;
    let mut revert_after = None;
    for arg in args {
        if let Some(parsed) = parse_sink(arg) {
            if sink.replace(parsed).is_some() {
                return Some(usage());
            }
        } else {
            match crate::config::parse_duration(arg) {
                Ok(duration) if !duration.is_zero() => {
                    if revert_after.replace(duration).is_some() {
                        return Some(usage());
                    }
                }
                Ok(_) => return Some(Err("the revert duration must be greater than zero".into())),
                Err(_) => return Some(Err(format!("unrecognized argument '{arg}'\n{LOG_USAGE}"))),
            }
        }
    }

    Some(Ok(LogCommand::Set {
        level,
        sink: sink.unwrap_or(Sink::All),
        revert_after,
    }))
}

struct SinkState {
    setter: Option<LevelSetter>,
    startup: LevelFilter,
    current: LevelFilter,
    generation: u64,
    revert_at: Option<Instant>,
}

pub(crate) struct LogControl {
    console: Mutex<SinkState>,
    file: Mutex<SinkState>,
}

fn level_name(level: LevelFilter) -> String {
    level.to_string().to_ascii_lowercase()
}

fn format_remaining(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

impl LogControl {
    pub(crate) fn new(
        console_setter: LevelSetter,
        console_level: LevelFilter,
        file_setter: Option<LevelSetter>,
        file_level: LevelFilter,
    ) -> Self {
        let state = |setter, level| {
            Mutex::new(SinkState {
                setter,
                startup: level,
                current: level,
                generation: 0,
                revert_at: None,
            })
        };
        Self {
            console: state(Some(console_setter), console_level),
            file: state(file_setter, file_level),
        }
    }

    fn state(&self, which: Which) -> &Mutex<SinkState> {
        match which {
            Which::Console => &self.console,
            Which::File => &self.file,
        }
    }

    fn lock(&self, which: Which) -> std::sync::MutexGuard<'_, SinkState> {
        self.state(which)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn has_file(&self) -> bool {
        self.lock(Which::File).setter.is_some()
    }

    fn targets(&self, sink: Sink) -> Result<Vec<Which>, String> {
        match sink {
            Sink::Console => Ok(vec![Which::Console]),
            Sink::File if self.has_file() => Ok(vec![Which::File]),
            Sink::File => Err("no log file is configured (start with --log-file)".into()),
            Sink::All if self.has_file() => Ok(vec![Which::Console, Which::File]),
            Sink::All => Ok(vec![Which::Console]),
        }
    }

    pub(crate) fn execute(self: &Arc<Self>, command: LogCommand) -> String {
        let result = match command {
            LogCommand::Show => Ok(self.describe()),
            LogCommand::Set {
                level,
                sink,
                revert_after,
            } => self.apply(sink, Some(level), revert_after),
            LogCommand::Reset { sink } => self.apply(sink, None, None),
        };
        match result {
            Ok(text) | Err(text) => format!("{text}\n"),
        }
    }

    /// Sets `level` (or the startup level when `None`) on the chosen sinks.
    fn apply(
        self: &Arc<Self>,
        sink: Sink,
        level: Option<LevelFilter>,
        revert_after: Option<Duration>,
    ) -> Result<String, String> {
        let targets = self.targets(sink)?;

        for which in targets {
            let mut state = self.lock(which);
            let new_level = level.unwrap_or(state.startup);
            let setter = state
                .setter
                .as_ref()
                .ok_or_else(|| format!("{} log sink is unavailable", which.name()))?;
            setter(new_level).map_err(|error| {
                format!("failed to change the {} log level: {error}", which.name())
            })?;

            state.current = new_level;
            state.generation += 1;
            state.revert_at = revert_after.map(|duration| Instant::now() + duration);
            let generation = state.generation;
            drop(state);

            tracing::warn!(
                "Log level for the {} sink set to {} via the status socket{}.",
                which.name(),
                level_name(new_level),
                match revert_after {
                    Some(duration) => format!(" for {}", format_remaining(duration)),
                    None => String::new(),
                }
            );

            if let Some(duration) = revert_after {
                let this = Arc::clone(self);
                tokio::spawn(async move {
                    tokio::time::sleep(duration).await;
                    this.revert(which, generation);
                });
            }
        }

        Ok(self.describe())
    }

    /// Returns a sink to its startup level unless a newer change superseded the
    /// one this timer was started for.
    fn revert(&self, which: Which, generation: u64) {
        let mut state = self.lock(which);
        if state.generation != generation {
            return;
        }
        let startup = state.startup;
        let Some(setter) = state.setter.as_ref() else {
            return;
        };
        if let Err(error) = setter(startup) {
            tracing::error!("Failed to revert the {} log level: {error}", which.name());
            return;
        }
        state.current = startup;
        state.revert_at = None;
        state.generation += 1;
        drop(state);
        tracing::warn!(
            "Log level for the {} sink reverted to {}.",
            which.name(),
            level_name(startup)
        );
    }

    /// The `logging` object of the status response.
    pub(crate) fn status_json(&self) -> serde_json::Value {
        let sink = |which: Which| {
            let state = self.lock(which);
            if state.setter.is_none() {
                return serde_json::Value::Null;
            }
            serde_json::json!({
                "level": level_name(state.current),
                "startup_level": level_name(state.startup),
                "reverts_in_seconds": state
                    .revert_at
                    .map(|at| at.saturating_duration_since(Instant::now()).as_secs()),
            })
        };
        serde_json::json!({
            "console": sink(Which::Console),
            "file": sink(Which::File),
        })
    }

    pub(crate) fn describe(&self) -> String {
        let line = |which: Which| {
            let state = self.lock(which);
            if state.setter.is_none() {
                return format!("{}: not configured", which.name());
            }
            let mut text = format!(
                "{}: {} (startup: {})",
                which.name(),
                level_name(state.current),
                level_name(state.startup)
            );
            if let Some(revert_at) = state.revert_at {
                text.push_str(&format!(
                    ", reverts in {}",
                    format_remaining(revert_at.saturating_duration_since(Instant::now()))
                ));
            }
            text
        };
        format!("{}\n{}", line(Which::Console), line(Which::File))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Calls = Arc<Mutex<Vec<LevelFilter>>>;

    fn recording_setter() -> (LevelSetter, Calls) {
        let calls: Calls = Arc::default();
        let recorded = Arc::clone(&calls);
        (
            Box::new(move |level| {
                recorded.lock().unwrap().push(level);
                Ok(())
            }),
            calls,
        )
    }

    fn control(with_file: bool) -> (Arc<LogControl>, Calls, Calls) {
        let (console, console_calls) = recording_setter();
        let (file, file_calls) = recording_setter();
        let control = LogControl::new(
            console,
            LevelFilter::INFO,
            with_file.then_some(file),
            LevelFilter::INFO,
        );
        (Arc::new(control), console_calls, file_calls)
    }

    #[test]
    fn parses_commands() {
        assert!(parse_log_command("status").is_none());
        assert!(parse_log_command("logs").is_none());
        assert_eq!(parse_log_command("log"), Some(Ok(LogCommand::Show)));
        assert_eq!(parse_log_command("log level"), Some(Ok(LogCommand::Show)));
        assert_eq!(
            parse_log_command("log level debug"),
            Some(Ok(LogCommand::Set {
                level: LevelFilter::DEBUG,
                sink: Sink::All,
                revert_after: None
            }))
        );
        assert_eq!(
            parse_log_command("log level TRACE file 10m"),
            Some(Ok(LogCommand::Set {
                level: LevelFilter::TRACE,
                sink: Sink::File,
                revert_after: Some(Duration::from_secs(600))
            }))
        );
        assert_eq!(
            parse_log_command("log level 30s debug console"),
            Some(Err(format!("unknown log level '30s'\n{LOG_USAGE}")))
        );
        assert_eq!(
            parse_log_command("log level reset file"),
            Some(Ok(LogCommand::Reset { sink: Sink::File }))
        );
        for bad in [
            "log level verbose",
            "log level debug file console",
            "log level debug 5m 10m",
            "log level debug 0s",
            "log level debug soon",
            "log level reset nowhere",
            "log other",
        ] {
            assert!(
                matches!(parse_log_command(bad), Some(Err(_))),
                "{bad:?} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn sets_levels_per_sink() {
        let (control, console, file) = control(true);
        control
            .apply(Sink::File, Some(LevelFilter::DEBUG), None)
            .unwrap();
        assert!(console.lock().unwrap().is_empty());
        assert_eq!(*file.lock().unwrap(), vec![LevelFilter::DEBUG]);

        control
            .apply(Sink::All, Some(LevelFilter::TRACE), None)
            .unwrap();
        assert_eq!(*console.lock().unwrap(), vec![LevelFilter::TRACE]);

        let text = control.describe();
        assert!(text.contains("console: trace (startup: info)"), "{text}");
        assert!(text.contains("file: trace (startup: info)"), "{text}");
    }

    #[tokio::test]
    async fn file_sink_requires_a_log_file() {
        let (control, console, _) = control(false);
        let error = control
            .apply(Sink::File, Some(LevelFilter::DEBUG), None)
            .unwrap_err();
        assert!(error.contains("--log-file"), "{error}");

        // `all` quietly means just the console when there is no file sink.
        control
            .apply(Sink::All, Some(LevelFilter::DEBUG), None)
            .unwrap();
        assert_eq!(*console.lock().unwrap(), vec![LevelFilter::DEBUG]);
        assert!(control.describe().contains("file: not configured"));
    }

    #[tokio::test]
    async fn reverts_after_the_duration() {
        let (control, console, _) = control(false);
        control
            .apply(
                Sink::Console,
                Some(LevelFilter::DEBUG),
                Some(Duration::from_millis(50)),
            )
            .unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            *console.lock().unwrap(),
            vec![LevelFilter::DEBUG, LevelFilter::INFO]
        );
        assert!(control.describe().contains("console: info (startup: info)"));
    }

    #[tokio::test]
    async fn a_newer_change_cancels_the_pending_revert() {
        let (control, console, _) = control(false);
        control
            .apply(
                Sink::Console,
                Some(LevelFilter::DEBUG),
                Some(Duration::from_millis(100)),
            )
            .unwrap();
        control
            .apply(Sink::Console, Some(LevelFilter::TRACE), None)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            *console.lock().unwrap(),
            vec![LevelFilter::DEBUG, LevelFilter::TRACE],
            "the stale timer must not revert a newer level"
        );
    }

    #[tokio::test]
    async fn status_json_reports_levels_and_pending_reverts() {
        let (control, _, _) = control(true);
        control
            .apply(
                Sink::File,
                Some(LevelFilter::DEBUG),
                Some(Duration::from_secs(600)),
            )
            .unwrap();

        let status = control.status_json();
        assert_eq!(status["console"]["level"], "info");
        assert_eq!(
            status["console"]["reverts_in_seconds"],
            serde_json::Value::Null
        );
        assert_eq!(status["file"]["level"], "debug");
        assert_eq!(status["file"]["startup_level"], "info");
        let remaining = status["file"]["reverts_in_seconds"].as_u64().unwrap();
        assert!((595..=600).contains(&remaining), "{remaining}");

        let (without_file, _, _) = self::control(false);
        assert_eq!(without_file.status_json()["file"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn reset_returns_to_startup_levels() {
        let (control, console, _) = control(false);
        control
            .apply(Sink::All, Some(LevelFilter::TRACE), None)
            .unwrap();
        control.apply(Sink::All, None, None).unwrap();
        assert_eq!(
            *console.lock().unwrap(),
            vec![LevelFilter::TRACE, LevelFilter::INFO]
        );
    }

    #[tokio::test]
    async fn a_failing_setter_reports_an_error_and_keeps_the_old_level() {
        let control = Arc::new(LogControl::new(
            Box::new(|_| Err("subscriber is gone".into())),
            LevelFilter::INFO,
            None,
            LevelFilter::INFO,
        ));
        let error = control
            .apply(Sink::Console, Some(LevelFilter::DEBUG), None)
            .unwrap_err();
        assert!(error.contains("subscriber is gone"), "{error}");
        assert!(control.describe().contains("console: info"));
    }
}
