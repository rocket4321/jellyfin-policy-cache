use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::app::EffectiveCacheSelection;
use crate::config::Config;
use crate::runtime::RuntimeView;

/// Identifies media independently of the cache tier where it is stored.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MediaKey {
    pub master_id: String,
    pub relative_path: PathBuf,
}

impl MediaKey {
    pub fn new(master_id: impl Into<String>, relative_path: impl Into<PathBuf>) -> Self {
        Self {
            master_id: master_id.into(),
            relative_path: relative_path.into(),
        }
    }
}

/// Identifies a cache root after resolving relative paths and symlinks.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PhysicalCacheRoot(PathBuf);

impl PhysicalCacheRoot {
    pub fn resolve(path: &Path) -> io::Result<Self> {
        Ok(Self(path.canonicalize()?))
    }
}

/// A physical copy is identified by its resolved root and media identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PhysicalCopyKey {
    pub root: PhysicalCacheRoot,
    pub media: MediaKey,
}

#[derive(Debug, Clone)]
pub struct PhysicalCopy {
    pub key: PhysicalCopyKey,
    pub size: u64,
    pub modified: SystemTime,
    /// Cache IDs that resolve to this same physical copy.
    pub cache_ids: HashSet<String>,
}

/// Inventory and logical dependencies, without placement or deletion behavior.
#[derive(Debug, Default)]
pub struct SharedCacheInventory {
    copies: HashMap<PhysicalCopyKey, PhysicalCopy>,
    dependencies: HashMap<MediaKey, HashSet<String>>,
    cache_dependencies: HashMap<MediaKey, HashMap<String, HashSet<String>>>,
}

