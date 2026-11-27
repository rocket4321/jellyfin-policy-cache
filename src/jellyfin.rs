use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::Instant;
use tracing::{debug, error};

use crate::config::JellyfinConfig;

const PAGE_SIZE: usize = 5000;
const NEXT_UP_PAGE_SIZE: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaLibrary {
    pub items: Vec<MediaItem>,
    pub next_up: Vec<MediaItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaItem {
    pub id: String,
    pub item_type: MediaType,
    pub name: String,
    pub path: String,
    pub size: Option<u64>,

    pub date_created: Option<DateTime<Utc>>,
    pub date_last_content_added: Option<DateTime<Utc>>,
    pub premiere_date: Option<DateTime<Utc>>,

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
    date_created: Option<DateTime<Utc>>,

    #[serde(rename = "DateLastContentAdded")]
    date_last_content_added: Option<DateTime<Utc>>,

    #[serde(rename = "PremiereDate")]
    premiere_date: Option<DateTime<Utc>>,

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
                .header("X-Emby-Token", &self.api_key)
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
                .header("X-Emby-Token", &self.api_key)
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
    pub async fn load_sessions(
        &self,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let url = format!("{}/Sessions", self.base_url);

        let response = self
            .client
            .get(&url)
            .header("X-Emby-Token", &self.api_key)
            .send()
            .await?
            .error_for_status()?;

        Ok(response.json().await?)
    }
}

#[derive(Debug, Deserialize)]
struct NextUpResponse {
    #[serde(rename = "Items")]
    items: Vec<JellyfinItem>,

    #[serde(rename = "TotalRecordCount", default)]
    total_record_count: Option<usize>,
}
