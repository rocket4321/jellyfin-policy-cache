//! Live test: a real Jellyfin server uses a JPC reflection mount as its media
//! root.
//!
//! This is the scenario that motivated the playback gate: Jellyfin scans and
//! plays from a FUSE mount whose master storage is offline. The test mounts a
//! reflection on the host (`runtime::mount_view`, the production mount path),
//! bind-mounts its parent directory into a dedicated Jellyfin container with
//! `rslave` propagation, and then drives Jellyfin through its HTTP API.
//!
//! Phase 1, library scan (default options, plus a second library with trickplay,
//! chapter-image and local-metadata options enabled): the master must not be
//! woken, no staging copy may start, no pending reads may linger, the mount
//! must stay unchanged and read-only, and Jellyfin must finish the scan.
//!
//! Phase 2, real playback: a Jellyfin session is reported as playing and
//! Jellyfin itself streams the file (direct play, Range request) through the
//! mount. The deferred read must be released by the matching session, wake the
//! master, return the exact fixture bytes, and populate the staging cache.
//!
//! Requirements: Docker with compose v2, /dev/fuse, `user_allow_other` in
//! /etc/fuse.conf when not running as root (the mount uses the default `all`
//! access policy so the container's root user can read it), and a host
//! directory whose mount is shared so `rslave` is accepted.
//!
//! Run one version at a time:
//! `JPC_JELLYFIN_VERSION=12.0.0 cargo test --locked \
//!  live_jellyfin_library_on_jpc_reflection_mount -- --ignored --nocapture`
//!
//! The playback gate is a process-wide singleton that can be configured once,
//! so this test refuses to run more than one Jellyfin version per process.

use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    error::Error,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

pub(super) type TestResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

pub(super) const CLIENT_HEADER: &str = concat!(
    "MediaBrowser Client=\"JPC Integration Tests\", ",
    "Device=\"Local Test\", DeviceId=\"jpc-mount-tests\", Version=\"0.1.0\""
);

/// Where the host directory appears inside the container.
const CONTAINER_HOST_DIR: &str = "/jpc-host";
/// The reflection is mounted at `<base>/jpc`, i.e. `/jpc-host/jpc` in the container.
const MOUNT_NAME: &str = "jpc";
const VIEW_ID: &str = "live-mount-reflection";
const MASTER_ID: &str = "live-mount-master";
/// Short enough that scanner reads fail quickly; long enough for the poller
/// (100 ms interval) to match a reported session.
const GATE_TIMEOUT: Duration = Duration::from_secs(8);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

const MOVIE_REL: &str = "movies/JPC Test Movie (2020)/JPC Test Movie (2020).mp4";
const EPISODE_RELS: [&str; 2] = [
    "tv/JPC Test Series (2020)/Season 01/JPC Test Series S01E01.mp4",
    "tv/JPC Test Series (2020)/Season 01/JPC Test Series S01E02.mp4",
];

/// Stops and removes the Jellyfin test container and its volumes, also when
/// the test panics.
pub(super) struct ComposeGuard {
    pub(super) project: String,
    pub(super) compose_file: PathBuf,
    pub(super) envs: Vec<(String, String)>,
}

impl ComposeGuard {
    pub(super) fn command(&self) -> Command {
        let mut command = Command::new("docker");
        command
            .args(["compose", "-p", &self.project, "-f"])
            .arg(&self.compose_file)
            .envs(self.envs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        command
    }

    pub(super) fn up(&self) -> TestResult<()> {
        let output = self
            .command()
            .args(["up", "-d", "--pull", "always"])
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "docker compose up failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(())
    }

    pub(super) fn logs(&self) -> String {
        self.command()
            .args(["logs", "--no-color", "--tail=300"])
            .output()
            .map(|output| {
                format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                )
            })
            .unwrap_or_default()
    }

    pub(super) fn down(&self) {
        let _ = self
            .command()
            .args(["down", "--volumes", "--remove-orphans"])
            .output();
    }
}

impl Drop for ComposeGuard {
    fn drop(&mut self) {
        self.down();
    }
}

fn docker_exec(container: &str, shell_command: &str) -> TestResult<std::process::Output> {
    Ok(Command::new("docker")
        .args(["exec", container, "sh", "-c", shell_command])
        .output()?)
}

