use regex::Regex;
use std::cmp::{Ordering, Reverse};
use std::collections::HashMap;

use crate::config::{Filter, Rule, RuleType, SeasonSelection, SortCriterion, SortDirection};
use crate::jellyfin::{MediaItem, MediaLibrary, MediaType};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedMedia {
    pub item_id: String,
    pub path: String,
    pub item_type: MediaType,
    pub priority: i32,
    pub rule_order: usize,
    pub item_order: usize,
    pub selected_by: Vec<String>,
}

/// First-match-preserving index into a MediaLibrary's items.
#[derive(Debug, Clone, Default)]
pub(crate) struct MediaLibraryIndex {
    positions: HashMap<String, usize>,
}

impl MediaLibraryIndex {
    pub(crate) fn new(library: &MediaLibrary) -> Self {
        let mut positions = HashMap::with_capacity(library.items.len());
        for (position, item) in library.items.iter().enumerate() {
            positions.entry(item.id.clone()).or_insert(position);
        }
        Self { positions }
    }

    pub(crate) fn get<'a>(
        &self,
        library: &'a MediaLibrary,
        item_id: &str,
    ) -> Option<&'a MediaItem> {
        self.positions
            .get(item_id)
            .and_then(|position| library.items.get(*position))
    }
}

/// Sorted path index for efficient lookup of concrete files represented by
/// selected Jellyfin items. Build once per inventory-processing operation.
#[derive(Debug, Clone, Default)]
pub(crate) struct InventoryPathIndex {
    sorted_paths: Vec<String>,
}

impl InventoryPathIndex {
    pub(crate) fn new(
        master_files: &HashMap<String, crate::library_snapshot::MasterFileMetadata>,
    ) -> Self {
        let mut sorted_paths: Vec<_> = master_files.keys().cloned().collect();
        sorted_paths.sort_unstable();
        Self { sorted_paths }
    }

    fn series_prefix(item_path: &str) -> String {
        let trimmed = item_path.trim_end_matches('/');
        if trimmed.is_empty() {
            "/".to_string()
        } else {
            format!("{trimmed}/")
        }
    }

    pub(crate) fn contains_item(
        &self,
        item_type: &MediaType,
        item_path: &str,
        master_files: &HashMap<String, crate::library_snapshot::MasterFileMetadata>,
    ) -> bool {
        match item_type {
            MediaType::Movie | MediaType::Episode => master_files.contains_key(item_path),
            MediaType::Series => {
                let prefix = Self::series_prefix(item_path);
                let start = self
                    .sorted_paths
                    .partition_point(|path| path.as_str() < prefix.as_str());

                self.sorted_paths[start..]
                    .iter()
                    .take_while(|path| path.starts_with(&prefix))
                    .any(|file_path| {
                        std::path::Path::new(file_path)
                            .strip_prefix(std::path::Path::new(item_path))
                            .is_ok_and(|relative| !relative.as_os_str().is_empty())
                    })
            }
        }
    }

    pub(crate) fn file_sizes_for_item(
        &self,
        item_type: &MediaType,
        item_path: &str,
        master_files: &HashMap<String, crate::library_snapshot::MasterFileMetadata>,
    ) -> Vec<(String, u64)> {
        match item_type {
            MediaType::Movie | MediaType::Episode => master_files
                .get(item_path)
                .map(|metadata| vec![(item_path.to_string(), metadata.size)])
                .unwrap_or_default(),
            MediaType::Series => {
                let prefix = Self::series_prefix(item_path);
                let start = self
                    .sorted_paths
                    .partition_point(|path| path.as_str() < prefix.as_str());

                self.sorted_paths[start..]
                    .iter()
                    .take_while(|path| path.starts_with(&prefix))
                    .filter_map(|file_path| {
                        std::path::Path::new(file_path)
                            .strip_prefix(std::path::Path::new(item_path))
                            .ok()
                            .filter(|relative| !relative.as_os_str().is_empty())
                            .and_then(|_| {
                                master_files
                                    .get(file_path)
                                    .map(|metadata| (file_path.clone(), metadata.size))
                            })
                    })
                    .collect()
            }
        }
    }
}

/// Calculates the size of the union of all concrete files represented by the
/// selected items. Overlapping Series and Episode selections count each file once.
pub(crate) fn inventory_total_selected_size_with_index(
    selected: &[SelectedMedia],
    master_files: &HashMap<String, crate::library_snapshot::MasterFileMetadata>,
    index: &InventoryPathIndex,
) -> std::io::Result<u64> {
    let mut unique_files = HashMap::<String, u64>::new();

    for item in selected {
        let files = index.file_sizes_for_item(&item.item_type, &item.path, master_files);

        if files.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no snapshot file metadata for {}", item.path),
            ));
        }

        for (path, size) in files {
            unique_files.entry(path).or_insert(size);
        }
    }

    Ok(unique_files
        .values()
        .copied()
        .fold(0u64, u64::saturating_add))
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CompiledFilter {
    media_type: Option<String>,
    title: Option<String>,
    series: Option<String>,
    title_regex: Option<Regex>,
    series_regex: Option<Regex>,
}

pub(crate) fn compile_filters(rules: &[Rule]) -> Result<Vec<CompiledFilter>, regex::Error> {
    rules
        .iter()
        .map(|rule| compile_filter(rule.filter.as_ref()))
        .collect()
}

fn compile_filter(filter: Option<&Filter>) -> Result<CompiledFilter, regex::Error> {
    let Some(filter) = filter else {
        return Ok(CompiledFilter::default());
    };

    Ok(CompiledFilter {
        media_type: filter.media_type.clone(),
        title: filter.title.clone(),
        series: filter.series.clone(),
        title_regex: filter.title_regex.as_deref().map(Regex::new).transpose()?,
        series_regex: filter.series_regex.as_deref().map(Regex::new).transpose()?,
    })
}

