use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::jellyfin::MediaLibrary;

const SNAPSHOT_FORMAT_VERSION: u32 = 1;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn ensure_snapshot_directory(path: &Path) -> std::io::Result<()> {
    let mut current = PathBuf::new();

    for component in path.components() {
        match component {
            std::path::Component::RootDir => current.push("/"),
            std::path::Component::CurDir => continue,
            std::path::Component::Normal(name) => current.push(name),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "snapshot directory contains an unsupported path component",
                ));
            }
        }

        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                tracing::warn!(
                    "Snapshot creation path traverses symlinked directory '{}'.",
                    current.display()
                );
                if !fs::metadata(&current)?.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        format!("snapshot path '{}' is not a directory", current.display()),
                    ));
                }
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    format!("snapshot path '{}' is not a directory", current.display()),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::DirBuilder::new().mode(0o700).create(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }

                let metadata = fs::symlink_metadata(&current)?;
                if metadata.file_type().is_symlink() {
                    tracing::warn!(
                        "Snapshot creation path traverses symlinked directory '{}'.",
                        current.display()
                    );
                    if !fs::metadata(&current)?.is_dir() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::NotADirectory,
                            format!("snapshot path '{}' is not a directory", current.display()),
                        ));
                    }
                } else if !metadata.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        format!("snapshot path '{}' is not a directory", current.display()),
                    ));
                }
            }
            Err(error) => return Err(error),
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LibrarySnapshot {
    format_version: u32,

    // Jellyfin library
    library_saved_at: Timestamp,
    library: MediaLibrary,

    #[serde(default)]
    master_files: std::collections::HashMap<String, MasterFileMetadata>,

    #[serde(default)]
    master_metadata_saved_at: Option<Timestamp>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MasterFileMetadata {
    pub size: u64,
    pub modified: Timestamp,
}

#[derive(Debug, Clone)]
pub struct LibrarySnapshotMetadata {
    pub library_saved_at: Timestamp,
    pub master_metadata_saved_at: Option<Timestamp>,
}

pub fn snapshot_path(base_dir: &Path, master_id: &str) -> PathBuf {
    base_dir.join(format!("{master_id}.json"))
}

fn write_snapshot_atomically(path: &Path, json: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    ensure_snapshot_directory(parent)?;
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();

    let (temp_path, mut file) = loop {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(
            ".{file_name}.{}.{}.tmp",
            std::process::id(),
            counter
        ));

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp_path)
        {
            Ok(file) => break (temp_path, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };

    let result = (|| {
        file.write_all(json)?;
        file.sync_all()?;
        drop(file);

        fs::rename(&temp_path, path)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }

    result
}

pub fn build_master_file_inventory(
    master: &crate::config::MasterConfig,
    library: &MediaLibrary,
) -> Result<
    std::collections::HashMap<String, MasterFileMetadata>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    build_master_file_inventory_with_force(master, library, false)
}

pub fn build_master_file_inventory_skipping_missing(
    master: &crate::config::MasterConfig,
    library: &MediaLibrary,
) -> Result<
    std::collections::HashMap<String, MasterFileMetadata>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    let mut inventory = std::collections::HashMap::new();

    for item in &library.items {
        let jellyfin_path = Path::new(&item.path);

        let Some((mapping_index, source_path)) =
            master.resolve_local_path_with_mapping(jellyfin_path)
        else {
            return Err(std::io::Error::other(format!(
                "Jellyfin path '{}' has no matching master path mapping.",
                item.path
            ))
            .into());
        };

        let mapping_root = Path::new(&master.path_mappings[mapping_index].local);
        let relative_path = source_path.strip_prefix(mapping_root).map_err(|error| {
            std::io::Error::other(format!(
                "Jellyfin path '{}' resolves outside mapping root '{}': {}",
                item.path,
                mapping_root.display(),
                error
            ))
        })?;

        if master.is_excluded_path(relative_path) {
            continue;
        }

        let metadata = match fs::metadata(&source_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(
                    "Jellyfin path '{}' maps to missing master path '{}'; skipping stale library entry during startup validation.",
                    item.path,
                    source_path.display()
                );
                continue;
            }
            Err(error) => {
                return Err(std::io::Error::other(format!(
                    "Jellyfin path '{}' maps to inaccessible master path '{}': {}",
                    item.path,
                    source_path.display(),
                    error
                ))
                .into());
            }
        };

        if !metadata.is_file() {
            continue;
        }

        let modified = metadata.modified()?;
        inventory.insert(
            item.path.clone(),
            MasterFileMetadata {
                size: metadata.len(),
                modified: Timestamp::try_from(modified)?,
            },
        );
    }

    Ok(inventory)
}

