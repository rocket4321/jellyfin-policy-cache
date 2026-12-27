use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::Instant;
use tracing::{debug, error};

use crate::config::JellyfinConfig;

const PAGE_SIZE: usize = 5000;
const NEXT_UP_PAGE_SIZE: usize = 200;

fn media_browser_authorization(api_key: &str) -> String {
    format!("MediaBrowser Token=\"{api_key}\"")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaLibrary {
    pub items: Vec<MediaItem>,
    pub next_up: Vec<MediaItem>,
    #[serde(skip)]
    pub currently_watching: Vec<MediaItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaItem {
    pub id: String,
    pub item_type: MediaType,
    pub name: String,
    pub path: String,
    pub size: Option<u64>,

    pub date_created: Option<Timestamp>,
    pub date_last_content_added: Option<Timestamp>,
    pub premiere_date: Option<Timestamp>,

    pub series_id: Option<String>,
    pub series_name: Option<String>,
    pub season_number: Option<i32>,
    pub episode_number: Option<i32>,

    pub runtime_ticks: Option<i64>,

    pub played: bool,
    pub play_count: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaType {
    Movie,
    Series,
    Episode,
}

#[derive(Debug, Deserialize)]
struct ItemsResponse {
    #[serde(rename = "Items")]
    items: Vec<JellyfinItem>,

    #[serde(rename = "TotalRecordCount")]
    total_record_count: usize,
}

#[derive(Debug, Deserialize)]
struct MediaSource {
    #[serde(rename = "Size")]
    size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct JellyfinItem {
    #[serde(rename = "Id")]
    id: String,

    #[serde(rename = "Type")]
    item_type: String,

    #[serde(rename = "Name")]
    name: String,

    #[serde(rename = "Path")]
    path: Option<String>,

    #[serde(rename = "DateCreated")]
    date_created: Option<Timestamp>,

    #[serde(rename = "DateLastContentAdded")]
    date_last_content_added: Option<Timestamp>,

    #[serde(rename = "PremiereDate")]
    premiere_date: Option<Timestamp>,

    #[serde(rename = "SeriesId")]
    series_id: Option<String>,

    #[serde(rename = "SeriesName")]
    series_name: Option<String>,

    #[serde(rename = "ParentIndexNumber")]
    season_number: Option<i32>,

    #[serde(rename = "IndexNumber")]
    episode_number: Option<i32>,

    #[serde(rename = "RunTimeTicks")]
    runtime_ticks: Option<i64>,

    #[serde(rename = "UserData")]
    user_data: Option<UserData>,

    #[serde(rename = "MediaSources")]
    media_sources: Option<Vec<MediaSource>>,
}

#[derive(Debug, Deserialize)]
struct UserData {
    #[serde(rename = "Played")]
    played: Option<bool>,

    #[serde(rename = "PlayCount")]
    play_count: Option<i32>,
}

impl JellyfinItem {
    fn into_media_item(self) -> Option<MediaItem> {
        let item_type = match self.item_type.as_str() {
            "Movie" => MediaType::Movie,
            "Series" => MediaType::Series,
            "Episode" => MediaType::Episode,
            _ => return None,
        };

        let size = self
            .media_sources
            .as_ref()
            .and_then(|sources| sources.first())
            .and_then(|source| source.size);

        Some(MediaItem {
            id: self.id,
            item_type,
            name: self.name,
            path: self.path?,
            size,
            date_created: self.date_created,
            date_last_content_added: self.date_last_content_added,
            premiere_date: self.premiere_date,
            series_id: self.series_id,
            series_name: self.series_name,
            season_number: self.season_number,
            episode_number: self.episode_number,
            runtime_ticks: self.runtime_ticks,
            played: self
                .user_data
                .as_ref()
                .and_then(|data| data.played)
                .unwrap_or(false),
            play_count: self.user_data.and_then(|data| data.play_count).unwrap_or(0),
        })
    }
}
#[derive(Debug, Clone, Deserialize)]
pub struct ScheduledTask {
    #[serde(rename = "Id")]
    pub id: String,

    #[serde(rename = "Key")]
    pub key: String,

    #[serde(rename = "State")]
    pub state: String,

    #[serde(rename = "LastExecutionResult")]
    pub last_execution_result: Option<ScheduledTaskExecutionResult>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScheduledTaskExecutionResult {
    #[serde(rename = "Id")]
    pub id: Option<String>,

    #[serde(rename = "StartTimeUtc")]
    pub start_time_utc: Option<Timestamp>,

    #[serde(rename = "EndTimeUtc")]
    pub end_time_utc: Option<Timestamp>,

    #[serde(rename = "Status")]
    pub status: Option<String>,

    #[serde(rename = "ErrorMessage")]
    pub error_message: Option<String>,

    #[serde(rename = "LongErrorMessage")]
    pub long_error_message: Option<String>,
}

/// How a Jellyfin scheduled task is identified. The `Key` is a stable,
/// untranslated identifier chosen by the task's author; the `Id` is the
/// GUID Jellyfin assigns. A task's display name is deliberately not accepted
/// because it is translated and can change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskSelector {
    Key(String),
    Id(String),
}

fn normalize_task_id(id: &str) -> String {
    id.chars()
        .filter(|character| *character != '-')
        .flat_map(char::to_lowercase)
        .collect()
}

impl TaskSelector {
    pub fn matches(&self, task: &ScheduledTask) -> bool {
        match self {
            TaskSelector::Key(key) => task.key == *key,
            TaskSelector::Id(id) => normalize_task_id(&task.id) == normalize_task_id(id),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            TaskSelector::Key(key) => format!("key {key}"),
            TaskSelector::Id(id) => format!("id {id}"),
        }
    }
}

pub struct JellyfinApi {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
    user_id: String,
}

impl JellyfinApi {
    pub fn new(config: &JellyfinConfig) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let timeout = config
            .request_timeout_duration()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;

        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(timeout)
            .build()?;

        Ok(Self {
            client,
            base_url: config.url.trim_end_matches('/').to_string(),
            api_key: config.api_key.clone(),
            user_id: config.user_id.clone(),
        })
    }

    async fn scheduled_task_response(
        &self,
        request: reqwest::RequestBuilder,
        operation: &str,
    ) -> Result<reqwest::Response, String> {
        let response = request
            .header("Authorization", media_browser_authorization(&self.api_key))
            .send()
            .await
            .map_err(|error| format!("{operation} request failed: {error}"))?;

        let status = response.status();
        if !status.is_success() {
            let detail = response.text().await.unwrap_or_default();
            let detail = detail.trim();
            let detail = if detail.is_empty() {
                String::new()
            } else {
                format!(": {detail}")
            };

            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                return Err(format!(
                    "{operation} was denied by Jellyfin (HTTP {status});                      the API key may lack administrator permissions{detail}"
                ));
            }

            return Err(format!(
                "{operation} failed with Jellyfin HTTP {status}{detail}"
            ));
        }

        Ok(response)
    }

    pub async fn scheduled_tasks(&self) -> Result<Vec<ScheduledTask>, String> {
        let url = format!("{}/ScheduledTasks", self.base_url);
        let response = self
            .scheduled_task_response(self.client.get(url), "Listing scheduled tasks")
            .await?;

        response
            .json::<Vec<ScheduledTask>>()
            .await
            .map_err(|error| format!("Could not decode Jellyfin scheduled tasks: {error}"))
    }

    pub async fn scheduled_task(&self, task_id: &str) -> Result<ScheduledTask, String> {
        let url = format!("{}/ScheduledTasks/{task_id}", self.base_url);
        let response = self
            .scheduled_task_response(self.client.get(url), "Reading scheduled task")
            .await?;

        response
            .json::<ScheduledTask>()
            .await
            .map_err(|error| format!("Could not decode Jellyfin scheduled task: {error}"))
    }

    pub async fn start_scheduled_task(&self, task_id: &str) -> Result<(), String> {
        let url = format!("{}/ScheduledTasks/Running/{task_id}", self.base_url);
        self.scheduled_task_response(self.client.post(url), "Starting Jellyfin scheduled task")
            .await?;
        Ok(())
    }

    pub async fn wait_for_library_scan(
        &self,
        poll_interval: std::time::Duration,
    ) -> Result<(), String> {
        self.wait_for_scheduled_task(
            &TaskSelector::Key("RefreshLibrary".to_string()),
            "Jellyfin library scan task (RefreshLibrary)",
            poll_interval,
        )
        .await
    }

    /// Starts the scheduled task chosen by `selector` (or waits for it when it
    /// is already running) and returns when that run has finished. `label`
    /// names the task in messages.
    pub async fn wait_for_scheduled_task(
        &self,
        selector: &TaskSelector,
        label: &str,
        poll_interval: std::time::Duration,
    ) -> Result<(), String> {
        self.wait_for_scheduled_task_result(selector, label, poll_interval)
            .await
            .map(|_| ())
    }

    /// Like `wait_for_scheduled_task`, but returns Jellyfin's published
    /// execution result so callers can retain its reported duration/outcome.
    pub async fn wait_for_scheduled_task_result(
        &self,
        selector: &TaskSelector,
        label: &str,
        poll_interval: std::time::Duration,
    ) -> Result<ScheduledTaskExecutionResult, String> {
        let tasks = self.scheduled_tasks().await?;
        let initial = tasks
            .into_iter()
            .find(|task| selector.matches(task))
            .ok_or_else(|| {
                format!(
                    "Jellyfin scheduled task with {} was not found. \
                     List the available tasks with GET /ScheduledTasks.",
                    selector.describe()
                )
            })?;

        let already_running = matches!(initial.state.as_str(), "Running" | "Cancelling");
        let previous_result = initial.last_execution_result.clone();

        if already_running {
            tracing::info!(
                task_id = %initial.id,
                state = %initial.state,
                task = %label,
                "Waiting for an existing Jellyfin scheduled task run."
            );
        } else {
            match self.start_scheduled_task(&initial.id).await {
                Ok(()) => {
                    tracing::info!(
                        task_id = %initial.id,
                        task = %label,
                        "Started Jellyfin scheduled task."
                    );
                }
                Err(start_error) => {
                    // Another client may have started the task between our
                    // initial lookup and the start request. Re-query before
                    // treating the start failure as final.
                    let current = self.scheduled_task(&initial.id).await;
                    match current {
                        Ok(task) if matches!(task.state.as_str(), "Running" | "Cancelling") => {
                            tracing::info!(
                                task_id = %task.id,
                                state = %task.state,
                                task = %label,
                                "Jellyfin scheduled task was started concurrently; waiting for it."
                            );
                        }
                        Ok(task)
                            if scheduled_task_result_changed(
                                previous_result.as_ref(),
                                task.last_execution_result.as_ref(),
                            ) =>
                        {
                            return scheduled_task_execution_result_for(
                                label,
                                task.last_execution_result.as_ref(),
                            );
                        }
                        Ok(_) => {
                            return Err(start_error);
                        }
                        Err(check_error) => {
                            return Err(format!(
                                "{start_error}; additionally could not verify whether                                  another client started the task: {check_error}"
                            ));
                        }
                    }
                }
            }
        }

        let mut observed_running = already_running;
        loop {
            tokio::time::sleep(poll_interval).await;

            let task = self.scheduled_task(&initial.id).await?;
            match task.state.as_str() {
                "Running" | "Cancelling" => {
                    observed_running = true;
                }
                "Idle" => {
                    let result = task.last_execution_result.as_ref();
                    let changed = scheduled_task_result_changed(previous_result.as_ref(), result);

                    if changed {
                        return scheduled_task_execution_result_for(label, result);
                    }

                    if observed_running {
                        return Err(format!(
                            "{label} became idle without publishing a new execution result."
                        ));
                    }
                }
                state => {
                    return Err(format!("{label} returned unknown state '{state}'."));
                }
            }
        }
    }

    /// Asks Jellyfin to re-probe one item's media information. Returns when
    /// Jellyfin has accepted the request; the refresh itself runs
    /// asynchronously. Existing metadata and images are not replaced.
    pub async fn refresh_item_media_info(
        &self,
        item_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.client
            .post(format!("{}/Items/{item_id}/Refresh", self.base_url))
            .header("Authorization", media_browser_authorization(&self.api_key))
            .header("Content-Length", "0")
            .query(&[
                ("MetadataRefreshMode", "FullRefresh"),
                ("ImageRefreshMode", "None"),
                ("ReplaceAllMetadata", "false"),
                ("ReplaceAllImages", "false"),
            ])
            .body("")
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// The runtime Jellyfin currently reports for each of `ids`.
    pub async fn load_item_runtimes(
        &self,
        ids: &[String],
    ) -> Result<
        std::collections::HashMap<String, Option<i64>>,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let mut runtimes = std::collections::HashMap::new();
        for chunk in ids.chunks(100) {
            let response: ItemsResponse = self
                .client
                .get(format!("{}/Items", self.base_url))
                .header("Authorization", media_browser_authorization(&self.api_key))
                .query(&[
                    ("UserId", self.user_id.as_str()),
                    ("Ids", chunk.join(",").as_str()),
                    ("Fields", "RunTimeTicks"),
                ])
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            for item in response.items {
                runtimes.insert(item.id, item.runtime_ticks);
            }
        }
        Ok(runtimes)
    }

    pub async fn load_library(
        &self,
    ) -> Result<MediaLibrary, Box<dyn std::error::Error + Send + Sync>> {
        let url = format!("{}/Items", self.base_url);
        let mut items = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut start_index = 0usize;
        let reported_total_count = loop {
            let request_start = Instant::now();

            let response = self
                .client
                .get(&url)
                .header("Authorization", media_browser_authorization(&self.api_key))
                .query(&[
                    ("UserId", self.user_id.as_str()),
                    ("Recursive", "true"),
                    ("IncludeItemTypes", "Movie,Series,Episode"),
                    (
                        "Fields",
                        "Path,MediaSources,DateCreated,DateLastContentAdded,PremiereDate,SeriesId,SeriesName,ParentIndexNumber,IndexNumber,RunTimeTicks",
                    ),
                    ("EnableUserData", "true"),
                    ("SortBy", "SortName"),
                    ("SortOrder", "Ascending"),
                    ("EnableTotalRecordCount", "true"),
                    ("StartIndex", &start_index.to_string()),
                    ("Limit", &PAGE_SIZE.to_string()),
                ])
                .send()
                .await?
                .error_for_status()?;

            let page: ItemsResponse = response.json().await?;
            let page_count = page.items.len();

            debug!(
                "Jellyfin request: start={} count={} elapsed={:.2}s",
                start_index,
                page_count,
                request_start.elapsed().as_secs_f64()
            );

            for item in page.items {
                // Deduplicate by Jellyfin ID before converting the item.
                if !seen_ids.insert(item.id.clone()) {
                    continue;
                }

                if let Some(item) = item.into_media_item() {
                    items.push(item);
                }
            }

            debug!(
                "Loaded {}/{} Jellyfin items",
                start_index + page_count,
                page.total_record_count
            );

            if page_count == 0 {
                break page.total_record_count;
            }

            start_index += page_count;

            if start_index >= page.total_record_count {
                break page.total_record_count;
            }
        };

        let actual = seen_ids.len();
        if actual != reported_total_count {
            error!(
                endpoint = "/Items",
                expected_count = reported_total_count,
                actual_count = actual,
                "Jellyfin pagination item count mismatch"
            );
        }

        Ok(MediaLibrary {
            items,
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        })
    }

    pub async fn load_next_up(
        &self,
    ) -> Result<Vec<MediaItem>, Box<dyn std::error::Error + Send + Sync>> {
        let url = format!("{}/Shows/NextUp", self.base_url);
        let mut items = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut start_index = 0usize;
        let mut reported_total_count = None;

        loop {
            let response = self
                .client
                .get(&url)
                .header("Authorization", media_browser_authorization(&self.api_key))
                .query(&[
                    ("Limit", NEXT_UP_PAGE_SIZE.to_string()),
                    ("StartIndex", start_index.to_string()),
                    ("UserId", self.user_id.clone()),
                    ("EnableTotalRecordCount", "true".to_string()),
                    (
                        "Fields",
                        "Path,DateCreated,DateLastContentAdded,PremiereDate,SeriesId,SeriesName,ParentIndexNumber,IndexNumber,RunTimeTicks".to_string(),
                    ),
                ])
                .send()
                .await?
                .error_for_status()?;

            let response: NextUpResponse = response.json().await?;
            let page_count = response.items.len();
            let total_record_count = response.total_record_count;
            if total_record_count.is_some() {
                reported_total_count = total_record_count;
            }

            for item in response.items {
                if !seen_ids.insert(item.id.clone()) {
                    continue;
                }

                if let Some(item) = item.into_media_item() {
                    items.push(item);
                }
            }

            if page_count == 0 {
                break;
            }

            start_index += page_count;

            match total_record_count {
                Some(total) if start_index >= total => break,
                Some(_) => continue,
                None if page_count < NEXT_UP_PAGE_SIZE => break,
                None => continue,
            }
        }

        if let Some(expected) = reported_total_count {
            let actual = seen_ids.len();
            if actual != expected {
                error!(
                    endpoint = "/Shows/NextUp",
                    expected_count = expected,
                    actual_count = actual,
                    "Jellyfin pagination item count mismatch"
                );
            }
        }

        Ok(items)
    }
    pub async fn load_currently_watching(
        &self,
    ) -> Result<Vec<MediaItem>, Box<dyn std::error::Error + Send + Sync>> {
        let sessions = self.load_sessions().await?;
        let Some(sessions) = sessions.as_array() else {
            return Ok(Vec::new());
        };

        let mut items = Vec::new();
        let mut seen = HashSet::new();
        for session in sessions {
            let actively_playing = session
                .get("PlayState")
                .and_then(|state| state.get("IsPaused"))
                .and_then(serde_json::Value::as_bool)
                == Some(false);
            if !actively_playing {
                continue;
            }
            let Some(raw_item) = session.get("NowPlayingItem") else {
                continue;
            };
            let Ok(item) = serde_json::from_value::<JellyfinItem>(raw_item.clone()) else {
                continue;
            };
            if item.item_type != "Episode" || !seen.insert(item.id.clone()) {
                continue;
            }
            if let Some(item) = item.into_media_item() {
                items.push(item);
            }
        }
        Ok(items)
    }

    pub async fn load_sessions(
        &self,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let url = format!("{}/Sessions", self.base_url);

        let response = self
            .client
            .get(&url)
            .header("Authorization", media_browser_authorization(&self.api_key))
            .send()
            .await?
            .error_for_status()?;

        Ok(response.json().await?)
    }
}

fn scheduled_task_result_changed(
    previous: Option<&ScheduledTaskExecutionResult>,
    current: Option<&ScheduledTaskExecutionResult>,
) -> bool {
    let Some(current) = current else {
        return false;
    };
    let Some(previous) = previous else {
        return current.id.is_some()
            || current.start_time_utc.is_some()
            || current.end_time_utc.is_some();
    };

    match (&previous.id, &current.id) {
        (Some(previous), Some(current)) if previous != current => return true,
        _ => {}
    }

    match (previous.start_time_utc, current.start_time_utc) {
        (Some(previous), Some(current)) if current > previous => return true,
        (None, Some(_)) => return true,
        _ => {}
    }

    match (previous.end_time_utc, current.end_time_utc) {
        (Some(previous), Some(current)) if current > previous => return true,
        (None, Some(_)) => return true,
        _ => {}
    }

    false
}

#[cfg(test)]
fn scheduled_task_execution_outcome(
    result: Option<&ScheduledTaskExecutionResult>,
) -> Result<(), String> {
    scheduled_task_execution_result_for("Jellyfin library scan task (RefreshLibrary)", result)
        .map(|_| ())
}

fn scheduled_task_execution_result_for(
    label: &str,
    result: Option<&ScheduledTaskExecutionResult>,
) -> Result<ScheduledTaskExecutionResult, String> {
    let result = result.ok_or_else(|| format!("{label} finished without an execution result."))?;

    let status = result.status.as_deref().unwrap_or("Unknown");
    if status.eq_ignore_ascii_case("Completed") {
        return Ok(result.clone());
    }

    let detail = result
        .long_error_message
        .as_deref()
        .filter(|message| !message.trim().is_empty())
        .or(result.error_message.as_deref())
        .unwrap_or("No error details were provided by Jellyfin.");

    Err(format!("{label} ended with status '{status}': {detail}"))
}

impl ScheduledTaskExecutionResult {
    /// Returns the duration Jellyfin reports for this execution, in ms.
    pub fn duration_ms(&self) -> Option<u64> {
        let start = self.start_time_utc?;
        let end = self.end_time_utc?;
        let elapsed_ns = end.as_nanosecond().checked_sub(start.as_nanosecond())?;
        if elapsed_ns < 0 {
            return None;
        }
        u64::try_from(elapsed_ns / 1_000_000).ok()
    }
}

#[derive(Debug, Deserialize)]
struct NextUpResponse {
    #[serde(rename = "Items")]
    items: Vec<JellyfinItem>,

    #[serde(rename = "TotalRecordCount", default)]
    total_record_count: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::{
        JellyfinApi, MediaType, ScheduledTask, ScheduledTaskExecutionResult, TaskSelector,
        media_browser_authorization, scheduled_task_execution_outcome,
        scheduled_task_result_changed,
    };
    use crate::config::JellyfinConfig;
    use jiff::Timestamp;
    use std::collections::HashSet;
    use std::error::Error;
    use std::path::PathBuf;

    fn mock_task_result(
        id: Option<&str>,
        start: Option<&str>,
        end: Option<&str>,
        status: Option<&str>,
    ) -> ScheduledTaskExecutionResult {
        ScheduledTaskExecutionResult {
            id: id.map(str::to_string),
            start_time_utc: start.map(|value| value.parse::<Timestamp>().unwrap()),
            end_time_utc: end.map(|value| value.parse::<Timestamp>().unwrap()),
            status: status.map(str::to_string),
            error_message: None,
            long_error_message: None,
        }
    }

    #[test]
    fn scheduled_task_result_change_detects_new_execution_id() {
        let previous = mock_task_result(Some("old"), None, None, None);
        let current = mock_task_result(Some("new"), None, None, None);

        assert!(scheduled_task_result_changed(
            Some(&previous),
            Some(&current)
        ));
    }

    #[test]
    fn scheduled_task_result_change_detects_new_start_time() {
        let previous = mock_task_result(None, Some("2026-01-01T00:00:00Z"), None, None);
        let current = mock_task_result(None, Some("2026-01-01T00:01:00Z"), None, None);

        assert!(scheduled_task_result_changed(
            Some(&previous),
            Some(&current)
        ));
    }

    #[test]
    fn scheduled_task_result_change_detects_new_end_time() {
        let previous = mock_task_result(None, None, Some("2026-01-01T00:00:00Z"), None);
        let current = mock_task_result(None, None, Some("2026-01-01T00:01:00Z"), None);

        assert!(scheduled_task_result_changed(
            Some(&previous),
            Some(&current)
        ));
    }

    #[test]
    fn scheduled_task_result_change_rejects_unchanged_result() {
        let previous = mock_task_result(
            Some("same"),
            Some("2026-01-01T00:00:00Z"),
            Some("2026-01-01T00:01:00Z"),
            Some("Completed"),
        );
        let current = previous.clone();

        assert!(!scheduled_task_result_changed(
            Some(&previous),
            Some(&current)
        ));
        assert!(!scheduled_task_result_changed(None, None));
    }

    #[test]
    fn scheduled_task_result_change_accepts_first_result_with_timestamp() {
        let current = mock_task_result(None, None, Some("2026-01-01T00:01:00Z"), None);

        assert!(scheduled_task_result_changed(None, Some(&current)));
    }

    #[test]
    fn scheduled_task_execution_outcome_accepts_completed() {
        let result = mock_task_result(None, None, None, Some("Completed"));

        assert!(scheduled_task_execution_outcome(Some(&result)).is_ok());
    }

    #[test]
    fn scheduled_task_execution_outcome_reports_failure_details() {
        let mut result = mock_task_result(None, None, None, Some("Failed"));
        result.long_error_message = Some("Library scan failed".to_string());

        let error = scheduled_task_execution_outcome(Some(&result)).unwrap_err();

        assert!(error.contains("Failed"));
        assert!(error.contains("Library scan failed"));
    }

    #[test]
    fn scheduled_task_execution_outcome_rejects_missing_result() {
        let error = scheduled_task_execution_outcome(None).unwrap_err();

        assert!(error.contains("without an execution result"));
    }

    #[test]
    fn media_browser_authorization_formats_token_header() {
        assert_eq!(
            media_browser_authorization("test-api-key"),
            r#"MediaBrowser Token="test-api-key""#
        );
    }

    #[tokio::test]
    #[ignore = "requires the local Jellyfin integration-test servers"]
    async fn live_jellyfin_compatibility() -> Result<(), Box<dyn Error + Send + Sync>> {
        let data_dir = std::env::var_os("JPC_JELLYFIN_TEST_DATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("tests/jellyfin/.data"));

        let expected_paths: HashSet<&str> = [
            "/media/movies/JPC Test Movie (2020)/JPC Test Movie (2020).mp4",
            "/media/tv/JPC Test Series (2020)/Season 01/JPC Test Series S01E01.mp4",
            "/media/tv/JPC Test Series (2020)/Season 01/JPC Test Series S01E02.mp4",
        ]
        .into_iter()
        .collect();

        let selected_version = std::env::var("JPC_JELLYFIN_VERSION").ok();
        let versions =
            crate::jellyfin_test_support::selected_versions(selected_version.as_deref())?;

        for version in versions {
            let credential_path = data_dir.join(format!("credentials-{version}.json"));
            let credentials: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&credential_path)?)?;

            let config = JellyfinConfig {
                url: credentials["url"]
                    .as_str()
                    .ok_or("credential URL missing")?
                    .to_string(),
                api_key: credentials["api_key"]
                    .as_str()
                    .ok_or("credential API key missing")?
                    .to_string(),
                user_id: credentials["user_id"]
                    .as_str()
                    .ok_or("credential user ID missing")?
                    .to_string(),
                request_timeout: Some("30s".to_string()),
            };

            eprintln!("Testing Jellyfin {version}");

            let api = JellyfinApi::new(&config)?;
            let library = api.load_library().await?;

            let movies = library
                .items
                .iter()
                .filter(|item| item.item_type == MediaType::Movie)
                .count();
            let series = library
                .items
                .iter()
                .filter(|item| item.item_type == MediaType::Series)
                .count();
            let episodes = library
                .items
                .iter()
                .filter(|item| item.item_type == MediaType::Episode)
                .count();

            assert_eq!(
                (movies, series, episodes),
                (1, 1, 2),
                "unexpected inventory on Jellyfin {version}"
            );

            let actual_paths: HashSet<&str> = library
                .items
                .iter()
                .map(|item| item.path.as_str())
                .filter(|path| expected_paths.contains(path))
                .collect();

            assert_eq!(
                actual_paths, expected_paths,
                "expected media paths missing on Jellyfin {version}"
            );

            eprintln!("  load_library: PASS");

            let next_up = api.load_next_up().await?;
            eprintln!("  load_next_up: PASS ({} items)", next_up.len());

            let sessions = api.load_sessions().await?;
            assert!(
                sessions.is_array(),
                "/Sessions did not return an array on Jellyfin {version}"
            );
            eprintln!("  load_sessions: PASS");

            let mut invalid_config = config.clone();
            invalid_config.api_key = "jpc-deliberately-invalid-token".to_string();
            let invalid_api = JellyfinApi::new(&invalid_config)?;

            assert!(
                invalid_api.load_library().await.is_err(),
                "invalid API key unexpectedly succeeded on Jellyfin {version}"
            );
            eprintln!("  invalid API key: PASS");
        }

        eprintln!("Live Jellyfin compatibility test passed.");
        Ok(())
    }

    fn mock_jellyfin_item(id: &str, item_type: &str, path: Option<&str>) -> serde_json::Value {
        let mut item = serde_json::json!({
            "Id": id,
            "Type": item_type,
            "Name": id
        });
        if let Some(path) = path {
            item["Path"] = serde_json::Value::String(path.to_string());
        }
        item
    }

    async fn start_jellyfin_mock(
        responses: Vec<serde_json::Value>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut targets = Vec::new();

            for response in responses {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];

                loop {
                    let count = stream.read(&mut buffer).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }

                let request_text = String::from_utf8_lossy(&request);
                let target = request_text
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .to_string();
                targets.push(target);

                let body = response.to_string();
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(headers.as_bytes()).await.unwrap();
                stream.write_all(body.as_bytes()).await.unwrap();
            }

            targets
        });

        (format!("http://{address}"), server)
    }

    fn mock_jellyfin_api(url: String) -> JellyfinApi {
        JellyfinApi::new(&JellyfinConfig {
            url,
            api_key: "offline-test-key".into(),
            user_id: "offline-test-user".into(),
            request_timeout: Some("2s".into()),
        })
        .unwrap()
    }

    #[test]
    fn items_response_parses_optional_fields_and_rejects_missing_required_fields() {
        let response: super::ItemsResponse = serde_json::from_str(
            r#"{"Items":[{"Id":"movie-1","Type":"Movie","Name":"Movie 1","Path":"/media/movie.mkv"}],"TotalRecordCount":1}"#,
        )
        .unwrap();

        assert_eq!(response.total_record_count, 1);
        assert_eq!(response.items.len(), 1);

        let item = response.items.into_iter().next().unwrap();
        let media_item = item.into_media_item().unwrap();
        assert_eq!(media_item.id, "movie-1");
        assert!(!media_item.played);
        assert_eq!(media_item.play_count, 0);
        assert!(media_item.size.is_none());

        assert!(serde_json::from_str::<super::ItemsResponse>(r#"{"Items":[]}"#).is_err());
        assert!(serde_json::from_str::<super::ItemsResponse>("not-json").is_err());
    }

    #[tokio::test]
    async fn load_library_continues_after_short_page_and_deduplicates_items() {
        let responses = vec![
            serde_json::json!({
                "Items": [
                    mock_jellyfin_item("movie-1", "Movie", Some("/media/one.mkv")),
                    mock_jellyfin_item("series-1", "Series", Some("/media/series"))
                ],
                "TotalRecordCount": 4
            }),
            serde_json::json!({
                "Items": [
                    mock_jellyfin_item("series-1", "Series", Some("/media/series")),
                    mock_jellyfin_item("episode-1", "Episode", None)
                ],
                "TotalRecordCount": 4
            }),
        ];
        let (url, server) = start_jellyfin_mock(responses).await;
        let api = mock_jellyfin_api(url);

        let library = api.load_library().await.unwrap();
        let targets = server.await.unwrap();

        assert_eq!(library.items.len(), 2);
        assert_eq!(library.items[0].id, "movie-1");
        assert_eq!(library.items[1].id, "series-1");
        assert_eq!(targets.len(), 2);
        assert!(targets[0].contains("StartIndex=0"));
        assert!(targets[1].contains("StartIndex=2"));
    }

    #[tokio::test]
    async fn load_next_up_continues_short_page_when_total_count_is_present() {
        let responses = vec![
            serde_json::json!({
                "Items": [
                    mock_jellyfin_item("episode-1", "Episode", Some("/media/one.mkv")),
                    mock_jellyfin_item("episode-2", "Episode", Some("/media/two.mkv"))
                ],
                "TotalRecordCount": 3
            }),
            serde_json::json!({
                "Items": [
                    mock_jellyfin_item("episode-2", "Episode", Some("/media/two.mkv")),
                    mock_jellyfin_item("episode-3", "Episode", None)
                ],
                "TotalRecordCount": 3
            }),
        ];
        let (url, server) = start_jellyfin_mock(responses).await;
        let api = mock_jellyfin_api(url);

        let next_up = api.load_next_up().await.unwrap();
        let targets = server.await.unwrap();

        assert_eq!(next_up.len(), 2);
        assert_eq!(next_up[0].id, "episode-1");
        assert_eq!(next_up[1].id, "episode-2");
        assert_eq!(targets.len(), 2);
        assert!(targets[0].contains("StartIndex=0"));
        assert!(targets[1].contains("StartIndex=2"));
    }

    #[tokio::test]
    async fn load_next_up_stops_after_short_page_without_total_count() {
        let responses = vec![serde_json::json!({
            "Items": [
                mock_jellyfin_item("episode-1", "Episode", Some("/media/one.mkv"))
            ]
        })];
        let (url, server) = start_jellyfin_mock(responses).await;
        let api = mock_jellyfin_api(url);

        let next_up = api.load_next_up().await.unwrap();
        let targets = server.await.unwrap();

        assert_eq!(next_up.len(), 1);
        assert_eq!(next_up[0].id, "episode-1");
        assert_eq!(targets.len(), 1);
        assert!(targets[0].contains("StartIndex=0"));
    }

    #[test]
    fn task_selector_matches_key_or_normalized_id() {
        let task = ScheduledTask {
            id: "A1B2C3D4E5F60718293A4B5C6D7E8F90".to_string(),
            key: "DownloadSubtitles".to_string(),
            state: "Idle".to_string(),
            last_execution_result: None,
        };
        assert!(TaskSelector::Key("DownloadSubtitles".into()).matches(&task));
        assert!(!TaskSelector::Key("downloadsubtitles".into()).matches(&task));
        assert!(TaskSelector::Id("a1b2c3d4-e5f6-0718-293a-4b5c6d7e8f90".into()).matches(&task));
        assert!(!TaskSelector::Id("00000000000000000000000000000000".into()).matches(&task));
    }
}