impl SharedCacheInventory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_copy(
        &mut self,
        cache_id: impl Into<String>,
        cache_root: &Path,
        media: MediaKey,
        size: u64,
        modified: SystemTime,
    ) -> io::Result<()> {
        let cache_id = cache_id.into();
        let key = PhysicalCopyKey {
            root: PhysicalCacheRoot::resolve(cache_root)?,
            media,
        };

        match self.copies.get_mut(&key) {
            Some(copy) => {
                // The same physical path may be configured under multiple IDs.
                copy.cache_ids.insert(cache_id);

                // Keep the most recently observed metadata if the file changed
                // while inventory was being collected.
                copy.size = size;
                copy.modified = modified;
            }
            None => {
                self.copies.insert(
                    key.clone(),
                    PhysicalCopy {
                        key,
                        size,
                        modified,
                        cache_ids: HashSet::from([cache_id]),
                    },
                );
            }
        }

        Ok(())
    }

    /// Associates another configured cache ID with copies found under
    /// the same canonical physical root.
    fn add_cache_alias(&mut self, root: &PhysicalCacheRoot, cache_id: &str) {
        for copy in self
            .copies
            .values_mut()
            .filter(|copy| &copy.key.root == root)
        {
            copy.cache_ids.insert(cache_id.to_owned());
        }
    }

    /// Replaces the physical-copy entries for one cache root.
    ///
    /// All configured cache IDs resolving to this root remain associated
    /// with its copies. Logical dependencies are intentionally unchanged.
    pub fn refresh_cache_root(
        &mut self,
        config: &crate::config::Config,
        cache_id: &str,
    ) -> io::Result<()> {
        let cache_config = config
            .caches
            .iter()
            .find(|cache| cache.id == cache_id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("Unknown cache ID '{cache_id}'"),
                )
            })?;

        let store = crate::cache::CacheStore::new(cache_config);
        store.ensure_exists()?;

        let root = PhysicalCacheRoot::resolve(&store.path)?;

        // Find every configured ID that aliases this physical root.
        let mut aliases = Vec::new();

        for cache_config in config.caches.iter().filter(|cache| !cache.is_staging()) {
            let candidate = crate::cache::CacheStore::new(cache_config);
            let candidate_root = PhysicalCacheRoot::resolve(&candidate.path)?;

            if candidate_root == root {
                aliases.push(cache_config.id.clone());
            }
        }

        // Remove only this physical root's previous inventory entries.
        self.copies.retain(|key, _| key.root != root);

        // Re-inventory this root, without scanning any other cache.
        for file in store.cached_files()? {
            self.add_copy(
                cache_id.to_owned(),
                &store.path,
                MediaKey::new(file.master_id, file.relative_path),
                file.size,
                file.modified,
            )?;
        }

        // Restore all configured aliases, including when the root is empty.
        for alias in aliases {
            if alias != cache_id {
                self.add_cache_alias(&root, &alias);
            }
        }

        Ok(())
    }

    pub fn add_dependency(&mut self, view_id: impl Into<String>, media: MediaKey) {
        self.dependencies
            .entry(media)
            .or_default()
            .insert(view_id.into());
    }

    pub fn add_dependency_for_caches(
        &mut self,
        view_id: impl Into<String>,
        media: MediaKey,
        cache_ids: HashSet<String>,
    ) {
        let view_id = view_id.into();
        self.add_dependency(view_id.clone(), media.clone());
        self.cache_dependencies
            .entry(media)
            .or_default()
            .insert(view_id, cache_ids);
    }

    /// Whether a view selecting this media is eligible to use this cache.
    pub fn view_uses_cache_for_media(
        &self,
        media: &MediaKey,
        view_id: &str,
        cache_id: &str,
    ) -> bool {
        self.cache_dependencies
            .get(media)
            .and_then(|views| views.get(view_id))
            .is_some_and(|caches| caches.contains(cache_id))
    }

    /// Whether any dependent view is eligible to use this cache.
    pub fn needed_by_view_using_cache(&self, media: &MediaKey, cache_id: &str) -> bool {
        self.cache_dependencies
            .get(media)
            .is_some_and(|views| views.values().any(|caches| caches.contains(cache_id)))
    }

    #[cfg(test)]
    pub fn copies(&self) -> impl Iterator<Item = &PhysicalCopy> {
        self.copies.values()
    }

    pub fn physical_copy_count(&self) -> usize {
        self.copies.len()
    }

    /// Counts each resolved physical location only once.
    pub fn physical_bytes(&self) -> u64 {
        self.copies.values().map(|copy| copy.size).sum()
    }

    pub fn dependent_views(&self, media: &MediaKey) -> Option<&HashSet<String>> {
        self.dependencies.get(media)
    }

    #[cfg(test)]
    pub fn depends_on(&self, view_id: &str, media: &MediaKey) -> bool {
        self.dependencies
            .get(media)
            .is_some_and(|views| views.contains(view_id))
    }

    pub fn copies_for(&self, media: &MediaKey) -> impl Iterator<Item = &PhysicalCopy> {
        self.copies
            .values()
            .filter(move |copy| &copy.key.media == media)
    }

    #[cfg(test)]
    pub fn has_verified_alternative_for_cache(
        &self,
        media: &MediaKey,
        candidate_cache_root: &Path,
        master_path: &Path,
    ) -> bool {
        let Ok(candidate_root) = PhysicalCacheRoot::resolve(candidate_cache_root) else {
            return false;
        };

        self.has_verified_alternative(media, &candidate_root, master_path)
    }

    /// Returns true only when a matching media copy exists in a different
    /// physical cache root and matches the authoritative master file.
    ///
    /// A missing or unavailable master cannot establish freshness, so it
    /// never authorizes eviction.
    pub fn has_verified_alternative(
        &self,
        media: &MediaKey,
        candidate_root: &PhysicalCacheRoot,
        master_path: &Path,
    ) -> bool {
        let Ok(master_metadata) = std::fs::metadata(master_path) else {
            return false;
        };
        if !master_metadata.is_file() {
            return false;
        }

        let Ok(master_modified) = master_metadata.modified() else {
            return false;
        };

        self.copies_for(media).any(|copy| {
            if &copy.key.root == candidate_root {
                return false;
            }

            let cache_path = copy
                .key
                .root
                .0
                .join(&media.master_id)
                .join(&media.relative_path);

            let Ok(metadata) = std::fs::metadata(cache_path) else {
                return false;
            };

            metadata.is_file()
                && metadata.len() == master_metadata.len()
                && metadata.modified().ok().is_some_and(|modified| {
                    crate::cache::modified_times_match(modified, master_modified)
                })
                && copy.size == master_metadata.len()
                && crate::cache::modified_times_match(copy.modified, master_modified)
        })
    }

    /// Returns true only if every dependent view eligible for the target
    /// cache has a verified alternative in another cache eligible for it.
    pub fn has_verified_alternative_for_cache_membership(
        &self,
        media: &MediaKey,
        target_cache_id: &str,
        candidate_root: &PhysicalCacheRoot,
        master_path: &Path,
    ) -> bool {
        let Ok(master_metadata) = std::fs::metadata(master_path) else {
            return false;
        };
        if !master_metadata.is_file() {
            return false;
        }

        let Ok(master_modified) = master_metadata.modified() else {
            return false;
        };

        let Some(views) = self.dependent_views(media) else {
            // Independent placement has no logical view dependencies.
            // Preserve its legacy physical-copy duplicate suppression.
            return self.has_verified_alternative(media, candidate_root, master_path);
        };

        let target_views = views
            .iter()
            .filter(|view_id| self.view_uses_cache_for_media(media, view_id, target_cache_id))
            .collect::<Vec<_>>();

        if target_views.is_empty() {
            return false;
        }

        target_views.into_iter().all(|view_id| {
            self.copies_for(media).any(|copy| {
                if &copy.key.root == candidate_root
                    || !copy
                        .cache_ids
                        .iter()
                        .any(|cache_id| self.view_uses_cache_for_media(media, view_id, cache_id))
                {
                    return false;
                }

                let cache_path = copy
                    .key
                    .root
                    .0
                    .join(&media.master_id)
                    .join(&media.relative_path);

                let Ok(metadata) = std::fs::metadata(cache_path) else {
                    return false;
                };

                metadata.is_file()
                    && metadata.len() == master_metadata.len()
                    && metadata.modified().ok().is_some_and(|modified| {
                        crate::cache::modified_times_match(modified, master_modified)
                    })
                    && copy.size == master_metadata.len()
                    && crate::cache::modified_times_match(copy.modified, master_modified)
            })
        })
    }
}

