use crate::{
    cache::CacheStore,
    config::{AccessPolicy, MasterConfig},
    namespace_snapshot::{EntryKind, NamespaceSnapshot},
    selection::SelectedMedia,
};
use fuser::{FileAttr, FileType, Filesystem, INodeNo, Request};
use std::{
    collections::HashMap,
    ffi::OsStr,
    path::PathBuf,
    sync::{Arc, RwLock},
};
use tracing::debug;

thread_local! {
    static FUSE_READ_BUFFER: std::cell::RefCell<Vec<u8>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

const READ_ERROR_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Default)]
struct ReadErrorLogState {
    last_logged: Option<std::time::Instant>,
    suppressed: u64,
}

impl ReadErrorLogState {
    fn record_failure_at(&mut self, now: std::time::Instant) -> Option<u64> {
        let should_log = self
            .last_logged
            .is_none_or(|last| now.saturating_duration_since(last) >= READ_ERROR_LOG_INTERVAL);

        if should_log {
            self.last_logged = Some(now);
            Some(std::mem::take(&mut self.suppressed))
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
            None
        }
    }
}

#[derive(Debug, Clone)]
struct VirtualNode {
    ino: INodeNo,
    parent: INodeNo,
    name: String,
    mapping_index: usize,
    relative_path: PathBuf,
    attr: FileAttr,
    cache_relative_path: Option<PathBuf>,
}

fn read_lock<'a, T>(lock: &'a RwLock<T>, name: &'static str) -> std::sync::RwLockReadGuard<'a, T> {
    lock.read().unwrap_or_else(|poisoned| {
        tracing::error!("Recovering poisoned read lock: {}", name);
        poisoned.into_inner()
    })
}

fn write_lock<'a, T>(
    lock: &'a RwLock<T>,
    name: &'static str,
) -> std::sync::RwLockWriteGuard<'a, T> {
    lock.write().unwrap_or_else(|poisoned| {
        tracing::error!("Recovering poisoned write lock: {}", name);
        poisoned.into_inner()
    })
}

fn mutex_lock<'a, T>(
    lock: &'a std::sync::Mutex<T>,
    name: &'static str,
) -> std::sync::MutexGuard<'a, T> {
    lock.lock().unwrap_or_else(|poisoned| {
        tracing::error!("Recovering poisoned mutex: {}", name);
        poisoned.into_inner()
    })
}

struct Namespace {
    nodes: HashMap<INodeNo, VirtualNode>,
    entries: HashMap<(INodeNo, String), INodeNo>,
    children: HashMap<INodeNo, Vec<INodeNo>>,
    path_to_inode: HashMap<std::path::PathBuf, INodeNo>,
    next_inode: u64,
}

pub struct ViewFilesystemOptions {
    pub read_refresh_tx: tokio::sync::watch::Sender<Option<std::time::Instant>>,
    pub read_completion_threshold: u64,
    pub io_stats: crate::io_stats::SharedIoStats,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Clone)]
pub struct ViewFilesystem {
    master: Arc<RwLock<Arc<MasterConfig>>>,
    access: Arc<RwLock<AccessPolicy>>,
    cache: Option<CacheStore>,
    cache_stores: Arc<RwLock<Vec<CacheStore>>>,
    namespace: Arc<RwLock<Namespace>>,
    // Serialize namespace builders without holding reader-visible locks while
    // filesystem metadata is gathered.
    namespace_build_lock: Arc<std::sync::Mutex<()>>,
    open_files: Arc<RwLock<HashMap<fuser::FileHandle, OpenFile>>>,
    staging: Arc<RwLock<Option<Arc<crate::staging::StagingCache>>>>,
    auto_refresh_callback: Arc<RwLock<Option<crate::staging::AutoRefreshCallback>>>,
    next_file_handle: Arc<std::sync::atomic::AtomicU64>,
    read_refresh_tx: tokio::sync::watch::Sender<Option<std::time::Instant>>,
    read_completion_threshold: u64,
    read_trigger_enabled: Arc<std::sync::atomic::AtomicBool>,
    mount_playback_gate: Arc<RwLock<Option<Arc<crate::playback_gate::MountPlaybackGate>>>>,
    io_stats: crate::io_stats::SharedIoStats,
    read_error_log: Arc<std::sync::Mutex<ReadErrorLogState>>,
    uid: u32,
    gid: u32,
    availability: Option<(
        std::sync::Arc<crate::master_availability::MasterAvailabilityManager>,
        tokio::runtime::Handle,
    )>,
}

impl ViewFilesystem {
    pub fn set_access_policy(&self, policy: AccessPolicy) {
        *write_lock(&self.access, "ViewFilesystem.access") = policy;
    }

    pub fn access_policy(&self) -> AccessPolicy {
        read_lock(&self.access, "ViewFilesystem.access").clone()
    }

    fn request_allowed(&self, req: &Request) -> bool {
        req.uid()
            .is_some_and(|uid| read_lock(&self.access, "ViewFilesystem.access").allows_uid(uid))
    }

    pub fn set_availability_manager(
        &mut self,
        manager: std::sync::Arc<crate::master_availability::MasterAvailabilityManager>,
        runtime: tokio::runtime::Handle,
    ) {
        self.availability = Some((manager, runtime));
    }

    pub fn set_mount_playback_gate(&self, gate: Arc<crate::playback_gate::MountPlaybackGate>) {
        *write_lock(
            &self.mount_playback_gate,
            "ViewFilesystem.mount_playback_gate",
        ) = Some(gate);
    }

    fn mount_playback_gate(&self) -> Option<Arc<crate::playback_gate::MountPlaybackGate>> {
        read_lock(
            &self.mount_playback_gate,
            "ViewFilesystem.mount_playback_gate",
        )
        .clone()
    }

    pub fn set_staging(&self, staging: Option<Arc<crate::staging::StagingCache>>) {
        *write_lock(&self.staging, "ViewFilesystem.staging") = staging;
    }

    pub fn set_auto_refresh_callback(&self, callback: Option<crate::staging::AutoRefreshCallback>) {
        *write_lock(
            &self.auto_refresh_callback,
            "ViewFilesystem.auto_refresh_callback",
        ) = callback;
    }

    #[cfg(test)]
    pub(crate) fn staging_cache_for_test(&self) -> Option<Arc<crate::staging::StagingCache>> {
        self.staging_cache()
    }

    fn staging_cache(&self) -> Option<Arc<crate::staging::StagingCache>> {
        read_lock(&self.staging, "ViewFilesystem.staging").clone()
    }