pub fn build_master_file_inventory_with_force(
    master: &crate::config::MasterConfig,
    library: &MediaLibrary,
    force: bool,
) -> Result<
    std::collections::HashMap<String, MasterFileMetadata>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    build_master_file_inventory_with_options(master, library, force, false)
}

pub fn build_master_file_inventory_complete(
    master: &crate::config::MasterConfig,
    library: &MediaLibrary,
) -> Result<
    std::collections::HashMap<String, MasterFileMetadata>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    build_master_file_inventory_with_options(master, library, false, true)
}

fn build_master_file_inventory_with_options(
    master: &crate::config::MasterConfig,
    library: &MediaLibrary,
    force: bool,
    reject_missing: bool,
) -> Result<
    std::collections::HashMap<String, MasterFileMetadata>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    let mut inventory = std::collections::HashMap::new();
    let mut skipped = 0usize;

    // Validate mapping roots before tolerating missing individual library paths.
    // This catches missing, non-directory, and inaccessible mapping roots.
    for mapping in &master.path_mappings {
        let root = std::path::Path::new(&mapping.local);

        let metadata = fs::metadata(root).map_err(|error| {
            std::io::Error::other(format!(
                "Master '{}' mapping root '{}' is inaccessible: {}",
                master.id,
                root.display(),
                error
            ))
        })?;

        if !metadata.is_dir() {
            return Err(std::io::Error::other(format!(
                "Master '{}' mapping root '{}' is not a directory.",
                master.id,
                root.display()
            ))
            .into());
        }

        fs::read_dir(root).map_err(|error| {
            std::io::Error::other(format!(
                "Master '{}' mapping root '{}' cannot be read: {}",
                master.id,
                root.display(),
                error
            ))
        })?;
    }

    for item in &library.items {
        let jellyfin_path = Path::new(&item.path);

        let Some((mapping_index, source_path)) =
            master.resolve_local_path_with_mapping(jellyfin_path)
        else {
            let message = format!(
                "Jellyfin path '{}' has no matching master path mapping.",
                item.path
            );

            if !force {
                return Err(std::io::Error::other(message).into());
            }

            tracing::warn!("{message} Skipping because force was requested.");
            skipped += 1;
            continue;
        };

        let mapping_root = Path::new(&master.path_mappings[mapping_index].local);
        let relative_path = source_path.strip_prefix(mapping_root).map_err(|error| {
            std::io::Error::other(format!(
                "Jellyfin path '{}' resolves outside mapping root '{}': {}",
                item.path,
                mapping_root.display(),
                error
            ))
        })?;

        if master.is_excluded_path(relative_path) {
            continue;
        }

        let metadata = match fs::metadata(&source_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let message = format!(
                    "Jellyfin path '{}' maps to missing master path '{}'.",
                    item.path,
                    source_path.display()
                );

                if reject_missing {
                    return Err(std::io::Error::other(message).into());
                }

                tracing::warn!("{message} Skipping stale library entry.");
                skipped += 1;
                continue;
            }
            Err(error) => {
                let message = format!(
                    "Jellyfin path '{}' maps to inaccessible master path '{}': {}",
                    item.path,
                    source_path.display(),
                    error
                );

                if !force {
                    return Err(std::io::Error::other(message).into());
                }

                tracing::warn!("{message} Skipping because force was requested.");
                skipped += 1;
                continue;
            }
        };

        // Jellyfin may list directories, such as series and season entries.
        // They are not media files and should not count as inventory failures.
        if !metadata.is_file() {
            tracing::debug!(
                "Skipping Jellyfin path '{}' because '{}' is not a regular file.",
                item.path,
                source_path.display()
            );
            continue;
        }

        let modified = match metadata.modified() {
            Ok(modified) => modified,
            Err(error) => {
                let message = format!(
                    "Cannot read modification time for Jellyfin path '{}' at '{}': {}",
                    item.path,
                    source_path.display(),
                    error
                );

                if !force {
                    return Err(std::io::Error::other(message).into());
                }

                tracing::warn!("{message} Skipping because force was requested.");
                skipped += 1;
                continue;
            }
        };

        inventory.insert(
            item.path.clone(),
            MasterFileMetadata {
                size: metadata.len(),
                modified: Timestamp::try_from(modified)?,
            },
        );
    }

    if skipped > 0 {
        tracing::warn!(
            master_id = %master.id,
            skipped,
            inventoried = inventory.len(),
            "Master file inventory is incomplete."
        );
    }

    Ok(inventory)
}

