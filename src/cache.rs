use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::debug;

use crate::config::CacheConfig;

static NEXT_TEMP_COPY_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

const MODIFIED_TIME_TOLERANCE: std::time::Duration = std::time::Duration::from_secs(2);

pub fn modified_times_match(
    actual: std::time::SystemTime,
    expected: std::time::SystemTime,
) -> bool {
    let difference = if actual >= expected {
        actual.duration_since(expected)
    } else {
        expected.duration_since(actual)
    };

    difference.is_ok_and(|difference| difference <= MODIFIED_TIME_TOLERANCE)
}

pub fn modified_times_match_timestamp(
    actual: std::time::SystemTime,
    expected: jiff::Timestamp,
) -> bool {
    std::time::SystemTime::try_from(expected)
        .is_ok_and(|expected| modified_times_match(actual, expected))
}

#[derive(Debug, Clone)]
pub struct CachedFile {
    pub master_id: String,
    pub relative_path: PathBuf,
    pub size: u64,
    pub modified: std::time::SystemTime,
}

#[derive(Debug, Clone, Default)]
pub struct CacheValidationReport {
    pub checked_at: Option<jiff::Timestamp>,
    pub files_checked: usize,
    pub valid_files: usize,
    pub invalid_files: usize,
    pub missing_files: usize,
    pub size_mismatches: usize,
    pub modified_mismatches: usize,
    pub unreadable_files: usize,
    pub permission_errors: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheFileState {
    Valid,
    Missing,
    Stale,
}

#[derive(Clone)]
pub struct CacheStore {
    pub path: PathBuf,
}

pub(crate) fn create_temporary_copy(destination: &Path) -> std::io::Result<(PathBuf, File)> {
    loop {
        let filename = destination
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("cache-file"))
            .to_string_lossy();

        let id = NEXT_TEMP_COPY_ID.fetch_add(1, Ordering::Relaxed);
        let temporary =
            destination.with_file_name(format!(".{filename}.{}.{}.jpcopy", std::process::id(), id));

        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
        {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

fn is_temporary_copy_name(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };

    let Some(stem) = name
        .strip_prefix('.')
        .and_then(|name| name.strip_suffix(".jpcopy"))
    else {
        return false;
    };

    let Some((prefix, id)) = stem.rsplit_once('.') else {
        return false;
    };

    let Some((original_name, pid)) = prefix.rsplit_once('.') else {
        return false;
    };

    !original_name.is_empty()
        && !pid.is_empty()
        && !id.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && id.bytes().all(|b| b.is_ascii_digit())
}

impl CacheStore {
    pub fn new(config: &CacheConfig) -> Self {
        Self {
            path: PathBuf::from(&config.path),
        }
    }

    pub fn file_count(&self) -> std::io::Result<usize> {
        Ok(self.cached_files()?.len())
    }

    /// Measures total bytes and cached file count in one directory traversal.
    /// Temporary-copy files contribute to size but are excluded from the count.
    pub fn size_and_file_count(&self) -> std::io::Result<(u64, usize)> {
        fn scan(
            root: &Path,
            current: &Path,
            total_size: &mut u64,
            file_count: &mut usize,
        ) -> std::io::Result<()> {
            let entries = match fs::read_dir(current) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    debug!(
                        "Cache statistics directory disappeared: {}",
                        current.display()
                    );
                    return Ok(());
                }
                Err(error) => return Err(error),
            };

            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        debug!(
                            "Cache statistics entry disappeared under '{}'",
                            current.display()
                        );
                        continue;
                    }
                    Err(error) => return Err(error),
                };