    pub fn set_read_trigger_enabled(&self, enabled: bool) {
        self.read_trigger_enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn new(
        master: &MasterConfig,
        cache: CacheStore,
        selected: &[SelectedMedia],
        read_refresh_tx: tokio::sync::watch::Sender<Option<std::time::Instant>>,
        read_completion_threshold: u64,
        io_stats: crate::io_stats::SharedIoStats,
    ) -> Self {
        let cache_stores = vec![cache.clone()];

        Self::new_with_cache_stores(
            master,
            cache,
            cache_stores,
            selected,
            ViewFilesystemOptions {
                read_refresh_tx,
                read_completion_threshold,
                io_stats,
                uid: 1000,
                gid: 1000,
            },
        )
    }

    pub fn new_with_cache_stores(
        master: &MasterConfig,
        cache: CacheStore,
        cache_stores: Vec<CacheStore>,
        selected: &[SelectedMedia],
        options: ViewFilesystemOptions,
    ) -> Self {
        Self::new_with_optional_cache_stores(master, Some(cache), cache_stores, selected, options)
    }

    pub fn new_with_optional_cache_stores(
        master: &MasterConfig,
        cache: Option<CacheStore>,
        cache_stores: Vec<CacheStore>,
        selected: &[SelectedMedia],
        options: ViewFilesystemOptions,
    ) -> Self {
        let ViewFilesystemOptions {
            read_refresh_tx,
            read_completion_threshold,
            io_stats,
            uid,
            gid,
        } = options;

        let filesystem = Self {
            master: Arc::new(RwLock::new(Arc::new(master.clone()))),
            access: Arc::new(RwLock::new(AccessPolicy::default())),
            cache,
            cache_stores: Arc::new(RwLock::new(cache_stores)),
            namespace: Arc::new(RwLock::new(Namespace {
                nodes: HashMap::new(),
                entries: HashMap::new(),
                children: HashMap::new(),
                path_to_inode: HashMap::new(),
                next_inode: 2,
            })),
            namespace_build_lock: Arc::new(std::sync::Mutex::new(())),
            open_files: Arc::new(RwLock::new(HashMap::new())),
            staging: Arc::new(RwLock::new(None)),
            auto_refresh_callback: Arc::new(RwLock::new(None)),
            next_file_handle: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            read_refresh_tx,
            read_completion_threshold,
            read_trigger_enabled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            mount_playback_gate: Arc::new(RwLock::new(None)),
            io_stats,
            read_error_log: Arc::new(std::sync::Mutex::new(ReadErrorLogState::default())),
            uid,
            gid,
            availability: None,
        };

        filesystem.build_namespace(selected);
        filesystem
    }
    pub fn reload_master(&self, master: &MasterConfig) {
        *write_lock(&self.master, "ViewFilesystem.master") = Arc::new(master.clone());
    }
    pub fn reload_namespace(&self, selected: &[SelectedMedia]) {
        self.build_namespace(selected);
    }
    pub fn reload_cache_stores(&self, cache_stores: &[CacheStore]) {
        *write_lock(&self.cache_stores, "ViewFilesystem.cache_stores") = cache_stores.to_vec();
    }

    pub fn reload_reflection_namespace(
        &self,
        snapshot: &NamespaceSnapshot,
        root: &std::path::Path,
    ) -> Result<(), String> {
        self.reload_namespace_from_snapshot(snapshot, Some(root))
    }

    pub fn reload_master_namespace(&self, snapshot: &NamespaceSnapshot) -> Result<(), String> {
        self.reload_namespace_from_snapshot(snapshot, None)
    }

    fn reload_namespace_from_snapshot(
        &self,
        snapshot: &NamespaceSnapshot,
        visible_root: Option<&std::path::Path>,
    ) -> Result<(), String> {
        use std::time::{Duration, UNIX_EPOCH};

        let _build_guard = mutex_lock(
            &self.namespace_build_lock,
            "ViewFilesystem.namespace_build_lock",
        );
        let master = read_lock(&self.master, "ViewFilesystem.master").clone();

        if snapshot.master_id != master.id {
            return Err(format!(
                "namespace snapshot master '{}' does not match '{}'",
                snapshot.master_id, master.id
            ));
        }

        let namespace_root = if visible_root.is_none() {
            Some(
                master
                    .namespace_root()
                    .ok_or_else(|| "master has no valid namespace root".to_string())?,
            )
        } else {
            None
        };

        let root_ino = INodeNo(1);
        let root_attr = FileAttr {
            ino: root_ino,
            size: 0,
            blocks: 0,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::Directory,
            perm: 0o755,
            nlink: 2,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        };

        let mut nodes = HashMap::new();
        let mut entries = HashMap::new();
        let mut children: HashMap<INodeNo, Vec<INodeNo>> = HashMap::new();
        let mut path_to_inode = HashMap::new();
        let mut seen_snapshot_paths = std::collections::HashSet::new();

        nodes.insert(
            root_ino,
            VirtualNode {
                ino: root_ino,
                parent: INodeNo(0),
                name: String::new(),
                mapping_index: 0,
                relative_path: PathBuf::new(),
                attr: root_attr,
                cache_relative_path: None,
            },
        );

        let mut next_inode = 2_u64;
        let mut sorted_entries = snapshot.entries.iter().collect::<Vec<_>>();
        sorted_entries.sort_by_key(|entry| std::path::Path::new(&entry.path).components().count());

        for entry in sorted_entries {
            let jellyfin_path = std::path::Path::new(&entry.path);

            if !seen_snapshot_paths.insert(jellyfin_path.to_path_buf()) {
                return Err(format!("duplicate namespace snapshot path: {}", entry.path));
            }

            let Some((mapping_index, _)) = master.resolve_local_path_with_mapping(jellyfin_path)
            else {
                return Err(format!(
                    "snapshot path is outside configured mappings: {}",
                    entry.path
                ));
            };

            let Some(relative_path) = master.relative_path(jellyfin_path) else {
                return Err(format!("cannot resolve snapshot path: {}", entry.path));
            };

            let (visible_relative_path, mapping_visible_root) = match visible_root {
                Some(root) => {
                    let visible_path = jellyfin_path
                        .strip_prefix(root)
                        .map_err(|_| {
                            format!(
                                "reflection snapshot path is outside its root: {}",
                                entry.path
                            )
                        })?
                        .to_path_buf();
                    (visible_path, None)
                }
                None => {
                    let namespace_root = namespace_root.as_ref().unwrap();
                    let mapping = &master.path_mappings[mapping_index];
                    let mapping_root = std::path::Path::new(&mapping.jellyfin);

                    let visible_path = jellyfin_path
                        .strip_prefix(namespace_root)
                        .map_err(|_| {
                            format!("snapshot path is outside namespace root: {}", entry.path)
                        })?
                        .to_path_buf();

                    let mapping_visible_root = mapping_root
                        .strip_prefix(namespace_root)
                        .map_err(|_| {
                            format!(
                                "mapping root is outside namespace root: {}",
                                mapping.jellyfin
                            )
                        })?
                        .to_path_buf();

                    (visible_path, Some(mapping_visible_root))
                }
            };

            let Some(cache_relative_path) = master.cache_relative_path(jellyfin_path) else {
                return Err(format!(
                    "cannot resolve cache path for snapshot entry: {}",
                    entry.path
                ));
            };

            let Some(name) = visible_relative_path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
            else {
                return Err(format!("invalid snapshot entry path: {}", entry.path));
            };

            let parent_relative = visible_relative_path
                .parent()
                .unwrap_or(std::path::Path::new(""));

            let parent_ino = if visible_root.is_some() {
                if parent_relative.as_os_str().is_empty() {
                    root_ino
                } else {
                    *path_to_inode.get(parent_relative).ok_or_else(|| {
                        format!("snapshot parent must precede child: {}", entry.path)
                    })?
                }
            } else {
                // Full-master snapshots omit mapping roots. Create any missing
                // visible parent directories, including those mapping roots.
                let mut parent_ino = root_ino;
                let mut parent_path = PathBuf::new();

                for component in parent_relative.components() {
                    parent_path.push(component);
                    let parent_name = component.as_os_str().to_string_lossy().into_owned();

                    if let Some(&existing_ino) = path_to_inode.get(&parent_path) {
                        parent_ino = existing_ino;
                        continue;
                    }

                    let ino = INodeNo(next_inode);
                    next_inode += 1;

                    let source_relative_path = parent_path
                        .strip_prefix(mapping_visible_root.as_ref().unwrap())
                        .unwrap_or(std::path::Path::new(""))
                        .to_path_buf();

                    let attr = FileAttr {
                        ino,
                        size: 0,
                        blocks: 0,
                        atime: UNIX_EPOCH,
                        mtime: UNIX_EPOCH,
                        ctime: UNIX_EPOCH,
                        crtime: UNIX_EPOCH,
                        kind: FileType::Directory,
                        perm: 0o755,
                        nlink: 2,
                        uid: self.uid,
                        gid: self.gid,
                        rdev: 0,
                        blksize: 4096,
                        flags: 0,
                    };

                    nodes.insert(
                        ino,
                        VirtualNode {
                            ino,
                            parent: parent_ino,
                            name: parent_name.clone(),
                            mapping_index,
                            relative_path: source_relative_path,
                            attr,
                            cache_relative_path: None,
                        },
                    );

                    entries.insert((parent_ino, parent_name), ino);
                    children.entry(parent_ino).or_default().push(ino);
                    path_to_inode.insert(parent_path.clone(), ino);
                    parent_ino = ino;
                }

                parent_ino
            };

            let modified = UNIX_EPOCH
                .checked_add(Duration::new(
                    entry.modified_seconds.max(0) as u64,
                    entry.modified_nanoseconds,
                ))
                .unwrap_or(UNIX_EPOCH);

            let kind = match entry.kind {
                EntryKind::Directory => FileType::Directory,
                EntryKind::File => FileType::RegularFile,
            };

            let attr = FileAttr {
                ino: INodeNo(next_inode),
                size: if kind == FileType::RegularFile {
                    entry.size
                } else {
                    0
                },
                blocks: entry.size.div_ceil(512),
                atime: modified,
                mtime: modified,
                ctime: modified,
                crtime: modified,
                kind,
                perm: if kind == FileType::RegularFile {
                    0o644
                } else {
                    0o755
                },
                nlink: if kind == FileType::Directory { 2 } else { 1 },
                uid: self.uid,
                gid: self.gid,
                rdev: 0,
                blksize: 4096,
                flags: 0,
            };

            // A directory may already exist because it was synthesized as
            // a parent. Upgrade it with the real snapshot metadata.
            if let Some(&existing_ino) = path_to_inode.get(&visible_relative_path) {
                if kind != FileType::Directory {
                    return Err(format!(
                        "snapshot path collides with an existing directory: {}",
                        entry.path
                    ));
                }

                let node = nodes.get_mut(&existing_ino).unwrap();
                node.mapping_index = mapping_index;
                node.relative_path = relative_path;
                node.attr = FileAttr {
                    ino: existing_ino,
                    ..attr
                };
                continue;
            }

            let ino = INodeNo(next_inode);
            next_inode += 1;

            nodes.insert(
                ino,
                VirtualNode {
                    ino,
                    parent: parent_ino,
                    name: name.clone(),
                    mapping_index,
                    relative_path,
                    attr: FileAttr { ino, ..attr },
                    cache_relative_path: if kind == FileType::RegularFile {
                        Some(cache_relative_path)
                    } else {
                        None
                    },
                },
            );

            entries.insert((parent_ino, name), ino);
            children.entry(parent_ino).or_default().push(ino);
            path_to_inode.insert(visible_relative_path, ino);
        }

        for child_inodes in children.values_mut() {
            child_inodes.sort_by(|a, b| {
                nodes
                    .get(a)
                    .map(|node| node.name.as_str())
                    .unwrap_or_default()
                    .cmp(
                        nodes
                            .get(b)
                            .map(|node| node.name.as_str())
                            .unwrap_or_default(),
                    )
            });
        }

        let file_count = nodes
            .values()
            .filter(|node| node.attr.kind == FileType::RegularFile)
            .count();

        let node_count = nodes.len();

        *write_lock(&self.namespace, "ViewFilesystem.namespace") = Namespace {
            nodes,
            entries,
            children,
            path_to_inode,
            next_inode,
        };

        debug!(
            "Library namespace contains {} nodes ({} files)",
            node_count, file_count
        );

        Ok(())
    }

    fn build_namespace(&self, selected: &[SelectedMedia]) {
        let _build_guard = mutex_lock(
            &self.namespace_build_lock,
            "ViewFilesystem.namespace_build_lock",
        );

        let master = read_lock(&self.master, "ViewFilesystem.master").clone();
        let cache_stores = read_lock(&self.cache_stores, "ViewFilesystem.cache_stores").clone();
        let namespace = read_lock(&self.namespace, "ViewFilesystem.namespace");
        let previous_path_to_inode = namespace.path_to_inode.clone();
        let mut path_to_inode = HashMap::new();
        let mut next_inode = namespace.next_inode;
        drop(namespace);

        let Some(namespace_root) = master.namespace_root() else {
            tracing::error!("Cannot build namespace: master has no valid namespace root");
            return;
        };

        let root_ino = INodeNo(1);
        let mut nodes = HashMap::new();
        let mut entries = HashMap::new();
        let mut children: HashMap<INodeNo, Vec<INodeNo>> = HashMap::new();

        let root_attr = FileAttr {
            ino: root_ino,
            size: 0,
            blocks: 0,
            atime: std::time::SystemTime::UNIX_EPOCH,
            mtime: std::time::SystemTime::UNIX_EPOCH,
            ctime: std::time::SystemTime::UNIX_EPOCH,
            crtime: std::time::SystemTime::UNIX_EPOCH,
            kind: FileType::Directory,
            perm: 0o755,
            nlink: 2,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        };

        nodes.insert(
            root_ino,
            VirtualNode {
                ino: root_ino,
                parent: INodeNo(0),
                name: String::new(),
                mapping_index: 0,
                relative_path: PathBuf::new(),
                attr: root_attr,
                cache_relative_path: None,
            },
        );

        for item in selected {
            let jellyfin_path = std::path::Path::new(&item.path);

            let Some((mapping_index, _)) = master.resolve_local_path_with_mapping(jellyfin_path)
            else {
                continue;
            };

            let Some(mapping) = master.path_mappings.get(mapping_index) else {
                continue;
            };

            let mapping_root = std::path::Path::new(&mapping.jellyfin);

            let Ok(visible_relative_path) = jellyfin_path.strip_prefix(&namespace_root) else {
                continue;
            };

            let Ok(mapping_visible_root) = mapping_root.strip_prefix(&namespace_root) else {
                continue;
            };

            let Some(cache_relative_path) = master.cache_relative_path(jellyfin_path) else {
                continue;
            };

            let mut parent_ino = root_ino;
            let mut current_path = PathBuf::new();
            let components: Vec<_> = visible_relative_path.components().collect();

            for (index, component) in components.iter().enumerate() {
                let name = component.as_os_str().to_string_lossy().into_owned();
                current_path.push(component);
                let is_file = index == components.len() - 1;
                let entry_key = (parent_ino, name.clone());

                // A visible directory may be shared by multiple mappings.
                if let Some(&existing_ino) = entries.get(&entry_key) {
                    parent_ino = existing_ino;
                    continue;
                }

                // Paths above or at the mapping root have no mapping-relative
                // component. Paths below it retain their original relative path.
                let source_relative_path = current_path
                    .strip_prefix(mapping_visible_root)
                    .unwrap_or_else(|_| std::path::Path::new(""));

                let ino = if let Some(&existing_ino) = previous_path_to_inode.get(&current_path) {
                    existing_ino
                } else {
                    let new_ino = INodeNo(next_inode);
                    next_inode = next_inode.saturating_add(1);
                    new_ino
                };

                path_to_inode.insert(current_path.clone(), ino);

                let kind = if is_file {
                    FileType::RegularFile
                } else {
                    FileType::Directory
                };

                let (size, modified) = if is_file {
                    let metadata = master
                        .resolve_local_relative_path(mapping_index, source_relative_path)
                        .and_then(|master_path| {
                            std::fs::metadata(master_path).ok().or_else(|| {
                                cache_stores.iter().find_map(|cache| {
                                    cache
                                        .contains(&master.id, &cache_relative_path)
                                        .then(|| cache.path_for(&master.id, &cache_relative_path))
                                        .and_then(|path| std::fs::metadata(path).ok())
                                })
                            })
                        });

                    metadata
                        .map(|metadata| {
                            (
                                metadata.len(),
                                metadata
                                    .modified()
                                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                            )
                        })
                        .unwrap_or((0, std::time::SystemTime::UNIX_EPOCH))
                } else {
                    (0, std::time::SystemTime::UNIX_EPOCH)
                };

                let attr = FileAttr {
                    ino,
                    size,
                    blocks: size.div_ceil(512),
                    atime: modified,
                    mtime: modified,
                    ctime: modified,
                    crtime: modified,
                    kind,
                    perm: if is_file { 0o644 } else { 0o755 },
                    nlink: 1,
                    uid: self.uid,
                    gid: self.gid,
                    rdev: 0,
                    blksize: 4096,
                    flags: 0,
                };

                nodes.insert(
                    ino,
                    VirtualNode {
                        ino,
                        parent: parent_ino,
                        name: name.clone(),
                        mapping_index,
                        relative_path: source_relative_path.to_path_buf(),
                        attr,
                        cache_relative_path: if is_file {
                            Some(cache_relative_path.to_path_buf())
                        } else {
                            None
                        },
                    },
                );

                entries.insert(entry_key, ino);
                children.entry(parent_ino).or_default().push(ino);
                parent_ino = ino;
            }
        }

        for child_inodes in children.values_mut() {
            child_inodes.sort_by(|a, b| {
                let a_name = nodes
                    .get(a)
                    .map(|node| node.name.as_str())
                    .unwrap_or_default();
                let b_name = nodes
                    .get(b)
                    .map(|node| node.name.as_str())
                    .unwrap_or_default();
                a_name.cmp(b_name)
            });
        }

        let file_count = nodes
            .values()
            .filter(|node| node.attr.kind == FileType::RegularFile)
            .count();
        let node_count = nodes.len();

        *write_lock(&self.namespace, "ViewFilesystem.namespace") = Namespace {
            nodes,
            entries,
            children,
            path_to_inode,
            next_inode,
        };

        debug!(
            "Virtual namespace contains {} nodes ({} files)",
            node_count, file_count
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContentState {
    Master,
    Cache,
    Unavailable,
    NoMapping,
}

#[derive(Clone)]
enum ContentSource {
    Cache(std::path::PathBuf),
    Master(std::path::PathBuf),
}

struct ReadRequest {
    ino: INodeNo,
    fh: fuser::FileHandle,
    offset: u64,
    size: u32,
    reply: fuser::ReplyData,
}

#[derive(Clone)]
struct OpenFile {
    /// Initialized backing for ordinary and cache-backed handles.
    backing: Arc<std::sync::Mutex<Option<Arc<crate::staging::HandleBacking>>>>,
    /// Present only for master handles deferred by the playback gate.
    deferred_master: Option<Arc<std::sync::Mutex<DeferredMasterOpen>>>,
    /// Waiters registered by reads on this handle; shared by cloned handles.
    pending_waiters: Arc<std::sync::Mutex<Vec<u64>>>,
    /// Set before cancellation when FUSE releases this handle.
    released: Arc<std::sync::atomic::AtomicBool>,
    size: u64,
    node: VirtualNode,
    auto_refresh_eligible: bool,
}

struct DeferredMasterOpen {
    path: std::path::PathBuf,
    node: VirtualNode,
    master_id: String,
    jellyfin_path: std::path::PathBuf,
    lease: Option<Arc<crate::staging::MasterLeaseGuard>>,
    /// True while one reader initializes the deferred master backing.
    initializing: bool,
    /// Wakes readers waiting for initialization or handle release.
    changed: Arc<std::sync::Condvar>,
}

fn release_open_file(
    open_file: OpenFile,
    playback_gate: Option<&Arc<crate::playback_gate::MountPlaybackGate>>,
) {
    open_file
        .released
        .store(true, std::sync::atomic::Ordering::Release);

    let waiter_ids = {
        let mut waiters = open_file
            .pending_waiters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *waiters)
    };
    if let Some(gate) = playback_gate {
        for waiter_id in waiter_ids {
            crate::playback_gate::cancel_waiter(gate, waiter_id);
        }
    }

    let deferred_lease = open_file.deferred_master.as_ref().and_then(|deferred| {
        let mut state = deferred
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let lease = state.lease.take();
        state.changed.notify_all();
        lease
    });
    drop(deferred_lease);

    let backing = open_file
        .backing
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();

    if let Some(backing) = backing {
        backing.release_now();
    }
}

fn should_abort_open_after_activation_failure(
    triggers: &[crate::config::ActivationTrigger],
    activation_failed: bool,
) -> bool {
    triggers.contains(&crate::config::ActivationTrigger::BeforeOperation) && activation_failed
}

fn resolve_source_unless_activation_failed<T>(
    triggers: &[crate::config::ActivationTrigger],
    activation_failed: bool,
    resolve: impl FnOnce() -> T,
) -> Option<T> {
    if should_abort_open_after_activation_failure(triggers, activation_failed) {
        None
    } else {
        Some(resolve())
    }
}

#[cfg(test)]
fn should_activate_master_before_open(
    triggers: &[crate::config::ActivationTrigger],
    state: ContentState,
) -> bool {
    triggers.contains(&crate::config::ActivationTrigger::BeforeOperation)
        && matches!(state, ContentState::Master | ContentState::Unavailable)
}

fn should_activate_master_on_read_miss(
    triggers: &[crate::config::ActivationTrigger],
    source_error: fuser::Errno,
) -> bool {
    triggers.contains(&crate::config::ActivationTrigger::OnReadMiss)
        && source_error == fuser::Errno::ENOENT
}

fn auto_refresh_eligible_after_activation(was_woken: bool, source_label: &str) -> bool {
    was_woken && source_label == "master"
}

async fn acquire_playback_bypass_lease(
    manager: Arc<crate::master_availability::MasterAvailabilityManager>,
    runtime: tokio::runtime::Handle,
    master_id: String,
) -> Result<Arc<crate::staging::MasterLeaseGuard>, String> {
    match manager.try_acquire_lease_if_online(&master_id).await {
        Ok(true) => Ok(Arc::new(crate::staging::MasterLeaseGuard::new(
            manager, runtime, master_id,
        ))),
        Ok(false) => Err(format!(
            "Master '{}' is offline; playback gate bypassed without waiting",
            master_id
        )),
        Err(error) => Err(error),
    }
}

impl ViewFilesystem {
    pub fn read_completion_threshold(&self) -> u64 {
        self.read_completion_threshold
    }

    /// Snapshot of every regular file in the namespace and where its content comes from.
    /// Clones the nodes first so the `nodes` lock is not held while stat-ing master storage.
    pub fn file_inventory(&self) -> Vec<crate::mount_check::InventoryEntry> {
        use crate::mount_check::{Backing, InventoryEntry};

        let files: Vec<VirtualNode> = read_lock(&self.namespace, "ViewFilesystem.namespace")
            .nodes
            .values()
            .filter(|node| node.attr.kind == FileType::RegularFile)
            .cloned()
            .collect();

        files
            .iter()
            .map(|node| InventoryEntry {
                relative_path: node.relative_path.clone(),
                size: node.attr.size,
                backing: match self.content_state_for(node) {
                    ContentState::Master => Backing::Master,
                    ContentState::Cache => Backing::Cache,
                    ContentState::Unavailable | ContentState::NoMapping => Backing::Unavailable,
                },
            })
            .collect()
    }
}

impl ViewFilesystem {
    fn cache_path_for(&self, master_id: &str, relative_path: &std::path::Path) -> Option<PathBuf> {
        let found = read_lock(&self.cache_stores, "ViewFilesystem.cache_stores")
            .iter()
            .find_map(|cache| {
                if cache.contains(master_id, relative_path) {
                    Some(cache.path_for(master_id, relative_path))
                } else {
                    None
                }
            });

        // Policy caches take precedence; a staged copy is the last resort
        // before the master.
        found.or_else(|| {
            self.staging_cache()
                .and_then(|staging| staging.lookup(master_id, relative_path))
        })
    }

    /// Count a handle on a staged file so LRU eviction leaves it alone.
    fn staged_open_guard(
        &self,
        node: &VirtualNode,
        source_path: &std::path::Path,
    ) -> Option<crate::staging::StagedOpenGuard> {
        let staging = self.staging_cache()?;

        if !source_path.starts_with(staging.path()) {
            return None;
        }

        let master_id = read_lock(&self.master, "ViewFilesystem.master").id.clone();
        staging.open_staged(&master_id, node.cache_relative_path.as_deref()?)
    }

    /// Start (or join) a background copy of a master file that is being read
    /// and is not cached anywhere. Never fails the open: any problem leaves
    /// the handle reading from the master.
    fn start_staging_copy(
        &self,
        node: &VirtualNode,
        file: &Arc<std::fs::File>,
        size: u64,
        backing: &Arc<crate::staging::HandleBacking>,
        auto_refresh_eligible: bool,
    ) {
        // A handle already registered with a copy needs no further staging
        // setup, including rebuilding its auto-refresh callback.
        if backing.has_ticket() {
            return;
        }

        // Avoid repeating the global session lookup and path construction on
        // every read while this handle is waiting for playback authorization.
        if !backing.is_authorized() && !backing.try_begin_authorization_check() {
            return;
        }

        let Some(staging) = self.staging_cache() else {
            return;
        };

        // Avoid repeating metadata, path construction, and staging-lock work
        // after a skipped attempt. Authorization is throttled separately.
        if !backing.try_begin_staging_attempt() {
            return;
        }

        let Some(relative_path) = node.cache_relative_path.clone() else {
            return;
        };

        if size == 0 {
            return;
        }

        let Ok(modified) = file.metadata().and_then(|metadata| metadata.modified()) else {
            return;
        };

        let (master_id, jellyfin_path) = {
            let master = read_lock(&self.master, "ViewFilesystem.master");
            let master_id = master.id.clone();
            let jellyfin_path = if backing.is_authorized() {
                None
            } else {
                let Some(mapping) = master.path_mappings.get(node.mapping_index) else {
                    return;
                };
                Some(std::path::Path::new(&mapping.jellyfin).join(&node.relative_path))
            };
            (master_id, jellyfin_path)
        };

        if let Some(jellyfin_path) = jellyfin_path {
            if !crate::playback_gate::has_active_session(&master_id, &jellyfin_path) {
                tracing::debug!(
                    master_id,
                    jellyfin_path = %jellyfin_path.display(),
                    "Skipping staging: no fresh matching unpaused Jellyfin session."
                );
                return;
            }
            backing.mark_authorized();
        }

        let availability = self.availability.clone();

        let acquire_lease = || -> Result<Option<crate::staging::MasterLeaseGuard>, String> {
            match &availability {
                None => Ok(None),
                Some((manager, runtime)) => runtime
                    .block_on(manager.acquire_lease(&master_id))
                    .map(|()| {
                        Some(crate::staging::MasterLeaseGuard::new(
                            Arc::clone(manager),
                            runtime.clone(),
                            master_id.clone(),
                        ))
                    }),
            }
        };

        let auto_refresh = if auto_refresh_eligible {
            read_lock(
                &self.auto_refresh_callback,
                "ViewFilesystem.auto_refresh_callback",
            )
            .clone()
        } else {
            None
        };

        let request = crate::staging::CopyRequest {
            master_id: master_id.clone(),
            relative_path,
            source: Arc::clone(file),
            size,
            modified,
            backing: Arc::clone(backing),
            io_stats: self.io_stats.clone(),
            auto_refresh,
        };

        match staging.start_or_attach(request, &acquire_lease) {
            crate::staging::StartOutcome::Started => {
                tracing::info!(
                    "Staging '{}' from master '{}' while it is read.",
                    node.name,
                    master_id
                );
            }
            crate::staging::StartOutcome::Attached => {
                tracing::debug!("Joined running staging copy for '{}'.", node.name);
            }
            crate::staging::StartOutcome::Skipped(reason) => {
                tracing::debug!("Not staging '{}': {reason:?}", node.name);
            }
        }
    }
    fn cached_or_unmapped_state_for(&self, node: &VirtualNode) -> Option<ContentState> {
        let master = read_lock(&self.master, "ViewFilesystem.master").clone();

        if node
            .cache_relative_path
            .as_deref()
            .is_some_and(|path| self.cache_path_for(&master.id, path).is_some())
        {
            return Some(ContentState::Cache);
        }

        master
            .resolve_local_relative_path(node.mapping_index, &node.relative_path)
            .is_none()
            .then_some(ContentState::NoMapping)
    }
    fn content_state_for(&self, node: &VirtualNode) -> ContentState {
        let master = read_lock(&self.master, "ViewFilesystem.master").clone();

        // Prefer cached content even when the master is online.
        if node
            .cache_relative_path
            .as_deref()
            .is_some_and(|path| self.cache_path_for(&master.id, path).is_some())
        {
            return ContentState::Cache;
        }

        let master_path =
            master.resolve_local_relative_path(node.mapping_index, &node.relative_path);

        if let Some(ref master_path) = master_path
            && master_path.is_file()
        {
            return ContentState::Master;
        }

        if master_path.is_none() {
            ContentState::NoMapping
        } else {
            ContentState::Unavailable
        }
    }

    fn content_source_for_open(&self, node: &VirtualNode) -> Result<ContentSource, fuser::Errno> {
        let master = read_lock(&self.master, "ViewFilesystem.master").clone();

        if let Some(cache_relative_path) = node.cache_relative_path.as_deref()
            && let Some(path) = self.cache_path_for(&master.id, cache_relative_path)
        {
            return Ok(ContentSource::Cache(path));
        }

        let path = master
            .resolve_local_relative_path(node.mapping_index, &node.relative_path)
            .ok_or(fuser::Errno::ENOENT)?;

        Ok(ContentSource::Master(path))
    }

    #[cfg(test)]
    fn content_source_for(&self, node: &VirtualNode) -> Result<ContentSource, fuser::Errno> {
        let master = self.master.read().unwrap().clone();

        match self.content_state_for(node) {
            ContentState::Master => {
                let path = master
                    .resolve_local_relative_path(node.mapping_index, &node.relative_path)
                    .ok_or(fuser::Errno::ENOENT)?;

                Ok(ContentSource::Master(path))
            }

            ContentState::Cache => {
                let Some(cache_relative_path) = node.cache_relative_path.as_deref() else {
                    return Err(fuser::Errno::EIO);
                };

                self.cache_path_for(&master.id, cache_relative_path)
                    .map(ContentSource::Cache)
                    .ok_or(fuser::Errno::EIO)
            }

            ContentState::NoMapping => Err(fuser::Errno::ENOENT),

            ContentState::Unavailable => Err(fuser::Errno::EIO),
        }
    }

    fn read_from_open_file(
        &self,
        open_file: OpenFile,
        ino: INodeNo,
        fh: fuser::FileHandle,
        offset: u64,
        size: u32,
        reply: fuser::ReplyData,
    ) {
        let backing = open_file
            .backing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .cloned();

        let Some(backing) = backing else {
            reply.error(fuser::Errno::EIO);
            return;
        };

        self.read_from_backing(
            open_file,
            backing,
            ReadRequest {
                ino,
                fh,
                offset,
                size,
                reply,
            },
        );
    }

    fn apply_playback_authorization(
        backing: &crate::staging::HandleBacking,
        playback_authorized: bool,
    ) {
        if playback_authorized {
            backing.mark_authorized();
        }
    }

    fn complete_deferred_read(
        &self,
        mut open_file: OpenFile,
        request: ReadRequest,
        auto_refresh_eligible: bool,
        playback_authorized: bool,
    ) {
        if open_file
            .released
            .load(std::sync::atomic::Ordering::Acquire)
        {
            request.reply.error(fuser::Errno::EBADF);
            return;
        }

        let Some(deferred) = open_file.deferred_master.as_ref() else {
            request.reply.error(fuser::Errno::EIO);
            return;
        };

        // Claim initialization once. Other readers wait on the condition
        // variable, which releases the deferred-state mutex while waiting.
        let (path, node, lease) = {
            let mut state = deferred
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            loop {
                if open_file
                    .released
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    request.reply.error(fuser::Errno::EBADF);
                    return;
                }

                let existing = open_file
                    .backing
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .as_ref()
                    .cloned();

                if let Some(backing) = existing {
                    drop(state);
                    self.read_from_backing(open_file, backing, request);
                    return;
                }

                if state.initializing {
                    let changed = Arc::clone(&state.changed);
                    state = changed
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                }

                state.initializing = true;
                break (state.path.clone(), state.node.clone(), state.lease.clone());
            }
        };

        // No deferred-state or backing mutex is held during filesystem I/O.
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) => {
                tracing::error!(
                    "Deferred master open failed after PlaybackStart: ino={} path={:?} error={}",
                    request.ino,
                    path,
                    error
                );
                let mut state = deferred
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.initializing = false;
                state.changed.notify_all();
                let released = open_file
                    .released
                    .load(std::sync::atomic::Ordering::Acquire);
                drop(state);
                request.reply.error(if released {
                    fuser::Errno::EBADF
                } else {
                    fuser::Errno::EIO
                });
                return;
            }
        };

        let actual_size = match file.metadata() {
            Ok(metadata) => metadata.len(),
            Err(error) => {
                tracing::error!(
                    "Deferred master metadata failed: ino={} path={:?} error={}",
                    request.ino,
                    path,
                    error
                );
                let mut state = deferred
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.initializing = false;
                state.changed.notify_all();
                let released = open_file
                    .released
                    .load(std::sync::atomic::Ordering::Acquire);
                drop(state);
                request.reply.error(if released {
                    fuser::Errno::EBADF
                } else {
                    fuser::Errno::EIO
                });
                return;
            }
        };

        let file = Arc::new(file);
        let backing = crate::staging::HandleBacking::new_with_shared_lease(
            Arc::clone(&file),
            "master",
            lease,
            None,
        );
        Self::apply_playback_authorization(&backing, playback_authorized);

        // Staging may synchronously wait for a master lease. It must happen
        // outside both the deferred-state and backing mutexes.
        if actual_size == node.attr.size
            && !open_file
                .released
                .load(std::sync::atomic::Ordering::Acquire)
        {
            open_file.auto_refresh_eligible = auto_refresh_eligible;
            self.start_staging_copy(&node, &file, actual_size, &backing, auto_refresh_eligible);
        }

        // Publish only if release did not win the race. If release happened
        // during staging startup, release this unpublished backing here so
        // any staging ticket it acquired is cancelled.
        let published = {
            let mut state = deferred
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut backing_slot = open_file
                .backing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            let released = open_file
                .released
                .load(std::sync::atomic::Ordering::Acquire);
            if !released && backing_slot.is_none() {
                *backing_slot = Some(Arc::clone(&backing));
            }

            let published = if released {
                None
            } else {
                backing_slot.as_ref().cloned()
            };

            state.initializing = false;
            state.changed.notify_all();
            published
        };

        let Some(backing) = published else {
            backing.release_now();
            request.reply.error(
                if open_file
                    .released
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    fuser::Errno::EBADF
                } else {
                    fuser::Errno::EIO
                },
            );
            return;
        };

        tracing::info!(
            "Deferred master open completed: ino={} name={:?} actual_size={}",
            request.ino,
            node.name,
            actual_size
        );