/// Every path below `root` (relative, `/`-separated; directories end in `/`).
fn list_tree(root: &Path) -> std::io::Result<BTreeSet<String>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .map_err(std::io::Error::other)?
                .to_string_lossy()
                .into_owned();
            if entry.file_type()?.is_dir() {
                out.insert(format!("{relative}/"));
                walk(root, &path, out)?;
            } else {
                out.insert(relative);
            }
        }
        Ok(())
    }

    let mut out = BTreeSet::new();
    walk(root, root, &mut out)?;
    Ok(out)
}

pub(super) struct Provisioned {
    pub(super) api_key: String,
    pub(super) user_id: String,
    pub(super) user_token: String,
}

pub(super) async fn wait_for_jellyfin(client: &reqwest::Client, base: &str) -> TestResult<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
    loop {
        if let Ok(response) = client
            .get(format!("{base}/System/Info/Public"))
            .send()
            .await
            && response.status().is_success()
            && let Ok(info) = response.json::<Value>().await
            && info["Version"].as_str().is_some_and(|v| !v.is_empty())
        {
            return Ok(info);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("Jellyfin did not become ready within 240 seconds".into());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// Creates the administrator and an API key, mirroring tests/jellyfin/provision.py.
pub(super) async fn provision(client: &reqwest::Client, base: &str) -> TestResult<Provisioned> {
    let username = "jpc-mount-admin";
    let password = format!("jpc-{}-{}", std::process::id(), nanos());

    client
        .get(format!("{base}/Startup/User"))
        .send()
        .await?
        .error_for_status()?;
    client
        .post(format!("{base}/Startup/User"))
        .json(&json!({"Name": username, "Password": password}))
        .send()
        .await?
        .error_for_status()?;
    client
        .post(format!("{base}/Startup/Complete"))
        .header("Content-Length", "0")
        .body("") // older servers reject an empty POST without Content-Length (HTTP 411)
        .send()
        .await?
        .error_for_status()?;

    let auth: Value = client
        .post(format!("{base}/Users/AuthenticateByName"))
        .header("Authorization", CLIENT_HEADER)
        .json(&json!({"Username": username, "Pw": password}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let user_token = auth["AccessToken"]
        .as_str()
        .ok_or("AccessToken missing")?
        .to_owned();
    let user_id = auth["User"]["Id"]
        .as_str()
        .ok_or("User.Id missing")?
        .to_owned();

    let user_auth = format!("MediaBrowser Token=\"{user_token}\"");
    let app = "JPC-Mount-Test";
    client
        .post(format!("{base}/Auth/Keys?app={app}"))
        .header("Authorization", &user_auth)
        .header("Content-Length", "0")
        .body("")
        .send()
        .await?
        .error_for_status()?;

    let keys: Value = client
        .get(format!("{base}/Auth/Keys"))
        .header("Authorization", &user_auth)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let items = keys
        .get("Items")
        .or_else(|| keys.get("items"))
        .and_then(Value::as_array)
        .ok_or("API key list missing")?;
    let api_key = items
        .iter()
        .filter(|item| {
            item.get("AppName")
                .or_else(|| item.get("appName"))
                .and_then(Value::as_str)
                == Some(app)
        })
        .filter_map(|item| {
            item.get("AccessToken")
                .or_else(|| item.get("accessToken"))
                .and_then(Value::as_str)
        })
        .next_back()
        .ok_or("created API key not found")?
        .to_owned();

    Ok(Provisioned {
        api_key,
        user_id,
        user_token,
    })
}

pub(super) fn nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default()
}

pub(super) async fn create_library(
    client: &reqwest::Client,
    base: &str,
    api_key: &str,
    name: &str,
    collection_type: &str,
    path: &str,
    body: Value,
) -> TestResult<()> {
    client
        .post(format!("{base}/Library/VirtualFolders"))
        .header("Authorization", format!("MediaBrowser Token=\"{api_key}\""))
        .query(&[
            ("name", name),
            ("collectionType", collection_type),
            ("paths", path),
            ("refreshLibrary", "false"),
        ])
        .json(&body)
        .send()
        .await?
        .error_for_status()
        .map_err(|error| format!("create library {name}: {error}"))?;
    Ok(())
}

pub(super) async fn library_items(
    client: &reqwest::Client,
    base: &str,
    prov: &Provisioned,
) -> TestResult<Vec<Value>> {
    let items: Value = client
        .get(format!("{base}/Items"))
        .header(
            "Authorization",
            format!("MediaBrowser Token=\"{}\"", prov.api_key),
        )
        .query(&[
            ("UserId", prov.user_id.as_str()),
            ("Recursive", "true"),
            ("IncludeItemTypes", "Movie,Episode"),
            ("Fields", "Path,MediaSources"),
            ("Limit", "100"),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(items["Items"].as_array().cloned().unwrap_or_default())
}

/// Waits until the Jellyfin library-refresh task has run and is idle again.
pub(super) async fn wait_for_scan(
    client: &reqwest::Client,
    base: &str,
    api_key: &str,
) -> TestResult<()> {
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(420);
    let mut saw_running = false;
    let mut idle_polls = 0u32;

    loop {
        let tasks: Value = client
            .get(format!("{base}/ScheduledTasks"))
            .header("Authorization", format!("MediaBrowser Token=\"{api_key}\""))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let state = tasks
            .as_array()
            .and_then(|tasks| {
                tasks
                    .iter()
                    .find(|task| task["Key"].as_str() == Some("RefreshLibrary"))
            })
            .and_then(|task| task["State"].as_str())
            .ok_or("RefreshLibrary scheduled task not found")?
            .to_owned();

        match state.as_str() {
            "Running" | "Cancelling" => {
                saw_running = true;
                idle_polls = 0;
            }
            _ => idle_polls += 1,
        }
        // A scan can finish between two polls; after 20 s of idleness, accept it.
        if idle_polls >= 3 && (saw_running || started.elapsed() > Duration::from_secs(20)) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("library scan did not finish within 420 seconds".into());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// The playback state a test reports to Jellyfin.
struct PlaybackReport<'a> {
    item_id: &'a str,
    source_id: &'a str,
    play_session_id: &'a str,
    paused: bool,
}

async fn report_session(
    client: &reqwest::Client,
    base: &str,
    user_token: &str,
    endpoint: &str,
    report: &PlaybackReport<'_>,
) -> TestResult<()> {
    client
        .post(format!("{base}{endpoint}"))
        .header(
            "Authorization",
            format!("{CLIENT_HEADER}, Token=\"{user_token}\""),
        )
        .json(&json!({
            "ItemId": report.item_id,
            "MediaSourceId": report.source_id,
            "PlaySessionId": report.play_session_id,
            "PlayMethod": "DirectPlay",
            "CanSeek": true,
            "IsPaused": report.paused,
            "IsMuted": false,
            "PositionTicks": 10_000_000
        }))
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

/// Which activation triggers the reflection's master is configured with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scenario {
    /// `[playback_match, on_read_miss]` on a reflection with a staging cache:
    /// reads of uncached files are deferred until a matching playback session,
    /// so a scan never reaches the ordinary open path and cannot wake the master.
    PlaybackGated,
    /// `[on_read_miss]` only: nothing is deferred, so the ordinary open of an
    /// offline master's file fails with ENOENT and wakes the master. This pins
    /// the behavior the README warns about.
    OnReadMissOnly,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker, /dev/fuse, rslave-capable host mount and provisioned fixtures"]
async fn live_jellyfin_library_on_jpc_reflection_mount() -> TestResult<()> {
    mount_scenario(Scenario::PlaybackGated).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Docker, /dev/fuse, rslave-capable host mount and provisioned fixtures"]
async fn live_jellyfin_scan_with_on_read_miss_only_wakes_master() -> TestResult<()> {
    mount_scenario(Scenario::OnReadMissOnly).await
}

async fn mount_scenario(scenario: Scenario) -> TestResult<()> {
    use crate::config::{
        AccessPolicy, ActivationTrigger, AutomaticCommandPolicy, AvailabilityConfig, CacheConfig,
        CacheRole, CommandSpec, FilesystemReadinessConfig, JellyfinConfig, LifecycleCommandConfig,
        ManualCommandPolicy, MasterAvailabilityConfig, MasterConfig, MasterType, PathMapping,
        ReadinessConfig, StagingConfig,
    };
    use std::os::unix::fs::PermissionsExt;

    let data_dir = std::env::var_os("JPC_JELLYFIN_TEST_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("tests/jellyfin/.data"));
    let data_dir = std::fs::canonicalize(&data_dir)
        .map_err(|error| format!("fixture directory {}: {error}", data_dir.display()))?;
    let version = std::env::var("JPC_JELLYFIN_VERSION").map_err(
        |_| "set JPC_JELLYFIN_VERSION: the playback gate can be configured once per process",
    )?;
    let target = crate::jellyfin_test_support::target_details(&version)?;
    eprintln!("Testing Jellyfin library on a JPC reflection mount: Jellyfin {version}");

    // ---- Host layout -------------------------------------------------------
    let work = tempfile::tempdir()?;
    let mount_base = data_dir.join(format!("mount-base-{version}"));
    let _ = std::fs::remove_dir_all(&mount_base);
    std::fs::create_dir_all(&mount_base)?;
    let mount_dir = mount_base.join(MOUNT_NAME);
    let master_root = work.path().join("master");
    let staging_root = work.path().join("staging");
    let ready_dir = work.path().join("master-ready");
    let fixtures = data_dir.join("media");

    let all_rels: Vec<&str> = std::iter::once(MOVIE_REL).chain(EPISODE_RELS).collect();
    for relative in &all_rels {
        let target_file = master_root.join(relative);
        std::fs::create_dir_all(target_file.parent().ok_or("fixture parent missing")?)?;
        std::fs::copy(fixtures.join(relative), &target_file)?;
    }

    // ---- Dedicated Jellyfin container (mount directory bound with rslave) ---
    let mount_port = target.port + 100;
    let container = format!("{}-mount", target.container_name);
    let compose = ComposeGuard {
        project: format!("{}-mount", target.compose_project),
        compose_file: PathBuf::from("tests/jellyfin/compose-mount.yaml"),
        envs: vec![
            ("JPC_JELLYFIN_IMAGE".into(), target.image.clone()),
            ("JPC_JELLYFIN_MOUNT_CONTAINER".into(), container.clone()),
            ("JPC_JELLYFIN_MOUNT_PORT".into(), mount_port.to_string()),
            (
                "JPC_MOUNT_BASE_DIR".into(),
                mount_base.to_string_lossy().into_owned(),
            ),
        ],
    };
    compose.down(); // leftovers from an aborted earlier run
    compose.up()?;

    let base = format!("http://127.0.0.1:{mount_port}");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?;
    let info = wait_for_jellyfin(&client, &base).await?;
    let server_version = info["Version"].as_str().unwrap_or_default().to_owned();
    if let Some(expected) = &target.expected_version {
        assert!(
            server_version.starts_with(expected.as_str()),
            "expected Jellyfin {expected}, got {server_version}"
        );
    }
    let prov = provision(&client, &base).await?;

    // ---- JPC: master, availability, gate, staging, reflection mount ---------
    let jellyfin_root = PathBuf::from(format!("{CONTAINER_HOST_DIR}/{MOUNT_NAME}"));
    let jellyfin_config = JellyfinConfig {
        url: base.clone(),
        api_key: prov.api_key.clone(),
        user_id: prov.user_id.clone(),
        request_timeout: Some("15s".into()),
    };
    let master = MasterConfig {
        id: MASTER_ID.into(),
        master_type: MasterType::Jellyfin,
        jellyfin: jellyfin_config.clone(),
        path_mappings: vec![PathMapping {
            jellyfin: jellyfin_root.to_string_lossy().into_owned(),
            local: master_root.to_string_lossy().into_owned(),
        }],
        exclude: Vec::new(),
        availability: Default::default(),
    };
    let snapshot = crate::namespace_snapshot::scan_reflection(&master, &master_root, &[])
        .map_err(|error| format!("reflection scan failed: {error:?}"))?;
    assert_eq!(
        master.resolve_jellyfin_path(&master_root).as_deref(),
        Some(jellyfin_root.as_path())
    );
    // The master is offline from here on: its files exist only in the snapshot.
    std::fs::remove_dir_all(&master_root)?;
    std::fs::create_dir_all(&master_root)?;

    let wake_script = work.path().join("wake-master.sh");
    let mut script = format!("#!/bin/sh\nset -eu\nmkdir -p '{}'\n", ready_dir.display());
    for relative in &all_rels {
        let destination = master_root.join(relative);
        script.push_str(&format!(
            "mkdir -p '{}'\ncp '{}' '{}'\n",
            destination.parent().ok_or("parent missing")?.display(),
            fixtures.join(relative).display(),
            destination.display(),
        ));
    }
    std::fs::write(&wake_script, script)?;
    let mut permissions = std::fs::metadata(&wake_script)?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&wake_script, permissions)?;

    let manager = Arc::new(crate::master_availability::MasterAvailabilityManager::new(
        AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                timeout: "10s".into(),
                poll_interval: "20ms".into(),
                filesystem: FilesystemReadinessConfig {
                    enabled: false,
                    ..Default::default()
                },
                command: Some(CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), ready_dir.to_string_lossy().into_owned()],
                }),
            },
            ..Default::default()
        },
    ));
    manager.register_master(
        MASTER_ID,
        MasterAvailabilityConfig {
            enabled: true,
            // PlaybackGated: with playback_match present the reflection defers
            // uncached opens, so on_read_miss is never reached by a scan.
            // OnReadMissOnly: nothing is deferred, so a scan's opens wake the master.
            activation: match scenario {
                Scenario::PlaybackGated => {
                    vec![
                        ActivationTrigger::PlaybackMatch,
                        ActivationTrigger::OnReadMiss,
                    ]
                }
                Scenario::OnReadMissOnly => vec![ActivationTrigger::OnReadMiss],
            },
            wake: Some(LifecycleCommandConfig {
                command: CommandSpec {
                    program: wake_script.to_string_lossy().into_owned(),
                    args: Vec::new(),
                },
                timeout: "10s".into(),
                automatic: AutomaticCommandPolicy::WhenTriggered,
                manual: ManualCommandPolicy::Enabled,
                verify_command: None,
                idle_delay: None,
            }),
            ..Default::default()
        },
        vec![ready_dir.clone()],
    );

    // configure() must precede the mount: each mount captures the gate timeout
    // when it registers.
    let (observation_tx, _observation_rx) = tokio::sync::mpsc::unbounded_channel();
    crate::playback_gate::configure(
        GATE_TIMEOUT,
        POLL_INTERVAL,
        vec![(
            MASTER_ID.into(),
            crate::jellyfin::JellyfinApi::new(&jellyfin_config)?,
        )],
        Vec::new(),
        observation_tx,
        Arc::clone(&manager),
        tokio::runtime::Handle::current(),
    )?;
    crate::playback_gate::startup_complete();

    let staging_config = CacheConfig {
        id: "live-mount-staging".into(),
        path: staging_root.to_string_lossy().into_owned(),
        limits: None,
        placement: Default::default(),
        allow_duplicates: true,
        max_reconciliation_deletion_percentage: Default::default(),
        role: CacheRole::Staging,
        staging: Some(StagingConfig::default()),
    };
    let staging = crate::staging::StagingCache::new(
        &staging_config,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )?;

    let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
    let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));
    let mut filesystem = crate::filesystem::ViewFilesystem::new_with_optional_cache_stores(
        &master,
        None,
        Vec::new(),
        &[],
        crate::filesystem::ViewFilesystemOptions {
            read_refresh_tx,
            read_completion_threshold: u64::MAX,
            io_stats,
            uid: 1000,
            gid: 1000,
        },
    );
    filesystem.set_availability_manager(Arc::clone(&manager), tokio::runtime::Handle::current());
    filesystem.set_staging(Some(Arc::clone(&staging)));
    filesystem.reload_reflection_namespace(&snapshot, &jellyfin_root)?;

    let (_filesystem_handle, session) = crate::runtime::mount_view_blocking(
        VIEW_ID.into(),
        mount_dir.clone(),
        filesystem,
        AccessPolicy::default(),
    )
    .await?;

    // The mount was created after the container started: prove propagation.
    let container_media = format!("{CONTAINER_HOST_DIR}/{MOUNT_NAME}");
    let propagation_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let listing = docker_exec(&container, &format!("ls '{container_media}/movies'"))?;
        if listing.status.success() && !listing.stdout.is_empty() {
            break;
        }
        if tokio::time::Instant::now() >= propagation_deadline {
            return Err(format!(
                "the JPC mount did not propagate into the container (is the base directory on a shared mount?): {}",
                String::from_utf8_lossy(&listing.stderr)
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    eprintln!("  rslave propagation of the JPC mount into Jellyfin: PASS");

    let tree_before = list_tree(&mount_dir)?;
    assert!(
        tree_before.contains(MOVIE_REL),
        "reflection namespace is missing the movie: {tree_before:?}"
    );

    // ---- Phase 1: library scan through the mount --------------------------
    create_library(
        &client,
        &base,
        &prov.api_key,
        "JPC Mount Movies",
        "movies",
        &format!("{container_media}/movies"),
        json!({}), // default library options
    )
    .await?;
    create_library(
        &client,
        &base,
        &prov.api_key,
        "JPC Mount TV",
        "tvshows",
        &format!("{container_media}/tv"),
        json!({"LibraryOptions": {
            "EnableRealtimeMonitor": true,
            "SaveLocalMetadata": true,
            "EnableTrickplayImageExtraction": true,
            "ExtractTrickplayImagesDuringLibraryScan": true,
            "EnableChapterImageExtraction": true,
            "ExtractChapterImagesDuringLibraryScan": true
        }}),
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
    let scan_result = wait_for_scan(&client, &base, &prov.api_key).await;
    if let Err(error) = &scan_result {
        eprintln!("--- Jellyfin logs ---\n{}", compose.logs());
        return Err(format!("scan did not complete: {error}").into());
    }

    // Jellyfin must still answer and must have indexed the files by name.
    client
        .get(format!("{base}/System/Info"))
        .header(
            "Authorization",
            format!("MediaBrowser Token=\"{}\"", prov.api_key),
        )
        .send()
        .await?
        .error_for_status()
        .map_err(|error| format!("Jellyfin unhealthy after scanning the mount: {error}"))?;
    let items = library_items(&client, &base, &prov).await?;
    let paths: BTreeSet<String> = items
        .iter()
        .filter_map(|item| item["Path"].as_str().map(str::to_owned))
        .collect();
    for relative in &all_rels {
        let expected = format!("{container_media}/{relative}");
        assert!(
            paths.contains(&expected),
            "Jellyfin did not index {expected}; indexed: {paths:?}"
        );
    }

    // Let straggling deferred reads (probe retries) drain.
    let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while crate::playback_gate::metrics_snapshot().pending != 0 {
        assert!(
            tokio::time::Instant::now() < drain_deadline,
            "deferred scanner reads were still pending 30 s after the scan"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let gate_metrics = crate::playback_gate::metrics_snapshot();
    let staging_after_scan = staging.snapshot();
    eprintln!(
        "  scan: gate matches={} timeouts={} staging copies_started={}",
        gate_metrics.matches_total, gate_metrics.timeouts_total, staging_after_scan.copies_started
    );
    if scenario == Scenario::OnReadMissOnly {
        // Nothing is deferred without playback_match, so the scanner's ordinary
        // opens hit ENOENT on the offline master and activate it.
        assert!(
            ready_dir.exists(),
            "with only on_read_miss configured, a library scan was expected to wake the master"
        );
        eprintln!("  on_read_miss only: scan woke the offline master (documented hazard): PASS");
        compose.down();
        crate::playback_gate::shutdown_mount(VIEW_ID);
        session.umount_and_join()?;
        let _ = std::fs::remove_dir_all(&mount_base);
        eprintln!("  Jellyfin {server_version}, on_read_miss only: PASS ({version})");
        return Ok(());
    }

    assert_eq!(
        gate_metrics.matches_total, 0,
        "no playback session existed, so no deferred read may have been authorized"
    );
    assert_eq!(
        staging_after_scan.copies_started, 0,
        "a library scan must not start staging copies"
    );
    assert_eq!(staging_after_scan.staged_files, 0);
    assert_eq!(
        staging_after_scan.copies_in_progress, 0,
        "a library scan left staging jobs running"
    );
    assert!(
        !ready_dir.exists(),
        "a library scan woke the master (wake command ran)"
    );
    assert_eq!(
        manager.active_leases(MASTER_ID).await?,
        0,
        "a library scan left a master lease behind"
    );
    assert!(
        std::fs::read_dir(&master_root)?.next().is_none(),
        "master storage was populated during the scan"
    );

    // ---- Failed writes: the mount stays read-only and unchanged -------------
    assert!(
        std::fs::write(mount_dir.join("movies").join("jpc-write-probe"), b"x").is_err(),
        "the host-side mount accepted a write"
    );
    for probe in [
        format!("touch '{container_media}/movies/jpc-container-write-probe'"),
        format!("touch '{container_media}/movies/JPC Test Movie (2020)/movie.nfo'"),
    ] {
        let attempt = docker_exec(&container, &probe)?;
        assert!(
            !attempt.status.success(),
            "container-side write unexpectedly succeeded: {probe}"
        );
    }
    let tree_after = list_tree(&mount_dir)?;
    assert_eq!(
        tree_before, tree_after,
        "Jellyfin's scan or write attempts changed the mount's tree"
    );
    let logs = compose.logs();
    eprintln!(
        "  Jellyfin log lines mentioning read-only/timeouts: {}",
        logs.lines()
            .filter(|line| {
                let line = line.to_ascii_lowercase();
                line.contains("read-only") || line.contains("timed out")
            })
            .count()
    );
    eprintln!("  scan through mount (no wake, no staging, no leases, tree unchanged): PASS");

    // ---- Phase 2: real playback through Jellyfin's HTTP API -----------------
    let movie = items
        .iter()
        .find(|item| {
            item["Path"]
                .as_str()
                .is_some_and(|path| path.ends_with("JPC Test Movie (2020).mp4"))
        })
        .ok_or("movie missing from inventory")?;
    let item_id = movie["Id"].as_str().ok_or("movie Id missing")?.to_owned();
    let jellyfin_path = movie["Path"]
        .as_str()
        .ok_or("movie Path missing")?
        .to_owned();
    let source_id = movie["MediaSources"][0]["Id"]
        .as_str()
        .ok_or("movie media source Id missing")?
        .to_owned();
    let expected_bytes = std::fs::read(fixtures.join(MOVIE_REL))?;
    let range_len = expected_bytes.len().min(4096);
    let play_session_id = format!("jpc-mount-{}-{}", std::process::id(), nanos());
    let report = PlaybackReport {
        item_id: &item_id,
        source_id: &source_id,
        play_session_id: &play_session_id,
        paused: false,
    };

    report_session(
        &client,
        &base,
        &prov.user_token,
        "/Sessions/Playing",
        &report,
    )
    .await?;

    let stream_client = client.clone();
    let stream_url = format!("{base}/Videos/{item_id}/stream");
    let stream_key = prov.api_key.clone();
    let stream_source = source_id.clone();
    let stream_task = tokio::spawn(async move {
        let response = stream_client
            .get(stream_url)
            .header(
                "Authorization",
                format!("MediaBrowser Token=\"{stream_key}\""),
            )
            .header("Range", format!("bytes=0-{}", range_len - 1))
            .query(&[
                ("static", "true"),
                ("MediaSourceId", stream_source.as_str()),
            ])
            .send()
            .await?;
        let status = response.status();
        let body = response.bytes().await?;
        Ok::<_, reqwest::Error>((status, body))
    });

    let (status, body) = tokio::time::timeout(Duration::from_secs(60), stream_task)
        .await
        .map_err(|_| "Jellyfin stream through the mount did not complete")???;
    assert!(
        status == reqwest::StatusCode::PARTIAL_CONTENT || status == reqwest::StatusCode::OK,
        "unexpected stream status {status} for {jellyfin_path}"
    );
    assert_eq!(
        body.as_ref(),
        &expected_bytes[..range_len],
        "bytes streamed by Jellyfin through the mount differ from the fixture"
    );
    assert!(
        ready_dir.is_dir(),
        "matching playback did not wake the master"
    );
    assert!(
        crate::playback_gate::metrics_snapshot().matches_total >= 1,
        "the gate recorded no session match"
    );

    let cache_relative = master
        .cache_relative_path(Path::new(&jellyfin_path))
        .ok_or("could not map the Jellyfin path to a cache-relative path")?;
    let staged_deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let staged_path = loop {
        if let Some(path) = staging.lookup(MASTER_ID, &cache_relative) {
            break path;
        }
        assert!(
            tokio::time::Instant::now() < staged_deadline,
            "playback through Jellyfin did not populate the staging cache"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(std::fs::read(staged_path)?, expected_bytes);
    eprintln!("  Jellyfin direct-play stream -> gate match -> wake -> staging: PASS");

    // ---- Teardown: release the container's bind before unmounting ----------
    report_session(
        &client,
        &base,
        &prov.user_token,
        "/Sessions/Playing/Stopped",
        &report,
    )
    .await?;
    compose.down();
    crate::playback_gate::shutdown_mount(VIEW_ID);
    session.umount_and_join()?;
    let _ = std::fs::remove_dir_all(&mount_base);

    eprintln!("  Jellyfin {server_version} on a JPC reflection mount: PASS ({version})");
    Ok(())
}
