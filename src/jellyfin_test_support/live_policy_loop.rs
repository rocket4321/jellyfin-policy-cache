//! Live test: the policy loop against real Jellyfin data (Checkpoint I).
//!
//! Existing live tests prove that library, NextUp and session calls succeed.
//! This one proves that the values Jellyfin returns drive the right outcome:
//! a series of five episodes and three movies is indexed by a real Jellyfin,
//! an `episode_window` rule (`behind: 0`, `ahead: 2`) and a `recently_added`
//! rule (`limit: 2`) select files from the live library, and the production
//! reconcile-and-populate path copies them into a policy cache.
//!
//! The test watches E01 (Jellyfin only reports a series in NextUp once
//! something in it was watched), then marks more episodes watched through
//! Jellyfin's API and checks that NextUp advances, the selection moves with
//! it, and the cache gains and loses exactly the expected files; unmarking
//! restores the earlier state.
//!
//! Scope: this covers selection and cache population/eviction from live data.
//! It calls the reconcile-and-populate function directly; it does not drive
//! the periodic scheduler, the status socket or a mounted view.

use super::live_mount_scan::{
    CLIENT_HEADER, ComposeGuard, Provisioned, TestResult, create_library, library_items, provision,
    wait_for_jellyfin, wait_for_scan,
};
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

const SERIES_DIR: &str = "tv/JPC Policy Series (2021)/Season 01";
const MOVIES: [&str; 3] = [
    "Policy Movie A (2021)",
    "Policy Movie B (2021)",
    "Policy Movie C (2021)",
];
const RULES_YAML: &str = r#"
- name: up-next
  type: episode_window
  priority: 100
  behind: 0
  ahead: 2
- name: newest-movies
  type: recently_added
  priority: 50
  filter:
    media_type: movie
  limit: 2
"#;

fn episode_file(number: u32) -> String {
    format!("JPC Policy Series S01E{number:02}.mp4")
}

/// File names (not paths) of every regular file below `root`.
fn cached_file_names(root: &Path) -> BTreeSet<String> {
    fn walk(dir: &Path, out: &mut BTreeSet<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if let Some(name) = path.file_name() {
                out.insert(name.to_string_lossy().into_owned());
            }
        }
    }
    let mut out = BTreeSet::new();
    walk(root, &mut out);
    out
}