pub fn save(
    base_dir: &Path,
    master_id: &str,
    library: &MediaLibrary,
    master_files: &std::collections::HashMap<String, MasterFileMetadata>,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = snapshot_path(base_dir, master_id);
    let snapshot = LibrarySnapshot {
        format_version: SNAPSHOT_FORMAT_VERSION,
        library_saved_at: Timestamp::now(),
        library: library.clone(),
        master_files: master_files.clone(),
        master_metadata_saved_at: Some(Timestamp::now()),
    };

    let json = serde_json::to_vec_pretty(&snapshot)?;
    write_snapshot_atomically(&path, &json)?;
    Ok(())
}
pub fn save_library_preserving_master_files(
    base_dir: &Path,
    master_id: &str,
    library: &MediaLibrary,
) -> Result<(), Box<dyn std::error::Error>> {
    let path = snapshot_path(base_dir, master_id);
    let previous = match fs::read(&path) {
        Ok(json) => {
            let snapshot: LibrarySnapshot = serde_json::from_slice(&json)?;
            if snapshot.format_version != SNAPSHOT_FORMAT_VERSION {
                return Err(format!(
                    "unsupported library snapshot format version {}",
                    snapshot.format_version
                )
                .into());
            }
            Some(snapshot)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };

    let (master_files, master_metadata_saved_at) = match previous {
        Some(snapshot) => (snapshot.master_files, snapshot.master_metadata_saved_at),
        None => (std::collections::HashMap::new(), None),
    };

    let snapshot = LibrarySnapshot {
        format_version: SNAPSHOT_FORMAT_VERSION,
        library_saved_at: Timestamp::now(),
        library: library.clone(),
        master_files,
        master_metadata_saved_at,
    };

    let json = serde_json::to_vec_pretty(&snapshot)?;
    write_snapshot_atomically(&path, &json)?;
    Ok(())
}
type SnapshotLoadResult = Result<
    (
        MediaLibrary,
        LibrarySnapshotMetadata,
        std::collections::HashMap<String, MasterFileMetadata>,
    ),
    Box<dyn std::error::Error>,
>;

pub fn load_with_metadata(base_dir: &Path, master_id: &str) -> SnapshotLoadResult {
    let path = snapshot_path(base_dir, master_id);
    let json = fs::read(&path)?;

    let snapshot: LibrarySnapshot = serde_json::from_slice(&json)?;

    if snapshot.format_version != SNAPSHOT_FORMAT_VERSION {
        return Err(format!(
            "unsupported library snapshot format version {}",
            snapshot.format_version
        )
        .into());
    }

    let metadata = LibrarySnapshotMetadata {
        library_saved_at: snapshot.library_saved_at,
        master_metadata_saved_at: snapshot.master_metadata_saved_at,
    };

    Ok((snapshot.library, metadata, snapshot.master_files))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jellyfin::{MediaItem, MediaType};

    #[test]
    fn snapshot_round_trip() {
        let base_dir = std::env::temp_dir().join(format!(
            "jellyfin-policy-cache-snapshot-test-{}",
            std::process::id()
        ));

        let library = MediaLibrary {
            items: vec![
                MediaItem {
                    id: "movie-1".to_string(),
                    item_type: MediaType::Movie,
                    name: "Test Movie".to_string(),
                    path: "/media/movies/test.mkv".to_string(),
                    size: Some(123456789),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: None,
                    series_name: None,
                    season_number: None,
                    episode_number: None,
                    runtime_ticks: Some(123456),
                    played: false,
                    play_count: 0,
                },
                MediaItem {
                    id: "episode-1".to_string(),
                    item_type: MediaType::Episode,
                    name: "Test Episode".to_string(),
                    path: "/media/show/s01e01.mkv".to_string(),
                    size: Some(987654321),
                    date_created: None,
                    date_last_content_added: None,
                    premiere_date: None,
                    series_id: Some("series-1".to_string()),
                    series_name: Some("Test Show".to_string()),
                    season_number: Some(1),
                    episode_number: Some(1),
                    runtime_ticks: Some(654321),
                    played: true,
                    play_count: 0,
                },
            ],
            next_up: vec![],
            currently_watching: Vec::new(),
        };

        let mut master_files = std::collections::HashMap::new();

        master_files.insert(
            "/media/test.mkv".to_string(),
            MasterFileMetadata {
                size: 123456789,
                modified: Timestamp::try_from(
                    std::time::SystemTime::UNIX_EPOCH
                        + std::time::Duration::from_secs(1_700_000_000),
                )
                .unwrap(),
            },
        );

        save(&base_dir, "test_master", &library, &master_files).unwrap();

        let (loaded, _, loaded_master_files) =
            load_with_metadata(&base_dir, "test_master").unwrap();

        assert_eq!(loaded.items.len(), 2);
        assert_eq!(loaded.next_up.len(), 0);

        assert_eq!(loaded.items[0].id, "movie-1");
        assert_eq!(loaded.items[0].name, "Test Movie");
        assert_eq!(loaded.items[0].size, Some(123456789));

        assert_eq!(loaded.items[1].id, "episode-1");
        assert_eq!(loaded.items[1].series_name.as_deref(), Some("Test Show"));
        assert_eq!(loaded.items[1].season_number, Some(1));
        assert_eq!(loaded.items[1].episode_number, Some(1));
        assert!(loaded.items[1].played);
        assert_eq!(loaded_master_files.len(), 1);

        let loaded_file = loaded_master_files.get("/media/test.mkv").unwrap();

        assert_eq!(loaded_file.size, 123456789);
        assert_eq!(
            loaded_file.modified,
            Timestamp::try_from(
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
            )
            .unwrap()
        );

        std::fs::remove_dir_all(base_dir).unwrap();
    }

    #[test]
    fn snapshot_rejects_unsupported_format_version() {
        let base_dir = std::env::temp_dir().join(format!(
            "jellyfin-policy-cache-snapshot-version-test-{}",
            std::process::id()
        ));

        std::fs::create_dir_all(&base_dir).unwrap();

        let path = snapshot_path(&base_dir, "test_master");

        let snapshot = serde_json::json!({
            "format_version": 999,
            "library_saved_at": Timestamp::now(),
            "library": {
                "items": [],
                "next_up": []
            }
        });

        std::fs::write(&path, serde_json::to_vec_pretty(&snapshot).unwrap()).unwrap();

        let result = load_with_metadata(&base_dir, "test_master");

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("unsupported library snapshot format version 999")
        );

        std::fs::remove_dir_all(base_dir).unwrap();
    }

    #[test]
    fn master_file_inventory_uses_filesystem_metadata() {
        use crate::config::{MasterConfig, PathMapping};
        use crate::jellyfin::{MediaItem, MediaLibrary, MediaType};
        use std::fs;
        use std::time::SystemTime;

        let temp_dir = tempfile::tempdir().unwrap();
        let media_dir = temp_dir.path().join("media");
        fs::create_dir_all(&media_dir).unwrap();

        let media_file = media_dir.join("movie.mkv");
        fs::write(&media_file, b"this is the real file content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "test_master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://127.0.0.1:8096".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![PathMapping {
                jellyfin: "/media".to_string(),
                local: media_dir.to_string_lossy().to_string(),
            }],
        };

        let library = MediaLibrary {
            items: vec![MediaItem {
                id: "movie-1".to_string(),
                item_type: MediaType::Movie,
                name: "Test Movie".to_string(),
                path: "/media/movie.mkv".to_string(),
                size: Some(999_999),
                date_created: None,
                date_last_content_added: None,
                premiere_date: None,
                series_id: None,
                series_name: None,
                season_number: None,
                episode_number: None,
                runtime_ticks: None,
                played: false,
                play_count: 0,
            }],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let inventory = build_master_file_inventory(&master, &library).unwrap();

        let metadata = fs::metadata(&media_file).unwrap();
        let recorded = inventory.get("/media/movie.mkv").unwrap();

        assert_eq!(recorded.size, metadata.len());
        assert_ne!(recorded.size, 999_999);

        let recorded_modified = recorded.modified;
        let actual_modified = Timestamp::try_from(metadata.modified().unwrap()).unwrap();

        assert_eq!(recorded_modified, actual_modified);

        // Sanity check that the recorded metadata corresponds to the actual file.
        assert!(metadata.modified().unwrap() >= SystemTime::UNIX_EPOCH);

        // A missing library file must not produce a successful replacement inventory.
        fs::remove_file(&media_file).unwrap();
        assert!(build_master_file_inventory_complete(&master, &library).is_err());
    }

    #[test]
    fn saving_library_preserves_master_inventory_and_timestamp() {
        let base_dir = tempfile::tempdir().unwrap();

        let original_library = MediaLibrary {
            items: Vec::new(),
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let mut master_files = std::collections::HashMap::new();
        master_files.insert(
            "/media/movie.mkv".to_string(),
            MasterFileMetadata {
                size: 1234,
                modified: Timestamp::now(),
            },
        );

        save(
            base_dir.path(),
            "test_master",
            &original_library,
            &master_files,
        )
        .unwrap();

        let (_, original_metadata, original_files) =
            load_with_metadata(base_dir.path(), "test_master").unwrap();

        assert_eq!(original_files.len(), master_files.len());

        for (path, expected) in &master_files {
            let actual = original_files
                .get(path)
                .expect("saved inventory entry should exist");

            assert_eq!(actual.size, expected.size);
            assert_eq!(actual.modified, expected.modified);
        }
        assert!(original_metadata.master_metadata_saved_at.is_some());

        let updated_library = MediaLibrary {
            items: vec![MediaItem {
                id: "new-movie".to_string(),
                item_type: MediaType::Movie,
                name: "New Movie".to_string(),
                path: "/media/new-movie.mkv".to_string(),
                size: Some(5678),
                date_created: None,
                date_last_content_added: None,
                premiere_date: None,
                series_id: None,
                series_name: None,
                season_number: None,
                episode_number: None,
                runtime_ticks: None,
                played: false,
                play_count: 0,
            }],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        save_library_preserving_master_files(base_dir.path(), "test_master", &updated_library)
            .unwrap();

        let (loaded_library, updated_metadata, updated_files) =
            load_with_metadata(base_dir.path(), "test_master").unwrap();

        assert_eq!(loaded_library.items.len(), 1);
        assert_eq!(loaded_library.items[0].id, "new-movie");
        assert_eq!(loaded_library.items[0].path, "/media/new-movie.mkv");
        assert!(loaded_library.next_up.is_empty());

        assert_eq!(updated_files.len(), original_files.len());

        for (path, original) in &original_files {
            let updated = updated_files
                .get(path)
                .expect("preserved inventory entry should exist");

            assert_eq!(updated.size, original.size);
            assert_eq!(updated.modified, original.modified);
        }

        assert_eq!(
            updated_metadata.master_metadata_saved_at,
            original_metadata.master_metadata_saved_at
        );
    }

    #[test]
    fn new_snapshot_directory_and_file_have_restrictive_modes() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let base_dir = temp.path().join("snapshots");
        let library = MediaLibrary {
            items: Vec::new(),
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        save(&base_dir, "test_master", &library, &Default::default()).unwrap();

        let file = snapshot_path(&base_dir, "test_master");
        assert_eq!(
            fs::metadata(&base_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn snapshot_save_preserves_existing_directory_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let base_dir = temp.path().join("snapshots");
        fs::create_dir(&base_dir).unwrap();
        fs::set_permissions(&base_dir, fs::Permissions::from_mode(0o750)).unwrap();

        let library = MediaLibrary {
            items: Vec::new(),
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };
        save(&base_dir, "test_master", &library, &Default::default()).unwrap();

        assert_eq!(
            fs::metadata(&base_dir).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_eq!(
            fs::metadata(snapshot_path(&base_dir, "test_master"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn snapshot_save_accepts_symlinked_directory() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("actual-snapshots");
        let alias = temp.path().join("snapshot-alias");
        fs::create_dir(&target).unwrap();
        symlink(&target, &alias).unwrap();

        let library = MediaLibrary {
            items: Vec::new(),
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };
        save(&alias, "test_master", &library, &Default::default()).unwrap();

        assert!(snapshot_path(&target, "test_master").is_file());
        assert!(
            fs::symlink_metadata(&alias)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
}