        self.read_from_backing(open_file, backing, request);
    }

    fn read_from_backing(
        &self,
        open_file: OpenFile,
        backing: Arc<crate::staging::HandleBacking>,
        request: ReadRequest,
    ) {
        use std::os::unix::fs::FileExt;

        // Holding the view keeps its master lease alive until this read
        // finishes, even if the handle is switched to a staged copy meanwhile.
        let view = backing.current();

        // Record playback activity for every master-eligible handle read,
        // including cache-backed reads after the backing has been switched.
        if !open_file
            .released
            .load(std::sync::atomic::Ordering::Acquire)
            && backing.try_begin_relevant_request()
        {
            let master_config = read_lock(&self.master, "ViewFilesystem.master").clone();
            let master_id = master_config.id.clone();
            let jellyfin_path = master_config
                .path_mappings
                .get(open_file.node.mapping_index)
                .map(|mapping| {
                    std::path::Path::new(&mapping.jellyfin).join(&open_file.node.relative_path)
                });
            crate::playback_gate::mark_relevant_request(
                &master_id,
                jellyfin_path.as_deref(),
                view.source == "master",
            );
        }

        if view.source == "master"
            && !open_file
                .released
                .load(std::sync::atomic::Ordering::Acquire)
        {
            self.start_staging_copy(
                &open_file.node,
                &view.file,
                open_file.size,
                &backing,
                open_file.auto_refresh_eligible,
            );
        }

        let read_start = std::time::Instant::now();

        let _active_io = crate::io_stats::ActiveIoGuard::new(
            self.io_stats.clone(),
            if view.source == "cache" {
                crate::io_stats::ActiveIoKind::CacheRead
            } else {
                crate::io_stats::ActiveIoKind::MasterRead
            },
        );

        FUSE_READ_BUFFER.with(|buffer| {
            let mut buffer = buffer.borrow_mut();
            let requested_size = request.size as usize;

            if buffer.len() < requested_size {
                buffer.resize(requested_size, 0);
            }

            let mut filled = 0usize;

            while filled < requested_size {
                let read_offset = request.offset.saturating_add(filled as u64);

                match view
                    .file
                    .read_at(&mut buffer[filled..requested_size], read_offset)
                {
                    Ok(0) => break,
                    Ok(bytes_read) => filled += bytes_read,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let suppressed =
                            mutex_lock(&self.read_error_log, "ViewFilesystem.read_error_log")
                                .record_failure_at(std::time::Instant::now());

                        if let Some(suppressed) = suppressed {
                            tracing::error!(
                                "FUSE read failed: ino={} fh={} source={} offset={} requested={} filled={} error_kind={:?} error={} suppressed_since_last_log={}",
                                request.ino,
                                request.fh.0,
                                view.source,
                                read_offset,
                                request.size,
                                filled,
                                error.kind(),
                                error,
                                suppressed
                            );
                        }

                        let mut stats = crate::io_stats::lock_stats(&self.io_stats);

                        if view.source == "cache" {
                            stats.cache_read_errors += 1;
                        } else {
                            stats.master_read_errors += 1;
                        }

                        request.reply.error(fuser::Errno::EIO);
                        return;
                    }
                }
            }

            let elapsed = read_start.elapsed();

            {
                let mut stats = crate::io_stats::lock_stats(&self.io_stats);

                if view.source == "cache" {
                    stats.cache_reads += 1;
                    stats.cache_read_bytes += filled as u64;
                    stats.cache_read_time += elapsed;
                } else {
                    stats.master_reads += 1;
                    stats.master_read_bytes += filled as u64;
                    stats.master_read_time += elapsed;
                }
            }

            let throughput = if elapsed.is_zero() {
                0.0
            } else {
                filled as f64 / elapsed.as_secs_f64()
            };

            debug!(
                "  Read completed from {}: {} bytes in {:?} ({:.2} MiB/s)",
                view.source,
                filled,
                elapsed,
                throughput / (1024.0 * 1024.0)
            );

            let read_end = request.offset.saturating_add(filled as u64);

            if self
                .read_trigger_enabled
                .load(std::sync::atomic::Ordering::Relaxed)
                && read_end
                    >= open_file
                        .size
                        .saturating_sub(self.read_completion_threshold)
            {
                self.read_refresh_tx
                    .send_replace(Some(std::time::Instant::now()));

                debug!(
                    "  Read reached file completion threshold: end={} file_size={} threshold={}",
                    read_end, open_file.size, self.read_completion_threshold
                );
            }

            request.reply.data(&buffer[..filled]);
        });
    }

    fn release_master_lease(&self, master_id: Option<&str>) {
        let Some(master_id) = master_id else {
            return;
        };

        if let Some((manager, runtime)) = &self.availability
            && let Err(error) = runtime.block_on(manager.release_lease(master_id))
        {
            tracing::error!(
                "Could not release master lease for '{}': {}",
                master_id,
                error
            );
        }
    }
    /// Count regular files currently represented in the in-memory FUSE namespace.
    /// This deliberately does not inspect the master or cache storage.
    pub fn namespace_file_count(&self) -> usize {
        read_lock(&self.namespace, "ViewFilesystem.namespace")
            .nodes
            .values()
            .filter(|node| node.attr.kind == FileType::RegularFile)
            .count()
    }
}