fn compare_optional_date<T: Ord>(
    a: &Option<T>,
    b: &Option<T>,
    direction: &SortDirection,
) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => {
            let ordering = a.cmp(b);
            match *direction {
                SortDirection::Ascending => ordering,
                SortDirection::Descending => ordering.reverse(),
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn compare_sort_criteria(
    a: &MediaItem,
    b: &MediaItem,
    criteria: &[crate::config::SortCriterion],
) -> Ordering {
    for criterion in criteria {
        let ordering = match criterion.by.as_str() {
            "date_created" => {
                compare_optional_date(&a.date_created, &b.date_created, &criterion.direction)
            }
            "date_last_content_added" => compare_optional_date(
                &a.date_last_content_added,
                &b.date_last_content_added,
                &criterion.direction,
            ),
            "premiere_date" => {
                compare_optional_date(&a.premiere_date, &b.premiere_date, &criterion.direction)
            }
            "episode_number" => a.episode_number.cmp(&b.episode_number),
            "season_number" => a.season_number.cmp(&b.season_number),
            "series_name" => a.series_name.cmp(&b.series_name),
            "played" => a.played.cmp(&b.played),
            "play_count" => a.play_count.cmp(&b.play_count),
            _ => unreachable!("sort field was validated during config validation"),
        };

        // Date comparisons already account for direction and keep missing
        // dates last. Other fields use the normal direction reversal.
        let ordering = match criterion.by.as_str() {
            "date_created" | "date_last_content_added" | "premiere_date" => ordering,
            _ => match &criterion.direction {
                SortDirection::Ascending => ordering,
                SortDirection::Descending => ordering.reverse(),
            },
        };

        if ordering != Ordering::Equal {
            return ordering;
        }
    }

    // Jellyfin item ordering is not a stable policy input. Use the item ID
    // as the deterministic final tie-breaker when all configured criteria tie.
    a.id.cmp(&b.id)
}

pub struct SelectionEngine<'a> {
    library: &'a MediaLibrary,
    items_by_id: HashMap<&'a str, &'a MediaItem>,
}

impl<'a> SelectionEngine<'a> {
    pub fn new(library: &'a MediaLibrary) -> Self {
        let mut items_by_id = HashMap::with_capacity(library.items.len());

        for item in &library.items {
            // Preserve the existing iter().find() behavior for duplicate IDs.
            items_by_id.entry(item.id.as_str()).or_insert(item);
        }

        Self {
            library,
            items_by_id,
        }
    }

    #[cfg(test)]
    pub fn select(&self, rules: &[Rule]) -> Vec<SelectedMedia> {
        let filters = match compile_filters(rules) {
            Ok(filters) => filters,
            Err(error) => {
                tracing::error!(
                    error = %error,
                    "Failed to compile selection filters"
                );
                return Vec::new();
            }
        };

        self.select_compiled(rules, &filters)
    }

    pub(crate) fn select_compiled(
        &self,
        rules: &[Rule],
        filters: &[CompiledFilter],
    ) -> Vec<SelectedMedia> {
        self.select_compiled_with_currently_watching(rules, filters, None)
    }

    pub(crate) fn select_compiled_with_currently_watching(
        &self,
        rules: &[Rule],
        filters: &[CompiledFilter],
        current_anchors: Option<&[MediaItem]>,
    ) -> Vec<SelectedMedia> {
        if rules.len() != filters.len() {
            tracing::error!(
                rules = rules.len(),
                filters = filters.len(),
                "Selection rules and compiled filters are misaligned"
            );
            return Vec::new();
        }

        let mut selected = Vec::new();
        let mut selected_positions = HashMap::new();

        for (rule_order, rule) in rules.iter().enumerate() {
            let filter = &filters[rule_order];

            match rule.rule_type {
                RuleType::RecentlyAdded => {
                    self.select_recently_added(
                        rule,
                        rule_order,
                        filter,
                        &mut selected,
                        &mut selected_positions,
                    );
                }
                RuleType::Pinned => {
                    self.select_pinned(
                        rule,
                        rule_order,
                        filter,
                        &mut selected,
                        &mut selected_positions,
                    );
                }
                RuleType::EpisodeWindow => {
                    self.select_episode_window(
                        rule,
                        rule_order,
                        &self.library.next_up,
                        &mut selected,
                        &mut selected_positions,
                    );
                }
                RuleType::CurrentlyWatching => {
                    self.select_episode_window(
                        rule,
                        rule_order,
                        current_anchors.unwrap_or(&self.library.currently_watching),
                        &mut selected,
                        &mut selected_positions,
                    );
                }
                RuleType::SeasonEpisodes => {
                    self.select_season_episodes(
                        rule,
                        rule_order,
                        filter,
                        &mut selected,
                        &mut selected_positions,
                    );
                }
            }
        }

        selected
    }

    fn select_recently_added(
        &self,
        rule: &Rule,
        rule_order: usize,
        filter: &CompiledFilter,
        selected: &mut Vec<SelectedMedia>,
        selected_positions: &mut HashMap<String, usize>,
    ) {
        let mut candidates: Vec<&MediaItem> = self
            .library
            .items
            .iter()
            .filter(|item| matches_filter(item, filter))
            .collect();

        tracing::debug!(
            rule = %rule.name,
            library_items = self.library.items.len(),
            matching_candidates = candidates.len(),
            "Recently-added selection filter results"
        );

        if let Some(sort) = &rule.sort {
            candidates.sort_by(|a, b| compare_sort_criteria(a, b, sort));
        } else {
            // Recently-added without an explicit sort defaults to newest first.
            // Item ID provides a deterministic tie-breaker independent of
            // Jellyfin's response ordering.
            candidates.sort_by(|a, b| {
                Reverse(a.date_created)
                    .cmp(&Reverse(b.date_created))
                    .then_with(|| a.id.cmp(&b.id))
            });
        }

        if let Some(limit) = rule.limit {
            candidates.truncate(limit);

            tracing::debug!(
                rule = %rule.name,
                limit = limit,
                candidates_after_limit = candidates.len(),
                "Recently-added selection limit applied"
            );
        }

        for (item_order, item) in candidates.into_iter().enumerate() {
            add_selection(
                selected,
                selected_positions,
                item,
                rule.name.clone(),
                rule.priority,
                rule_order,
                item_order,
            );
        }
    }

    fn select_season_episodes(
        &self,
        rule: &Rule,
        rule_order: usize,
        filter: &CompiledFilter,
        selected: &mut Vec<SelectedMedia>,
        selected_positions: &mut HashMap<String, usize>,
    ) {
        let mut candidates: Vec<&MediaItem> = self
            .library
            .items
            .iter()
            .filter(|item| {
                if item.item_type != MediaType::Episode
                    || !item.episode_number.is_some_and(|number| number > 0)
                    || !matches_filter(item, filter)
                {
                    return false;
                }

                let Some(season) = item.season_number else {
                    return false;
                };

                if season <= 0 {
                    return false;
                }

                match &rule.seasons {
                    None => season == 1,
                    Some(SeasonSelection::Values(values)) => values.contains(&season),
                    Some(SeasonSelection::Expression(expression))
                        if expression.trim().eq_ignore_ascii_case("all") =>
                    {
                        true
                    }
                    Some(SeasonSelection::Expression(expression)) => {
                        let Some((first, last)) = expression.split_once('-') else {
                            return false;
                        };
                        match (first.trim().parse::<i32>(), last.trim().parse::<i32>()) {
                            (Ok(first), Ok(last)) => (first..=last).contains(&season),
                            _ => false,
                        }
                    }
                }
            })
            .collect();

        let default_episode_sort = vec![
            SortCriterion {
                by: "season_number".to_string(),
                direction: SortDirection::Ascending,
            },
            SortCriterion {
                by: "episode_number".to_string(),
                direction: SortDirection::Ascending,
            },
        ];

        let episode_sort = rule
            .episode_sort
            .as_ref()
            .or(rule.sort.as_ref())
            .unwrap_or(&default_episode_sort);

        candidates.sort_by(|a, b| compare_sort_criteria(a, b, episode_sort));

        // Group the sorted candidates by series so that the limits below act on
        // whole series rather than on a list that interleaves every series
        // (the default sort would otherwise return S01E01 of many series first).
        // Within a series, the rule's sort order is preserved.
        let mut by_series: std::collections::HashMap<String, Vec<&MediaItem>> =
            std::collections::HashMap::new();
        for item in candidates {
            by_series.entry(series_key(item)).or_default().push(item);
        }

        // Series are ordered by name (case-insensitive), then key, so that
        // limit_series picks a deterministic set of series.
        let mut groups: Vec<Vec<&MediaItem>> = by_series.into_values().collect();

        if let Some(series_sort) = &rule.series_sort {
            // Each group's first episode represents the series for sorting.
            // Episode ordering has already been applied within each group.
            groups.sort_by(|a, b| {
                compare_sort_criteria(a[0], b[0], series_sort)
                    .then_with(|| series_key(a[0]).cmp(&series_key(b[0])))
            });
        } else {
            // Preserve the existing default: series name, then stable key.
            groups.sort_by_cached_key(|group| {
                (
                    group[0]
                        .series_name
                        .as_deref()
                        .unwrap_or_default()
                        .to_lowercase(),
                    series_key(group[0]),
                )
            });
        }

        if let Some(limit) = rule.limit_series {
            groups.truncate(limit);
        }

        let per_series = rule.limit_per_series.unwrap_or(usize::MAX);
        for group in &mut groups {
            group.truncate(per_series);
        }

        // `limit` keeps its meaning from the other rule types: total files.
        // When it is smaller than what the series limits would allow, the
        // budget is shared evenly in round-robin order: one episode from each
        // series in turn, then a second from each, and so on. Any remainder
        // goes to the earlier series in name order. Output stays interleaved
        // by series.
        if let Some(limit) = rule.limit {
            let mut taken = vec![0usize; groups.len()];
            let mut remaining = limit;
            while remaining > 0 {
                let mut progressed = false;
                for (index, group) in groups.iter().enumerate() {
                    if remaining == 0 {
                        break;
                    }
                    if taken[index] < group.len() {
                        taken[index] += 1;
                        remaining -= 1;
                        progressed = true;
                    }
                }
                if !progressed {
                    break;
                }
            }
            for (group, count) in groups.iter_mut().zip(taken) {
                group.truncate(count);
            }
        }

        let rounds = groups.iter().map(Vec::len).max().unwrap_or(0);
        let mut ordered: Vec<&MediaItem> = Vec::new();
        for round in 0..rounds {
            for group in &groups {
                if let Some(item) = group.get(round) {
                    ordered.push(*item);
                }
            }
        }

        tracing::debug!(
            rule = %rule.name,
            limit_series = ?rule.limit_series,
            limit_per_series = ?rule.limit_per_series,
            limit_total = ?rule.limit,
            selected = ordered.len(),
            "Season-episodes selection limits applied"
        );

        for (item_order, item) in ordered.into_iter().enumerate() {
            add_selection(
                selected,
                selected_positions,
                item,
                rule.name.clone(),
                rule.priority,
                rule_order,
                item_order,
            );
        }
    }

    fn select_episode_window(
        &self,
        rule: &Rule,
        rule_order: usize,
        anchors: &[MediaItem],
        selected: &mut Vec<SelectedMedia>,
        selected_positions: &mut HashMap<String, usize>,
    ) {
        let behind = rule.behind.unwrap_or(0);
        let ahead = rule.ahead.unwrap_or(0);

        let mut episodes_by_series: std::collections::HashMap<&str, Vec<&MediaItem>> =
            std::collections::HashMap::new();

        for item in &self.library.items {
            if !matches!(item.item_type, MediaType::Episode) {
                continue;
            }

            if item.season_number.is_none() || item.episode_number.is_none() {
                continue;
            }

            let Some(series_id) = item.series_id.as_deref() else {
                continue;
            };

            episodes_by_series.entry(series_id).or_default().push(item);
        }

        for episodes in episodes_by_series.values_mut() {
            episodes.sort_by_key(|item| (item.season_number, item.episode_number));
        }

        let mut item_order = 0;

        for anchor in anchors {
            if anchor.item_type != MediaType::Episode {
                continue;
            }
            let Some(series_id) = anchor.series_id.as_deref() else {
                continue;
            };

            let Some(episodes) = episodes_by_series.get(series_id) else {
                continue;
            };

            let Some(anchor_index) = episodes.iter().position(|item| item.id == anchor.id) else {
                continue;
            };

            let start = anchor_index.saturating_sub(behind);
            let end = anchor_index
                .saturating_add(ahead)
                .saturating_add(1)
                .min(episodes.len());

            for item in &episodes[start..end] {
                // A configured limit may trim the surrounding window, but it
                // must never discard a valid Next Up or playback anchor.
                if let Some(limit) = rule.limit
                    && item_order >= limit
                    && item.id != anchor.id
                {
                    continue;
                }

                add_selection(
                    selected,
                    selected_positions,
                    item,
                    rule.name.clone(),
                    rule.priority,
                    rule_order,
                    item_order,
                );
                item_order += 1;
            }
        }
    }

    fn select_pinned(
        &self,
        rule: &Rule,
        rule_order: usize,
        filter: &CompiledFilter,
        selected: &mut Vec<SelectedMedia>,
        selected_positions: &mut HashMap<String, usize>,
    ) {
        let mut added_ids = std::collections::HashSet::new();
        let mut item_order = 0;

        // Explicit IDs: YAML order determines ranking.
        if let Some(ids) = &rule.ids {
            for id in ids {
                if let Some(item) = self.items_by_id.get(id.as_str()).copied() {
                    // Duplicate IDs must not consume additional limit slots.
                    if added_ids.contains(&item.id) {
                        continue;
                    }

                    if let Some(limit) = rule.limit
                        && item_order >= limit
                    {
                        return;
                    }

                    added_ids.insert(item.id.clone());

                    add_selection(
                        selected,
                        selected_positions,
                        item,
                        rule.name.clone(),
                        rule.priority,
                        rule_order,
                        item_order,
                    );

                    item_order += 1;
                }
            }
        }

        // Filter matches are sorted by item ID so Jellyfin response ordering
        // cannot change which items are selected when a limit is present.
        let mut filter_matches: Vec<&MediaItem> = if rule.filter.is_some() {
            self.library
                .items
                .iter()
                .filter(|item| !added_ids.contains(&item.id))
                .filter(|item| matches_filter(item, filter))
                .collect()
        } else {
            Vec::new()
        };

        filter_matches.sort_by(|a, b| a.id.cmp(&b.id));

        for item in filter_matches {
            if let Some(limit) = rule.limit
                && item_order >= limit
            {
                return;
            }

            add_selection(
                selected,
                selected_positions,
                item,
                rule.name.clone(),
                rule.priority,
                rule_order,
                item_order,
            );

            item_order += 1;
        }
    }
}

fn matches_filter(item: &MediaItem, filter: &CompiledFilter) -> bool {
    if let Some(media_type) = &filter.media_type {
        let matches = matches!(
            (&item.item_type, media_type.to_lowercase().as_str()),
            (MediaType::Movie, "movie")
                | (MediaType::Series, "series" | "tv")
                | (MediaType::Episode, "episode" | "tv")
        );

        if !matches {
            return false;
        }
    }

    if let Some(title) = &filter.title
        && !item.name.to_lowercase().contains(&title.to_lowercase())
    {
        return false;
    }

    if let Some(series) = &filter.series {
        let Some(series_name) = &item.series_name else {
            return false;
        };

        if !series_name.to_lowercase().contains(&series.to_lowercase()) {
            return false;
        }
    }

    if let Some(regex) = &filter.title_regex
        && !regex.is_match(&item.name)
    {
        return false;
    }

    if let Some(regex) = &filter.series_regex {
        let Some(series_name) = &item.series_name else {
            return false;
        };

        if !regex.is_match(series_name) {
            return false;
        }
    }

    true
}

/// Stable identity of the series an item belongs to, used to group episodes.
fn series_key(item: &MediaItem) -> String {
    item.series_id
        .clone()
        .or_else(|| item.series_name.clone())
        .unwrap_or_else(|| item.id.clone())
}

/// One view's library and current selection, used to measure how far ahead
/// of the playing episode the selections reach.
pub(crate) struct ViewSelection<'a> {
    pub library: &'a MediaLibrary,
    pub index: &'a MediaLibraryIndex,
    pub selected: &'a [SelectedMedia],
}