                let path = entry.path();
                let temporary = path.file_name().is_some_and(is_temporary_copy_name);

                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        debug!("Cache statistics entry disappeared: {}", path.display());
                        continue;
                    }
                    Err(error) => return Err(error),
                };

                if metadata.is_dir() {
                    scan(root, &path, total_size, file_count)?;
                } else if metadata.is_file() {
                    *total_size = total_size
                        .checked_add(metadata.len())
                        .ok_or_else(|| std::io::Error::other("cache size overflow"))?;

                    if !temporary {
                        let relative = path.strip_prefix(root).map_err(|_| {
                            std::io::Error::other("cache file is outside cache root")
                        })?;

                        let mut components = relative.components();
                        if matches!(components.next(), Some(std::path::Component::Normal(_))) {
                            *file_count += 1;
                        }
                    }
                }
            }

            Ok(())
        }

        let mut total_size = 0;
        let mut file_count = 0;

        if self.path.exists() {
            scan(&self.path, &self.path, &mut total_size, &mut file_count)?;
        }

        Ok((total_size, file_count))
    }

    pub fn filesystem_stat(&self) -> std::io::Result<libc::statvfs> {
        let path =
            std::ffi::CString::new(self.path.to_string_lossy().as_bytes()).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "cache path contains NUL byte",
                )
            })?;

        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();

        let result = unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) };

        if result != 0 {
            return Err(std::io::Error::last_os_error());
        }

        Ok(unsafe { stat.assume_init() })
    }
    pub fn filesystem_free_space(&self) -> std::io::Result<u64> {
        let stat = self.filesystem_stat()?;

        Ok(stat.f_bavail * stat.f_frsize)
    }
    pub fn cleanup_temporary_copies(&self) -> std::io::Result<usize> {
        fn clean_directory(directory: &Path) -> std::io::Result<usize> {
            let mut removed = 0;

            for entry in std::fs::read_dir(directory)? {
                let entry = entry?;
                let file_type = entry.file_type()?;
                let path = entry.path();

                if file_type.is_dir() {
                    removed += clean_directory(&path)?;
                } else if file_type.is_file()
                    && path.file_name().is_some_and(is_temporary_copy_name)
                {
                    std::fs::remove_file(&path)?;
                    removed += 1;
                }
            }

            Ok(removed)
        }

        if !self.path.exists() {
            return Ok(0);
        }

        clean_directory(&self.path)
    }
    pub fn cached_files(&self) -> std::io::Result<Vec<CachedFile>> {
        fn collect_files(
            root: &Path,
            current: &Path,
            files: &mut Vec<CachedFile>,
        ) -> std::io::Result<()> {
            let entries = match fs::read_dir(current) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    debug!(
                        "Cache inventory directory disappeared: {}",
                        current.display()
                    );
                    return Ok(());
                }
                Err(error) => return Err(error),
            };

            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        debug!(
                            "Cache inventory entry disappeared under '{}'",
                            current.display()
                        );
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let path = entry.path();

                if path.file_name().is_some_and(is_temporary_copy_name) {
                    continue;
                }

                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        debug!("Cache inventory file disappeared: {}", path.display());
                        continue;
                    }
                    Err(error) => return Err(error),
                };

                if metadata.is_dir() {
                    collect_files(root, &path, files)?;
                } else if metadata.is_file() {
                    let relative = path
                        .strip_prefix(root)
                        .map_err(|_| std::io::Error::other("cache file is outside cache root"))?
                        .to_path_buf();

                    let mut components = relative.components();

                    let master_id = match components.next() {
                        Some(std::path::Component::Normal(value)) => {
                            value.to_string_lossy().into_owned()
                        }
                        _ => {
                            continue;
                        }
                    };

                    let relative_path = components.collect::<PathBuf>();
                    let modified = metadata.modified()?;

                    files.push(CachedFile {
                        master_id,
                        relative_path,
                        size: metadata.len(),
                        modified,
                    });
                }
            }

            Ok(())
        }

        let mut files = Vec::new();

        if self.path.exists() {
            collect_files(&self.path, &self.path, &mut files)?;
        }

        Ok(files)
    }
    pub fn cached_file_map(
        &self,
    ) -> std::io::Result<std::collections::HashMap<(String, PathBuf), CachedFile>> {
        let mut files = std::collections::HashMap::new();

        for file in self.cached_files()? {
            files.insert((file.master_id.clone(), file.relative_path.clone()), file);
        }

        Ok(files)
    }
    pub fn file_state(
        &self,
        master: &crate::config::MasterConfig,
        relative_path: &Path,
        expected: &crate::library_snapshot::MasterFileMetadata,
    ) -> std::io::Result<CacheFileState> {
        let cache_path = self.path_for(&master.id, relative_path);

        let metadata = match fs::metadata(&cache_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CacheFileState::Missing);
            }
            Err(error) => return Err(error),
        };

        if !metadata.is_file() {
            return Ok(CacheFileState::Stale);
        }

        if metadata.len() != expected.size {
            return Ok(CacheFileState::Stale);
        }

        let actual_modified = metadata.modified()?;

        if !modified_times_match_timestamp(actual_modified, expected.modified) {
            return Ok(CacheFileState::Stale);
        }

        Ok(CacheFileState::Valid)
    }
    pub fn validate(
        &self,
        master: &crate::config::MasterConfig,
        master_files: &std::collections::HashMap<
            String,
            crate::library_snapshot::MasterFileMetadata,
        >,
    ) -> std::io::Result<CacheValidationReport> {
        use std::fs::File;
        use std::io::Read;

        let validation_start = std::time::Instant::now();

        let mut report = CacheValidationReport {
            checked_at: Some(jiff::Timestamp::now()),
            ..Default::default()
        };

        let mut master_files_by_relative_path = std::collections::HashMap::new();

        for (jellyfin_path, expected) in master_files {
            let path = std::path::Path::new(jellyfin_path);

            if let Some(relative) = master.cache_relative_path(path) {
                master_files_by_relative_path
                    .entry(relative)
                    .or_insert(expected);
            }
        }

        for cached_file in self.cached_files()? {
            if cached_file.master_id != master.id {
                continue;
            }

            let cache_path = self.path_for(&cached_file.master_id, &cached_file.relative_path);

            report.files_checked += 1;

            let expected = master_files_by_relative_path
                .get(&cached_file.relative_path)
                .copied();

            let Some(expected) = expected else {
                report.missing_files += 1;
                report.invalid_files += 1;

                tracing::warn!(
                    "Cache validation: cached file '{}' has no corresponding master file.",
                    cache_path.display()
                );

                continue;
            };

            let metadata = match fs::metadata(&cache_path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    report.invalid_files += 1;

                    if error.kind() == std::io::ErrorKind::PermissionDenied {
                        report.permission_errors += 1;
                    }

                    tracing::warn!(
                        "Cache validation: unable to stat '{}': {}",
                        cache_path.display(),
                        error
                    );

                    continue;
                }
            };

            if !metadata.is_file() {
                report.invalid_files += 1;

                tracing::warn!(
                    "Cache validation: '{}' is not a regular file.",
                    cache_path.display()
                );

                continue;
            }

            let mut valid = true;

            if metadata.len() != expected.size {
                report.size_mismatches += 1;
                valid = false;

                tracing::warn!(
                    "Cache validation: size mismatch for '{}': expected {}, found {}.",
                    cache_path.display(),
                    expected.size,
                    metadata.len()
                );
            }

            match metadata.modified() {
                Ok(actual_modified) => {
                    if !modified_times_match_timestamp(actual_modified, expected.modified) {
                        report.modified_mismatches += 1;
                        valid = false;

                        let actual_modified = jiff::Timestamp::try_from(actual_modified)
                            .map(|timestamp| timestamp.to_string())
                            .unwrap_or_else(|_| format!("{actual_modified:?}"));

                        tracing::warn!(
                            "Cache validation: modified time mismatch for '{}': expected {}, found {}.",
                            cache_path.display(),
                            expected.modified,
                            actual_modified
                        );
                    }
                }
                Err(error) => {
                    report.modified_mismatches += 1;
                    valid = false;

                    tracing::warn!(
                        "Cache validation: unable to read modified time for '{}': {}",
                        cache_path.display(),
                        error
                    );
                }
            }

            match File::open(&cache_path) {
                Ok(mut file) => {
                    let mut buffer = [0u8; 1];

                    if let Err(error) = file.read(&mut buffer) {
                        report.unreadable_files += 1;
                        valid = false;

                        tracing::warn!(
                            "Cache validation: unable to read '{}': {}",
                            cache_path.display(),
                            error
                        );
                    }
                }
                Err(error) => {
                    report.permission_errors += 1;
                    valid = false;

                    tracing::warn!(
                        "Cache validation: unable to open '{}': {}",
                        cache_path.display(),
                        error
                    );
                }
            }

            if valid {
                report.valid_files += 1;
            } else {
                report.invalid_files += 1;
            }
        }

        tracing::info!(
            "Cache validation complete: {} checked, {} valid, {} invalid \
         ({} missing, {} size mismatches, {} modified mismatches, \
         {} unreadable, {} permission errors), elapsed {:.3}s.",
            report.files_checked,
            report.valid_files,
            report.invalid_files,
            report.missing_files,
            report.size_mismatches,
            report.modified_mismatches,
            report.unreadable_files,
            report.permission_errors,
            validation_start.elapsed().as_secs_f64(),
        );

        Ok(report)
    }

    pub fn ensure_exists(&self) -> std::io::Result<()> {
        match fs::symlink_metadata(&self.path) {
            Ok(metadata) => {
                let target_metadata = if metadata.file_type().is_symlink() {
                    fs::metadata(&self.path)?
                } else {
                    metadata
                };

                if !target_metadata.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        format!("cache root '{}' is not a directory", self.path.display()),
                    ));
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = self.path.parent() {
                    fs::create_dir_all(parent)?;
                }

                match fs::DirBuilder::new().mode(0o700).create(&self.path) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        self.ensure_exists()
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    pub fn validate_write_access(&self) -> std::io::Result<()> {
        self.ensure_exists()?;

        let (temporary, mut file) = loop {
            let id = NEXT_TEMP_COPY_ID.fetch_add(1, Ordering::Relaxed);
            let temporary = self.path.join(format!(
                ".jpcache-write-check.{}.{}.tmp",
                std::process::id(),
                id
            ));

            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
            {
                Ok(file) => break (temporary, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    continue;
                }
                Err(error) => return Err(error),
            }
        };

        use std::io::Write;
        let result = file.write_all(b"jpcache-write-check");
        drop(file);

        let cleanup_result = std::fs::remove_file(&temporary);

        result.and(cleanup_result)
    }

    pub fn contains(&self, master_id: &str, relative_path: &std::path::Path) -> bool {
        self.path_for(master_id, relative_path).is_file()
    }

    pub fn path_for(&self, master_id: &str, relative_path: &std::path::Path) -> PathBuf {
        let relative_path = relative_path.strip_prefix("/").unwrap_or(relative_path);

        self.path.join(master_id).join(relative_path)
    }

    pub fn ensure_parent(
        &self,
        master_id: &str,
        relative_path: &std::path::Path,
    ) -> std::io::Result<()> {
        let destination = self.path_for(master_id, relative_path);
        ensure_cache_parent_directories(&self.path, &destination, true)
    }

    pub fn copy_in_cancellable(
        &self,
        master_id: &str,
        source: &std::path::Path,
        relative_path: &std::path::Path,
        io_stats: &crate::io_stats::SharedIoStats,
        shutdown_requested: Option<&AtomicBool>,
    ) -> std::io::Result<(u64, std::time::Duration)> {
        self.ensure_parent(master_id, relative_path)?;

        let destination = self.path_for(master_id, relative_path);

        debug!("  Source:      {}", source.display());
        debug!("  Destination: {}", destination.display());

        let start = std::time::Instant::now();
        let _active_io = crate::io_stats::ActiveIoGuard::new(
            io_stats.clone(),
            crate::io_stats::ActiveIoKind::Copy,
        );

        let (temporary, temporary_file) = create_temporary_copy(&destination)?;

        let result = (|| {
            if shutdown_requested.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cache copy cancelled by shutdown",
                ));
            }

            let source_file = File::open(source)?;
            let source_metadata = source_file.metadata()?;
            let expected_size = source_metadata.len();
            let source_modified = source_metadata.modified()?;
            let mut reader = std::io::BufReader::new(source_file);
            let mut writer = std::io::BufWriter::new(temporary_file);
            let mut buffer = vec![0u8; 1024 * 1024];
            let mut bytes = 0u64;

            loop {
                if shutdown_requested.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "cache copy cancelled by shutdown",
                    ));
                }

                let count = reader.read(&mut buffer)?;
                if count == 0 {
                    break;
                }

                writer.write_all(&buffer[..count])?;
                bytes += count as u64;
            }

            writer.flush()?;
            let temporary_file = writer.into_inner().map_err(|error| error.into_error())?;

            if bytes != expected_size {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!(
                        "cache copy size mismatch for '{}': expected {} bytes, copied {} bytes",
                        source.display(),
                        expected_size,
                        bytes
                    ),
                ));
            }

            std::fs::File::open(&temporary)?
                .set_times(std::fs::FileTimes::new().set_modified(source_modified))?;

            temporary_file.sync_all()?;
            drop(temporary_file);

            if shutdown_requested.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "cache copy cancelled by shutdown",
                ));
            }

            fs::rename(&temporary, &destination)?;

            let destination_parent = destination.parent().unwrap_or_else(|| Path::new("."));
            File::open(destination_parent)?.sync_all()?;

            Ok(bytes)
        })();

        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }

        let elapsed = start.elapsed();

        match result {
            Ok(bytes) => {
                let throughput = if elapsed.is_zero() {
                    0.0
                } else {
                    bytes as f64 / elapsed.as_secs_f64()
                };

                debug!(
                    "  Copy completed: {} bytes in {:?} ({:.2} MiB/s)",
                    bytes,
                    elapsed,
                    throughput / (1024.0 * 1024.0)
                );

                let mut stats = io_stats.lock().expect("I/O stats mutex poisoned");
                stats.files_copied += 1;
                stats.bytes_copied += bytes;
                stats.copy_time += elapsed;

                Ok((bytes, elapsed))
            }
            Err(error) => {
                let mut stats = io_stats.lock().expect("I/O stats mutex poisoned");
                stats.copy_errors += 1;
                Err(error)
            }
        }
    }

    pub fn remove(&self, master_id: &str, relative_path: &std::path::Path) -> std::io::Result<()> {
        let path = self.path_for(master_id, relative_path);
        fs::remove_file(path)
    }

    pub fn total_size(&self) -> std::io::Result<u64> {
        fn directory_size(path: &Path) -> std::io::Result<u64> {
            let mut total = 0;

            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let metadata = entry.metadata()?;

                if metadata.is_dir() {
                    total += directory_size(&entry.path())?;
                } else if metadata.is_file() {
                    total += metadata.len();
                }
            }

            Ok(total)
        }

        directory_size(&self.path)
    }
    pub fn evict(&self, master_id: &str, relative_path: &std::path::Path) -> std::io::Result<()> {
        let path = self.path_for(master_id, relative_path);
        ensure_cache_parent_directories(&self.path, &path, false)?;

        self.remove(master_id, relative_path)?;

        if let Some(parent) = path.parent() {
            prune_empty_parent_directories(&self.path, parent);
        }

        Ok(())
    }
}
fn ensure_cache_parent_directories(
    cache_root: &Path,
    target: &Path,
    create_missing: bool,
) -> std::io::Result<()> {
    let relative = target.strip_prefix(cache_root).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cache target is outside the cache root",
        )
    })?;

    let physical_root = cache_root.canonicalize()?;
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    let mut current = physical_root;

    for component in parent.components() {
        match component {
            std::path::Component::Normal(name) => current.push(name),
            std::path::Component::CurDir => continue,
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "cache target contains an invalid parent component",
                ));
            }
        }

        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing to traverse symlinked cache directory '{}'",
                        current.display()
                    ),
                ));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    format!("cache parent '{}' is not a directory", current.display()),
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && create_missing => {
                match fs::DirBuilder::new().mode(0o700).create(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }

                let metadata = fs::symlink_metadata(&current)?;
                if metadata.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "refusing to traverse symlinked cache directory '{}'",
                            current.display()
                        ),
                    ));
                }
                if !metadata.is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        format!("cache parent '{}' is not a directory", current.display()),
                    ));
                }
            }
            Err(error) => return Err(error),
        }
    }

    Ok(())
}
pub(crate) fn prune_empty_parent_directories(cache_root: &Path, parent: &Path) {
    let Ok(root) = fs::canonicalize(cache_root) else {
        return;
    };

    let mut current = parent.to_path_buf();

    while let Ok(metadata) = fs::symlink_metadata(&current) {
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            break;
        }

        let Ok(canonical) = fs::canonicalize(&current) else {
            break;
        };

        if canonical == root || !canonical.starts_with(&root) {
            break;
        }

        let Ok(mut entries) = fs::read_dir(&current) else {
            break;
        };

        if entries.next().is_some() {
            break;
        }

        if fs::remove_dir(&current).is_err() {
            break;
        }

        let Some(parent) = current.parent() else {
            break;
        };
        current = parent.to_path_buf();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;

    fn test_cache() -> (tempfile::TempDir, CacheStore, crate::config::MasterConfig) {
        let temp = tempfile::tempdir().unwrap();

        let config = crate::config::CacheConfig {
            id: "test-cache".to_string(),
            path: temp.path().to_string_lossy().into_owned(),
            limits: None,

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&config);

        let master = crate::config::MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://localhost:8096".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: Vec::new(),
        };

        (temp, cache, master)
    }

    #[test]
    fn size_and_file_count_scans_once_with_temporary_copy_rules() {
        let (temp, cache, _master) = test_cache();
        let master_dir = temp.path().join("master");

        fs::create_dir_all(&master_dir).unwrap();
        fs::write(master_dir.join("movie.mkv"), b"12345").unwrap();
        fs::write(master_dir.join("Movie.jpcopy"), b"12").unwrap();
        fs::write(master_dir.join(".Movie.mkv.1234.0.jpcopy"), b"1234").unwrap();

        assert_eq!(cache.size_and_file_count().unwrap(), (11, 2));
    }

    #[test]
    fn file_state_reports_missing() {
        let (_temp, cache, master) = test_cache();

        let expected = crate::library_snapshot::MasterFileMetadata {
            size: 5,
            modified: Timestamp::now(),
        };

        let state = cache
            .file_state(&master, Path::new("movie.mkv"), &expected)
            .unwrap();

        assert_eq!(state, CacheFileState::Missing);
    }

    #[test]
    fn file_state_reports_valid() {
        let (temp, cache, master) = test_cache();

        let relative_path = Path::new("movie.mkv");
        let cache_path = temp.path().join("master").join(relative_path);

        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(&cache_path, b"12345").unwrap();

        let modified = fs::metadata(&cache_path).unwrap().modified().unwrap();
        let modified = Timestamp::try_from(modified).unwrap();

        let expected = crate::library_snapshot::MasterFileMetadata { size: 5, modified };

        let state = cache.file_state(&master, relative_path, &expected).unwrap();

        assert_eq!(state, CacheFileState::Valid);
    }

    #[test]
    fn file_state_reports_stale_when_size_differs() {
        let (temp, cache, master) = test_cache();

        let relative_path = Path::new("movie.mkv");
        let cache_path = temp.path().join("master").join(relative_path);

        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(&cache_path, b"12345").unwrap();

        let modified = fs::metadata(&cache_path).unwrap().modified().unwrap();
        let modified = Timestamp::try_from(modified).unwrap();

        let expected = crate::library_snapshot::MasterFileMetadata { size: 99, modified };

        let state = cache.file_state(&master, relative_path, &expected).unwrap();

        assert_eq!(state, CacheFileState::Stale);
    }
    #[test]
    fn file_state_reports_stale_when_modified_differs() {
        let (temp, cache, master) = test_cache();

        let relative_path = Path::new("movie.mkv");
        let cache_path = temp.path().join("master").join(relative_path);

        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(&cache_path, b"12345").unwrap();

        let cache_modified = fs::metadata(&cache_path).unwrap().modified().unwrap();
        let cache_modified = Timestamp::try_from(cache_modified).unwrap();

        let expected = crate::library_snapshot::MasterFileMetadata {
            size: 5,
            modified: cache_modified + jiff::SignedDuration::from_secs(3),
        };

        let state = cache.file_state(&master, relative_path, &expected).unwrap();

        assert_eq!(state, CacheFileState::Stale);
    }

    #[test]
    fn file_state_treats_small_modified_time_difference_as_valid() {
        let (temp, cache, master) = test_cache();

        let relative_path = Path::new("movie.mkv");
        let cache_path = temp.path().join("master").join(relative_path);

        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(&cache_path, b"12345").unwrap();

        let cache_modified = fs::metadata(&cache_path).unwrap().modified().unwrap();
        let cache_modified = Timestamp::try_from(cache_modified).unwrap();

        let expected = crate::library_snapshot::MasterFileMetadata {
            size: 5,
            modified: cache_modified + jiff::SignedDuration::from_secs(1),
        };

        let state = cache.file_state(&master, relative_path, &expected).unwrap();

        assert_eq!(state, CacheFileState::Valid);
    }

    #[test]
    fn cached_file_map_indexes_cached_files() {
        let (temp, cache, _master) = test_cache();

        let path = temp.path().join("master").join("movie.mkv");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"12345").unwrap();

        let files = cache.cached_file_map().unwrap();

        let file = files
            .get(&("master".to_string(), PathBuf::from("movie.mkv")))
            .unwrap();

        assert_eq!(file.size, 5);
    }

    #[test]
    fn validate_reports_valid_and_missing_cached_files() {
        let (temp, cache, mut master) = test_cache();

        master.path_mappings = vec![crate::config::PathMapping {
            jellyfin: "/media".to_string(),
            local: "/tmp/media".to_string(),
        }];

        let valid_relative_path = Path::new("media/movie.mkv");
        let valid_cache_path = temp.path().join("master").join(valid_relative_path);

        fs::create_dir_all(valid_cache_path.parent().unwrap()).unwrap();
        fs::write(&valid_cache_path, b"12345").unwrap();

        let valid_modified = fs::metadata(&valid_cache_path).unwrap().modified().unwrap();
        let valid_modified = Timestamp::try_from(valid_modified).unwrap();

        let missing_master_relative_path = Path::new("media/missing.mkv");
        let missing_master_cache_path = temp
            .path()
            .join("master")
            .join(missing_master_relative_path);

        fs::write(&missing_master_cache_path, b"67890").unwrap();

        let mut master_files = std::collections::HashMap::new();

        master_files.insert(
            "/media/movie.mkv".to_string(),
            crate::library_snapshot::MasterFileMetadata {
                size: 5,
                modified: valid_modified,
            },
        );

        let report = cache.validate(&master, &master_files).unwrap();

        assert_eq!(report.files_checked, 2);
        assert_eq!(report.valid_files, 1);
        assert_eq!(report.invalid_files, 1);
        assert_eq!(report.missing_files, 1);
        assert_eq!(report.size_mismatches, 0);
        assert_eq!(report.modified_mismatches, 0);
        assert_eq!(report.unreadable_files, 0);
        assert_eq!(report.permission_errors, 0);
    }

    #[test]
    fn cancelled_copy_preserves_existing_cache_and_cleans_temporary_file() {
        let (temp, cache, _master) = test_cache();

        let source_dir = tempfile::tempdir().unwrap();
        let source = source_dir.path().join("source.mkv");
        let relative_path = Path::new("movie.mkv");
        let destination = temp.path().join("master").join(relative_path);

        fs::write(&source, b"new content").unwrap();
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(&destination, b"old content").unwrap();

        let shutdown = AtomicBool::new(true);
        let io_stats = crate::io_stats::SharedIoStats::default();

        let result =
            cache.copy_in_cancellable("master", &source, relative_path, &io_stats, Some(&shutdown));

        assert!(result.is_err());
        assert_eq!(fs::read(&destination).unwrap(), b"old content");

        let files = cache.cached_files().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].relative_path, relative_path);

        let leftovers: Vec<_> = fs::read_dir(destination.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".jpcopy"))
            .collect();

        assert!(leftovers.is_empty());
    }

    #[test]
    fn evict_prunes_empty_parent_directories_but_preserves_cache_root() {
        let (temp, cache, _master) = test_cache();
        let relative_path = Path::new("nested/deeper/movie.mkv");
        let file = cache.path_for("master", relative_path);

        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"movie").unwrap();

        cache.evict("master", relative_path).unwrap();

        assert!(!file.exists());
        assert!(!temp.path().join("master/nested/deeper").exists());
        assert!(!temp.path().join("master/nested").exists());
        assert!(temp.path().exists());
    }

    #[test]
    fn evict_stops_pruning_at_nonempty_parent() {
        let (_temp, cache, _master) = test_cache();
        let directory = cache.path.join("master/nested");
        let file = directory.join("movie.mkv");
        let sibling = directory.join("keep.txt");

        fs::create_dir_all(&directory).unwrap();
        fs::write(&file, b"movie").unwrap();
        fs::write(&sibling, b"keep").unwrap();

        cache
            .evict("master", Path::new("nested/movie.mkv"))
            .unwrap();

        assert!(!file.exists());
        assert!(sibling.exists());
        assert!(directory.exists());
        assert!(cache.path.join("master").exists());
    }

    #[test]
    fn evict_failure_leaves_parent_directories_untouched() {
        let (_temp, cache, _master) = test_cache();
        let directory = cache.path.join("master/nested");

        fs::create_dir_all(&directory).unwrap();

        let result = cache.evict("master", Path::new("nested/missing.mkv"));

        assert!(result.is_err());
        assert!(directory.exists());
        assert!(cache.path.join("master").exists());
    }

    #[test]
    fn cleanup_temporary_copies_removes_only_generated_files() {
        let (temp, cache, _master) = test_cache();

        let directory = temp.path().join("master");
        fs::create_dir_all(&directory).unwrap();

        let abandoned = directory.join(".Movie.mkv.1234.0.jpcopy");
        let legitimate = directory.join("Movie.jpcopy");

        fs::write(&abandoned, b"partial copy").unwrap();
        fs::write(&legitimate, b"real media").unwrap();

        let removed = cache.cleanup_temporary_copies().unwrap();

        assert_eq!(removed, 1);
        assert!(!abandoned.exists());
        assert_eq!(fs::read(&legitimate).unwrap(), b"real media");

        let files = cache.cached_files().unwrap();
        assert!(
            files
                .iter()
                .any(|file| file.relative_path.ends_with("Movie.jpcopy"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn evict_refuses_symlinked_parent_without_deleting_outside_file() {
        use std::os::unix::fs::symlink;

        let (temp, cache, _master) = test_cache();
        let outside = temp.path().join("outside");
        let outside_file = outside.join("movie.mkv");
        let master_dir = cache.path.join("master");

        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&master_dir).unwrap();
        fs::write(&outside_file, b"movie").unwrap();
        symlink(&outside, master_dir.join("linked")).unwrap();

        let result = cache.evict("master", Path::new("linked/movie.mkv"));

        assert!(
            result.is_err(),
            "eviction must refuse to traverse a symlinked parent"
        );
        assert_eq!(
            fs::read(&outside_file).unwrap(),
            b"movie",
            "the file outside the cache root must remain untouched"
        );
        assert!(
            master_dir
                .join("linked")
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink itself must remain untouched"
        );
    }
}
