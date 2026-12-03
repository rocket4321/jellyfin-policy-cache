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

#[derive(Debug, Deserialize)]
struct NextUpResponse {
    #[serde(rename = "Items")]
    items: Vec<JellyfinItem>,

    #[serde(rename = "TotalRecordCount", default)]
    total_record_count: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::{JellyfinApi, MediaType, media_browser_authorization};
    use crate::config::JellyfinConfig;
    use std::collections::HashSet;
    use std::error::Error;
    use std::path::PathBuf;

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
}