/// Season and episode position, excluding specials and unnumbered items.
fn episode_position(item: &MediaItem) -> Option<(i32, i32)> {
    if item.item_type != MediaType::Episode {
        return None;
    }
    let season = item.season_number.filter(|number| *number > 0)?;
    let episode = item.episode_number.filter(|number| *number > 0)?;
    Some((season, episode))
}

/// Counts consecutive selected episodes in the playing episode's series,
/// starting with the playing episode, across the selections of all `views`.
///
/// Counting follows library order by season and episode and stops at the first
/// episode that no view selects. Watch status is ignored. Specials and
/// unnumbered episodes are skipped. The playing item itself must be selected,
/// while a later position is covered by any selected version of that episode.
///
/// Returns `Some(0)` when the playing episode is not selected, and `None` when
/// no view's library knows it as a numbered episode.
pub(crate) fn consecutive_selected_episodes(
    views: &[ViewSelection<'_>],
    playing_item_id: &str,
) -> Option<usize> {
    let (position, series) = views.iter().find_map(|view| {
        let item = view.index.get(view.library, playing_item_id)?;
        Some((episode_position(item)?, series_key(item)))
    })?;

    let selected_ids: std::collections::HashSet<&str> = views
        .iter()
        .flat_map(|view| view.selected.iter())
        .map(|selected| selected.item_id.as_str())
        .collect();

    if !selected_ids.contains(playing_item_id) {
        return Some(0);
    }

    let mut later = std::collections::BTreeMap::<(i32, i32), bool>::new();
    for item in views.iter().flat_map(|view| view.library.items.iter()) {
        let Some(candidate) = episode_position(item) else {
            continue;
        };
        if candidate > position && series_key(item) == series {
            *later.entry(candidate).or_default() |= selected_ids.contains(item.id.as_str());
        }
    }

    Some(1 + later.values().take_while(|selected| **selected).count())
}

fn add_selection(
    selected: &mut Vec<SelectedMedia>,
    selected_positions: &mut HashMap<String, usize>,
    item: &MediaItem,
    rule_name: String,
    priority: i32,
    rule_order: usize,
    item_order: usize,
) {
    if let Some(&index) = selected_positions.get(&item.id) {
        let existing = &mut selected[index];

        if !existing.selected_by.contains(&rule_name) {
            existing.selected_by.push(rule_name.clone());
        }

        let new_rule_wins = priority > existing.priority
            || (priority == existing.priority && rule_order < existing.rule_order);

        if new_rule_wins {
            existing.priority = priority;
            existing.rule_order = rule_order;
            existing.item_order = item_order;
        }

        return;
    }

    let index = selected.len();

    selected.push(SelectedMedia {
        item_id: item.id.clone(),
        path: item.path.clone(),
        item_type: item.item_type.clone(),
        priority,
        rule_order,
        item_order,
        selected_by: vec![rule_name],
    });

    selected_positions.insert(item.id.clone(), index);
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;

    fn test_media_item(
        id: &str,
        series_name: Option<&str>,
        season_number: Option<i32>,
        episode_number: Option<i32>,
    ) -> MediaItem {
        MediaItem {
            id: id.to_string(),
            item_type: MediaType::Episode,
            name: id.to_string(),
            path: format!("/media/{id}.mkv"),
            size: Some(1),
            date_created: Some(Timestamp::now()),
            date_last_content_added: None,
            premiere_date: None,
            series_id: Some(series_name.unwrap_or("series").to_string()),
            series_name: series_name.map(str::to_string),
            season_number,
            episode_number,
            runtime_ticks: None,
            played: false,
            play_count: 0,
        }
    }
    fn test_movie_item(id: &str, date_created: Timestamp) -> MediaItem {
        MediaItem {
            id: id.to_string(),
            item_type: MediaType::Movie,
            name: id.to_string(),
            path: format!("/media/{id}.mkv"),
            size: Some(1),
            date_created: Some(date_created),
            date_last_content_added: None,
            premiere_date: None,
            series_id: None,
            series_name: None,
            season_number: None,
            episode_number: None,
            runtime_ticks: None,
            played: false,
            play_count: 0,
        }
    }
    fn selection_signature(
        selected: &[SelectedMedia],
    ) -> Vec<(String, String, i32, usize, usize, Vec<String>)> {
        selected
            .iter()
            .map(|item| {
                (
                    item.item_id.clone(),
                    item.path.clone(),
                    item.priority,
                    item.rule_order,
                    item.item_order,
                    item.selected_by.clone(),
                )
            })
            .collect()
    }

    #[test]
    fn multi_level_sort_uses_later_criteria_for_ties() {
        let criteria = vec![
            crate::config::SortCriterion {
                by: "series_name".to_string(),
                direction: SortDirection::Ascending,
            },
            crate::config::SortCriterion {
                by: "season_number".to_string(),
                direction: SortDirection::Ascending,
            },
            crate::config::SortCriterion {
                by: "episode_number".to_string(),
                direction: SortDirection::Ascending,
            },
        ];

        let episode_2 = test_media_item("episode-2", Some("Alpha"), Some(1), Some(2));
        let episode_1 = test_media_item("episode-1", Some("Alpha"), Some(1), Some(1));
        let season_2 = test_media_item("season-2", Some("Alpha"), Some(2), Some(1));
        let other_series = test_media_item("other-series", Some("Beta"), Some(1), Some(1));

        let mut items = [&episode_2, &other_series, &season_2, &episode_1];

        items.sort_by(|a, b| compare_sort_criteria(a, b, &criteria));

        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();

        assert_eq!(
            ids,
            vec!["episode-1", "episode-2", "season-2", "other-series",]
        );
    }

    #[test]
    fn multi_level_sort_honors_individual_directions() {
        let criteria = vec![
            crate::config::SortCriterion {
                by: "series_name".to_string(),
                direction: SortDirection::Ascending,
            },
            crate::config::SortCriterion {
                by: "season_number".to_string(),
                direction: SortDirection::Descending,
            },
            crate::config::SortCriterion {
                by: "episode_number".to_string(),
                direction: SortDirection::Ascending,
            },
        ];

        let alpha_season_1_ep_2 = test_media_item("alpha-s1-e2", Some("Alpha"), Some(1), Some(2));
        let alpha_season_2_ep_2 = test_media_item("alpha-s2-e2", Some("Alpha"), Some(2), Some(2));
        let alpha_season_2_ep_1 = test_media_item("alpha-s2-e1", Some("Alpha"), Some(2), Some(1));
        let beta_season_1_ep_1 = test_media_item("beta-s1-e1", Some("Beta"), Some(1), Some(1));

        let mut items = [
            &alpha_season_1_ep_2,
            &beta_season_1_ep_1,
            &alpha_season_2_ep_1,
            &alpha_season_2_ep_2,
        ];

        items.sort_by(|a, b| compare_sort_criteria(a, b, &criteria));

        let ids: Vec<&str> = items.iter().map(|item| item.id.as_str()).collect();

        assert_eq!(
            ids,
            vec!["alpha-s2-e1", "alpha-s2-e2", "alpha-s1-e2", "beta-s1-e1",]
        );
    }

    #[test]
    fn sort_by_date_last_content_added_honors_direction() {
        let older = test_media_item("older", Some("Alpha"), Some(1), Some(1));
        let newer = test_media_item("newer", Some("Alpha"), Some(1), Some(2));

        let older = MediaItem {
            date_last_content_added: Some("2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap()),
            ..older
        };

        let newer = MediaItem {
            date_last_content_added: Some("2026-02-01T00:00:00Z".parse::<Timestamp>().unwrap()),
            ..newer
        };

        let ascending = vec![crate::config::SortCriterion {
            by: "date_last_content_added".to_string(),
            direction: SortDirection::Ascending,
        }];

        let mut items = [&newer, &older];
        items.sort_by(|a, b| compare_sort_criteria(a, b, &ascending));

        assert_eq!(items[0].id, "older");
        assert_eq!(items[1].id, "newer");

        let descending = vec![crate::config::SortCriterion {
            by: "date_last_content_added".to_string(),
            direction: SortDirection::Descending,
        }];

        let mut items = [&older, &newer];
        items.sort_by(|a, b| compare_sort_criteria(a, b, &descending));

        assert_eq!(items[0].id, "newer");
        assert_eq!(items[1].id, "older");
    }

    #[test]
    fn missing_dates_sort_last_in_both_directions() {
        let date = "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap();

        let mut dated = test_movie_item("dated", date);
        dated.date_last_content_added = Some(date);
        dated.premiere_date = Some(date);

        let mut missing = test_movie_item("missing", date);
        missing.date_created = None;
        missing.date_last_content_added = None;
        missing.premiere_date = None;

        for field in ["date_created", "date_last_content_added", "premiere_date"] {
            for direction in [SortDirection::Ascending, SortDirection::Descending] {
                let criteria = vec![crate::config::SortCriterion {
                    by: field.to_string(),
                    direction,
                }];

                let mut items = [&missing, &dated];
                items.sort_by(|a, b| compare_sort_criteria(a, b, &criteria));

                assert_eq!(items[0].id, "dated");
                assert_eq!(items[1].id, "missing");
            }
        }
    }

    #[test]
    fn sort_by_play_count_honors_direction() {
        let low = MediaItem {
            play_count: 1,
            ..test_media_item("low", Some("series"), Some(1), Some(1))
        };

        let high = MediaItem {
            play_count: 3,
            ..test_media_item("high", Some("series"), Some(1), Some(2))
        };

        let ascending = vec![crate::config::SortCriterion {
            by: "play_count".to_string(),
            direction: SortDirection::Ascending,
        }];

        let mut items = [&high, &low];
        items.sort_by(|a, b| compare_sort_criteria(a, b, &ascending));

        assert_eq!(items[0].id, "low");
        assert_eq!(items[1].id, "high");

        let descending = vec![crate::config::SortCriterion {
            by: "play_count".to_string(),
            direction: SortDirection::Descending,
        }];

        let mut items = [&low, &high];
        items.sort_by(|a, b| compare_sort_criteria(a, b, &descending));

        assert_eq!(items[0].id, "high");
        assert_eq!(items[1].id, "low");
    }

    #[test]
    fn recently_added_respects_series_media_type_filter() {
        let older = "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap();

        let newer = "2026-02-01T00:00:00Z".parse::<Timestamp>().unwrap();

        let movie = test_movie_item("movie-a", newer);
        let series = MediaItem {
            item_type: MediaType::Series,
            date_created: Some(older),
            ..test_movie_item(
                "series-a",
                "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap(),
            )
        };

        let library = MediaLibrary {
            items: vec![movie, series],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let rule = Rule {
            name: "recent-series".to_string(),
            rule_type: RuleType::RecentlyAdded,
            priority: 10,
            filter: Some(Filter {
                media_type: Some("series".to_string()),
                title: None,
                series: None,
                title_regex: None,
                series_regex: None,
            }),
            sort: None,
            episode_sort: None,
            series_sort: None,
            limit: Some(10),
            behind: None,
            ahead: None,
            ids: None,
            seasons: None,
            limit_series: None,
            limit_per_series: None,
        };

        let selected = SelectionEngine::new(&library).select(&[rule]);

        let ids: Vec<&str> = selected.iter().map(|item| item.item_id.as_str()).collect();

        assert_eq!(ids, vec!["series-a"]);
    }

    #[test]
    fn recently_added_selection_is_stable_when_library_order_changes() {
        let date_created = "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap();

        let movie_a = test_movie_item("movie-a", date_created);
        let movie_b = test_movie_item("movie-b", date_created);
        let movie_c = test_movie_item("movie-c", date_created);

        let rule = Rule {
            name: "recent".to_string(),
            rule_type: RuleType::RecentlyAdded,
            priority: 10,
            filter: None,
            sort: None,
            episode_sort: None,
            series_sort: None,
            limit: Some(2),
            behind: None,
            ahead: None,
            ids: None,
            seasons: None,
            limit_series: None,
            limit_per_series: None,
        };

        let library_a = MediaLibrary {
            items: vec![movie_a.clone(), movie_b.clone(), movie_c.clone()],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let library_b = MediaLibrary {
            items: vec![movie_c, movie_a, movie_b],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let selected_a = SelectionEngine::new(&library_a).select(std::slice::from_ref(&rule));

        let selected_b = SelectionEngine::new(&library_b).select(std::slice::from_ref(&rule));

        let ids_a: Vec<&str> = selected_a
            .iter()
            .map(|item| item.item_id.as_str())
            .collect();

        let ids_b: Vec<&str> = selected_b
            .iter()
            .map(|item| item.item_id.as_str())
            .collect();

        assert_eq!(ids_a, ids_b);
    }
    #[test]
    fn pinned_filter_selection_is_stable_when_library_order_changes() {
        let date_created = "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap();

        let movie_a = test_movie_item("movie-a", date_created);
        let movie_b = test_movie_item("movie-b", date_created);
        let movie_c = test_movie_item("movie-c", date_created);

        let rule = Rule {
            name: "pinned-filter".to_string(),
            rule_type: RuleType::Pinned,
            priority: 10,
            filter: Some(Filter {
                media_type: Some("movie".to_string()),
                title: None,
                series: None,
                title_regex: None,
                series_regex: None,
            }),
            sort: None,
            episode_sort: None,
            series_sort: None,
            limit: Some(2),
            behind: None,
            ahead: None,
            ids: None,
            seasons: None,
            limit_series: None,
            limit_per_series: None,
        };

        let library_a = MediaLibrary {
            items: vec![movie_a.clone(), movie_b.clone(), movie_c.clone()],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let library_b = MediaLibrary {
            items: vec![movie_c, movie_a, movie_b],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let selected_a = SelectionEngine::new(&library_a).select(std::slice::from_ref(&rule));

        let selected_b = SelectionEngine::new(&library_b).select(std::slice::from_ref(&rule));

        let ids_a: Vec<&str> = selected_a
            .iter()
            .map(|item| item.item_id.as_str())
            .collect();

        let ids_b: Vec<&str> = selected_b
            .iter()
            .map(|item| item.item_id.as_str())
            .collect();

        assert_eq!(ids_a, ids_b);
    }

    #[test]
    fn repeated_selection_of_unchanged_library_is_identical() {
        let date_a = "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap();

        let date_b = "2026-02-01T00:00:00Z".parse::<Timestamp>().unwrap();

        let movie_a = test_movie_item("movie-a", date_a);
        let movie_b = test_movie_item("movie-b", date_b);

        let library = MediaLibrary {
            items: vec![movie_a, movie_b],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let rules = vec![Rule {
            name: "recent".to_string(),
            rule_type: RuleType::RecentlyAdded,
            priority: 10,
            filter: None,
            sort: None,
            episode_sort: None,
            series_sort: None,
            limit: Some(2),
            behind: None,
            ahead: None,
            ids: None,
            seasons: None,
            limit_series: None,
            limit_per_series: None,
        }];

        let engine = SelectionEngine::new(&library);

        let first = engine.select(&rules);
        let second = engine.select(&rules);
        let third = engine.select(&rules);

        assert_eq!(selection_signature(&first), selection_signature(&second));
        assert_eq!(selection_signature(&second), selection_signature(&third));
    }

    #[test]
    fn recently_added_selection_changes_when_new_movie_is_added() {
        let date_a = "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap();

        let date_b = "2026-02-01T00:00:00Z".parse::<Timestamp>().unwrap();

        let date_new = "2026-03-01T00:00:00Z".parse::<Timestamp>().unwrap();

        let movie_a = test_movie_item("movie-a", date_a);
        let movie_b = test_movie_item("movie-b", date_b);
        let new_movie = test_movie_item("movie-new", date_new);

        let rule = Rule {
            name: "recent".to_string(),
            rule_type: RuleType::RecentlyAdded,
            priority: 10,
            filter: None,
            sort: None,
            episode_sort: None,
            series_sort: None,
            limit: Some(2),
            behind: None,
            ahead: None,
            ids: None,
            seasons: None,
            limit_series: None,
            limit_per_series: None,
        };

        let library_before = MediaLibrary {
            items: vec![movie_a.clone(), movie_b.clone()],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let library_after = MediaLibrary {
            items: vec![movie_a, movie_b, new_movie],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let selected_before =
            SelectionEngine::new(&library_before).select(std::slice::from_ref(&rule));

        let selected_after =
            SelectionEngine::new(&library_after).select(std::slice::from_ref(&rule));

        let ids_before: Vec<&str> = selected_before
            .iter()
            .map(|item| item.item_id.as_str())
            .collect();

        let ids_after: Vec<&str> = selected_after
            .iter()
            .map(|item| item.item_id.as_str())
            .collect();

        assert_eq!(ids_before, vec!["movie-b", "movie-a"]);
        assert_eq!(ids_after, vec!["movie-new", "movie-b"]);
    }

    fn season_rule(
        seasons: Option<SeasonSelection>,
        limit: Option<usize>,
        sort: Option<Vec<SortCriterion>>,
    ) -> Rule {
        Rule {
            name: "season-episodes".to_string(),
            rule_type: RuleType::SeasonEpisodes,
            priority: 10,
            filter: None,
            sort,
            episode_sort: None,
            series_sort: None,
            limit,
            behind: None,
            ahead: None,
            ids: None,
            seasons,
            limit_series: None,
            limit_per_series: None,
        }
    }

    fn series_limit_rule(
        limit_series: Option<usize>,
        limit_per_series: Option<usize>,
        limit: Option<usize>,
    ) -> Rule {
        let mut rule = season_rule(Some(SeasonSelection::Expression("all".into())), limit, None);
        rule.limit_series = limit_series;
        rule.limit_per_series = limit_per_series;
        rule
    }

    fn three_series_library() -> MediaLibrary {
        // Inserted out of order on purpose; each series has two seasons of two episodes.
        let mut items = Vec::new();
        for (series, prefix) in [("gamma", "c"), ("alpha", "a"), ("beta", "b")] {
            for (season, episode) in [(2, 2), (1, 1), (2, 1), (1, 2)] {
                items.push(test_media_item(
                    &format!("{prefix}s{season}e{episode}"),
                    Some(series),
                    Some(season),
                    Some(episode),
                ));
            }
        }
        MediaLibrary {
            items,
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        }
    }

    #[test]
    fn season_episodes_total_limit_shares_budget_evenly_across_series() {
        // 5 files over 3 series: 2 + 2 + 1, remainder to the earlier series,
        // listed in rotating order (one episode from each series per round).
        let rule = series_limit_rule(None, None, Some(5));
        assert_eq!(
            selected_ids(&three_series_library(), &rule),
            vec!["as1e1", "bs1e1", "cs1e1", "as1e2", "bs1e2"]
        );

        let rule = series_limit_rule(None, None, Some(2));
        assert_eq!(
            selected_ids(&three_series_library(), &rule),
            vec!["as1e1", "bs1e1"]
        );
    }

    #[test]
    fn season_episodes_limit_series_keeps_first_series_by_name_in_rotating_order() {
        let rule = series_limit_rule(Some(2), None, None);
        assert_eq!(
            selected_ids(&three_series_library(), &rule),
            vec![
                "as1e1", "bs1e1", "as1e2", "bs1e2", "as2e1", "bs2e1", "as2e2", "bs2e2"
            ]
        );
    }

    #[test]
    fn season_episodes_limit_per_series_applies_to_every_series() {
        let rule = series_limit_rule(None, Some(1), None);
        assert_eq!(
            selected_ids(&three_series_library(), &rule),
            vec!["as1e1", "bs1e1", "cs1e1"]
        );

        let rule = series_limit_rule(None, Some(3), None);
        assert_eq!(
            selected_ids(&three_series_library(), &rule),
            vec![
                "as1e1", "bs1e1", "cs1e1", "as1e2", "bs1e2", "cs1e2", "as2e1", "bs2e1", "cs2e1"
            ]
        );
    }

    #[test]
    fn season_episodes_total_below_series_times_per_series_fills_evenly() {
        // 3 series x 2 per series = 6 allowed, but only 4 total: 2 + 1 + 1.
        let rule = series_limit_rule(Some(3), Some(2), Some(4));
        assert_eq!(
            selected_ids(&three_series_library(), &rule),
            vec!["as1e1", "bs1e1", "cs1e1", "as1e2"]
        );
    }

    #[test]
    fn season_episodes_total_not_binding_keeps_all_capped_episodes() {
        let rule = series_limit_rule(Some(2), Some(1), Some(10));
        assert_eq!(
            selected_ids(&three_series_library(), &rule),
            vec!["as1e1", "bs1e1"]
        );
    }

    #[test]
    fn season_episodes_limits_combine_series_then_per_series_then_total() {
        let rule = series_limit_rule(Some(2), Some(2), Some(3));
        assert_eq!(
            selected_ids(&three_series_library(), &rule),
            vec!["as1e1", "bs1e1", "as1e2"]
        );
    }

    fn selected_ids(library: &MediaLibrary, rule: &Rule) -> Vec<String> {
        SelectionEngine::new(library)
            .select(std::slice::from_ref(rule))
            .into_iter()
            .map(|item| item.item_id)
            .collect()
    }

    #[test]
    fn season_episodes_defaults_to_season_one_and_excludes_specials() {
        let library = MediaLibrary {
            items: vec![
                test_media_item("s0e1", Some("series"), Some(0), Some(1)),
                test_media_item("s1e2", Some("series"), Some(1), Some(2)),
                test_media_item("s2e1", Some("series"), Some(2), Some(1)),
                test_media_item("s1e1", Some("series"), Some(1), Some(1)),
            ],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        assert_eq!(
            selected_ids(&library, &season_rule(None, None, None)),
            vec!["s1e1", "s1e2"]
        );
    }

    #[test]
    fn season_episodes_supports_lists_ranges_and_all() {
        let library = MediaLibrary {
            items: vec![
                test_media_item("s1", Some("series"), Some(1), Some(1)),
                test_media_item("s2", Some("series"), Some(2), Some(1)),
                test_media_item("s3", Some("series"), Some(3), Some(1)),
                test_media_item("s4", Some("series"), Some(4), Some(1)),
                test_media_item("special", Some("series"), Some(0), Some(1)),
            ],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        assert_eq!(
            selected_ids(
                &library,
                &season_rule(Some(SeasonSelection::Values(vec![1, 3])), None, None)
            ),
            vec!["s1", "s3"]
        );
        assert_eq!(
            selected_ids(
                &library,
                &season_rule(Some(SeasonSelection::Expression("2-4".into())), None, None)
            ),
            vec!["s2", "s3", "s4"]
        );
        assert_eq!(
            selected_ids(
                &library,
                &season_rule(Some(SeasonSelection::Expression("all".into())), None, None)
            ),
            vec!["s1", "s2", "s3", "s4"]
        );
    }

    #[test]
    fn season_episodes_limit_applies_across_all_seasons() {
        let library = MediaLibrary {
            items: vec![
                test_media_item("s1e1", Some("series"), Some(1), Some(1)),
                test_media_item("s1e2", Some("series"), Some(1), Some(2)),
                test_media_item("s2e1", Some("series"), Some(2), Some(1)),
                test_media_item("s2e2", Some("series"), Some(2), Some(2)),
            ],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let rule = season_rule(
            Some(SeasonSelection::Expression("1-2".into())),
            Some(3),
            None,
        );

        assert_eq!(selected_ids(&library, &rule), vec!["s1e1", "s1e2", "s2e1"]);
    }

    #[test]
    fn season_episodes_sorts_series_and_episodes_independently() {
        let library = three_series_library();

        let mut rule = season_rule(Some(SeasonSelection::Expression("all".into())), None, None);

        rule.episode_sort = Some(vec![
            SortCriterion {
                by: "season_number".into(),
                direction: SortDirection::Descending,
            },
            SortCriterion {
                by: "episode_number".into(),
                direction: SortDirection::Ascending,
            },
        ]);

        rule.series_sort = Some(vec![SortCriterion {
            by: "series_name".into(),
            direction: SortDirection::Descending,
        }]);

        assert_eq!(
            selected_ids(&library, &rule),
            vec![
                "cs2e1", "bs2e1", "as2e1", "cs2e2", "bs2e2", "as2e2", "cs1e1", "bs1e1", "as1e1",
                "cs1e2", "bs1e2", "as1e2",
            ]
        );
    }

    #[test]
    fn season_episodes_respects_custom_sort_and_ignores_next_up() {
        let library = MediaLibrary {
            items: vec![
                test_media_item("s1e1", Some("series"), Some(1), Some(1)),
                test_media_item("s1e2", Some("series"), Some(1), Some(2)),
                test_media_item("s2e1", Some("series"), Some(2), Some(1)),
            ],
            next_up: vec![],
            currently_watching: Vec::new(),
        };

        let rule = season_rule(
            Some(SeasonSelection::Expression("all".into())),
            None,
            Some(vec![SortCriterion {
                by: "episode_number".into(),
                direction: SortDirection::Descending,
            }]),
        );

        assert_eq!(selected_ids(&library, &rule), vec!["s1e2", "s1e1", "s2e1"]);
    }

    #[test]
    fn episode_window_changes_when_next_up_changes() {
        let episode_1 = test_media_item("episode-1", Some("series-a"), Some(1), Some(1));
        let episode_2 = test_media_item("episode-2", Some("series-a"), Some(1), Some(2));
        let episode_3 = test_media_item("episode-3", Some("series-a"), Some(1), Some(3));
        let episode_4 = test_media_item("episode-4", Some("series-a"), Some(1), Some(4));
        let episode_5 = test_media_item("episode-5", Some("series-a"), Some(1), Some(5));

        let rule = Rule {
            name: "upcoming".to_string(),
            rule_type: RuleType::EpisodeWindow,
            priority: 10,
            filter: None,
            sort: None,
            episode_sort: None,
            series_sort: None,
            limit: None,
            behind: Some(0),
            ahead: Some(1),
            ids: None,
            seasons: None,
            limit_series: None,
            limit_per_series: None,
        };

        let library_next_up_3 = MediaLibrary {
            items: vec![
                episode_5.clone(),
                episode_2.clone(),
                episode_4.clone(),
                episode_1.clone(),
                episode_3.clone(),
            ],
            next_up: vec![episode_3.clone()],
            currently_watching: Vec::new(),
        };

        let library_next_up_4 = MediaLibrary {
            items: vec![
                episode_5,
                episode_2,
                episode_4.clone(),
                episode_1,
                episode_3,
            ],
            next_up: vec![episode_4],
            currently_watching: Vec::new(),
        };

        let selected_next_up_3 =
            SelectionEngine::new(&library_next_up_3).select(std::slice::from_ref(&rule));

        let selected_next_up_4 =
            SelectionEngine::new(&library_next_up_4).select(std::slice::from_ref(&rule));

        let ids_next_up_3: Vec<&str> = selected_next_up_3
            .iter()
            .map(|item| item.item_id.as_str())
            .collect();

        let ids_next_up_4: Vec<&str> = selected_next_up_4
            .iter()
            .map(|item| item.item_id.as_str())
            .collect();

        assert_eq!(ids_next_up_3, vec!["episode-3", "episode-4"]);
        assert_eq!(ids_next_up_4, vec!["episode-4", "episode-5"]);
    }

    #[test]
    fn currently_watching_covers_every_anchor_in_the_same_series() {
        let episodes: Vec<_> = (1..=8)
            .map(|number| {
                test_media_item(
                    &format!("episode-{number}"),
                    Some("series-a"),
                    Some(1),
                    Some(number),
                )
            })
            .collect();
        let library = MediaLibrary {
            items: episodes.clone(),
            next_up: vec![],
            currently_watching: vec![episodes[1].clone(), episodes[5].clone()],
        };
        let rule = Rule {
            name: "watching".to_string(),
            rule_type: RuleType::CurrentlyWatching,
            priority: 10,
            filter: None,
            sort: None,
            episode_sort: None,
            series_sort: None,
            limit: None,
            behind: Some(1),
            ahead: Some(1),
            ids: None,
            seasons: None,
            limit_series: None,
            limit_per_series: None,
        };

        assert_eq!(
            selected_ids(&library, &rule),
            vec![
                "episode-1",
                "episode-2",
                "episode-3",
                "episode-5",
                "episode-6",
                "episode-7"
            ]
        );
    }

    #[test]
    fn episode_window_always_includes_next_up_episode() {
        let episode_1 = test_media_item("episode-1", Some("series-a"), Some(1), Some(1));
        let episode_2 = test_media_item("episode-2", Some("series-a"), Some(1), Some(2));
        let episode_3 = test_media_item("episode-3", Some("series-a"), Some(1), Some(3));
        let episode_4 = test_media_item("episode-4", Some("series-a"), Some(1), Some(4));
        let episode_5 = test_media_item("episode-5", Some("series-a"), Some(1), Some(5));

        let library = MediaLibrary {
            items: vec![
                episode_5,
                episode_2,
                episode_4.clone(),
                episode_1,
                episode_3,
            ],
            next_up: vec![episode_4],
            currently_watching: Vec::new(),
        };

        let mut rule = Rule {
            name: "upcoming".to_string(),
            rule_type: RuleType::EpisodeWindow,
            priority: 10,
            filter: None,
            sort: None,
            episode_sort: None,
            series_sort: None,
            limit: None,
            behind: Some(0),
            ahead: Some(0),
            ids: None,
            seasons: None,
            limit_series: None,
            limit_per_series: None,
        };

        assert_eq!(selected_ids(&library, &rule), vec!["episode-4"]);

        rule.behind = Some(3);
        rule.ahead = Some(0);

        assert_eq!(
            selected_ids(&library, &rule),
            vec!["episode-1", "episode-2", "episode-3", "episode-4"]
        );
    }

    #[test]
    fn pinned_duplicate_ids_do_not_consume_limit_slots() {
        let date_created = "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap();

        let movie_a = test_movie_item("movie-a", date_created);
        let movie_b = test_movie_item("movie-b", date_created);

        let library = MediaLibrary {
            items: vec![movie_a, movie_b],
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        };

        let rule = Rule {
            name: "pinned".to_string(),
            rule_type: RuleType::Pinned,
            priority: 10,
            filter: None,
            sort: None,
            episode_sort: None,
            series_sort: None,
            limit: Some(2),
            behind: None,
            ahead: None,
            ids: Some(vec![
                "movie-a".to_string(),
                "movie-a".to_string(),
                "movie-b".to_string(),
            ]),
            seasons: None,
            limit_series: None,
            limit_per_series: None,
        };

        assert_eq!(selected_ids(&library, &rule), vec!["movie-a", "movie-b"]);
    }

    fn selected_episode(item_id: &str) -> SelectedMedia {
        SelectedMedia {
            item_id: item_id.to_string(),
            path: format!("/media/{item_id}.mkv"),
            item_type: MediaType::Episode,
            priority: 0,
            rule_order: 0,
            item_order: 0,
            selected_by: vec!["test".to_string()],
        }
    }

    fn count(library: &MediaLibrary, selections: &[&[&str]], playing: &str) -> Option<usize> {
        let index = MediaLibraryIndex::new(library);
        let selected: Vec<Vec<SelectedMedia>> = selections
            .iter()
            .map(|ids| ids.iter().copied().map(selected_episode).collect())
            .collect();
        let views: Vec<ViewSelection<'_>> = selected
            .iter()
            .map(|selected| ViewSelection {
                library,
                index: &index,
                selected,
            })
            .collect();
        consecutive_selected_episodes(&views, playing)
    }

    fn episodes(items: &[(&str, &str, i32, i32)]) -> MediaLibrary {
        MediaLibrary {
            items: items
                .iter()
                .map(|(id, series, season, episode)| {
                    test_media_item(id, Some(series), Some(*season), Some(*episode))
                })
                .collect(),
            next_up: Vec::new(),
            currently_watching: Vec::new(),
        }
    }

    #[test]
    fn consecutive_episodes_stop_at_the_first_unselected_one() {
        let library = episodes(&[
            ("e1", "show", 1, 1),
            ("e2", "show", 1, 2),
            ("e3", "show", 1, 3),
            ("e4", "show", 1, 4),
            ("e5", "show", 1, 5),
        ]);
        assert_eq!(count(&library, &[&["e1", "e2", "e3", "e5"]], "e2"), Some(2));
    }

    #[test]
    fn consecutive_episodes_ignore_watch_status() {
        let mut library = episodes(&[("e1", "show", 1, 1), ("e2", "show", 1, 2)]);
        for item in &mut library.items {
            item.played = true;
        }
        assert_eq!(count(&library, &[&["e1", "e2"]], "e1"), Some(2));
    }

    #[test]
    fn consecutive_episodes_are_zero_when_the_playing_one_is_not_selected() {
        let library = episodes(&[("e1", "show", 1, 1), ("e2", "show", 1, 2)]);
        assert_eq!(count(&library, &[&["e2"]], "e1"), Some(0));
    }

    #[test]
    fn consecutive_episodes_combine_views_and_ignore_views_without_the_series() {
        let library = episodes(&[
            ("e1", "show", 1, 1),
            ("e2", "show", 1, 2),
            ("other", "another", 1, 1),
        ]);
        assert_eq!(
            count(&library, &[&["other"], &["e1"], &["e2"], &[]], "e1"),
            Some(2)
        );
    }

    #[test]
    fn consecutive_episodes_span_seasons_and_exclude_other_series() {
        let library = episodes(&[
            ("s2e1", "show", 2, 1),
            ("s1e1", "show", 1, 1),
            ("special", "show", 0, 1),
            ("other", "another", 1, 2),
        ]);
        assert_eq!(count(&library, &[&["s1e1", "s2e1"]], "s1e1"), Some(2));
    }

    #[test]
    fn consecutive_episodes_accept_any_selected_version_of_a_later_episode() {
        let library = episodes(&[
            ("e1", "show", 1, 1),
            ("e2-hd", "show", 1, 2),
            ("e2-4k", "show", 1, 2),
        ]);
        assert_eq!(count(&library, &[&["e1", "e2-4k"]], "e1"), Some(2));
    }

    #[test]
    fn consecutive_episodes_are_unknown_for_specials_and_missing_items() {
        let library = episodes(&[("special", "show", 0, 1)]);
        assert_eq!(count(&library, &[&["special"]], "special"), None);
        assert_eq!(count(&library, &[&[]], "missing"), None);
    }
}

#[cfg(test)]
mod inventory_tests {
    use super::InventoryPathIndex;
    use crate::jellyfin::MediaType;
    use crate::library_snapshot::MasterFileMetadata;
    use std::collections::HashMap;

    fn inventory(paths: &[&str]) -> HashMap<String, MasterFileMetadata> {
        paths
            .iter()
            .map(|path| {
                (
                    (*path).to_string(),
                    MasterFileMetadata {
                        size: 100,
                        modified: jiff::Timestamp::now(),
                    },
                )
            })
            .collect()
    }

    fn inventory_contains_path(
        item_type: &MediaType,
        item_path: &str,
        master_files: &HashMap<String, MasterFileMetadata>,
    ) -> bool {
        let index = InventoryPathIndex::new(master_files);
        index.contains_item(item_type, item_path, master_files)
    }

    #[test]
    fn series_is_present_when_descendant_files_exist() {
        let files = inventory(&[
            "/media/TV/Matlock/Season 1/Episode 1.mkv",
            "/media/TV/Matlock/Season 1/Episode 2.mkv",
        ]);
        assert!(inventory_contains_path(
            &MediaType::Series,
            "/media/TV/Matlock",
            &files
        ));
    }

    #[test]
    fn series_without_descendant_files_is_not_present() {
        let files = inventory(&["/media/TV/Other Show/Episode 1.mkv"]);
        assert!(!inventory_contains_path(
            &MediaType::Series,
            "/media/TV/Matlock",
            &files
        ));
    }

    #[test]
    fn series_matching_uses_path_components() {
        let files = inventory(&["/media/TV/Matlock Showcase/Episode 1.mkv"]);
        assert!(!inventory_contains_path(
            &MediaType::Series,
            "/media/TV/Matlock",
            &files
        ));
    }

    #[test]
    fn movie_and_episode_require_exact_inventory_paths() {
        let files = inventory(&["/media/Movies/Movie.mkv"]);
        assert!(inventory_contains_path(
            &MediaType::Movie,
            "/media/Movies/Movie.mkv",
            &files
        ));
        assert!(!inventory_contains_path(
            &MediaType::Episode,
            "/media/Movies/Movie",
            &files
        ));
    }

    #[test]
    fn series_and_episode_overlap_is_counted_once() {
        let files = inventory(&[
            "/media/TV/Matlock/S01E01.mkv",
            "/media/TV/Matlock/S01E02.mkv",
        ]);
        let selected = vec![
            super::SelectedMedia {
                item_id: "series".into(),
                path: "/media/TV/Matlock".into(),
                item_type: MediaType::Series,
                priority: 10,
                rule_order: 0,
                item_order: 0,
                selected_by: vec![],
            },
            super::SelectedMedia {
                item_id: "episode".into(),
                path: "/media/TV/Matlock/S01E01.mkv".into(),
                item_type: MediaType::Episode,
                priority: 5,
                rule_order: 1,
                item_order: 0,
                selected_by: vec![],
            },
        ];

        let index = InventoryPathIndex::new(&files);
        assert_eq!(
            super::inventory_total_selected_size_with_index(&selected, &files, &index).unwrap(),
            200
        );
    }

    #[test]
    fn selected_series_size_is_sum_of_descendant_files() {
        let files = inventory(&[
            "/media/TV/Matlock/S01E01.mkv",
            "/media/TV/Matlock/S01E02.mkv",
        ]);
        let selected = vec![super::SelectedMedia {
            item_id: "series".into(),
            path: "/media/TV/Matlock".into(),
            item_type: MediaType::Series,
            priority: 10,
            rule_order: 0,
            item_order: 0,
            selected_by: vec![],
        }];

        let index = InventoryPathIndex::new(&files);
        assert_eq!(
            super::inventory_total_selected_size_with_index(&selected, &files, &index).unwrap(),
            200
        );
    }
}