/// Builds a read-only inventory of physical cache copies and logical view
/// dependencies. Does not modify or remove cached media.
///
/// Each canonical cache root is scanned once, while aliases retain their
/// cache IDs. Fails if a selected file cannot be mapped to its master.
pub fn build_shared_cache_inventory(
    config: &Config,
    runtime_views: &[RuntimeView],
) -> io::Result<SharedCacheInventory> {
    let selections = runtime_views
        .iter()
        .flat_map(|view| view.application.effective_cache_selections.iter().cloned())
        .collect::<Vec<_>>();

    build_shared_cache_inventory_from_selections(config, &selections)
}

/// Builds the shared inventory from lightweight selection data.
///
/// This is suitable for blocking workers that must not capture RuntimeView
/// or its FUSE filesystem.
pub fn build_shared_cache_inventory_from_selections(
    config: &Config,
    selections: &[EffectiveCacheSelection],
) -> io::Result<SharedCacheInventory> {
    let mut inventory = SharedCacheInventory::new();
    let mut scanned_roots = HashSet::<PhysicalCacheRoot>::new();

    // Inventory every distinct physical policy cache root. Staging caches are
    // excluded: a staged copy is never a protected or alternative copy of a
    // policy cache file, because staging eviction is by access time only.
    for cache_config in config.caches.iter().filter(|cache| !cache.is_staging()) {
        let store = crate::cache::CacheStore::new(cache_config);
        store.ensure_exists()?;

        let root = PhysicalCacheRoot::resolve(&store.path)?;

        if !scanned_roots.insert(root.clone()) {
            // This cache ID is an alias of a root already inventoried.
            inventory.add_cache_alias(&root, &cache_config.id);
            continue;
        }

        for file in store.cached_files()? {
            inventory.add_copy(
                cache_config.id.clone(),
                &store.path,
                MediaKey::new(file.master_id, file.relative_path),
                file.size,
                file.modified,
            )?;
        }
    }

    // Record logical dependencies independently of physical placement.
    for selection in selections {
        let master = config.master(&selection.master_id).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "view '{}' references unknown master '{}'",
                    selection.view_id, selection.master_id,
                ),
            )
        })?;

        let relative_path = master
            .cache_relative_path(std::path::Path::new(&selection.selected.path))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "view '{}' cannot map selected path '{}' to master '{}'",
                        selection.view_id, selection.selected.path, selection.master_id,
                    ),
                )
            })?;

        let view = config
            .views
            .iter()
            .find(|view| view.id == selection.view_id)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("selection references unknown view '{}'", selection.view_id),
                )
            })?;

        let eligible_cache_ids = config
            .effective_cache_tier_ids(view)
            .into_iter()
            .map(str::to_owned)
            .collect::<HashSet<_>>();

        inventory.add_dependency_for_caches(
            selection.view_id.clone(),
            MediaKey::new(selection.master_id.clone(), relative_path),
            eligible_cache_ids,
        );
    }

    Ok(inventory)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_root_aliases_count_as_one_physical_copy() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("cache");
        std::fs::create_dir_all(&root).unwrap();

        // A path containing "." resolves to the same directory.
        let alias = root.join(".");

        let media = MediaKey::new("master-a", "movies/movie.mkv");
        let modified = SystemTime::UNIX_EPOCH;
        let mut inventory = SharedCacheInventory::new();

        inventory
            .add_copy("cache-a", &root, media.clone(), 100, modified)
            .unwrap();
        inventory
            .add_copy("cache-alias", &alias, media, 100, modified)
            .unwrap();

        assert_eq!(inventory.physical_copy_count(), 1);
        assert_eq!(inventory.physical_bytes(), 100);

        let copy = inventory.copies().next().unwrap();
        assert_eq!(copy.cache_ids.len(), 2);
        assert!(copy.cache_ids.contains("cache-a"));
        assert!(copy.cache_ids.contains("cache-alias"));
    }

    #[test]
    fn dependencies_are_tracked_independently_of_physical_copies() {
        let media = MediaKey::new("master-a", "movies/movie.mkv");
        let mut inventory = SharedCacheInventory::new();

        inventory.add_dependency("view-main", media.clone());
        inventory.add_dependency("view-mobile", media.clone());
        inventory.add_dependency("view-main", media.clone());

        let views = inventory.dependent_views(&media).unwrap();
        assert_eq!(views.len(), 2);
        assert!(inventory.depends_on("view-main", &media));
        assert!(inventory.depends_on("view-mobile", &media));
        assert!(!inventory.depends_on("view-other", &media));

        // Logical dependencies don't imply that a physical copy exists.
        assert_eq!(inventory.physical_copy_count(), 0);
    }

    #[test]
    fn identical_paths_from_different_masters_are_distinct_media() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("cache");
        std::fs::create_dir_all(&root).unwrap();

        let first = MediaKey::new("master-a", "movies/movie.mkv");
        let second = MediaKey::new("master-b", "movies/movie.mkv");
        let mut inventory = SharedCacheInventory::new();

        inventory
            .add_copy("cache-a", &root, first.clone(), 100, SystemTime::UNIX_EPOCH)
            .unwrap();
        inventory
            .add_copy(
                "cache-a",
                &root,
                second.clone(),
                200,
                SystemTime::UNIX_EPOCH,
            )
            .unwrap();

        assert_eq!(inventory.physical_copy_count(), 2);
        assert_eq!(inventory.physical_bytes(), 300);
        assert_eq!(inventory.copies_for(&first).count(), 1);
        assert_eq!(inventory.copies_for(&second).count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_cache_roots_resolve_to_the_same_physical_location() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("cache");
        let alias = temp.path().join("cache-alias");
        std::fs::create_dir_all(&root).unwrap();
        symlink(&root, &alias).unwrap();

        let media = MediaKey::new("master-a", "movies/movie.mkv");
        let mut inventory = SharedCacheInventory::new();

        inventory
            .add_copy("cache-a", &root, media.clone(), 100, SystemTime::UNIX_EPOCH)
            .unwrap();
        inventory
            .add_copy("cache-b", &alias, media, 100, SystemTime::UNIX_EPOCH)
            .unwrap();

        assert_eq!(inventory.physical_copy_count(), 1);
        assert_eq!(inventory.physical_bytes(), 100);
    }

    #[test]
    fn builder_scans_aliased_roots_once_and_preserves_cache_ids() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("cache");
        let media_path = root.join("master-a/movies/movie.mkv");

        std::fs::create_dir_all(media_path.parent().unwrap()).unwrap();
        std::fs::write(&media_path, b"test-media-content").unwrap();

        let root_text = root.display().to_string();
        let yaml = format!(
            r#"
masters: []
caches:
  - id: cache-a
    path: "{root_text}"
    limits: null
  - id: cache-b
    path: "{root_text}"
    limits: null
views: []
refresh: {{}}
share_cached_files_across_views: false
"#
        );

        let config: Config = serde_yaml::from_str(&yaml).unwrap();
        let inventory = build_shared_cache_inventory(&config, &[]).unwrap();

        let media = MediaKey::new("master-a", "movies/movie.mkv");
        let copies: Vec<_> = inventory.copies_for(&media).collect();

        assert_eq!(inventory.physical_copy_count(), 1);
        assert_eq!(
            inventory.physical_bytes(),
            b"test-media-content".len() as u64
        );
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].cache_ids.len(), 2);
        assert!(copies[0].cache_ids.contains("cache-a"));
        assert!(copies[0].cache_ids.contains("cache-b"));
    }

    #[test]
    fn cache_dependencies_protect_only_caches_used_by_dependent_views() {
        let media = MediaKey::new("master-a", "movies/movie.mkv");
        let mut inventory = SharedCacheInventory::new();

        inventory.add_dependency_for_caches(
            "view-main",
            media.clone(),
            ["cache-a".to_string(), "cache-b".to_string()]
                .into_iter()
                .collect(),
        );
        inventory.add_dependency_for_caches(
            "view-mobile",
            media.clone(),
            ["cache-b".to_string()].into_iter().collect(),
        );

        assert!(inventory.needed_by_view_using_cache(&media, "cache-a"));
        assert!(inventory.needed_by_view_using_cache(&media, "cache-b"));
        assert!(!inventory.needed_by_view_using_cache(&media, "cache-c"));

        assert!(inventory.view_uses_cache_for_media(&media, "view-main", "cache-a"));
        assert!(!inventory.view_uses_cache_for_media(&media, "view-mobile", "cache-a"));
    }

    #[test]
    fn excluded_cache_copy_cannot_satisfy_a_view() {
        let temp = tempfile::tempdir().unwrap();
        let master = temp.path().join("master.mkv");
        let cache_a = temp.path().join("cache-a");
        let cache_b = temp.path().join("cache-b");
        let relative = PathBuf::from("movies/movie.mkv");
        let media = MediaKey::new("master-a", relative.clone());

        std::fs::create_dir_all(&cache_a).unwrap();
        std::fs::create_dir_all(&cache_b).unwrap();
        std::fs::write(&master, b"matching-content").unwrap();

        let cached = cache_a.join("master-a").join(&relative);
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, b"matching-content").unwrap();

        let mut inventory = SharedCacheInventory::new();
        inventory
            .add_copy(
                "cache-a",
                &cache_a,
                media.clone(),
                std::fs::metadata(&cached).unwrap().len(),
                std::fs::metadata(&cached).unwrap().modified().unwrap(),
            )
            .unwrap();

        inventory.add_dependency_for_caches(
            "view-main",
            media.clone(),
            ["cache-b".to_string()].into_iter().collect(),
        );

        let candidate_root = PhysicalCacheRoot::resolve(&cache_b).unwrap();
        assert!(!inventory.has_verified_alternative_for_cache_membership(
            &media,
            "cache-b",
            &candidate_root,
            &master
        ));
    }

    #[test]
    fn every_dependent_view_needs_an_eligible_verified_alternative() {
        let temp = tempfile::tempdir().unwrap();
        let master = temp.path().join("master.mkv");
        let cache_a = temp.path().join("cache-a");
        let cache_b = temp.path().join("cache-b");
        let cache_c = temp.path().join("cache-c");
        let relative = PathBuf::from("movies/movie.mkv");
        let media = MediaKey::new("master-a", relative.clone());

        for root in [&cache_a, &cache_b, &cache_c] {
            std::fs::create_dir_all(root).unwrap();
        }
        std::fs::write(&master, b"matching-content").unwrap();

        let add_copy = |inventory: &mut SharedCacheInventory, cache_id: &str, root: &Path| {
            let cached = root.join("master-a").join(&relative);
            std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
            std::fs::write(&cached, b"matching-content").unwrap();
            let metadata = std::fs::metadata(&cached).unwrap();
            inventory
                .add_copy(
                    cache_id,
                    root,
                    media.clone(),
                    metadata.len(),
                    metadata.modified().unwrap(),
                )
                .unwrap();
        };

        let mut inventory = SharedCacheInventory::new();

        // Each view can use the target cache, but their alternatives differ.
        inventory.add_dependency_for_caches(
            "view-main",
            media.clone(),
            ["cache-a".to_string(), "cache-b".to_string()]
                .into_iter()
                .collect(),
        );
        inventory.add_dependency_for_caches(
            "view-mobile",
            media.clone(),
            ["cache-b".to_string(), "cache-c".to_string()]
                .into_iter()
                .collect(),
        );

        // Only view-main has an eligible alternative.
        add_copy(&mut inventory, "cache-a", &cache_a);

        let candidate_root = PhysicalCacheRoot::resolve(&cache_b).unwrap();
        assert!(!inventory.has_verified_alternative_for_cache_membership(
            &media,
            "cache-b",
            &candidate_root,
            &master
        ));

        // Now view-mobile also has an eligible alternative.
        add_copy(&mut inventory, "cache-c", &cache_c);
        assert!(inventory.has_verified_alternative_for_cache_membership(
            &media,
            "cache-b",
            &candidate_root,
            &master
        ));
    }

    #[test]
    fn verified_alternative_requires_matching_master_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let master = temp.path().join("master.mkv");
        let cache_a = temp.path().join("cache-a");
        let cache_b = temp.path().join("cache-b");

        std::fs::create_dir_all(cache_a.join("master-a")).unwrap();
        std::fs::create_dir_all(&cache_b).unwrap();
        std::fs::write(&master, b"matching-content").unwrap();

        let relative = PathBuf::from("movies/movie.mkv");
        let cached = cache_a.join("master-a").join(&relative);
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, b"matching-content").unwrap();

        let master_modified = std::fs::metadata(&master).unwrap().modified().unwrap();
        let within_tolerance = master_modified + std::time::Duration::from_secs(1);
        let outside_tolerance = master_modified + std::time::Duration::from_secs(3);

        // Both the actual cached file and its inventory timestamp may differ
        // from the master by up to the shared two-second tolerance.
        std::fs::File::open(&cached)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(within_tolerance))
            .unwrap();
        let cached_modified = std::fs::metadata(&cached).unwrap().modified().unwrap();

        let mut inventory = SharedCacheInventory::new();
        inventory
            .add_copy(
                "cache-a",
                &cache_a,
                MediaKey::new("master-a", relative.clone()),
                std::fs::metadata(&cached).unwrap().len(),
                cached_modified,
            )
            .unwrap();

        let media = MediaKey::new("master-a", relative.clone());

        assert!(inventory.has_verified_alternative_for_cache(&media, &cache_b, &master));

        // A cached file outside the tolerance must not be accepted.
        std::fs::File::open(&cached)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(outside_tolerance))
            .unwrap();
        assert!(!inventory.has_verified_alternative_for_cache(&media, &cache_b, &master));

        // The inventory timestamp must independently satisfy the tolerance.
        std::fs::File::open(&cached)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(within_tolerance))
            .unwrap();
        let mut stale_inventory = SharedCacheInventory::new();
        stale_inventory
            .add_copy(
                "cache-a",
                &cache_a,
                media.clone(),
                std::fs::metadata(&cached).unwrap().len(),
                outside_tolerance,
            )
            .unwrap();
        assert!(!stale_inventory.has_verified_alternative_for_cache(&media, &cache_b, &master));

        // A missing master cannot establish that a copy is current.
        assert!(!inventory.has_verified_alternative_for_cache(
            &media,
            &cache_b,
            &temp.path().join("missing.mkv"),
        ));
    }
}