async fn set_played(
    client: &reqwest::Client,
    base: &str,
    prov: &Provisioned,
    item_id: &str,
    played: bool,
) -> TestResult<()> {
    let url = format!("{base}/Users/{}/PlayedItems/{item_id}", prov.user_id);
    let request = if played {
        client.post(url).header("Content-Length", "0").body("")
    } else {
        client.delete(url)
    };
    request
        .header(
            "Authorization",
            format!("{CLIENT_HEADER}, Token=\"{}\"", prov.user_token),
        )
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

/// Waits until Jellyfin's `/Shows/NextUp` returns exactly `expected` (a file
/// name). Marking items played is not guaranteed to be visible instantly, so
/// this polls; on timeout it fails with the raw NextUp response and the played
/// state of every episode, which is what is needed to tell a timing problem
/// from a server that never reports NextUp.
async fn wait_for_next_up(
    client: &reqwest::Client,
    base: &str,
    prov: &Provisioned,
    expected: &str,
) -> TestResult<()> {
    let authorization = format!("MediaBrowser Token=\"{}\"", prov.api_key);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let next_up: Value = client
            .get(format!("{base}/Shows/NextUp"))
            .header("Authorization", &authorization)
            .query(&[("UserId", prov.user_id.as_str()), ("Fields", "Path")])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let names: Vec<String> = next_up["Items"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item["Path"].as_str())
                    .filter_map(|path| Path::new(path).file_name())
                    .map(|name| name.to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        if names == [expected.to_owned()] {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            let episodes: Value = client
                .get(format!("{base}/Items"))
                .header("Authorization", &authorization)
                .query(&[
                    ("UserId", prov.user_id.as_str()),
                    ("Recursive", "true"),
                    ("IncludeItemTypes", "Episode"),
                    ("Fields", "Path,ParentId,SeriesId"),
                    ("EnableUserData", "true"),
                ])
                .send()
                .await?
                .json()
                .await?;
            return Err(format!(
                "NextUp never became [{expected}] within 30 s; last NextUp names: {names:?}\n\
                 raw NextUp: {next_up}\nepisodes with user data: {episodes}"
            )
            .into());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker and provisioned fixtures"]
async fn live_jellyfin_policy_loop_nextup_selection_and_cache() -> TestResult<()> {
    use crate::app::Application;
    use crate::config::{
        CacheConfig, CachePlacementPolicy, Config, JellyfinConfig, LibrarySnapshotConfig,
        MasterConfig, MasterType, PathMapping, ReconciliationDeletionLimit, RefreshConfig, Rule,
        ViewConfig,
    };
    use crate::jellyfin::{JellyfinApi, MediaType};

    let data_dir = std::env::var_os("JPC_JELLYFIN_TEST_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("tests/jellyfin/.data"));
    let data_dir = std::fs::canonicalize(&data_dir)
        .map_err(|error| format!("fixture directory {}: {error}", data_dir.display()))?;
    let version = std::env::var("JPC_JELLYFIN_VERSION")
        .map_err(|_| "set JPC_JELLYFIN_VERSION to the Jellyfin target to test")?;
    let target = crate::jellyfin_test_support::target_details(&version)?;
    eprintln!("Testing the policy loop against live Jellyfin {version}");

    // ---- Media: 5 episodes and 3 movies, created oldest to newest ----------
    let media_dir = data_dir.join(format!("policy-media-{version}"));
    let _ = std::fs::remove_dir_all(&media_dir);
    let fixture = data_dir.join("media/movies/JPC Test Movie (2020)/JPC Test Movie (2020).mp4");
    std::fs::create_dir_all(media_dir.join(SERIES_DIR))?;
    for number in 1..=5 {
        std::fs::copy(
            &fixture,
            media_dir.join(SERIES_DIR).join(episode_file(number)),
        )?;
    }
    for movie in MOVIES {
        let directory = media_dir.join("movies").join(movie);
        std::fs::create_dir_all(&directory)?;
        std::fs::copy(&fixture, directory.join(format!("{movie}.mp4")))?;
        // Distinct creation times so recently_added has a real ordering.
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }

    let port = target.port + 200;
    let compose = ComposeGuard {
        project: format!("{}-policy", target.compose_project),
        compose_file: PathBuf::from("tests/jellyfin/compose-policy.yaml"),
        envs: vec![
            ("JPC_JELLYFIN_IMAGE".into(), target.image.clone()),
            (
                "JPC_JELLYFIN_POLICY_CONTAINER".into(),
                format!("{}-policy", target.container_name),
            ),
            ("JPC_JELLYFIN_POLICY_PORT".into(), port.to_string()),
            (
                "JPC_POLICY_MEDIA_DIR".into(),
                media_dir.to_string_lossy().into_owned(),
            ),
        ],
    };
    compose.down();
    compose.up()?;

    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?;
    wait_for_jellyfin(&client, &base).await?;
    let prov = provision(&client, &base).await?;
    create_library(
        &client,
        &base,
        &prov.api_key,
        "JPC Policy Movies",
        "movies",
        "/media/movies",
        serde_json::json!({}),
    )
    .await?;
    create_library(
        &client,
        &base,
        &prov.api_key,
        "JPC Policy TV",
        "tvshows",
        "/media/tv",
        serde_json::json!({}),
    )
    .await?;
    client
        .post(format!("{base}/Library/Refresh"))
        .header(
            "Authorization",
            format!("MediaBrowser Token=\"{}\"", prov.api_key),
        )
        .header("Content-Length", "0")
        .body("")
        .send()
        .await?
        .error_for_status()?;
    wait_for_scan(&client, &base, &prov.api_key).await?;

    let items = library_items(&client, &base, &prov).await?;
    let id_of = |suffix: &str| -> TestResult<String> {
        items
            .iter()
            .find(|item| {
                item["Path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with(suffix))
            })
            .and_then(|item| item["Id"].as_str())
            .map(str::to_owned)
            .ok_or_else(|| format!("{suffix} was not indexed by Jellyfin").into())
    };
    let episode_ids: Vec<String> = (1..=5)
        .map(|number| id_of(&episode_file(number)))
        .collect::<TestResult<_>>()?;
    // All 8 files must be known before the loop starts.
    for movie in MOVIES {
        id_of(&format!("{movie}.mp4"))?;
    }

    // ---- JPC configuration: one view, two rules, one policy cache -----------
    let work = tempfile::tempdir()?;
    let cache_dir = work.path().join("policy-cache");
    std::fs::create_dir_all(&cache_dir)?;
    let jellyfin_config = JellyfinConfig {
        url: base.clone(),
        api_key: prov.api_key.clone(),
        user_id: prov.user_id.clone(),
        request_timeout: Some("30s".into()),
    };
    let master = MasterConfig {
        id: "policy-master".into(),
        master_type: MasterType::Jellyfin,
        jellyfin: jellyfin_config.clone(),
        path_mappings: vec![PathMapping {
            jellyfin: "/media".into(),
            local: media_dir.to_string_lossy().into_owned(),
        }],
        exclude: Vec::new(),
        availability: Default::default(),
    };
    let rules: Vec<Rule> = serde_yaml::from_str(RULES_YAML)?;
    let view = ViewConfig {
        id: "policy-view".into(),
        mount: work.path().join("mount").to_string_lossy().into_owned(),
        master: master.id.clone(),
        cache: "policy-cache".into(),
        playback_gate: crate::config::PlaybackGateConfig::default(),
        access: None,
        namespace: Default::default(),
        cache_tiers: None,
        selection_from: None,
        limits: None,
        uid: 1000,
        gid: 1000,
        rules,
    };
    let config = Config {
        availability: Default::default(),
        access: crate::config::AccessPolicy::default(),
        masters: vec![master.clone()],
        caches: vec![CacheConfig {
            id: "policy-cache".into(),
            path: cache_dir.to_string_lossy().into_owned(),
            limits: None,
            placement: CachePlacementPolicy::Fallback,
            allow_duplicates: false,
            // Removing 2 of 5 episodes is a 40% change; do not let the safety
            // limit mask the behavior under test.
            max_reconciliation_deletion_percentage: ReconciliationDeletionLimit::Disabled,
            role: Default::default(),
            staging: None,
        }],
        views: vec![view],
        reflections: Vec::new(),
        refresh: RefreshConfig {
            read_trigger: crate::config::ReadTrigger::Disabled,
            playback_episode_refresh_threshold: 0,
            jellyfin_library_scan: Default::default(),
            interval: "1h".into(),
            lockout: "1m".into(),
            read_delay: "0s".into(),
            read_completion_threshold: "0".into(),
        },
        library_snapshots: LibrarySnapshotConfig::default(),
        library_retry: Default::default(),
        metrics: Default::default(),
        share_cached_files_across_views: false,
        cache_order: None,
    };

    let api = JellyfinApi::new(&jellyfin_config)?;
    let io_stats = Arc::new(Mutex::new(crate::io_stats::IoStats::default()));

    // One JPC refresh from live Jellyfin data: load, select, populate/reconcile.
    // Returns (NextUp file names, cached file names, movies ranked by date).
    let refresh = || async {
        // load_library() leaves next_up empty; production loads it separately.
        let mut library = api.load_library().await?;
        library.next_up = api.load_next_up().await?;
        let next_up: BTreeSet<String> = library
            .next_up
            .iter()
            .filter_map(|item| Path::new(&item.path).file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        let mut movies_by_age: Vec<_> = library
            .items
            .iter()
            .filter(|item| item.item_type == MediaType::Movie)
            .collect();
        movies_by_age.sort_by_key(|item| std::cmp::Reverse(item.date_created));
        let newest_two: BTreeSet<String> = movies_by_age
            .iter()
            .take(2)
            .filter_map(|item| Path::new(&item.path).file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect();

        let master_libraries = HashMap::from([(master.id.clone(), library.clone())]);
        let app = Application::new(&config, "policy-view", library, &master_libraries)?;
        let (tx, _rx) = tokio::sync::watch::channel(None);
        let filesystem = crate::filesystem::ViewFilesystem::new_with_cache_stores(
            &master,
            app.cache_store.clone(),
            app.cache_stores.clone(),
            &app.selected,
            crate::filesystem::ViewFilesystemOptions {
                read_refresh_tx: tx,
                read_completion_threshold: 0,
                io_stats: io_stats.clone(),
                uid: 1000,
                gid: 1000,
            },
        );
        let runtime_views = vec![crate::runtime::RuntimeView::new(app, filesystem)];
        crate::reconcile_and_populate_caches(
            &config,
            &runtime_views,
            &HashSet::new(),
            &HashSet::new(),
            &io_stats,
            &AtomicBool::new(false),
        );
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((
            next_up,
            cached_file_names(&cache_dir),
            newest_two,
        ))
    };

    let names = |numbers: &[u32]| -> BTreeSet<String> {
        numbers.iter().map(|n| episode_file(*n)).collect()
    };
    let with_movies = |episodes: BTreeSet<String>, movies: &BTreeSet<String>| -> BTreeSet<String> {
        episodes.into_iter().chain(movies.iter().cloned()).collect()
    };

    // Jellyfin only reports a series in NextUp once something in it has been
    // watched (a fresh library returns an empty NextUp on 10.7.7), so the loop
    // starts by watching E01.
    set_played(&client, &base, &prov, &episode_ids[0], true).await?;
    wait_for_next_up(&client, &base, &prov, &episode_file(2)).await?;

    // State 1: E01 watched. NextUp is E02; window E02..E04; newest 2 movies.
    let (next_up, cached, newest_two) = refresh().await?;
    assert_eq!(next_up, names(&[2]), "NextUp after watching E01");
    assert_eq!(newest_two.len(), 2);
    assert_eq!(
        cached,
        with_movies(names(&[2, 3, 4]), &newest_two),
        "cache after the first refresh"
    );
    assert_eq!(
        MOVIES.len() - newest_two.len(),
        1,
        "recently_added limit left one movie uncached"
    );
    eprintln!("  state 1: watched E01 -> NextUp=E02, cache E02-E04 + newest 2 movies: PASS");
    let movies_state_1 = newest_two;
    let cache_state_1 = cached;

    // State 2: also watch E02 and E03. NextUp advances to E04; the window
    // shrinks to the two remaining episodes. The cache loses E02/E03, gains E05.
    for id in &episode_ids[1..3] {
        set_played(&client, &base, &prov, id, true).await?;
    }
    wait_for_next_up(&client, &base, &prov, &episode_file(4)).await?;
    let (next_up, cached, newest_two) = refresh().await?;
    assert_eq!(next_up, names(&[4]), "NextUp after watching E01-E03");
    assert_eq!(
        newest_two, movies_state_1,
        "movie selection must not change"
    );
    assert_eq!(
        cached,
        with_movies(names(&[4, 5]), &newest_two),
        "cache must lose E02/E03 and gain E05"
    );
    for lost in [2, 3] {
        assert!(
            !cached.contains(&episode_file(lost)),
            "E0{lost} should have been evicted"
        );
    }
    assert!(
        cached.contains(&episode_file(5)),
        "E05 should have been cached"
    );
    eprintln!("  state 2: watched E02,E03 -> NextUp=E04, cache lost E02,E03 and gained E05: PASS");

    // State 3: unwatch E02 and E03 (E01 stays watched). NextUp returns to E02
    // and the cache returns to state 1.
    for id in &episode_ids[1..3] {
        set_played(&client, &base, &prov, id, false).await?;
    }
    wait_for_next_up(&client, &base, &prov, &episode_file(2)).await?;
    let (next_up, cached, _) = refresh().await?;
    assert_eq!(next_up, names(&[2]), "NextUp after unwatching E02 and E03");
    assert_eq!(
        cached, cache_state_1,
        "cache must return to the state-1 contents"
    );
    eprintln!("  state 3: unwatched E02,E03 -> NextUp=E02, cache restored: PASS");

    compose.down();
    let _ = std::fs::remove_dir_all(&media_dir);
    eprintln!("  Policy loop on Jellyfin {version}: PASS");
    Ok(())
}