impl Filesystem for ViewFilesystem {
    fn open(
        &self,
        req: &Request,
        ino: INodeNo,
        _flags: fuser::OpenFlags,
        _is_flock_owner: bool,
        reply: fuser::ReplyOpen,
    ) {
        if !self.request_allowed(req) {
            reply.error(fuser::Errno::EACCES);
            return;
        }
        let node = {
            let namespace = read_lock(&self.namespace, "ViewFilesystem.namespace");
            let nodes = &namespace.nodes;

            let Some(node) = nodes.get(&ino) else {
                reply.error(fuser::Errno::ENOENT);
                return;
            };

            node.clone()
        };

        if node.attr.kind != FileType::RegularFile {
            reply.error(fuser::Errno::EISDIR);
            return;
        }

        let master_config = read_lock(&self.master, "ViewFilesystem.master").clone();
        let master_id = master_config.id.clone();

        let activation_triggers = if let Some((manager, runtime)) = &self.availability {
            match runtime.block_on(manager.activation_triggers_async(&master_id)) {
                Ok(triggers) => Some(triggers),
                Err(error) => {
                    tracing::warn!(
                        "Could not read activation triggers for '{}': {}",
                        master_id,
                        error
                    );
                    None
                }
            }
        } else {
            None
        };

        // BeforeOperation: avoid probing the master filesystem until activation
        // has been attempted when the cache cannot serve this file.
        let mut before_operation_activation_failed = false;
        let mut before_operation_lease: Option<String> = None;

        if activation_triggers.as_deref().is_some_and(|triggers| {
            triggers.contains(&crate::config::ActivationTrigger::BeforeOperation)
        }) {
            let state = self.cached_or_unmapped_state_for(&node);

            if state.is_none()
                && let Some((manager, runtime)) = &self.availability
            {
                match runtime.block_on(manager.ensure_online_and_acquire_lease_with_trigger(
                    &master_id,
                    false,
                    crate::config::MasterTrigger::BeforeOperation,
                )) {
                    Ok(_) => before_operation_lease = Some(master_id.clone()),
                    Err(error) => {
                        tracing::warn!(
                            "Master activation or lease acquisition failed for '{}': {}",
                            master_id,
                            error
                        );
                        before_operation_activation_failed = true;
                    }
                }
            }
        }

        let Some(source_result) = resolve_source_unless_activation_failed(
            activation_triggers.as_deref().unwrap_or(&[]),
            before_operation_activation_failed,
            || self.content_source_for_open(&node),
        ) else {
            self.release_master_lease(before_operation_lease.as_deref());
            reply.error(fuser::Errno::EIO);
            return;
        };

        let source = match source_result {
            Ok(source) => source,
            Err(error) => {
                tracing::error!(
                    "FUSE open source resolution failed: ino={} name={:?} relative_path={:?} cache_relative_path={:?} mapping_index={} error={:?}",
                    ino,
                    node.name,
                    node.relative_path,
                    node.cache_relative_path,
                    node.mapping_index,
                    error
                );
                self.release_master_lease(before_operation_lease.as_deref());
                reply.error(error);
                return;
            }
        };

        let (mut source_path, mut source_label) = match source {
            ContentSource::Cache(path) => (path, "cache"),
            ContentSource::Master(path) => (path, "master"),
        };

        let should_defer_playback_read = if source_label == "master"
            && self.staging_cache().is_some()
            && activation_triggers.as_deref().is_some_and(|triggers| {
                triggers.contains(&crate::config::ActivationTrigger::PlaybackMatch)
            }) {
            if let Some((manager, runtime)) = &self.availability {
                let id = read_lock(&self.master, "ViewFilesystem.master").id.clone();

                if manager
                    .playback_match_activation_enabled(&id)
                    .unwrap_or(false)
                {
                    let probe = runtime.block_on(async {
                        if manager.is_manual_offline(&id).await? {
                            return Ok(None);
                        }

                        manager.try_acquire_lease_if_online(&id).await.map(Some)
                    });

                    match probe {
                        Ok(Some(true)) => {
                            if let Err(error) = runtime.block_on(manager.release_lease(&id)) {
                                tracing::error!(
                                    "Could not release playback-read readiness probe lease for '{}': {}",
                                    id,
                                    error
                                );
                            }
                            false
                        }
                        Ok(Some(false)) => true,
                        Ok(None) => false,
                        Err(error) => {
                            tracing::warn!(
                                "Could not check playback-read eligibility for '{}': {}",
                                id,
                                error
                            );
                            false
                        }
                    }
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        let mut master_lease = if source_label == "master" && !should_defer_playback_read {
            if let Some(lease) = before_operation_lease.take() {
                Some(lease)
            } else if let Some((manager, runtime)) = &self.availability {
                let master_id = read_lock(&self.master, "ViewFilesystem.master").id.clone();
                match runtime.block_on(manager.acquire_lease(&master_id)) {
                    Ok(()) => Some(master_id),
                    Err(error) => {
                        tracing::error!(
                            "Could not acquire master lease for '{}': {}",
                            master_id,
                            error
                        );
                        reply.error(fuser::Errno::EIO);
                        return;
                    }
                }
            } else {
                None
            }
        } else {
            self.release_master_lease(before_operation_lease.take().as_deref());
            None
        };

        if should_defer_playback_read {
            let master_config = read_lock(&self.master, "ViewFilesystem.master").clone();
            let Some(mapping) = master_config.path_mappings.get(node.mapping_index) else {
                tracing::error!(
                    "Cannot defer master open: mapping index {} is invalid",
                    node.mapping_index
                );
                self.release_master_lease(master_lease.take().as_deref());
                reply.error(fuser::Errno::EIO);
                return;
            };
            let jellyfin_path = std::path::Path::new(&mapping.jellyfin).join(&node.relative_path);
            let master_id = master_config.id.clone();

            let lease_guard = master_lease.take().and_then(|master_id| {
                self.availability.as_ref().map(|(manager, runtime)| {
                    crate::staging::MasterLeaseGuard::new(
                        Arc::clone(manager),
                        runtime.clone(),
                        master_id,
                    )
                })
            });

            let deferred_master = Arc::new(std::sync::Mutex::new(DeferredMasterOpen {
                path: source_path.clone(),
                node: node.clone(),
                master_id,
                jellyfin_path,
                lease: lease_guard.map(Arc::new),
                initializing: false,
                changed: Arc::new(std::sync::Condvar::new()),
            }));

            let file_handle = fuser::FileHandle(
                self.next_file_handle
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            );

            write_lock(&self.open_files, "ViewFilesystem.open_files").insert(
                file_handle,
                OpenFile {
                    backing: Arc::new(std::sync::Mutex::new(None)),
                    deferred_master: Some(deferred_master),
                    pending_waiters: Arc::new(std::sync::Mutex::new(Vec::new())),
                    released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    size: node.attr.size,
                    node: node.clone(),
                    auto_refresh_eligible: false,
                },
            );

            debug!(
                "Deferred master open until PlaybackStart: ino={} name={:?} path={:?}",
                ino, node.name, source_path
            );

            reply.opened(file_handle, fuser::FopenFlags::empty());
            return;
        }

        let mut auto_refresh_eligible = false;
        let mut file = match std::fs::File::open(&source_path) {
            Ok(file) => file,
            Err(first_error) => {
                tracing::warn!(
                    "FUSE open failed: ino={} name={:?} source={} path={:?} error={}",
                    ino,
                    node.name,
                    source_label,
                    source_path,
                    first_error
                );
                tracing::debug!(
                    master_id = %master_id,
                    ino = ?ino,
                    relative_path = ?node.relative_path,
                    cache_relative_path = ?node.cache_relative_path,
                    mapping_index = node.mapping_index,
                    source = source_label,
                    path = ?source_path,
                    error_kind = ?first_error.kind(),
                    error = %first_error,
                    activation_triggers = ?activation_triggers,
                    "Master/cache backing-file open failed"
                );

                self.release_master_lease(master_lease.as_deref());

                let source_error = if first_error.kind() == std::io::ErrorKind::NotFound {
                    fuser::Errno::ENOENT
                } else {
                    fuser::Errno::EIO
                };

                let should_activate = source_label == "master"
                    && should_activate_master_on_read_miss(
                        activation_triggers.as_deref().unwrap_or(&[]),
                        source_error,
                    );

                if !should_activate {
                    let reason = if source_label != "master" {
                        "not_master_source"
                    } else if source_error != fuser::Errno::ENOENT {
                        "not_enoent"
                    } else if self.availability.is_none() {
                        "availability_manager_unavailable"
                    } else if activation_triggers.is_none() {
                        "activation_triggers_unavailable"
                    } else {
                        "on_read_miss_not_configured"
                    };

                    tracing::debug!(
                        master_id = %master_id,
                        ino = ?ino,
                        relative_path = ?node.relative_path,
                        path = ?source_path,
                        source = source_label,
                        error = %first_error,
                        reason,
                        activation_triggers = ?activation_triggers,
                        "Automatic master activation not attempted"
                    );

                    reply.error(
                        if source_label == "master"
                            || first_error.kind() != std::io::ErrorKind::NotFound
                        {
                            fuser::Errno::EIO
                        } else {
                            fuser::Errno::ENOENT
                        },
                    );
                    return;
                }

                let was_woken = if let Some((manager, runtime)) = &self.availability {
                    match runtime.block_on(manager.ensure_online_and_acquire_lease_with_trigger(
                        &master_id,
                        false,
                        crate::config::MasterTrigger::OnReadMiss,
                    )) {
                        Ok(was_woken) => {
                            master_lease = Some(master_id.clone());
                            was_woken
                        }
                        Err(error) => {
                            tracing::warn!(
                                "Master activation or lease acquisition failed for '{}': {}",
                                master_id,
                                error
                            );
                            reply.error(fuser::Errno::EIO);
                            return;
                        }
                    }
                } else {
                    tracing::info!(
                        master_id = %master_id,
                        ino = ?ino,
                        relative_path = ?node.relative_path,
                        reason = "availability_manager_unavailable",
                        "Automatic master activation could not be attempted"
                    );
                    reply.error(fuser::Errno::EIO);
                    return;
                };

                tracing::info!(
                    master_id = %master_id,
                    ino = ?ino,
                    relative_path = ?node.relative_path,
                    was_woken,
                    "Automatic master activation completed; retrying source resolution"
                );

                let retry_source = match self.content_source_for_open(&node) {
                    Ok(source) => source,
                    Err(error) => {
                        tracing::warn!(
                            master_id = %master_id,
                            ino = ?ino,
                            relative_path = ?node.relative_path,
                            error = ?error,
                            "Source resolution failed after master activation"
                        );
                        self.release_master_lease(master_lease.take().as_deref());
                        reply.error(fuser::Errno::EIO);
                        return;
                    }
                };

                (source_path, source_label) = match retry_source {
                    ContentSource::Cache(path) => (path, "cache"),
                    ContentSource::Master(path) => (path, "master"),
                };

                auto_refresh_eligible =
                    auto_refresh_eligible_after_activation(was_woken, source_label);

                if source_label != "master" {
                    self.release_master_lease(master_lease.take().as_deref());
                }

                match std::fs::File::open(&source_path) {
                    Ok(file) => file,
                    Err(error) => {
                        tracing::error!(
                            "FUSE retry open failed: ino={} name={:?} source={} path={:?} error={}",
                            ino,
                            node.name,
                            source_label,
                            source_path,
                            error
                        );
                        self.release_master_lease(master_lease.as_deref());
                        reply.error(
                            if source_label == "master"
                                || error.kind() != std::io::ErrorKind::NotFound
                            {
                                fuser::Errno::EIO
                            } else {
                                fuser::Errno::ENOENT
                            },
                        );
                        return;
                    }
                }
            }
        };

        let mut size = match file.metadata() {
            Ok(metadata) => metadata.len(),
            Err(_) => {
                self.release_master_lease(master_lease.as_deref());
                reply.error(fuser::Errno::EIO);
                return;
            }
        };

        if source_label == "cache" && size != node.attr.size {
            tracing::warn!(
                "FUSE cache size mismatch: master_id={} ino={} name={:?} relative_path={:?} cache_path={:?} expected_size={} actual_size={}",
                master_id,
                ino,
                node.name,
                node.relative_path,
                source_path,
                node.attr.size,
                size
            );

            let cache_is_empty = size == 0;

            let should_fallback = if cache_is_empty {
                // An empty cache file cannot provide useful content.
                // Unlike a nonempty cache, it may trigger automatic activation.
                match &self.availability {
                    Some((manager, runtime)) => {
                        match runtime.block_on(
                            manager.ensure_online_and_acquire_lease_with_trigger(
                                &master_id,
                                false,
                                crate::config::MasterTrigger::OnReadMiss,
                            ),
                        ) {
                            Ok(_) => true,
                            Err(error) => {
                                tracing::warn!(
                                    "Could not activate master for empty cache file: master_id={} ino={} error={}",
                                    master_id,
                                    ino,
                                    error
                                );
                                reply.error(fuser::Errno::EIO);
                                return;
                            }
                        }
                    }
                    None => {
                        tracing::warn!(
                            "Cannot serve empty cache file without master availability: master_id={} ino={}",
                            master_id,
                            ino
                        );
                        reply.error(fuser::Errno::EIO);
                        return;
                    }
                }
            } else {
                // A nonempty cache remains usable offline. Only fall back
                // when readiness can be confirmed without waking the master.
                match &self.availability {
                    Some((manager, runtime)) => {
                        match runtime.block_on(manager.try_acquire_lease_if_online(&master_id)) {
                            Ok(true) => true,
                            Ok(false) => {
                                tracing::warn!(
                                    "Serving nonempty cache despite size mismatch; master is offline: master_id={} ino={} cache_path={:?}",
                                    master_id,
                                    ino,
                                    source_path
                                );
                                false
                            }
                            Err(error) => {
                                tracing::warn!(
                                    "Could not check master readiness; serving nonempty cache despite size mismatch: master_id={} ino={} error={}",
                                    master_id,
                                    ino,
                                    error
                                );
                                false
                            }
                        }
                    }
                    None => {
                        tracing::warn!(
                            "Serving nonempty cache despite size mismatch; master availability is not configured: master_id={} ino={}",
                            master_id,
                            ino
                        );
                        false
                    }
                }
            };

            if should_fallback {
                // The manager has already acquired a lease for this master.
                master_lease = Some(master_id.clone());

                let Some(master_path) = master_config
                    .resolve_local_relative_path(node.mapping_index, &node.relative_path)
                else {
                    tracing::error!(
                        "Cannot resolve master fallback path: master_id={} ino={} relative_path={:?}",
                        master_id,
                        ino,
                        node.relative_path
                    );
                    self.release_master_lease(master_lease.take().as_deref());
                    reply.error(fuser::Errno::EIO);
                    return;
                };

                let master_file = match std::fs::File::open(&master_path) {
                    Ok(file) => file,
                    Err(error) => {
                        tracing::error!(
                            "Master fallback open failed: master_id={} ino={} path={:?} error={}",
                            master_id,
                            ino,
                            master_path,
                            error
                        );
                        self.release_master_lease(master_lease.take().as_deref());
                        reply.error(fuser::Errno::EIO);
                        return;
                    }
                };

                let master_size = match master_file.metadata() {
                    Ok(metadata) => metadata.len(),
                    Err(error) => {
                        tracing::error!(
                            "Master fallback metadata failed: master_id={} ino={} path={:?} error={}",
                            master_id,
                            ino,
                            master_path,
                            error
                        );
                        self.release_master_lease(master_lease.take().as_deref());
                        reply.error(fuser::Errno::EIO);
                        return;
                    }
                };

                tracing::info!(
                    "Using master fallback after cache size mismatch: master_id={} ino={} path={:?} expected_size={} actual_size={}",
                    master_id,
                    ino,
                    master_path,
                    node.attr.size,
                    master_size
                );

                file = master_file;
                source_path = master_path;
                source_label = "master";
                size = master_size;
            }
        }

        if source_label == "master" && size != node.attr.size {
            tracing::warn!(
                "FUSE master size mismatch; serving opened master file: master_id={} ino={} name={:?} relative_path={:?} master_path={:?} expected_size={} actual_size={}",
                master_id,
                ino,
                node.name,
                node.relative_path,
                source_path,
                node.attr.size,
                size
            );
        }

        let file_handle = fuser::FileHandle(
            self.next_file_handle
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        );

        let file = Arc::new(file);

        let lease_guard = master_lease.take().and_then(|master_id| {
            self.availability.as_ref().map(|(manager, runtime)| {
                crate::staging::MasterLeaseGuard::new(
                    Arc::clone(manager),
                    runtime.clone(),
                    master_id,
                )
            })
        });

        let staged_guard = if source_label == "cache" {
            self.staged_open_guard(&node, &source_path)
        } else {
            None
        };

        let backing = crate::staging::HandleBacking::new(
            Arc::clone(&file),
            source_label,
            lease_guard,
            staged_guard,
        );

        // Stage only when the namespace agrees with the master about the file
        // size; otherwise the staged copy would immediately fail its own size
        // check on the next open.
        if source_label == "master" && size == node.attr.size {
            self.start_staging_copy(&node, &file, size, &backing, auto_refresh_eligible);
        }

        write_lock(&self.open_files, "ViewFilesystem.open_files").insert(
            file_handle,
            OpenFile {
                backing: Arc::new(std::sync::Mutex::new(Some(backing))),
                deferred_master: None,
                pending_waiters: Arc::new(std::sync::Mutex::new(Vec::new())),
                released: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                size,
                node: node.clone(),
                auto_refresh_eligible,
            },
        );

        reply.opened(file_handle, fuser::FopenFlags::empty());
    }

    fn statfs(&self, req: &Request, _ino: INodeNo, reply: fuser::ReplyStatfs) {
        if !self.request_allowed(req) {
            reply.error(fuser::Errno::EACCES);
            return;
        }

        let Some(cache) = self.cache.as_ref() else {
            reply.statfs(0, 0, 0, 0, 0, 0, 0, 0);
            return;
        };

        let stat = match cache.filesystem_stat() {
            Ok(stat) => stat,
            Err(_) => {
                reply.error(fuser::Errno::EIO);
                return;
            }
        };

        reply.statfs(
            stat.f_blocks,
            stat.f_bfree,
            stat.f_bavail,
            stat.f_files,
            stat.f_ffree,
            stat.f_bsize as u32,
            stat.f_namemax as u32,
            stat.f_frsize as u32,
        );
    }
    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: fuser::FileHandle,
        _flags: fuser::OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        _flush: bool,
        reply: fuser::ReplyEmpty,
    ) {
        if let Some(open_file) =
            write_lock(&self.open_files, "ViewFilesystem.open_files").remove(&fh)
        {
            release_open_file(open_file, self.mount_playback_gate().as_ref());
        }
        reply.ok();
    }

    fn read(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: fuser::FileHandle,
        offset: u64,
        size: u32,
        _flags: fuser::OpenFlags,
        _lock_owner: Option<fuser::LockOwner>,
        reply: fuser::ReplyData,
    ) {
        if !self.request_allowed(req) {
            reply.error(fuser::Errno::EACCES);
            return;
        }

        let open_file = {
            let open_files = read_lock(&self.open_files, "ViewFilesystem.open_files");

            let Some(open_file) = open_files.get(&fh).cloned() else {
                reply.error(fuser::Errno::EBADF);
                return;
            };

            open_file
        };

        let needs_deferred_open = open_file.deferred_master.is_some()
            && open_file
                .backing
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_none();

        if !needs_deferred_open {
            self.read_from_open_file(open_file, ino, fh, offset, size, reply);
            return;
        }

        let Some(gate) = self.mount_playback_gate() else {
            tracing::error!(
                "Deferred master read has no registered mount playback gate: ino={} fh={}",
                ino,
                fh.0
            );
            reply.error(fuser::Errno::EIO);
            return;
        };

        let Some(deferred) = open_file.deferred_master.as_ref() else {
            reply.error(fuser::Errno::EIO);
            return;
        };

        let (master_id, jellyfin_path) = {
            let state = deferred
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (state.master_id.clone(), state.jellyfin_path.clone())
        };

        let Some((manager, runtime)) = &self.availability else {
            tracing::error!(
                "Deferred master read has no availability runtime: master_id={}",
                master_id
            );
            reply.error(fuser::Errno::EIO);
            return;
        };

        let filesystem = self.clone();
        let runtime = runtime.clone();
        let callback_runtime = runtime.clone();
        let manager_for_bypass = Arc::clone(manager);
        let callback_open_file = open_file.clone();
        let callback_deferred = Arc::clone(deferred);

        let callback_master_id = master_id.clone();
        let callback_jellyfin_path = jellyfin_path.clone();
        let callback: crate::playback_gate::DeferredReply = Box::new(move |result| match result {
            Ok((lease, auto_refresh_eligible, playback_authorized)) => {
                if callback_open_file
                    .released
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    reply.error(fuser::Errno::EBADF);
                    return;
                }

                {
                    let mut state = callback_deferred
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());

                    if state.lease.is_none() {
                        state.lease = Some(lease);
                    }
                }

                let filesystem = filesystem.clone();
                callback_runtime.spawn_blocking(move || {
                    filesystem.complete_deferred_read(
                        callback_open_file,
                        ReadRequest {
                            ino,
                            fh,
                            offset,
                            size,
                            reply,
                        },
                        auto_refresh_eligible,
                        playback_authorized,
                    );
                });
            }
            Err(error) => {
                let errno = match &error {
                    crate::playback_gate::DeferredReadError::TimedOut => fuser::Errno::ETIMEDOUT,
                    crate::playback_gate::DeferredReadError::AccessDenied(_) => {
                        fuser::Errno::EACCES
                    }
                    crate::playback_gate::DeferredReadError::Cancelled => fuser::Errno::EBADF,
                    crate::playback_gate::DeferredReadError::Failed(_) => fuser::Errno::EIO,
                };

                tracing::debug!(
                    master_id = %callback_master_id,
                    jellyfin_path = %callback_jellyfin_path.display(),
                    error = %error,
                    errno = ?errno,
                    "Deferred playback read could not be completed."
                );
                reply.error(errno);
            }
        });

        match crate::playback_gate::defer_read(&gate, &master_id, &jellyfin_path, callback) {
            crate::playback_gate::Admission::Queued(waiter_id) => {
                open_file
                    .pending_waiters
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(waiter_id);

                // Close the race where release() drains the waiter list just
                // before this read registers its waiter ID.
                if open_file
                    .released
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    crate::playback_gate::cancel_waiter(&gate, waiter_id);
                }
            }
            crate::playback_gate::Admission::Bypass(callback) => {
                // Bypass the playback wait, not master lease protection.
                // Acquire only if the master is already online; never wake it.
                let bypass_master_id = master_id.clone();
                let bypass_runtime = runtime.clone();

                runtime.spawn(async move {
                    let result = acquire_playback_bypass_lease(
                        manager_for_bypass,
                        bypass_runtime,
                        bypass_master_id,
                    )
                    .await;

                    callback(
                        result
                            .map(|lease| (lease, false, false))
                            .map_err(crate::playback_gate::DeferredReadError::Failed),
                    );
                });
            }
            crate::playback_gate::Admission::Closed(callback) => {
                callback(Err(crate::playback_gate::DeferredReadError::Failed(
                    "FUSE mount playback gate is closed".into(),
                )));
            }
        }
    }

    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: fuser::ReplyEntry) {
        if !self.request_allowed(req) {
            reply.error(fuser::Errno::EACCES);
            return;
        }
        let namespace = read_lock(&self.namespace, "ViewFilesystem.namespace");
        let nodes = &namespace.nodes;
        let entries = &namespace.entries;

        let name = name.to_string_lossy();
        let key = (parent, name.into_owned());

        let Some(&child_ino) = entries.get(&key) else {
            reply.error(fuser::Errno::ENOENT);
            return;
        };

        let Some(child) = nodes.get(&child_ino) else {
            reply.error(fuser::Errno::ENOENT);
            return;
        };

        // Ensure the node's recorded parent matches the lookup parent.
        if child.parent != parent {
            reply.error(fuser::Errno::ENOENT);
            return;
        }

        reply.entry(
            &std::time::Duration::from_secs(1),
            &child.attr,
            fuser::Generation(0),
        );
    }
    fn getattr(
        &self,
        req: &Request,
        ino: INodeNo,
        _fh: Option<fuser::FileHandle>,
        reply: fuser::ReplyAttr,
    ) {
        if !self.request_allowed(req) {
            reply.error(fuser::Errno::EACCES);
            return;
        }
        let node = {
            let namespace = read_lock(&self.namespace, "ViewFilesystem.namespace");
            let nodes = &namespace.nodes;

            let Some(node) = nodes.get(&ino) else {
                reply.error(fuser::Errno::ENOENT);
                return;
            };

            node.clone()
        };

        reply.attr(&std::time::Duration::from_secs(1), &node.attr);
    }

    fn readdir(
        &self,
        req: &Request,
        ino: INodeNo,
        _fh: fuser::FileHandle,
        offset: u64,
        mut reply: fuser::ReplyDirectory,
    ) {
        if !self.request_allowed(req) {
            reply.error(fuser::Errno::EACCES);
            return;
        }
        let node = {
            let namespace = read_lock(&self.namespace, "ViewFilesystem.namespace");
            let nodes = &namespace.nodes;

            let Some(node) = nodes.get(&ino) else {
                reply.error(fuser::Errno::ENOENT);
                return;
            };

            node.clone()
        };

        if node.attr.kind != FileType::Directory {
            reply.error(fuser::Errno::ENOTDIR);
            return;
        }

        let children: Vec<VirtualNode> = {
            let namespace = read_lock(&self.namespace, "ViewFilesystem.namespace");
            let nodes = &namespace.nodes;
            let children = &namespace.children;

            children
                .get(&ino)
                .into_iter()
                .flatten()
                .filter_map(|child_ino| nodes.get(child_ino))
                .cloned()
                .collect()
        };

        let parent_ino = if ino == INodeNo(1) { ino } else { node.parent };

        let entries = std::iter::once((ino, FileType::Directory, "."))
            .chain(std::iter::once((parent_ino, FileType::Directory, "..")))
            .chain(
                children
                    .iter()
                    .map(|child| (child.ino, child.attr.kind, child.name.as_str())),
            );

        for (index, (child_ino, kind, name)) in entries.enumerate() {
            let entry_offset = index as u64 + 1;

            if entry_offset <= offset {
                continue;
            }

            if reply.add(child_ino, entry_offset, kind, name) {
                break;
            }
        }

        reply.ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releasing_deferred_open_wakes_initializer_and_drains_waiters() {
        let node = VirtualNode {
            ino: fuser::INodeNo(2),
            parent: fuser::INodeNo(1),
            name: "movie.mkv".into(),
            mapping_index: 0,
            relative_path: PathBuf::from("Movies/Test/movie.mkv"),
            attr: FileAttr {
                ino: fuser::INodeNo(2),
                size: 128,
                blocks: 1,
                atime: std::time::UNIX_EPOCH,
                mtime: std::time::UNIX_EPOCH,
                ctime: std::time::UNIX_EPOCH,
                crtime: std::time::UNIX_EPOCH,
                kind: FileType::RegularFile,
                perm: 0o644,
                nlink: 1,
                uid: 1000,
                gid: 1000,
                rdev: 0,
                blksize: 4096,
                flags: 0,
            },
            cache_relative_path: Some(PathBuf::from("Movies/Test/movie.mkv")),
        };

        let deferred = Arc::new(std::sync::Mutex::new(DeferredMasterOpen {
            path: PathBuf::from("/master/movie.mkv"),
            node: node.clone(),
            master_id: "release-test-master".into(),
            jellyfin_path: PathBuf::from("/media/Movies/Test/movie.mkv"),
            lease: None,
            initializing: true,
            changed: Arc::new(std::sync::Condvar::new()),
        }));
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pending_waiters = Arc::new(std::sync::Mutex::new(vec![41, 42]));

        let open_file = OpenFile {
            backing: Arc::new(std::sync::Mutex::new(None)),
            deferred_master: Some(Arc::clone(&deferred)),
            pending_waiters: Arc::clone(&pending_waiters),
            released: Arc::clone(&released),
            size: node.attr.size,
            node,
            auto_refresh_eligible: false,
        };

        let waiter_state = Arc::clone(&deferred);
        let waiter_released = Arc::clone(&released);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let mut state = waiter_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let changed = Arc::clone(&state.changed);
            started_tx.send(()).unwrap();

            while state.initializing && !waiter_released.load(std::sync::atomic::Ordering::Acquire)
            {
                state = changed
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }

            waiter_released.load(std::sync::atomic::Ordering::Acquire)
        });

        started_rx.recv().unwrap();
        release_open_file(open_file, None);

        assert!(released.load(std::sync::atomic::Ordering::Acquire));
        assert!(pending_waiters.lock().unwrap().is_empty());
        assert!(deferred.lock().unwrap().lease.is_none());
        assert!(
            waiter.join().unwrap(),
            "release must wake the deferred initializer so it can observe EBADF state"
        );
    }

    #[tokio::test]
    async fn playback_bypass_acquires_lease_for_online_master() {
        use crate::config::{
            AvailabilityConfig, FilesystemReadinessConfig, MasterAvailabilityConfig,
            ReadinessConfig,
        };
        use crate::master_availability::MasterAvailabilityManager;

        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                filesystem: FilesystemReadinessConfig {
                    enabled: false,
                    ..Default::default()
                },
                command: Some(crate::config::CommandSpec {
                    program: "true".into(),
                    args: vec![],
                }),
                ..Default::default()
            },
            ..Default::default()
        }));
        manager.register_master(
            "master",
            MasterAvailabilityConfig {
                enabled: true,
                ..Default::default()
            },
            Vec::new(),
        );

        let lease = acquire_playback_bypass_lease(
            Arc::clone(&manager),
            tokio::runtime::Handle::current(),
            "master".to_string(),
        )
        .await
        .expect("an online master should grant a bypass lease");

        assert_eq!(manager.active_leases("master").await.unwrap(), 1);
        drop(lease);

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if manager.active_leases("master").await.unwrap() == 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dropping the bypass lease should release it");
    }

    #[tokio::test]
    async fn playback_bypass_does_not_wake_offline_master() {
        use crate::config::{
            AutomaticCommandPolicy, AvailabilityConfig, FilesystemReadinessConfig,
            LifecycleCommandConfig, ManualCommandPolicy, MasterAvailabilityConfig, ReadinessConfig,
        };
        use crate::master_availability::MasterAvailabilityManager;

        let temp = tempfile::tempdir().unwrap();
        let wake_marker = temp.path().join("wake-was-called");
        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                filesystem: FilesystemReadinessConfig {
                    enabled: false,
                    ..Default::default()
                },
                command: Some(crate::config::CommandSpec {
                    program: "false".into(),
                    args: vec![],
                }),
                ..Default::default()
            },
            ..Default::default()
        }));
        manager.register_master(
            "master",
            MasterAvailabilityConfig {
                enabled: true,
                wake: Some(LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: "touch".into(),
                        args: vec![wake_marker.to_string_lossy().into_owned()],
                    },
                    timeout: "1s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    manual: ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                ..Default::default()
            },
            Vec::new(),
        );

        let result = acquire_playback_bypass_lease(
            Arc::clone(&manager),
            tokio::runtime::Handle::current(),
            "master".to_string(),
        )
        .await;

        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("offline master unexpectedly granted a bypass lease"),
        };
        assert!(error.contains("offline; playback gate bypassed"));
        assert_eq!(manager.active_leases("master").await.unwrap(), 0);
        assert!(
            !wake_marker.exists(),
            "bypass must not run the wake command"
        );
    }

    #[test]
    fn filesystem_stages_file_through_attached_staging_cache() {
        let master_dir = tempfile::tempdir().unwrap();
        let staging_dir = tempfile::tempdir().unwrap();
        let relative = PathBuf::from("Movies/Test/movie.mkv");
        let source_path = master_dir.path().join(&relative);
        std::fs::create_dir_all(source_path.parent().unwrap()).unwrap();

        let content = b"reflection staging handoff regression";
        std::fs::write(&source_path, content).unwrap();
        let file = Arc::new(std::fs::File::open(&source_path).unwrap());
        let size = file.metadata().unwrap().len();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "filesystem-staging-authorization-test".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_dir.path().to_string_lossy().into_owned(),
            }],
        };

        let selected = vec![SelectedMedia {
            item_id: "movie1".to_string(),
            path: "/media/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new_with_optional_cache_stores(
            &master,
            None,
            Vec::new(),
            &selected,
            ViewFilesystemOptions {
                read_refresh_tx,
                read_completion_threshold: 0,
                io_stats,
                uid: 1000,
                gid: 1000,
            },
        );

        let staging_config = crate::config::CacheConfig {
            id: "reflection-stage".to_string(),
            path: staging_dir.path().to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: true,
            max_reconciliation_deletion_percentage: Default::default(),
            role: crate::config::CacheRole::Staging,
            staging: Some(crate::config::StagingConfig::default()),
        };
        let staging = crate::staging::StagingCache::new(
            &staging_config,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
        filesystem.set_staging(Some(Arc::clone(&staging)));

        let mut node = read_lock(&filesystem.namespace, "filesystem staging test namespace")
            .nodes
            .values()
            .find(|node| node.relative_path == relative)
            .expect("selected file should exist in the filesystem namespace")
            .clone();
        node.cache_relative_path = Some(relative.clone());

        // The same handle must remain on the master without an active session.
        let backing = crate::staging::HandleBacking::new(Arc::clone(&file), "master", None, None);
        filesystem.start_staging_copy(&node, &file, size, &backing, false);

        assert_eq!(backing.source(), "master");
        assert!(!backing.has_ticket());
        assert_eq!(staging.snapshot().staged_files, 0);

        let master_id = master.id.clone();

        // A session for a different file must not authorize this handle.
        crate::playback_gate::set_test_active_session(
            &master_id,
            std::path::Path::new("/media/Movies/Test/other.mkv"),
        );
        std::thread::sleep(std::time::Duration::from_millis(1100));
        filesystem.start_staging_copy(&node, &file, size, &backing, false);

        assert_eq!(backing.source(), "master");
        assert!(!backing.has_ticket());
        assert_eq!(staging.snapshot().staged_files, 0);

        // The exact matching session should authorize this same handle.
        crate::playback_gate::set_test_active_session(
            &master_id,
            &std::path::Path::new("/media").join(&relative),
        );
        std::thread::sleep(std::time::Duration::from_millis(1100));
        filesystem.start_staging_copy(&node, &file, size, &backing, false);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while backing.source() != "cache" && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert_eq!(backing.source(), "cache");
        assert_eq!(
            std::fs::read(
                staging_dir
                    .path()
                    .join("filesystem-staging-authorization-test")
                    .join(&relative)
            )
            .unwrap(),
            content,
        );
        assert_eq!(staging.snapshot().staged_files, 1);
    }

    #[test]
    fn deferred_master_read_hands_off_to_staging_cache() {
        use std::thread;

        let master_dir = tempfile::tempdir().unwrap();
        let staging_dir = tempfile::tempdir().unwrap();
        let relative = PathBuf::from("Movies/Test/movie.mkv");
        let source_path = master_dir.path().join(&relative);
        std::fs::create_dir_all(source_path.parent().unwrap()).unwrap();

        let content = b"end-to-end playback polling staging handoff";
        std::fs::write(&source_path, content).unwrap();
        let file = Arc::new(std::fs::File::open(&source_path).unwrap());
        let size = file.metadata().unwrap().len();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "local-test-token".to_string(),
                user_id: "local-test-user".to_string(),
                request_timeout: Some("5s".to_string()),
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_dir.path().to_string_lossy().into_owned(),
            }],
        };

        let selected = vec![SelectedMedia {
            item_id: "movie1".to_string(),
            path: "/media/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let manager = Arc::new(crate::master_availability::MasterAvailabilityManager::new(
            crate::config::AvailabilityConfig {
                enabled: true,
                readiness: crate::config::ReadinessConfig {
                    filesystem: crate::config::FilesystemReadinessConfig {
                        enabled: false,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
        ));
        manager.register_master(
            "master",
            crate::config::MasterAvailabilityConfig {
                enabled: true,
                activation: vec![crate::config::ActivationTrigger::OnReadMiss],
                ..Default::default()
            },
            Vec::new(),
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));
        let mut filesystem = ViewFilesystem::new_with_optional_cache_stores(
            &master,
            None,
            Vec::new(),
            &selected,
            ViewFilesystemOptions {
                read_refresh_tx,
                read_completion_threshold: 0,
                io_stats,
                uid: 1000,
                gid: 1000,
            },
        );
        filesystem.set_availability_manager(Arc::clone(&manager), runtime.handle().clone());

        let staging_config = crate::config::CacheConfig {
            id: "reflection-stage".to_string(),
            path: staging_dir.path().to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: true,
            max_reconciliation_deletion_percentage: Default::default(),
            role: crate::config::CacheRole::Staging,
            staging: Some(crate::config::StagingConfig::default()),
        };
        let staging = crate::staging::StagingCache::new(
            &staging_config,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
        filesystem.set_staging(Some(Arc::clone(&staging)));

        let node = read_lock(&filesystem.namespace, "playback handoff test namespace")
            .nodes
            .values()
            .find(|node| node.relative_path == relative)
            .expect("selected file should exist in the namespace")
            .clone();

        runtime.block_on(manager.acquire_lease("master")).unwrap();
        let playback_lease = crate::staging::MasterLeaseGuard::new(
            Arc::clone(&manager),
            runtime.handle().clone(),
            "master".to_string(),
        );

        assert_eq!(
            runtime.block_on(manager.active_leases("master")).unwrap(),
            1
        );

        let backing = crate::staging::HandleBacking::new(
            Arc::clone(&file),
            "master",
            Some(playback_lease),
            None,
        );

        // A queued playback grant remains valid even if the /Sessions
        // snapshot has expired by the time the deferred open is completed.
        ViewFilesystem::apply_playback_authorization(&backing, true);
        assert!(backing.is_authorized());
        filesystem.start_staging_copy(&node, &file, size, &backing, false);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while backing.source() != "cache" && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(10));
        }

        assert_eq!(backing.source(), "cache");
        let staged_relative = node
            .cache_relative_path
            .as_deref()
            .expect("staging request should have a cache-relative path");
        let staged_master_id = read_lock(&filesystem.master, "playback handoff test master")
            .id
            .clone();
        let staged_path = staging
            .lookup(&staged_master_id, staged_relative)
            .expect("successfully staged file should be indexed");
        assert_eq!(std::fs::read(staged_path).unwrap(), content);
        assert_eq!(staging.snapshot().staged_files, 1);

        drop(backing);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while runtime.block_on(manager.active_leases("master")).unwrap() != 0
            && std::time::Instant::now() < deadline
        {
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            runtime.block_on(manager.active_leases("master")).unwrap(),
            0
        );
    }

    #[test]
    fn namespace_contains_selected_file() {
        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: "/tmp/media".to_string(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: "/tmp/cache".to_string(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);

        let selected = vec![SelectedMedia {
            item_id: "movie1".to_string(),
            path: "/media/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let read_completion_threshold = 0;

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new(
            &master,
            cache,
            &selected,
            read_refresh_tx,
            read_completion_threshold,
            io_stats,
        );

        assert!(
            filesystem
                .namespace
                .read()
                .unwrap()
                .nodes
                .values()
                .any(|node| {
                    node.relative_path == std::path::Path::new("Movies/Test/movie.mkv")
                })
        );
    }
    #[test]
    fn namespace_attributes_use_configured_uid_gid() {
        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: "/tmp/media".to_string(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: "/tmp/cache".to_string(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let selected = vec![SelectedMedia {
            item_id: "movie1".to_string(),
            path: "/media/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new_with_cache_stores(
            &master,
            CacheStore::new(&cache_config),
            vec![],
            &selected,
            ViewFilesystemOptions {
                read_refresh_tx,
                read_completion_threshold: 0,
                io_stats,
                uid: 1234,
                gid: 2345,
            },
        );

        let namespace_guard_for_nodes = filesystem.namespace.read().unwrap();
        let nodes = &namespace_guard_for_nodes.nodes;

        let root = nodes.get(&INodeNo(1)).unwrap();
        assert_eq!(root.attr.uid, 1234);
        assert_eq!(root.attr.gid, 2345);

        let movie = nodes
            .values()
            .find(|node| node.relative_path == std::path::Path::new("Movies/Test/movie.mkv"))
            .unwrap();

        assert_eq!(movie.attr.uid, 1234);
        assert_eq!(movie.attr.gid, 2345);
    }
    #[test]
    fn namespace_refresh_replaces_selected_files_without_remount() {
        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: "/tmp/media".to_string(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: "/tmp/cache".to_string(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);

        let initial = vec![SelectedMedia {
            item_id: "old".to_string(),
            path: "/media/Movies/old.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let replacement = vec![
            SelectedMedia {
                item_id: "old".to_string(),
                path: "/media/Movies/old.mkv".to_string(),
                item_type: crate::jellyfin::MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["test".to_string()],
            },
            SelectedMedia {
                item_id: "new".to_string(),
                path: "/media/Movies/new.mkv".to_string(),
                item_type: crate::jellyfin::MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["test".to_string()],
            },
        ];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem =
            ViewFilesystem::new(&master, cache, &initial, read_refresh_tx, 0, io_stats);

        let old_inode = {
            let namespace_guard_for_nodes = filesystem.namespace.read().unwrap();
            let nodes = &namespace_guard_for_nodes.nodes;

            let old = nodes
                .values()
                .find(|node| node.relative_path == std::path::Path::new("Movies/old.mkv"))
                .expect("initial old.mkv node should exist");

            old.ino
        };

        filesystem.reload_namespace(&replacement);

        let namespace_guard_for_nodes = filesystem.namespace.read().unwrap();
        let nodes = &namespace_guard_for_nodes.nodes;

        let refreshed_old_inode = nodes
            .values()
            .find(|node| node.relative_path == std::path::Path::new("Movies/old.mkv"))
            .expect("refreshed old.mkv node should exist")
            .ino;

        let new_inode = nodes
            .values()
            .find(|node| node.relative_path == std::path::Path::new("Movies/new.mkv"))
            .expect("new.mkv node should exist")
            .ino;

        assert_eq!(
            refreshed_old_inode, old_inode,
            "inode for an unchanged path must survive namespace refresh"
        );

        assert_ne!(
            new_inode, old_inode,
            "a newly added path must receive a distinct inode"
        );
    }
    #[test]
    fn namespace_indexes_match_nodes_and_preserve_child_order() {
        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: "/tmp/media".to_string(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: "/tmp/cache".to_string(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);

        let selected = vec![
            SelectedMedia {
                item_id: "z".to_string(),
                path: "/media/Movies/Zulu.mkv".to_string(),
                item_type: crate::jellyfin::MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["test".to_string()],
            },
            SelectedMedia {
                item_id: "a".to_string(),
                path: "/media/Movies/Alpha.mkv".to_string(),
                item_type: crate::jellyfin::MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["test".to_string()],
            },
            SelectedMedia {
                item_id: "m".to_string(),
                path: "/media/Movies/Middle.mkv".to_string(),
                item_type: crate::jellyfin::MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["test".to_string()],
            },
        ];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem =
            ViewFilesystem::new(&master, cache, &selected, read_refresh_tx, 0, io_stats);

        let namespace_guard = filesystem.namespace.read().unwrap();
        let nodes = &namespace_guard.nodes;
        let entries = &namespace_guard.entries;
        let children = &namespace_guard.children;

        let root = INodeNo(1);

        let movie_dir_ino = *entries
            .get(&(root, "Movies".to_string()))
            .expect("Movies directory must be indexed");

        let movie_children = children
            .get(&movie_dir_ino)
            .expect("Movies directory must have indexed children");

        let child_names: Vec<&str> = movie_children
            .iter()
            .map(|ino| {
                nodes
                    .get(ino)
                    .expect("indexed child must exist in nodes")
                    .name
                    .as_str()
            })
            .collect();

        assert_eq!(
            child_names,
            vec!["Alpha.mkv", "Middle.mkv", "Zulu.mkv"],
            "children index must preserve alphabetical readdir order"
        );

        for &child_ino in movie_children {
            let child = nodes
                .get(&child_ino)
                .expect("child inode must exist in nodes");

            assert_eq!(
                entries.get(&(child.parent, child.name.clone())),
                Some(&child.ino),
                "entries index must resolve every child back to its inode"
            );
        }

        assert_eq!(
            movie_children.len(),
            3,
            "Movies directory must contain exactly the three selected files"
        );
    }

    #[test]
    fn namespace_keeps_identical_relative_paths_from_multiple_mappings_distinct() {
        let temp = tempfile::tempdir().unwrap();
        let cache_root = temp.path().join("cache");

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![
                crate::config::PathMapping {
                    jellyfin: "/data/movies".to_string(),
                    local: temp.path().join("movies").to_string_lossy().into_owned(),
                },
                crate::config::PathMapping {
                    jellyfin: "/data/tv".to_string(),
                    local: temp.path().join("tv").to_string_lossy().into_owned(),
                },
            ],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let selected = vec![
            SelectedMedia {
                item_id: "movie".to_string(),
                path: "/data/movies/foo.mkv".to_string(),
                item_type: crate::jellyfin::MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["test".to_string()],
            },
            SelectedMedia {
                item_id: "tv".to_string(),
                path: "/data/tv/foo.mkv".to_string(),
                item_type: crate::jellyfin::MediaType::Episode,
                priority: 100,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["test".to_string()],
            },
        ];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new(
            &master,
            CacheStore::new(&cache_config),
            &selected,
            read_refresh_tx,
            0,
            io_stats,
        );

        let namespace_guard_for_nodes = filesystem.namespace.read().unwrap();
        let nodes = &namespace_guard_for_nodes.nodes;

        let movie = nodes
            .values()
            .find(|node| {
                node.mapping_index == 0 && node.relative_path == std::path::Path::new("foo.mkv")
            })
            .expect("movie mapping must retain foo.mkv");

        let tv = nodes
            .values()
            .find(|node| {
                node.mapping_index == 1 && node.relative_path == std::path::Path::new("foo.mkv")
            })
            .expect("TV mapping must retain foo.mkv");

        assert_ne!(movie.ino, tv.ino);

        let namespace_guard = filesystem.namespace.read().unwrap();
        let path_to_inode = &namespace_guard.path_to_inode;

        assert!(path_to_inode.contains_key(&PathBuf::from("movies/foo.mkv")));
        assert!(path_to_inode.contains_key(&PathBuf::from("tv/foo.mkv")));

        assert_eq!(
            path_to_inode.get(&PathBuf::from("movies/foo.mkv")),
            Some(&movie.ino)
        );
        assert_eq!(
            path_to_inode.get(&PathBuf::from("tv/foo.mkv")),
            Some(&tv.ino)
        );
    }

    #[test]
    fn snapshot_restores_identical_relative_paths_from_multiple_mappings() {
        let temp = tempfile::tempdir().unwrap();

        let movies_root = temp.path().join("movies");
        let tv_root = temp.path().join("tv");
        let cache_root = temp.path().join("cache");

        std::fs::create_dir_all(&movies_root).unwrap();
        std::fs::create_dir_all(&tv_root).unwrap();

        std::fs::write(movies_root.join("foo.mkv"), b"movie").unwrap();
        std::fs::write(tv_root.join("foo.mkv"), b"episode").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![
                crate::config::PathMapping {
                    jellyfin: "/data/movies".to_string(),
                    local: movies_root.to_string_lossy().into_owned(),
                },
                crate::config::PathMapping {
                    jellyfin: "/data/tv".to_string(),
                    local: tv_root.to_string_lossy().into_owned(),
                },
            ],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new(
            &master,
            CacheStore::new(&cache_config),
            &[],
            read_refresh_tx,
            0,
            io_stats,
        );

        let snapshot = crate::namespace_snapshot::scan(&master).unwrap();

        filesystem.reload_master_namespace(&snapshot).unwrap();

        let namespace_guard_for_nodes = filesystem.namespace.read().unwrap();
        let nodes = &namespace_guard_for_nodes.nodes;

        let movie = nodes
            .values()
            .find(|node| {
                node.mapping_index == 0 && node.relative_path == std::path::Path::new("foo.mkv")
            })
            .expect("snapshot must restore movie foo.mkv");

        let tv = nodes
            .values()
            .find(|node| {
                node.mapping_index == 1 && node.relative_path == std::path::Path::new("foo.mkv")
            })
            .expect("snapshot must restore TV foo.mkv");

        assert_ne!(movie.ino, tv.ino);

        let namespace_guard = filesystem.namespace.read().unwrap();
        let path_to_inode = &namespace_guard.path_to_inode;

        assert_eq!(
            path_to_inode.get(&PathBuf::from("movies/foo.mkv")),
            Some(&movie.ino)
        );
        assert_eq!(
            path_to_inode.get(&PathBuf::from("tv/foo.mkv")),
            Some(&tv.ino)
        );
    }

    #[test]
    fn content_source_uses_matching_mapping_for_second_mapping() {
        let root = std::env::temp_dir().join(format!(
            "jellyfin-policy-cache-mapping-test-{}",
            std::process::id()
        ));

        let local_one = root.join("disk1");
        let local_two = root.join("disk2");

        std::fs::create_dir_all(local_one.join("Movies/Test")).unwrap();
        std::fs::create_dir_all(local_two.join("Movies/Test")).unwrap();

        let first_file = local_one.join("Movies/Test/movie.mkv");
        let second_file = local_two.join("Movies/Test/movie.mkv");

        std::fs::write(&first_file, b"wrong mapping").unwrap();
        std::fs::write(&second_file, b"correct mapping").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![
                crate::config::PathMapping {
                    jellyfin: "/media/tv".to_string(),
                    local: local_one.to_string_lossy().into_owned(),
                },
                crate::config::PathMapping {
                    jellyfin: "/media/movies".to_string(),
                    local: local_two.to_string_lossy().into_owned(),
                },
            ],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: root.join("cache").to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);

        let selected = vec![SelectedMedia {
            item_id: "movie1".to_string(),
            path: "/media/movies/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem =
            ViewFilesystem::new(&master, cache, &selected, read_refresh_tx, 0, io_stats);

        let node = filesystem
            .namespace
            .read()
            .unwrap()
            .nodes
            .values()
            .find(|node| node.attr.kind == FileType::RegularFile)
            .unwrap()
            .clone();

        assert_eq!(node.mapping_index, 1);
        assert_eq!(node.attr.size, b"correct mapping".len() as u64);

        match filesystem.content_source_for(&node).unwrap() {
            ContentSource::Master(path) => assert_eq!(path, second_file),
            ContentSource::Cache(_) => panic!("expected master content source"),
        }

        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn content_source_fails_when_master_and_cache_are_unavailable() {
        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: "/tmp/nonexistent-jellyfin-master".to_string(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: "/tmp/nonexistent-jellyfin-cache".to_string(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);

        let selected = vec![SelectedMedia {
            item_id: "movie1".to_string(),
            path: "/media/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem =
            ViewFilesystem::new(&master, cache, &selected, read_refresh_tx, 0, io_stats);

        let node = filesystem
            .namespace
            .read()
            .unwrap()
            .nodes
            .values()
            .find(|node| node.attr.kind == FileType::RegularFile)
            .unwrap()
            .clone();

        assert_eq!(
            filesystem.content_state_for(&node),
            ContentState::Unavailable
        );

        assert!(matches!(
            filesystem.content_source_for(&node),
            Err(fuser::Errno::EIO)
        ));
    }

    #[test]
    fn content_source_uses_ordered_cache_tiers_and_reloads_them() {
        let root = std::env::temp_dir().join(format!(
            "jellyfin-policy-cache-tier-test-{}",
            std::process::id()
        ));
        let tier1_root = root.join("tier1");
        let tier2_root = root.join("tier2");

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: root.join("missing-master").to_string_lossy().into_owned(),
            }],
        };

        let make_cache = |id: &str, path: &std::path::Path| {
            CacheStore::new(&crate::config::CacheConfig {
                id: id.to_string(),
                path: path.to_string_lossy().into_owned(),
                limits: Some(crate::config::CacheLimits {
                    maximum_size: None,
                    minimum_free_space: None,
                    maximum_file_size: None,
                    limit: None,
                }),

                placement: Default::default(),
                allow_duplicates: false,
                max_reconciliation_deletion_percentage: Default::default(),
                role: Default::default(),
                staging: None,
            })
        };

        let tier1 = make_cache("tier1", &tier1_root);
        let tier2 = make_cache("tier2", &tier2_root);
        let relative_path = PathBuf::from("Movies/Test/movie.mkv");
        let cache_relative_path = master
            .cache_relative_path(std::path::Path::new("/media/Movies/Test/movie.mkv"))
            .unwrap();

        // Initially, only tier 2 contains the file.
        let tier2_path = tier2.path_for(&master.id, &cache_relative_path);
        std::fs::create_dir_all(tier2_path.parent().unwrap()).unwrap();
        std::fs::write(&tier2_path, b"secondary tier").unwrap();

        let selected = vec![SelectedMedia {
            item_id: "movie1".to_string(),
            path: "/media/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new_with_cache_stores(
            &master,
            tier1.clone(),
            vec![tier1.clone(), tier2.clone()],
            &selected,
            ViewFilesystemOptions {
                read_refresh_tx,
                read_completion_threshold: 0,
                io_stats,
                uid: 1000,
                gid: 1000,
            },
        );

        let node = filesystem
            .namespace
            .read()
            .unwrap()
            .nodes
            .values()
            .find(|node| node.relative_path == relative_path)
            .unwrap()
            .clone();

        // Secondary-tier content supplies both namespace metadata and reads.
        assert_eq!(node.attr.size, b"secondary tier".len() as u64);
        assert_eq!(filesystem.content_state_for(&node), ContentState::Cache);
        match filesystem.content_source_for(&node).unwrap() {
            ContentSource::Cache(path) => assert_eq!(path, tier2_path),
            ContentSource::Master(_) => panic!("expected cached content source"),
        }

        // When both tiers contain the file, tier 1 wins.
        let tier1_path = tier1.path_for(&master.id, &cache_relative_path);
        std::fs::create_dir_all(tier1_path.parent().unwrap()).unwrap();
        std::fs::write(&tier1_path, b"primary tier").unwrap();

        match filesystem.content_source_for(&node).unwrap() {
            ContentSource::Cache(path) => assert_eq!(path, tier1_path),
            ContentSource::Master(_) => panic!("expected cached content source"),
        }

        // Reloading the tier order makes tier 2 take precedence.
        filesystem.reload_cache_stores(&[tier2.clone(), tier1.clone()]);

        match filesystem.content_source_for(&node).unwrap() {
            ContentSource::Cache(path) => assert_eq!(path, tier2_path),
            ContentSource::Master(_) => panic!("expected cached content source"),
        }

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn content_source_uses_cache_when_master_is_unavailable() {
        use crate::Path;
        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: "/tmp/nonexistent-jellyfin-master".to_string(),
            }],
        };

        let cache_root =
            std::env::temp_dir().join(format!("jellyfin-policy-cache-test-{}", std::process::id()));

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);

        let relative_path = PathBuf::from("Movies/Test/movie.mkv");

        let cache_relative_path = master
            .cache_relative_path(Path::new("/media/Movies/Test/movie.mkv"))
            .unwrap();

        let cache_path = cache.path_for(&master.id, &cache_relative_path);

        std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        std::fs::write(&cache_path, b"cached movie").unwrap();

        let selected = vec![SelectedMedia {
            item_id: "movie1".to_string(),
            path: "/media/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem =
            ViewFilesystem::new(&master, cache, &selected, read_refresh_tx, 0, io_stats);

        let node = filesystem
            .namespace
            .read()
            .unwrap()
            .nodes
            .values()
            .find(|node| node.relative_path == relative_path)
            .unwrap()
            .clone();

        assert_eq!(filesystem.content_state_for(&node), ContentState::Cache);

        match filesystem.content_source_for(&node) {
            Ok(ContentSource::Cache(path)) => assert_eq!(path, cache_path),
            Ok(ContentSource::Master(_)) => {
                panic!("expected cached content source");
            }
            Err(error) => {
                panic!("expected cached content source, got {error:?}");
            }
        }

        std::fs::remove_dir_all(cache_root).unwrap();
    }

    #[test]
    fn content_source_prefers_master_when_master_is_available() {
        let master_root = std::env::temp_dir().join(format!(
            "jellyfin-policy-cache-master-source-test-{}",
            std::process::id()
        ));
        let cache_root = std::env::temp_dir().join(format!(
            "jellyfin-policy-cache-cache-source-test-{}",
            std::process::id()
        ));

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.to_string_lossy().into_owned(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);
        let relative_path = PathBuf::from("Movies/Test/movie.mkv");

        let master_path = master_root.join(&relative_path);
        std::fs::create_dir_all(master_path.parent().unwrap()).unwrap();
        std::fs::write(&master_path, b"master movie").unwrap();

        let cache_path = cache.path_for(&master.id, &relative_path);
        std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        std::fs::write(&cache_path, b"cached movie").unwrap();

        let selected = vec![SelectedMedia {
            item_id: "movie1".to_string(),
            path: "/media/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem =
            ViewFilesystem::new(&master, cache, &selected, read_refresh_tx, 0, io_stats);

        let node = filesystem
            .namespace
            .read()
            .unwrap()
            .nodes
            .values()
            .find(|node| node.relative_path == relative_path)
            .unwrap()
            .clone();

        assert_eq!(filesystem.content_state_for(&node), ContentState::Master);

        match filesystem.content_source_for(&node) {
            Ok(ContentSource::Master(path)) => assert_eq!(path, master_path),
            Ok(ContentSource::Cache(_)) => {
                panic!("expected master content source");
            }
            Err(error) => {
                panic!("expected master content source, got {error:?}");
            }
        }

        std::fs::remove_dir_all(master_root).unwrap();
        std::fs::remove_dir_all(cache_root).unwrap();
    }

    #[test]
    fn namespace_refresh_prunes_removed_paths_and_preserves_existing_inodes() {
        let temp = tempfile::tempdir().unwrap();
        let master_root = temp.path().join("master");
        let cache_root = temp.path().join("cache");

        std::fs::create_dir_all(&master_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();

        let retained_path = master_root.join("retained.mkv");
        let removed_path = master_root.join("removed.mkv");

        std::fs::write(&retained_path, b"retained").unwrap();
        std::fs::write(&removed_path, b"removed").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.to_string_lossy().into_owned(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);

        let retained = SelectedMedia {
            item_id: "retained".to_string(),
            path: "/media/retained.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        };

        let removed = SelectedMedia {
            item_id: "removed".to_string(),
            path: "/media/removed.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 1,
            selected_by: vec!["test".to_string()],
        };

        let initial = vec![retained.clone(), removed];
        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem =
            ViewFilesystem::new(&master, cache, &initial, read_refresh_tx, 0, io_stats);

        let retained_relative = PathBuf::from("retained.mkv");
        let removed_relative = PathBuf::from("removed.mkv");

        let original_retained_inode = {
            let namespace = filesystem.namespace.read().unwrap();
            *namespace.path_to_inode.get(&retained_relative).unwrap()
        };

        {
            let namespace = filesystem.namespace.read().unwrap();
            assert!(namespace.path_to_inode.contains_key(&removed_relative));
        }

        filesystem.build_namespace(&[retained]);

        let namespace = filesystem.namespace.read().unwrap();

        assert_eq!(
            namespace.path_to_inode.get(&retained_relative),
            Some(&original_retained_inode),
            "the inode for a path that remains selected should be preserved"
        );

        assert!(
            !namespace.path_to_inode.contains_key(&removed_relative),
            "the path-to-inode index should no longer contain removed paths"
        );

        assert!(
            !namespace
                .nodes
                .values()
                .any(|node| node.relative_path == removed_relative),
            "the rebuilt namespace should no longer contain the removed file node"
        );

        assert_eq!(
            namespace.path_to_inode.len(),
            namespace.nodes.len() - 1,
            "the path-to-inode index should contain only currently indexed paths"
        );
    }

    #[test]
    fn failed_library_namespace_reload_preserves_active_namespace() {
        let temp = tempfile::tempdir().unwrap();
        let master_root = temp.path().join("master");
        let cache_root = temp.path().join("cache");

        std::fs::create_dir_all(&master_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();

        let movie_path = master_root.join("movie.mkv");
        std::fs::write(&movie_path, b"movie content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.to_string_lossy().into_owned(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);
        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new(&master, cache, &[], read_refresh_tx, 0, io_stats);

        let valid_snapshot = crate::namespace_snapshot::scan(&master).unwrap();
        filesystem
            .reload_namespace_from_snapshot(&valid_snapshot, None)
            .unwrap();

        let movie_virtual_path = std::path::PathBuf::from("movie.mkv");
        let original_inode = *filesystem
            .namespace
            .read()
            .unwrap()
            .path_to_inode
            .get(&movie_virtual_path)
            .expect("movie should exist in active library namespace");

        let original_node_count = filesystem.namespace.read().unwrap().nodes.len();

        let mut invalid_snapshot = valid_snapshot.clone();
        invalid_snapshot
            .entries
            .push(crate::namespace_snapshot::NamespaceEntry {
                path: "/outside/invalid.mkv".to_string(),
                kind: crate::namespace_snapshot::EntryKind::File,
                size: 1,
                modified_seconds: 0,
                modified_nanoseconds: 0,
            });

        assert!(
            filesystem
                .reload_namespace_from_snapshot(&invalid_snapshot, None)
                .is_err(),
            "snapshot paths outside configured mappings must be rejected"
        );

        let namespace_guard = filesystem.namespace.read().unwrap();
        let path_to_inode = &namespace_guard.path_to_inode;
        assert_eq!(
            path_to_inode.get(&movie_virtual_path),
            Some(&original_inode)
        );
        assert!(!path_to_inode.contains_key(&std::path::PathBuf::from("/outside/invalid.mkv")));
        drop(namespace_guard);

        assert_eq!(
            filesystem.namespace.read().unwrap().nodes.len(),
            original_node_count
        );

        let mut duplicate_snapshot = valid_snapshot.clone();
        duplicate_snapshot.entries.push(
            duplicate_snapshot
                .entries
                .iter()
                .find(|entry| entry.path == "/media/movie.mkv")
                .expect("test movie should be present in snapshot")
                .clone(),
        );

        let duplicate_error = filesystem
            .reload_namespace_from_snapshot(&duplicate_snapshot, None)
            .expect_err("duplicate snapshot paths must be rejected");
        assert!(
            duplicate_error.contains("duplicate namespace snapshot path"),
            "unexpected error: {duplicate_error}"
        );

        let namespace_guard = filesystem.namespace.read().unwrap();
        let path_to_inode = &namespace_guard.path_to_inode;
        assert_eq!(
            path_to_inode.get(&movie_virtual_path),
            Some(&original_inode),
            "duplicate-path rejection must preserve the active inode mapping"
        );
        drop(namespace_guard);

        assert_eq!(
            filesystem.namespace.read().unwrap().nodes.len(),
            original_node_count,
            "duplicate-path rejection must preserve active nodes"
        );
    }

    #[test]
    fn namespace_metadata_survives_content_loss() {
        let master_root = std::env::temp_dir().join(format!(
            "jellyfin-policy-cache-master-test-{}",
            std::process::id()
        ));

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.to_string_lossy().into_owned(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: std::env::temp_dir()
                .join(format!(
                    "jellyfin-policy-cache-empty-{}",
                    std::process::id()
                ))
                .to_string_lossy()
                .into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let relative_path = PathBuf::from("Movies/Test/movie.mkv");
        let master_path = master_root.join(&relative_path);

        std::fs::create_dir_all(master_path.parent().unwrap()).unwrap();
        std::fs::write(&master_path, b"master movie content").unwrap();

        let metadata = std::fs::metadata(&master_path).unwrap();

        let cache = CacheStore::new(&cache_config);
        let selected = vec![SelectedMedia {
            item_id: "movie1".to_string(),
            path: "/media/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem =
            ViewFilesystem::new(&master, cache, &selected, read_refresh_tx, 0, io_stats);

        let node = filesystem
            .namespace
            .read()
            .unwrap()
            .nodes
            .values()
            .find(|node| node.relative_path == relative_path)
            .unwrap()
            .clone();

        assert_eq!(node.attr.kind, FileType::RegularFile);
        assert_eq!(node.attr.size, metadata.len());
        assert_eq!(node.attr.mtime, metadata.modified().unwrap());

        std::fs::remove_file(&master_path).unwrap();

        assert!(
            filesystem
                .namespace
                .read()
                .unwrap()
                .nodes
                .values()
                .any(|node| node.relative_path == relative_path)
        );

        assert!(matches!(
            filesystem.content_source_for(&node),
            Err(fuser::Errno::EIO)
        ));

        std::fs::remove_dir_all(master_root).unwrap();
    }

    #[test]
    fn fuse_mount_preserves_metadata_and_rejects_unavailable_content() {
        let test_root = tempfile::tempdir().unwrap();
        let master_root = test_root.path().join("master");
        let cache_root = test_root.path().join("cache");
        let mount_root = test_root.path().join("mount");

        std::fs::create_dir_all(&master_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&mount_root).unwrap();

        let relative_path = PathBuf::from("Movies/Test/movie.mkv");
        let master_path = master_root.join(&relative_path);

        std::fs::create_dir_all(master_path.parent().unwrap()).unwrap();
        std::fs::write(&master_path, b"master movie content").unwrap();

        let original_metadata = std::fs::metadata(&master_path).unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.to_string_lossy().into_owned(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);

        let selected = vec![SelectedMedia {
            item_id: "movie1".to_string(),
            path: "/media/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem =
            ViewFilesystem::new(&master, cache, &selected, read_refresh_tx, 0, io_stats);

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, &mount_root, &mount_config).unwrap();

        let virtual_file = mount_root.join(&relative_path);

        let mounted_metadata = std::fs::metadata(&virtual_file).unwrap();

        assert_eq!(mounted_metadata.len(), original_metadata.len());
        assert_eq!(
            mounted_metadata.modified().unwrap(),
            original_metadata.modified().unwrap()
        );

        let content = std::fs::read(&virtual_file).unwrap();
        assert_eq!(content, b"master movie content");

        std::fs::remove_file(&master_path).unwrap();

        let remaining_metadata = std::fs::metadata(&virtual_file).unwrap();

        assert_eq!(remaining_metadata.len(), original_metadata.len());
        assert_eq!(
            remaining_metadata.modified().unwrap(),
            original_metadata.modified().unwrap()
        );

        let error = std::fs::File::open(&virtual_file).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));

        session.umount_and_join().unwrap();
    }
    #[test]
    fn fuse_mount_reports_filesystem_statistics() {
        let test_root = tempfile::tempdir().unwrap();
        let master_root = test_root.path().join("master");
        let cache_root = test_root.path().join("cache");
        let mount_root = test_root.path().join("mount");

        std::fs::create_dir_all(&master_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&mount_root).unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.to_string_lossy().into_owned(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);
        let selected = Vec::new();

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem =
            ViewFilesystem::new(&master, cache, &selected, read_refresh_tx, 0, io_stats);

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-statfs-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, &mount_root, &mount_config).unwrap();

        let path = std::ffi::CString::new(mount_root.to_string_lossy().as_bytes()).unwrap();
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();

        let result = unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) };

        assert_eq!(result, 0);

        let stat = unsafe { stat.assume_init() };

        assert!(stat.f_blocks > 0);
        assert!(stat.f_bsize > 0);

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_mount_statfs_returns_zeroed_values_without_primary_cache() {
        let test_root = tempfile::tempdir().unwrap();
        let master_root = test_root.path().join("master");
        let cache_root = test_root.path().join("cache");
        let mount_root = test_root.path().join("mount");

        std::fs::create_dir_all(&master_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&mount_root).unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.to_string_lossy().into_owned(),
            }],
        };

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new_with_optional_cache_stores(
            &master,
            None,
            vec![],
            &[],
            ViewFilesystemOptions {
                read_refresh_tx,
                read_completion_threshold: 0,
                io_stats,
                uid: 1000,
                gid: 1000,
            },
        );

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-no-cache-statfs-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, &mount_root, &mount_config).unwrap();

        let path = std::ffi::CString::new(mount_root.to_string_lossy().as_bytes()).unwrap();
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();

        let result = unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) };

        assert_eq!(result, 0, "statvfs should succeed without a primary cache");

        let stat = unsafe { stat.assume_init() };

        assert_eq!(stat.f_blocks, 0);
        assert_eq!(stat.f_bfree, 0);
        assert_eq!(stat.f_bavail, 0);
        assert_eq!(stat.f_files, 0);
        assert_eq!(stat.f_ffree, 0);
        assert_eq!(stat.f_bsize, 0);
        assert_eq!(stat.f_namemax, 0);
        assert_eq!(stat.f_frsize, 0);

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_mount_reads_secondary_tier_when_master_is_unavailable() {
        let test_root = tempfile::tempdir().unwrap();
        let master_root = test_root.path().join("master");
        let tier1_root = test_root.path().join("cache-tier1");
        let tier2_root = test_root.path().join("cache-tier2");
        let mount_root = test_root.path().join("mount");

        std::fs::create_dir_all(&master_root).unwrap();
        std::fs::create_dir_all(&tier1_root).unwrap();
        std::fs::create_dir_all(&tier2_root).unwrap();
        std::fs::create_dir_all(&mount_root).unwrap();

        let relative_path = PathBuf::from("Movies/Test/movie.mkv");

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.to_string_lossy().into_owned(),
            }],
        };

        let make_cache = |id: &str, path: &std::path::Path| {
            CacheStore::new(&crate::config::CacheConfig {
                id: id.to_string(),
                path: path.to_string_lossy().into_owned(),
                limits: Some(crate::config::CacheLimits {
                    maximum_size: None,
                    minimum_free_space: None,
                    maximum_file_size: None,
                    limit: None,
                }),

                placement: Default::default(),
                allow_duplicates: false,
                max_reconciliation_deletion_percentage: Default::default(),
                role: Default::default(),
                staging: None,
            })
        };

        let tier1 = make_cache("tier1", &tier1_root);
        let tier2 = make_cache("tier2", &tier2_root);
        let cache_relative_path = master
            .cache_relative_path(std::path::Path::new("/media/Movies/Test/movie.mkv"))
            .unwrap();
        let tier2_path = tier2.path_for(&master.id, &cache_relative_path);

        // The requested file exists only in the secondary cache tier.
        std::fs::create_dir_all(tier2_path.parent().unwrap()).unwrap();
        std::fs::write(&tier2_path, b"secondary tier movie content").unwrap();

        let selected = vec![SelectedMedia {
            item_id: "movie1".to_string(),
            path: "/media/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new_with_cache_stores(
            &master,
            tier1,
            vec![make_cache("tier1", &tier1_root), tier2],
            &selected,
            ViewFilesystemOptions {
                read_refresh_tx,
                read_completion_threshold: 0,
                io_stats,
                uid: 1000,
                gid: 1000,
            },
        );

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-secondary-tier-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, &mount_root, &mount_config).unwrap();

        let virtual_file = mount_root.join(&relative_path);

        let content = std::fs::read(&virtual_file).unwrap();
        assert_eq!(content, b"secondary tier movie content");

        // Confirm the master is unavailable and tier 1 has no copy.
        assert!(!master_root.join(&relative_path).exists());
        assert!(!tier1_root.join("master").join(&relative_path).exists());

        // Repeated reads must continue to serve the secondary-tier copy.
        let content_after_checks = std::fs::read(&virtual_file).unwrap();
        assert_eq!(content_after_checks, b"secondary tier movie content");

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_mount_readdir_lists_virtual_directory_contents() {
        let test_root = tempfile::tempdir().unwrap();
        let master_root = test_root.path().join("master");
        let cache_root = test_root.path().join("cache");
        let mount_root = test_root.path().join("mount");

        std::fs::create_dir_all(&master_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&mount_root).unwrap();

        let movie_a = PathBuf::from("Movies/Test/movie-a.mkv");
        let movie_b = PathBuf::from("Movies/Test/movie-b.mkv");

        let master_a = master_root.join(&movie_a);
        let master_b = master_root.join(&movie_b);

        std::fs::create_dir_all(master_a.parent().unwrap()).unwrap();
        std::fs::write(&master_a, b"movie A content").unwrap();
        std::fs::write(&master_b, b"movie B content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.to_string_lossy().into_owned(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);

        let selected = vec![
            SelectedMedia {
                item_id: "movie-a".to_string(),
                path: "/media/Movies/Test/movie-a.mkv".to_string(),
                item_type: crate::jellyfin::MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 0,
                selected_by: vec!["test".to_string()],
            },
            SelectedMedia {
                item_id: "movie-b".to_string(),
                path: "/media/Movies/Test/movie-b.mkv".to_string(),
                item_type: crate::jellyfin::MediaType::Movie,
                priority: 100,
                rule_order: 0,
                item_order: 1,
                selected_by: vec!["test".to_string()],
            },
        ];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new(
            &master,
            cache,
            &selected,
            read_refresh_tx,
            u64::MAX,
            io_stats,
        );

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-readdir-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, &mount_root, &mount_config).unwrap();

        let root_entries = std::fs::read_dir(&mount_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();

        assert_eq!(root_entries, vec![std::ffi::OsString::from("Movies")]);

        let test_dir = mount_root.join("Movies/Test");

        let test_entries = std::fs::read_dir(&test_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();

        assert_eq!(
            test_entries,
            vec![
                std::ffi::OsString::from("movie-a.mkv"),
                std::ffi::OsString::from("movie-b.mkv"),
            ]
        );

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_mount_refreshes_namespace_without_remounting() {
        let test_root = tempfile::tempdir().unwrap();
        let master_root = test_root.path().join("master");
        let cache_root = test_root.path().join("cache");
        let mount_root = test_root.path().join("mount");

        std::fs::create_dir_all(&master_root).unwrap();
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&mount_root).unwrap();

        let movie_a = PathBuf::from("Movies/Test/movie-a.mkv");
        let movie_b = PathBuf::from("Movies/Test/movie-b.mkv");

        let master_a = master_root.join(&movie_a);
        let master_b = master_root.join(&movie_b);

        std::fs::create_dir_all(master_a.parent().unwrap()).unwrap();
        std::fs::write(&master_a, b"movie A content").unwrap();
        std::fs::write(&master_b, b"movie B content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.to_string_lossy().into_owned(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);

        let selected_a = vec![SelectedMedia {
            item_id: "movie-a".to_string(),
            path: "/media/Movies/Test/movie-a.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let selected_b = vec![SelectedMedia {
            item_id: "movie-b".to_string(),
            path: "/media/Movies/Test/movie-b.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new(
            &master,
            cache,
            &selected_a,
            read_refresh_tx,
            u64::MAX,
            io_stats,
        );

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-refresh-test".to_string(),
        ));

        let filesystem_handle = filesystem.clone();

        let session = fuser::spawn_mount(filesystem, &mount_root, &mount_config).unwrap();

        let virtual_a = mount_root.join(&movie_a);

        assert_eq!(std::fs::read(&virtual_a).unwrap(), b"movie A content");

        let open_a = std::fs::File::open(&virtual_a).unwrap();

        filesystem_handle.reload_namespace(&selected_b);

        use std::io::Read;
        let mut old_a_content = vec![0u8; b"movie A content".len()];
        let mut open_a = open_a;

        open_a.read_exact(&mut old_a_content).unwrap();

        assert_eq!(old_a_content, b"movie A content");

        drop(open_a);

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_mount_reads_cached_content_after_master_disappears() {
        let mount_root = tempfile::tempdir().unwrap();
        let master_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();

        let movie = PathBuf::from("Movies/Test/movie.mkv");
        let master_file = master_root.path().join(&movie);
        let cached_file = cache_root.path().join("master").join("media").join(&movie);

        std::fs::create_dir_all(master_file.parent().unwrap()).unwrap();
        std::fs::write(&master_file, b"master content").unwrap();
        std::fs::create_dir_all(cached_file.parent().unwrap()).unwrap();
        std::fs::write(&cached_file, b"cached content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.path().to_string_lossy().into_owned(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.path().to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);

        let selected = vec![SelectedMedia {
            item_id: "movie".to_string(),
            path: format!("/media/{}", movie.display()),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new(
            &master,
            cache,
            &selected,
            read_refresh_tx,
            u64::MAX,
            io_stats,
        );

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-master-offline-cache-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, &mount_root, &mount_config).unwrap();

        let virtual_file = mount_root.path().join(&movie);

        std::fs::remove_file(&master_file).unwrap();

        assert_eq!(
            std::fs::read(&virtual_file).unwrap(),
            b"cached content",
            "the FUSE path should serve cached bytes after the master copy disappears"
        );

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_mount_open_handle_fails_read_after_master_disappears() {
        let mount_root = tempfile::tempdir().unwrap();
        let master_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();

        let movie = PathBuf::from("Movies/Test/movie.mkv");
        let master_file = master_root.path().join(&movie);

        std::fs::create_dir_all(master_file.parent().unwrap()).unwrap();
        std::fs::write(&master_file, b"movie content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.path().to_string_lossy().into_owned(),
            }],
        };

        let cache_config = crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.path().to_string_lossy().into_owned(),
            limits: Some(crate::config::CacheLimits {
                maximum_size: None,
                minimum_free_space: None,
                maximum_file_size: None,
                limit: None,
            }),

            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        };

        let cache = CacheStore::new(&cache_config);

        let selected = vec![SelectedMedia {
            item_id: "movie".to_string(),
            path: "/media/Movies/Test/movie.mkv".to_string(),
            item_type: crate::jellyfin::MediaType::Movie,
            priority: 100,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }];

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);

        let io_stats =
            std::sync::Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem = ViewFilesystem::new(
            &master,
            cache,
            &selected,
            read_refresh_tx,
            u64::MAX,
            io_stats,
        );

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-master-loss-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, &mount_root, &mount_config).unwrap();

        let virtual_file = mount_root.path().join(&movie);

        let mut file = std::fs::File::open(&virtual_file).unwrap();

        // An open handle should continue reading the original file after unlink.
        std::fs::remove_file(&master_file).unwrap();

        use std::io::Read;
        let mut content = Vec::new();
        file.read_to_end(&mut content).unwrap();

        assert_eq!(content, b"movie content");

        drop(file);

        session.umount_and_join().unwrap();
    }

    #[test]
    fn before_operation_activates_only_when_master_is_needed() {
        use crate::config::ActivationTrigger;

        assert!(should_activate_master_before_open(
            &[ActivationTrigger::BeforeOperation],
            ContentState::Master,
        ));
        assert!(should_activate_master_before_open(
            &[ActivationTrigger::BeforeOperation],
            ContentState::Unavailable,
        ));

        assert!(!should_activate_master_before_open(
            &[ActivationTrigger::BeforeOperation],
            ContentState::Cache,
        ));
        assert!(!should_activate_master_before_open(
            &[ActivationTrigger::BeforeOperation],
            ContentState::NoMapping,
        ));
        assert!(!should_activate_master_before_open(
            &[],
            ContentState::Master,
        ));
        assert!(!should_activate_master_before_open(
            &[ActivationTrigger::OnReadMiss],
            ContentState::Unavailable,
        ));
        assert!(!should_activate_master_before_open(
            &[ActivationTrigger::PlaybackMatch],
            ContentState::Unavailable,
        ));
    }

    #[test]
    fn before_operation_activation_failure_skips_source_resolution() {
        use crate::config::ActivationTrigger;
        use std::cell::Cell;

        let called = Cell::new(false);

        let result = resolve_source_unless_activation_failed(
            &[ActivationTrigger::BeforeOperation],
            true,
            || {
                called.set(true);
                Ok::<_, fuser::Errno>(())
            },
        );

        assert!(result.is_none());
        assert!(!called.get(), "source resolution must not run");

        let result = resolve_source_unless_activation_failed(
            &[ActivationTrigger::BeforeOperation],
            false,
            || {
                called.set(true);
                Ok::<_, fuser::Errno>(())
            },
        );

        assert_eq!(result, Some(Ok(())));
        assert!(called.get(), "source resolution should run on success");
    }

    #[test]
    fn auto_refresh_requires_actual_wake_and_master_retry() {
        assert!(auto_refresh_eligible_after_activation(true, "master"));
        assert!(!auto_refresh_eligible_after_activation(false, "master"));
        assert!(!auto_refresh_eligible_after_activation(true, "cache"));
        assert!(!auto_refresh_eligible_after_activation(false, "cache"));
    }

    #[test]
    fn on_read_miss_activates_only_after_enoent() {
        use crate::config::ActivationTrigger;

        assert!(!should_activate_master_on_read_miss(
            &[ActivationTrigger::OnReadMiss],
            fuser::Errno::EIO,
        ));

        assert!(should_activate_master_on_read_miss(
            &[ActivationTrigger::OnReadMiss],
            fuser::Errno::ENOENT,
        ));
        assert!(!should_activate_master_on_read_miss(
            &[ActivationTrigger::BeforeOperation],
            fuser::Errno::ENOENT,
        ));
        assert!(!should_activate_master_on_read_miss(
            &[ActivationTrigger::PlaybackMatch],
            fuser::Errno::ENOENT,
        ));
        assert!(!should_activate_master_on_read_miss(
            &[],
            fuser::Errno::ENOENT,
        ));
    }

    #[test]
    fn fuse_open_before_operation_activates_unavailable_master() {
        use crate::config::{
            ActivationTrigger, AutomaticCommandPolicy, AvailabilityConfig,
            FilesystemReadinessConfig, LifecycleCommandConfig, ManualCommandPolicy,
            MasterAvailabilityConfig, ReadinessConfig,
        };
        use crate::master_availability::MasterAvailabilityManager;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let mount_root = tempfile::tempdir().unwrap();
        let master_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let helper_root = tempfile::tempdir().unwrap();

        let movie = PathBuf::from("Movies/Test/movie.mkv");
        let master_file = master_root.path().join(&movie);
        let ready_path = helper_root.path().join("online");
        let helper = helper_root.path().join("wake-master");
        let wake_count = helper_root.path().join("wake-count");

        // Create the file first so the snapshot records its real metadata.
        std::fs::create_dir_all(master_file.parent().unwrap()).unwrap();
        std::fs::write(&master_file, b"activated content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.path().to_string_lossy().into_owned(),
            }],
        };

        let snapshot = crate::namespace_snapshot::scan(&master).unwrap();

        // Simulate the master going offline after the snapshot is captured.
        std::fs::remove_file(&master_file).unwrap();

        // The activation command restores the file and marks the master ready.
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\n\
                 echo wake >> '{}'\n\
                 mkdir -p '{}'\n\
                 printf 'activated content' > '{}'\n\
                 mkdir -p '{}'\n",
                wake_count.display(),
                master_file.parent().unwrap().display(),
                master_file.display(),
                ready_path.display(),
            ),
        )
        .unwrap();

        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&helper, permissions).unwrap();

        let cache = CacheStore::new(&crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.path().to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        });

        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                timeout: "2s".into(),
                poll_interval: "10ms".into(),
                filesystem: FilesystemReadinessConfig {
                    enabled: false,
                    verify_source: true,
                    require_readable: true,
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), ready_path.to_string_lossy().into_owned()],
                }),
            },
            ..AvailabilityConfig::default()
        }));

        manager.register_master(
            "master",
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![ActivationTrigger::BeforeOperation],
                wake: Some(LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: helper.to_string_lossy().into_owned(),
                        args: vec![],
                    },
                    timeout: "2s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    manual: ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                ..MasterAvailabilityConfig::default()
            },
            vec![ready_path],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let mut filesystem =
            ViewFilesystem::new(&master, cache, &[], read_refresh_tx, u64::MAX, io_stats);

        // Load the saved metadata while the actual master file is absent.
        filesystem.reload_master_namespace(&snapshot).unwrap();
        filesystem.set_availability_manager(Arc::clone(&manager), runtime.handle().clone());

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-activation-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, mount_root.path(), &mount_config).unwrap();

        let virtual_file = mount_root.path().join(&movie);

        // Verify snapshot metadata before attempting the read.
        assert_eq!(
            std::fs::metadata(&virtual_file).unwrap().len(),
            b"activated content".len() as u64
        );

        // Opening should activate the master, after which the read succeeds.
        let actual = std::fs::read(&virtual_file).unwrap();
        assert_eq!(actual, b"activated content");

        let wakes = std::fs::read_to_string(&wake_count).unwrap();
        assert_eq!(wakes.lines().count(), 1, "wake command must run once");

        let status = runtime
            .block_on(manager.statuses())
            .into_iter()
            .find(|status| status.id == "master")
            .expect("master status should exist");

        assert_eq!(status.state, "available");
        assert!(status.orchestrator_started);

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_open_before_operation_uses_cache_without_activating_master() {
        use crate::config::{
            ActivationTrigger, AutomaticCommandPolicy, AvailabilityConfig,
            FilesystemReadinessConfig, LifecycleCommandConfig, ManualCommandPolicy,
            MasterAvailabilityConfig, ReadinessConfig,
        };
        use crate::master_availability::MasterAvailabilityManager;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let mount_root = tempfile::tempdir().unwrap();
        let master_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let helper_root = tempfile::tempdir().unwrap();

        let movie = PathBuf::from("Movies/Test/movie.mkv");
        let master_file = master_root.path().join(&movie);
        let ready_path = helper_root.path().join("online");
        let helper = helper_root.path().join("wake-master");
        let wake_marker = helper_root.path().join("wake-was-called");

        // Create the master file so the namespace snapshot records its metadata.
        std::fs::create_dir_all(master_file.parent().unwrap()).unwrap();
        std::fs::write(&master_file, b"activated content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.path().to_string_lossy().into_owned(),
            }],
        };

        // Persist and reload the snapshot before simulating master loss.
        let snapshot_dir = helper_root.path().join("snapshots");
        let snapshot = crate::namespace_snapshot::scan(&master).unwrap();
        crate::namespace_snapshot::save_master(&snapshot_dir, &master, &snapshot).unwrap();
        let snapshot = crate::namespace_snapshot::load_master(&snapshot_dir, &master).unwrap();

        // Remove the master file to simulate an offline master.
        std::fs::remove_file(&master_file).unwrap();

        // Configure the helper to leave a marker if activation is attempted.
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\n\
                 touch '{}'\n",
                wake_marker.display(),
            ),
        )
        .unwrap();

        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&helper, permissions).unwrap();

        let cache = CacheStore::new(&crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.path().to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        });

        // Put the requested movie in the cache using the same relative-path
        // mapping used by the filesystem.
        let cache_relative_path = master
            .cache_relative_path(std::path::Path::new("/media/Movies/Test/movie.mkv"))
            .expect("movie path should map to a cache-relative path");

        let cache_file = cache_root.path().join("master").join(cache_relative_path);
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, b"cached content").unwrap();
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, b"cached content").unwrap();

        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                timeout: "2s".into(),
                poll_interval: "10ms".into(),
                filesystem: FilesystemReadinessConfig {
                    enabled: true,
                    verify_source: true,
                    require_readable: true,
                },
                command: None,
            },
            ..AvailabilityConfig::default()
        }));

        manager.register_master(
            "master",
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![ActivationTrigger::BeforeOperation],
                wake: Some(LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: helper.to_string_lossy().into_owned(),
                        args: vec![],
                    },
                    timeout: "2s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    manual: ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                ..MasterAvailabilityConfig::default()
            },
            vec![ready_path],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let mut filesystem =
            ViewFilesystem::new(&master, cache, &[], read_refresh_tx, u64::MAX, io_stats);

        // Restore namespace metadata without requiring the master to be online.
        filesystem.reload_master_namespace(&snapshot).unwrap();
        filesystem.set_availability_manager(Arc::clone(&manager), runtime.handle().clone());

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-activation-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, mount_root.path(), &mount_config).unwrap();

        let virtual_file = mount_root.path().join(&movie);

        // Snapshot metadata should still describe the original master file.
        assert_eq!(
            std::fs::metadata(&virtual_file).unwrap().len(),
            b"activated content".len() as u64
        );

        // The cache must serve the read without activating the master.
        let actual = std::fs::read(&virtual_file).unwrap();
        assert_eq!(actual, b"cached content");
        assert!(!wake_marker.exists());

        let status = runtime
            .block_on(manager.statuses())
            .into_iter()
            .find(|status| status.id == "master")
            .expect("master status should exist");

        assert!(!status.orchestrator_started);

        assert_eq!(
            runtime.block_on(manager.active_leases("master")).unwrap(),
            0,
            "serving the offline cache must not acquire a master lease"
        );

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_open_on_read_miss_serializes_concurrent_file_opens() {
        use crate::config::{
            ActivationTrigger, AutomaticCommandPolicy, AvailabilityConfig,
            FilesystemReadinessConfig, LifecycleCommandConfig, ManualCommandPolicy,
            MasterAvailabilityConfig, ReadinessConfig,
        };
        use crate::master_availability::MasterAvailabilityManager;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let mount_root = tempfile::tempdir().unwrap();
        let master_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let helper_root = tempfile::tempdir().unwrap();

        let first = PathBuf::from("Movies/Test/first.mkv");
        let second = PathBuf::from("Movies/Test/second.mkv");
        let first_master = master_root.path().join(&first);
        let second_master = master_root.path().join(&second);
        let ready_path = helper_root.path().join("online");
        let helper = helper_root.path().join("wake-master");
        let wake_count = helper_root.path().join("wake-count");

        std::fs::create_dir_all(first_master.parent().unwrap()).unwrap();
        std::fs::write(&first_master, b"first content").unwrap();
        std::fs::write(&second_master, b"second content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.path().to_string_lossy().into_owned(),
            }],
        };

        let snapshot = crate::namespace_snapshot::scan(&master).unwrap();

        // Remove both files after capturing the namespace snapshot.
        std::fs::remove_file(&first_master).unwrap();
        std::fs::remove_file(&second_master).unwrap();

        // One wake command restores both files and marks the master ready.
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\n\
                 echo wake >> '{}'\n\
                 sleep 0.15\n\
                 printf 'first content' > '{}'\n\
                 printf 'second content' > '{}'\n\
                 mkdir -p '{}'\n",
                wake_count.display(),
                first_master.display(),
                second_master.display(),
                ready_path.display(),
            ),
        )
        .unwrap();

        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&helper, permissions).unwrap();

        let cache = CacheStore::new(&crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.path().to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        });

        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                timeout: "2s".into(),
                poll_interval: "10ms".into(),
                filesystem: FilesystemReadinessConfig {
                    enabled: false,
                    verify_source: true,
                    require_readable: true,
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), ready_path.to_string_lossy().into_owned()],
                }),
            },
            ..AvailabilityConfig::default()
        }));

        manager.register_master(
            "master",
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![ActivationTrigger::OnReadMiss],
                wake: Some(LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: helper.to_string_lossy().into_owned(),
                        args: vec![],
                    },
                    timeout: "2s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    manual: ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                ..MasterAvailabilityConfig::default()
            },
            vec![ready_path],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let mut filesystem =
            ViewFilesystem::new(&master, cache, &[], read_refresh_tx, u64::MAX, io_stats);

        filesystem.reload_master_namespace(&snapshot).unwrap();
        filesystem.set_availability_manager(Arc::clone(&manager), runtime.handle().clone());

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-on-read-miss-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, mount_root.path(), &mount_config).unwrap();

        let first_virtual = mount_root.path().join(&first);
        let second_virtual = mount_root.path().join(&second);

        // Confirm that both paths are present in the saved namespace before opening.
        assert_eq!(
            std::fs::metadata(&first_virtual).unwrap().len(),
            b"first content".len() as u64
        );
        assert_eq!(
            std::fs::metadata(&second_virtual).unwrap().len(),
            b"second content".len() as u64
        );

        // Start three opens concurrently: two for the same file and one
        // for a different file. All must retry their own lookup after wake.
        let first_path_a = first_virtual.clone();
        let first_path_b = first_virtual.clone();
        let second_path = second_virtual.clone();

        let first_task_a = std::thread::spawn(move || std::fs::read(first_path_a).unwrap());
        let first_task_b = std::thread::spawn(move || std::fs::read(first_path_b).unwrap());
        let second_task = std::thread::spawn(move || std::fs::read(second_path).unwrap());

        assert_eq!(first_task_a.join().unwrap(), b"first content");
        assert_eq!(first_task_b.join().unwrap(), b"first content");
        assert_eq!(second_task.join().unwrap(), b"second content");

        let wakes = std::fs::read_to_string(&wake_count).unwrap();
        assert_eq!(wakes.lines().count(), 1, "wake command must run once");

        let status = runtime
            .block_on(manager.statuses())
            .into_iter()
            .find(|status| status.id == "master")
            .expect("master status should exist");

        assert_eq!(status.state, "available");
        assert!(status.orchestrator_started);

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_open_size_mismatch_uses_master_when_already_online() {
        use crate::config::{
            ActivationTrigger, AutomaticCommandPolicy, AvailabilityConfig,
            FilesystemReadinessConfig, LifecycleCommandConfig, ManualCommandPolicy,
            MasterAvailabilityConfig, ReadinessConfig,
        };
        use crate::master_availability::MasterAvailabilityManager;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let mount_root = tempfile::tempdir().unwrap();
        let master_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let helper_root = tempfile::tempdir().unwrap();

        let movie = PathBuf::from("Movies/Test/movie.mkv");
        let master_file = master_root.path().join(&movie);
        let ready_path = helper_root.path().join("online");
        let helper = helper_root.path().join("wake-master");
        let wake_marker = helper_root.path().join("wake-was-called");

        // Create the master file so the namespace snapshot records its metadata.
        std::fs::create_dir_all(master_file.parent().unwrap()).unwrap();
        std::fs::write(&master_file, b"activated content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.path().to_string_lossy().into_owned(),
            }],
        };

        // Persist and reload the snapshot while the master is online.
        let snapshot_dir = helper_root.path().join("snapshots");
        let snapshot = crate::namespace_snapshot::scan(&master).unwrap();
        crate::namespace_snapshot::save_master(&snapshot_dir, &master, &snapshot).unwrap();
        let snapshot = crate::namespace_snapshot::load_master(&snapshot_dir, &master).unwrap();

        // The readiness command reports that the master is already online.
        std::fs::create_dir_all(&ready_path).unwrap();

        // Configure the helper to leave a marker if activation is attempted.
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\n\
                 touch '{}'\n",
                wake_marker.display(),
            ),
        )
        .unwrap();

        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&helper, permissions).unwrap();

        let cache = CacheStore::new(&crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.path().to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        });

        // Put a nonempty, size-mismatched copy in the cache.
        let cache_relative_path = master
            .cache_relative_path(std::path::Path::new("/media/Movies/Test/movie.mkv"))
            .expect("movie path should map to a cache-relative path");

        let cache_file = cache_root.path().join("master").join(cache_relative_path);
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, b"cached content").unwrap();

        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                timeout: "2s".into(),
                poll_interval: "10ms".into(),
                filesystem: FilesystemReadinessConfig {
                    enabled: false,
                    verify_source: true,
                    require_readable: true,
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), ready_path.to_string_lossy().into_owned()],
                }),
            },
            ..AvailabilityConfig::default()
        }));

        manager.register_master(
            "master",
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![ActivationTrigger::BeforeOperation],
                wake: Some(LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: helper.to_string_lossy().into_owned(),
                        args: vec![],
                    },
                    timeout: "2s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    manual: ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                ..MasterAvailabilityConfig::default()
            },
            vec![ready_path],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let mut filesystem =
            ViewFilesystem::new(&master, cache, &[], read_refresh_tx, u64::MAX, io_stats);

        filesystem.reload_master_namespace(&snapshot).unwrap();
        filesystem.set_availability_manager(Arc::clone(&manager), runtime.handle().clone());

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-online-fallback-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, mount_root.path(), &mount_config).unwrap();

        let virtual_file = mount_root.path().join(&movie);

        // Namespace metadata continues to describe the original master file.
        assert_eq!(
            std::fs::metadata(&virtual_file).unwrap().len(),
            b"activated content".len() as u64
        );

        // The online master must be preferred over the mismatched cache file.
        let actual = std::fs::read(&virtual_file).unwrap();
        assert_eq!(actual, b"activated content");
        assert!(
            !wake_marker.exists(),
            "an already-online master must not be woken"
        );

        let release_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);

        loop {
            let active_leases = runtime.block_on(manager.active_leases("master")).unwrap();

            if active_leases == 0 {
                break;
            }

            assert!(
                std::time::Instant::now() < release_deadline,
                "master lease was not released within 2 seconds; active leases: {}",
                active_leases
            );

            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_open_size_mismatch_master_fallback_open_failure_releases_lease() {
        use crate::config::{
            ActivationTrigger, AutomaticCommandPolicy, AvailabilityConfig,
            FilesystemReadinessConfig, LifecycleCommandConfig, ManualCommandPolicy,
            MasterAvailabilityConfig, ReadinessConfig,
        };
        use crate::master_availability::MasterAvailabilityManager;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let mount_root = tempfile::tempdir().unwrap();
        let master_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let helper_root = tempfile::tempdir().unwrap();

        let movie = PathBuf::from("Movies/Test/movie.mkv");
        let master_file = master_root.path().join(&movie);
        let ready_path = helper_root.path().join("online");
        let helper = helper_root.path().join("wake-master");
        let wake_marker = helper_root.path().join("wake-was-called");

        // Create the master file so the namespace snapshot records its metadata.
        std::fs::create_dir_all(master_file.parent().unwrap()).unwrap();
        std::fs::write(&master_file, b"activated content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.path().to_string_lossy().into_owned(),
            }],
        };

        // Persist and reload the snapshot while the master file exists.
        let snapshot_dir = helper_root.path().join("snapshots");
        let snapshot = crate::namespace_snapshot::scan(&master).unwrap();
        crate::namespace_snapshot::save_master(&snapshot_dir, &master, &snapshot).unwrap();
        let snapshot = crate::namespace_snapshot::load_master(&snapshot_dir, &master).unwrap();

        // Readiness reports online, but the actual file will be unavailable.
        std::fs::create_dir_all(&ready_path).unwrap();

        // The wake helper leaves a marker if it is ever invoked.
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\n\
                 touch '{}'\n",
                wake_marker.display(),
            ),
        )
        .unwrap();

        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&helper, permissions).unwrap();

        let cache = CacheStore::new(&crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.path().to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        });

        // Put a nonempty, size-mismatched copy in the cache.
        let cache_relative_path = master
            .cache_relative_path(std::path::Path::new("/media/Movies/Test/movie.mkv"))
            .expect("movie path should map to a cache-relative path");

        let cache_file = cache_root.path().join("master").join(cache_relative_path);
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, b"cached content").unwrap();

        // Remove the master file after capturing the namespace snapshot.
        std::fs::remove_file(&master_file).unwrap();

        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                timeout: "2s".into(),
                poll_interval: "10ms".into(),
                filesystem: FilesystemReadinessConfig {
                    enabled: false,
                    verify_source: true,
                    require_readable: true,
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), ready_path.to_string_lossy().into_owned()],
                }),
            },
            ..AvailabilityConfig::default()
        }));

        manager.register_master(
            "master",
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![ActivationTrigger::BeforeOperation],
                wake: Some(LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: helper.to_string_lossy().into_owned(),
                        args: vec![],
                    },
                    timeout: "2s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    manual: ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                ..MasterAvailabilityConfig::default()
            },
            vec![ready_path],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let mut filesystem =
            ViewFilesystem::new(&master, cache, &[], read_refresh_tx, u64::MAX, io_stats);

        filesystem.reload_master_namespace(&snapshot).unwrap();
        filesystem.set_availability_manager(Arc::clone(&manager), runtime.handle().clone());

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-fallback-open-failure-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, mount_root.path(), &mount_config).unwrap();

        let virtual_file = mount_root.path().join(&movie);

        // Namespace metadata remains available from the saved snapshot.
        assert_eq!(
            std::fs::metadata(&virtual_file).unwrap().len(),
            b"activated content".len() as u64
        );

        // The cache mismatch triggers master fallback, but opening the
        // unavailable master file must fail with EIO.
        let error = std::fs::read(&virtual_file).expect_err("master fallback open should fail");

        assert_eq!(
            error.raw_os_error(),
            Some(libc::EIO),
            "master fallback open failure must be reported as EIO"
        );

        assert!(
            !wake_marker.exists(),
            "an already-online master must not be woken"
        );

        assert_eq!(
            runtime.block_on(manager.active_leases("master")).unwrap(),
            0,
            "the lease acquired for master fallback must be released on open failure"
        );

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_open_size_mismatch_cache_larger_uses_master_when_already_online() {
        use crate::config::{
            ActivationTrigger, AutomaticCommandPolicy, AvailabilityConfig,
            FilesystemReadinessConfig, LifecycleCommandConfig, ManualCommandPolicy,
            MasterAvailabilityConfig, ReadinessConfig,
        };
        use crate::master_availability::MasterAvailabilityManager;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let mount_root = tempfile::tempdir().unwrap();
        let master_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let helper_root = tempfile::tempdir().unwrap();

        let movie = PathBuf::from("Movies/Test/movie.mkv");
        let master_file = master_root.path().join(&movie);
        let ready_path = helper_root.path().join("online");
        let helper = helper_root.path().join("wake-master");
        let wake_marker = helper_root.path().join("wake-was-called");

        // Create the smaller master file before capturing namespace metadata.
        std::fs::create_dir_all(master_file.parent().unwrap()).unwrap();
        std::fs::write(&master_file, b"master").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.path().to_string_lossy().into_owned(),
            }],
        };

        let snapshot_dir = helper_root.path().join("snapshots");
        let snapshot = crate::namespace_snapshot::scan(&master).unwrap();
        crate::namespace_snapshot::save_master(&snapshot_dir, &master, &snapshot).unwrap();
        let snapshot = crate::namespace_snapshot::load_master(&snapshot_dir, &master).unwrap();

        // Make the master report ready without invoking its wake command.
        std::fs::create_dir_all(&ready_path).unwrap();

        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\n\
                 touch '{}'\n",
                wake_marker.display(),
            ),
        )
        .unwrap();

        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&helper, permissions).unwrap();

        let cache = CacheStore::new(&crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.path().to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        });

        // Store a nonempty cache file larger than the master file.
        let cache_relative_path = master
            .cache_relative_path(std::path::Path::new("/media/Movies/Test/movie.mkv"))
            .expect("movie path should map to a cache-relative path");

        let cache_file = cache_root.path().join("master").join(cache_relative_path);
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, b"larger cached content").unwrap();

        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                timeout: "2s".into(),
                poll_interval: "10ms".into(),
                filesystem: FilesystemReadinessConfig {
                    enabled: false,
                    verify_source: true,
                    require_readable: true,
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), ready_path.to_string_lossy().into_owned()],
                }),
            },
            ..AvailabilityConfig::default()
        }));

        manager.register_master(
            "master",
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![ActivationTrigger::BeforeOperation],
                wake: Some(LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: helper.to_string_lossy().into_owned(),
                        args: vec![],
                    },
                    timeout: "2s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    manual: ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                ..MasterAvailabilityConfig::default()
            },
            vec![ready_path],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let mut filesystem =
            ViewFilesystem::new(&master, cache, &[], read_refresh_tx, u64::MAX, io_stats);

        filesystem.reload_master_namespace(&snapshot).unwrap();
        filesystem.set_availability_manager(Arc::clone(&manager), runtime.handle().clone());

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-larger-fallback-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, mount_root.path(), &mount_config).unwrap();

        let virtual_file = mount_root.path().join(&movie);

        assert_eq!(
            std::fs::metadata(&virtual_file).unwrap().len(),
            b"master".len() as u64
        );

        let actual = std::fs::read(&virtual_file).unwrap();
        assert_eq!(actual, b"master");
        assert!(
            !wake_marker.exists(),
            "an already-online master must not be woken"
        );

        let release_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);

        loop {
            let active_leases = runtime.block_on(manager.active_leases("master")).unwrap();

            if active_leases == 0 {
                break;
            }

            assert!(
                std::time::Instant::now() < release_deadline,
                "master lease was not released within 2 seconds; active leases: {}",
                active_leases
            );

            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_open_empty_cache_activates_unavailable_master() {
        use crate::config::{
            ActivationTrigger, AutomaticCommandPolicy, AvailabilityConfig,
            FilesystemReadinessConfig, LifecycleCommandConfig, ManualCommandPolicy,
            MasterAvailabilityConfig, ReadinessConfig,
        };
        use crate::master_availability::MasterAvailabilityManager;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let mount_root = tempfile::tempdir().unwrap();
        let master_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let helper_root = tempfile::tempdir().unwrap();

        let movie = PathBuf::from("Movies/Test/movie.mkv");
        let master_file = master_root.path().join(&movie);
        let ready_path = helper_root.path().join("online");
        let helper = helper_root.path().join("wake-master");
        let wake_count = helper_root.path().join("wake-count");

        // Create the master file first so the snapshot records its real metadata.
        std::fs::create_dir_all(master_file.parent().unwrap()).unwrap();
        std::fs::write(&master_file, b"activated content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.path().to_string_lossy().into_owned(),
            }],
        };

        // Capture namespace metadata while the master file exists.
        let snapshot = crate::namespace_snapshot::scan(&master).unwrap();

        // Simulate the master going offline after the snapshot is captured.
        std::fs::remove_file(&master_file).unwrap();

        // The activation command restores the file and marks the master ready.
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\n\
                 echo wake >> '{}'\n\
                 mkdir -p '{}'\n\
                 printf 'activated content' > '{}'\n\
                 mkdir -p '{}'\n",
                wake_count.display(),
                master_file.parent().unwrap().display(),
                master_file.display(),
                ready_path.display(),
            ),
        )
        .unwrap();

        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&helper, permissions).unwrap();

        let cache = CacheStore::new(&crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.path().to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        });

        // Create an empty cache file at the expected cache-relative path.
        let cache_relative_path = master
            .cache_relative_path(std::path::Path::new("/media/Movies/Test/movie.mkv"))
            .expect("movie path should map to a cache-relative path");

        let cache_file = cache_root.path().join("master").join(cache_relative_path);
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, b"").unwrap();

        assert_eq!(
            std::fs::metadata(&cache_file).unwrap().len(),
            0,
            "test cache file must be empty"
        );

        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                timeout: "2s".into(),
                poll_interval: "10ms".into(),
                filesystem: FilesystemReadinessConfig {
                    enabled: false,
                    verify_source: true,
                    require_readable: true,
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), ready_path.to_string_lossy().into_owned()],
                }),
            },
            ..AvailabilityConfig::default()
        }));

        manager.register_master(
            "master",
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![ActivationTrigger::OnReadMiss],
                wake: Some(LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: helper.to_string_lossy().into_owned(),
                        args: vec![],
                    },
                    timeout: "2s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    manual: ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                ..MasterAvailabilityConfig::default()
            },
            vec![ready_path],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let mut filesystem =
            ViewFilesystem::new(&master, cache, &[], read_refresh_tx, u64::MAX, io_stats);

        // Load saved metadata while the master file is absent.
        filesystem.reload_master_namespace(&snapshot).unwrap();
        filesystem.set_availability_manager(Arc::clone(&manager), runtime.handle().clone());

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-empty-activation-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, mount_root.path(), &mount_config).unwrap();

        let virtual_file = mount_root.path().join(&movie);

        // Namespace metadata must continue to describe the original master file.
        assert_eq!(
            std::fs::metadata(&virtual_file).unwrap().len(),
            b"activated content".len() as u64
        );

        // Opening the empty cache file must activate the master and serve its content.
        let actual = std::fs::read(&virtual_file).unwrap();
        assert_eq!(actual, b"activated content");

        let wakes = std::fs::read_to_string(&wake_count).unwrap();
        assert_eq!(wakes.lines().count(), 1, "wake command must run once");

        let status = runtime
            .block_on(manager.statuses())
            .into_iter()
            .find(|status| status.id == "master")
            .expect("master status should exist");

        assert_eq!(status.state, "available");
        assert!(status.orchestrator_started);

        let lease_deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);

        let active_leases = loop {
            let active = runtime.block_on(manager.active_leases("master")).unwrap();

            if active == 0 || std::time::Instant::now() >= lease_deadline {
                break active;
            }

            std::thread::sleep(std::time::Duration::from_millis(10));
        };

        assert_eq!(
            active_leases, 0,
            "the activation lease must be released after the read"
        );

        session.umount_and_join().unwrap();
    }

    #[test]
    fn fuse_open_empty_cache_fails_when_availability_disabled() {
        use crate::config::{
            ActivationTrigger, AutomaticCommandPolicy, AvailabilityConfig,
            FilesystemReadinessConfig, LifecycleCommandConfig, ManualCommandPolicy,
            MasterAvailabilityConfig, ReadinessConfig,
        };
        use crate::master_availability::MasterAvailabilityManager;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let mount_root = tempfile::tempdir().unwrap();
        let master_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let helper_root = tempfile::tempdir().unwrap();

        let movie = PathBuf::from("Movies/Test/movie.mkv");
        let master_file = master_root.path().join(&movie);
        let ready_path = helper_root.path().join("online");
        let helper = helper_root.path().join("wake-master");
        let wake_marker = helper_root.path().join("wake-was-called");

        // Create the master file so the namespace snapshot records its metadata.
        std::fs::create_dir_all(master_file.parent().unwrap()).unwrap();
        std::fs::write(&master_file, b"master content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.path().to_string_lossy().into_owned(),
            }],
        };

        let snapshot = crate::namespace_snapshot::scan(&master).unwrap();

        // Simulate the master going offline after the snapshot is captured.
        std::fs::remove_file(&master_file).unwrap();

        // The helper must never run because availability is disabled.
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\n\
                 touch '{}'\n",
                wake_marker.display(),
            ),
        )
        .unwrap();

        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&helper, permissions).unwrap();

        let cache = CacheStore::new(&crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.path().to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        });

        // Create an empty cache file at the expected cache-relative path.
        let cache_relative_path = master
            .cache_relative_path(std::path::Path::new("/media/Movies/Test/movie.mkv"))
            .expect("movie path should map to a cache-relative path");

        let cache_file = cache_root.path().join("master").join(cache_relative_path);
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, b"").unwrap();

        assert_eq!(std::fs::metadata(&cache_file).unwrap().len(), 0);

        // Register the master, but disable global availability orchestration.
        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: false,
            readiness: ReadinessConfig {
                timeout: "2s".into(),
                poll_interval: "10ms".into(),
                filesystem: FilesystemReadinessConfig {
                    enabled: false,
                    verify_source: true,
                    require_readable: true,
                },
                command: Some(crate::config::CommandSpec {
                    program: "test".into(),
                    args: vec!["-d".into(), ready_path.to_string_lossy().into_owned()],
                }),
            },
            ..AvailabilityConfig::default()
        }));

        manager.register_master(
            "master",
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![ActivationTrigger::BeforeOperation],
                wake: Some(LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: helper.to_string_lossy().into_owned(),
                        args: vec![],
                    },
                    timeout: "2s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    manual: ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                ..MasterAvailabilityConfig::default()
            },
            vec![ready_path],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let mut filesystem =
            ViewFilesystem::new(&master, cache, &[], read_refresh_tx, u64::MAX, io_stats);

        filesystem.reload_master_namespace(&snapshot).unwrap();
        filesystem.set_availability_manager(Arc::clone(&manager), runtime.handle().clone());

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-empty-disabled-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, mount_root.path(), &mount_config).unwrap();

        let virtual_file = mount_root.path().join(&movie);

        // Namespace metadata remains available from the saved snapshot.
        assert_eq!(
            std::fs::metadata(&virtual_file).unwrap().len(),
            b"master content".len() as u64
        );

        // Opening the empty cache must fail because availability is disabled.
        let error = std::fs::read(&virtual_file)
            .expect_err("reading an empty cache with disabled availability must fail");

        assert_eq!(
            error.raw_os_error(),
            Some(libc::EIO),
            "the FUSE open failure must be reported as EIO"
        );

        assert!(!wake_marker.exists(), "the wake command must not run");

        assert_eq!(
            runtime.block_on(manager.active_leases("master")).unwrap(),
            0,
            "disabled availability must not acquire a master lease"
        );

        session.umount_and_join().unwrap();
    }

    #[test]
    fn cached_or_unmapped_state_avoids_master_filesystem_probe() {
        let master_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.path().to_string_lossy().into_owned(),
            }],
        };

        let cache = CacheStore::new(&crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.path().to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        });

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let filesystem =
            ViewFilesystem::new(&master, cache, &[], read_refresh_tx, u64::MAX, io_stats);

        let relative_path = PathBuf::from("Movies/Test/movie.mkv");
        let cache_relative_path = master
            .cache_relative_path(std::path::Path::new("/media/Movies/Test/movie.mkv"))
            .unwrap();

        let node = VirtualNode {
            ino: fuser::INodeNo(2),
            parent: fuser::INodeNo(1),
            name: "movie.mkv".to_string(),
            mapping_index: 0,
            relative_path: relative_path.clone(),
            attr: FileAttr {
                ino: fuser::INodeNo(2),
                size: 0,
                blocks: 0,
                atime: std::time::UNIX_EPOCH,
                mtime: std::time::UNIX_EPOCH,
                ctime: std::time::UNIX_EPOCH,
                crtime: std::time::UNIX_EPOCH,
                kind: FileType::RegularFile,
                perm: 0o644,
                nlink: 1,
                uid: 1000,
                gid: 1000,
                rdev: 0,
                blksize: 4096,
                flags: 0,
            },
            cache_relative_path: Some(cache_relative_path.clone()),
        };

        // A mapped file absent from the cache returns None without probing
        // whether the master file exists.
        assert_eq!(filesystem.cached_or_unmapped_state_for(&node), None);

        // A cache hit is detected without needing the master file.
        let cache_file = cache_root.path().join("master").join(&cache_relative_path);
        std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
        std::fs::write(&cache_file, b"cached content").unwrap();
        assert_eq!(
            filesystem.cached_or_unmapped_state_for(&node),
            Some(ContentState::Cache)
        );

        // A node with no mapping is identified without probing the master.
        let unmapped_node = VirtualNode {
            mapping_index: usize::MAX,
            cache_relative_path: None,
            ..node
        };
        assert_eq!(
            filesystem.cached_or_unmapped_state_for(&unmapped_node),
            Some(ContentState::NoMapping)
        );
    }

    #[test]
    fn fuse_open_before_operation_aborts_when_activation_fails() {
        use crate::config::{
            ActivationTrigger, AutomaticCommandPolicy, AvailabilityConfig,
            FilesystemReadinessConfig, LifecycleCommandConfig, ManualCommandPolicy,
            MasterAvailabilityConfig, ReadinessConfig,
        };
        use crate::master_availability::MasterAvailabilityManager;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let mount_root = tempfile::tempdir().unwrap();
        let master_root = tempfile::tempdir().unwrap();
        let cache_root = tempfile::tempdir().unwrap();
        let helper_root = tempfile::tempdir().unwrap();

        let movie = PathBuf::from("Movies/Test/movie.mkv");
        let master_file = master_root.path().join(&movie);
        let ready_path = helper_root.path().join("online");
        let helper = helper_root.path().join("wake-master");
        let wake_count = helper_root.path().join("wake-count");

        // Create the file first so the snapshot records its real metadata.
        std::fs::create_dir_all(master_file.parent().unwrap()).unwrap();
        std::fs::write(&master_file, b"activated content").unwrap();

        let master = MasterConfig {
            exclude: Vec::new(),
            availability: Default::default(),
            id: "master".to_string(),
            master_type: crate::config::MasterType::Jellyfin,
            jellyfin: crate::config::JellyfinConfig {
                url: "http://example".to_string(),
                api_key: "test".to_string(),
                user_id: "test-user".to_string(),
                request_timeout: None,
            },
            path_mappings: vec![crate::config::PathMapping {
                jellyfin: "/media".to_string(),
                local: master_root.path().to_string_lossy().into_owned(),
            }],
        };

        let snapshot = crate::namespace_snapshot::scan(&master).unwrap();

        // Simulate the master going offline after the snapshot is captured.
        std::fs::remove_file(&master_file).unwrap();

        // record the activation attempt and exit unsuccessfully
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\n\
                 echo wake >> '{}'\n\
                 exit 1\n",
                wake_count.display(),
            ),
        )
        .unwrap();

        let mut permissions = std::fs::metadata(&helper).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&helper, permissions).unwrap();

        let cache = CacheStore::new(&crate::config::CacheConfig {
            id: "cache".to_string(),
            path: cache_root.path().to_string_lossy().into_owned(),
            limits: None,
            placement: Default::default(),
            allow_duplicates: false,
            max_reconciliation_deletion_percentage: Default::default(),
            role: Default::default(),
            staging: None,
        });

        let manager = Arc::new(MasterAvailabilityManager::new(AvailabilityConfig {
            enabled: true,
            readiness: ReadinessConfig {
                timeout: "2s".into(),
                poll_interval: "10ms".into(),
                filesystem: FilesystemReadinessConfig {
                    enabled: true,
                    verify_source: true,
                    require_readable: true,
                },
                command: None,
            },
            ..AvailabilityConfig::default()
        }));

        manager.register_master(
            "master",
            MasterAvailabilityConfig {
                enabled: true,
                activation: vec![ActivationTrigger::BeforeOperation],
                wake: Some(LifecycleCommandConfig {
                    command: crate::config::CommandSpec {
                        program: helper.to_string_lossy().into_owned(),
                        args: vec![],
                    },
                    timeout: "2s".into(),
                    automatic: AutomaticCommandPolicy::WhenTriggered,
                    manual: ManualCommandPolicy::Enabled,
                    verify_command: None,
                    idle_delay: None,
                }),
                ..MasterAvailabilityConfig::default()
            },
            vec![ready_path],
        );

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let (read_refresh_tx, _read_refresh_rx) = tokio::sync::watch::channel(None);
        let io_stats = Arc::new(std::sync::Mutex::new(crate::io_stats::IoStats::default()));

        let mut filesystem =
            ViewFilesystem::new(&master, cache, &[], read_refresh_tx, u64::MAX, io_stats);

        // Load the saved metadata while the actual master file is absent.
        filesystem.reload_master_namespace(&snapshot).unwrap();
        filesystem.set_availability_manager(Arc::clone(&manager), runtime.handle().clone());

        let mut mount_config = fuser::Config::default();
        mount_config.mount_options.push(fuser::MountOption::RO);
        mount_config.mount_options.push(fuser::MountOption::FSName(
            "jellyfin-policy-cache-activation-test".to_string(),
        ));

        let session = fuser::spawn_mount(filesystem, mount_root.path(), &mount_config).unwrap();

        let virtual_file = mount_root.path().join(&movie);

        // Verify snapshot metadata before attempting the read.
        assert_eq!(
            std::fs::metadata(&virtual_file).unwrap().len(),
            b"activated content".len() as u64
        );

        // Opening must fail when activation fails.
        // It must not continue to resolve the unavailable master source.
        let result = std::fs::read(&virtual_file);
        assert!(result.is_err(), "open should fail after activation fails");

        let wakes = std::fs::read_to_string(&wake_count).unwrap();
        assert_eq!(wakes.lines().count(), 1, "wake command must run once");

        let status = runtime
            .block_on(manager.statuses())
            .into_iter()
            .find(|status| status.id == "master")
            .expect("master status should exist");

        assert_eq!(status.state, "unavailable");

        session.umount_and_join().unwrap();
    }

    #[test]
    fn read_error_log_rate_limit_suppresses_repeats_and_reports_count() {
        let start = std::time::Instant::now();
        let mut state = ReadErrorLogState::default();

        assert_eq!(state.record_failure_at(start), Some(0));
        assert_eq!(
            state.record_failure_at(start + std::time::Duration::from_secs(1)),
            None
        );
        assert_eq!(
            state.record_failure_at(start + std::time::Duration::from_secs(30)),
            None
        );
        assert_eq!(
            state.record_failure_at(start + READ_ERROR_LOG_INTERVAL),
            Some(2)
        );

        assert_eq!(
            state.record_failure_at(
                start + READ_ERROR_LOG_INTERVAL + std::time::Duration::from_secs(1)
            ),
            None
        );
        assert_eq!(
            state.record_failure_at(start + READ_ERROR_LOG_INTERVAL * 2),
            Some(1)
        );
    }

    #[test]
    fn every_filesystem_callback_enforces_access_policy() {
        use syn::{Expr, ExprMethodCall, ImplItem, Item, Type, visit::Visit};

        struct AccessCheck {
            found: bool,
        }

        impl<'ast> Visit<'ast> for AccessCheck {
            fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
                if node.method == "request_allowed"
                    && matches!(
                        &*node.receiver,
                        Expr::Path(path) if path.path.is_ident("self")
                    )
                {
                    self.found = true;
                }

                syn::visit::visit_expr_method_call(self, node);
            }
        }

        let syntax =
            syn::parse_file(include_str!("filesystem.rs")).expect("filesystem.rs must parse");

        let filesystem_impl = syntax
            .items
            .iter()
            .find_map(|item| {
                let Item::Impl(item_impl) = item else {
                    return None;
                };

                let implements_filesystem = item_impl.trait_.as_ref().is_some_and(|(path, _)| {
                    path.segments
                        .last()
                        .is_some_and(|segment| segment.ident == "Filesystem")
                });

                let implements_view_filesystem = matches!(
                    &*item_impl.self_ty,
                    Type::Path(path) if path.path.is_ident("ViewFilesystem")
                );

                (implements_filesystem && implements_view_filesystem).then_some(item_impl)
            })
            .expect("ViewFilesystem must implement Filesystem");

        let mut checked_methods = 0;
        let mut missing_checks = Vec::new();

        for item in &filesystem_impl.items {
            let ImplItem::Fn(method) = item else {
                continue;
            };

            // release() only cleans up an existing handle and must remain
            // available even if the caller's access policy has changed.
            if method.sig.ident == "release" {
                continue;
            }

            checked_methods += 1;

            let mut access_check = AccessCheck { found: false };
            access_check.visit_block(&method.block);

            if !access_check.found {
                missing_checks.push(method.sig.ident.to_string());
            }
        }

        assert!(
            checked_methods > 0,
            "Filesystem implementation has no methods"
        );

        assert!(
            missing_checks.is_empty(),
            "Filesystem callbacks missing self.request_allowed(req): {}",
            missing_checks.join(", ")
        );
    }
}
