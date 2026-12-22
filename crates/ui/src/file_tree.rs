//! File hierarchy shared by the torrent details and add dialog. File nodes
//! retain their original index even when folders collapse or rows are filtered.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use underpass_core::FilePriority;

pub(crate) const ROW_HEIGHT: i32 = 22;

#[derive(Default)]
pub(crate) struct FileTree {
    files: Arc<[String]>,
    nodes: Vec<Node>,
    visible: Vec<(usize, usize)>,
    selected: HashSet<usize>,
    anchor: Option<usize>,
    matching: Option<Vec<bool>>,
    collapsed_matches: HashSet<usize>,
    priorities: Arc<[FilePriority]>,
    priority_masks: Vec<u8>,
    pub(crate) scroll: usize,
    wheel_remainder: i32,
}

#[derive(Default)]
struct Node {
    name: String,
    file: Option<usize>,
    children: Vec<usize>,
    parent: usize,
    collapsed: bool,
}

pub(crate) struct Entry<'a> {
    pub(crate) name: &'a str,
    pub(crate) depth: usize,
    pub(crate) file: Option<usize>,
    pub(crate) collapsed: bool,
}

impl FileTree {
    pub(crate) fn sync(&mut self, files: &Arc<[String]>) {
        if Arc::ptr_eq(&self.files, files) {
            return;
        }
        self.rebuild(files, None);
    }

    fn rebuild(&mut self, files: &Arc<[String]>, group: Option<&str>) {
        self.files = files.clone();
        self.scroll = 0;
        self.wheel_remainder = 0;
        self.matching = None;
        self.collapsed_matches.clear();
        self.selected.clear();
        self.anchor = None;
        self.priority_masks.clear();
        self.nodes.clear();
        self.nodes.push(Node::default());
        let root = group.map_or(0, |name| Self::add_node(&mut self.nodes, 0, name, None));
        let mut folders = HashMap::new();
        for (file, path) in self.files.iter().enumerate() {
            let mut parts = path
                .split(['/', '\\'])
                .filter(|part| !part.is_empty())
                .peekable();
            let mut parent = root;
            while let Some(name) = parts.next() {
                if parts.peek().is_none() {
                    Self::add_node(&mut self.nodes, parent, name, Some(file));
                } else {
                    parent = *folders
                        .entry((parent, name))
                        .or_insert_with(|| Self::add_node(&mut self.nodes, parent, name, None));
                }
            }
        }
        self.update_visible();
    }

    fn add_node(nodes: &mut Vec<Node>, parent: usize, name: &str, file: Option<usize>) -> usize {
        let id = nodes.len();
        nodes[parent].children.push(id);
        nodes.push(Node {
            name: name.to_string(),
            file,
            parent,
            ..Node::default()
        });
        id
    }

    fn update_visible(&mut self) {
        self.visible.clear();
        let mut pending: Vec<_> = self.nodes[0]
            .children
            .iter()
            .rev()
            .map(|&id| (id, 0))
            .collect();
        while let Some((id, depth)) = pending.pop() {
            if self.matching.as_ref().is_some_and(|matching| !matching[id]) {
                continue;
            }
            self.visible.push((id, depth));
            let node = &self.nodes[id];
            if !self.is_collapsed(id) {
                pending.extend(node.children.iter().rev().map(|&child| (child, depth + 1)));
            }
        }
    }

    fn is_collapsed(&self, node: usize) -> bool {
        if self.matching.is_some() {
            self.collapsed_matches.contains(&node)
        } else {
            self.nodes[node].collapsed
        }
    }

    fn filter(&mut self, query: &str) -> Option<usize> {
        self.collapsed_matches.clear();
        let matching_files = if query.is_empty() {
            self.matching = None;
            None
        } else {
            let mut matching = vec![false; self.nodes.len()];
            let mut count = 0;
            // Parents precede their children, so one reverse pass marks every
            // folder that leads to a matching file.
            for id in (1..self.nodes.len()).rev() {
                let node = &self.nodes[id];
                if let Some(file) = node.file {
                    matching[id] = self.files[file].to_lowercase().contains(query);
                    count += usize::from(matching[id]);
                }
                matching[node.parent] |= matching[id];
            }
            self.matching = Some(matching);
            Some(count)
        };
        self.update_visible();
        matching_files
    }

    pub(crate) fn len(&self) -> usize {
        self.visible.len()
    }

    pub(crate) fn scroll_wheel(&mut self, delta: i32, rows: usize) {
        let last = self.len().saturating_sub(rows);
        if last == 0 {
            self.scroll = 0;
            self.wheel_remainder = 0;
            return;
        }
        // Precision wheels can send several partial deltas for one notch.
        let delta = self.wheel_remainder - delta * 3;
        self.wheel_remainder = delta % 120;
        self.scroll = self
            .scroll
            .saturating_add_signed((delta / 120) as isize)
            .min(last);
    }

    pub(crate) fn entry(&self, index: usize) -> Option<Entry<'_>> {
        let (id, depth) = *self.visible.get(index)?;
        let node = &self.nodes[id];
        Some(Entry {
            name: &node.name,
            depth,
            file: node.file,
            collapsed: self.is_collapsed(id),
        })
    }

    fn subtree(&self, root: usize) -> impl Iterator<Item = usize> + '_ {
        let mut pending = vec![root];
        std::iter::from_fn(move || {
            let id = pending.pop()?;
            pending.extend(self.nodes[id].children.iter().rev().copied());
            Some(id)
        })
    }

    fn node_at(&self, row: usize) -> Option<usize> {
        self.visible.get(row).map(|&(node, _)| node)
    }

    pub(crate) fn select_row(&mut self, row: usize, ctrl: bool, shift: bool) {
        let Some(node) = self.node_at(row) else {
            return;
        };
        if !ctrl {
            self.selected.clear();
        }
        if shift {
            let anchor = self
                .visible
                .iter()
                .position(|&(id, _)| Some(id) == self.anchor);
            let anchor = anchor.unwrap_or(row);
            self.anchor = self.node_at(anchor);
            self.selected.extend(
                self.visible[anchor.min(row)..=anchor.max(row)]
                    .iter()
                    .map(|&(id, _)| id),
            );
        } else {
            self.anchor = Some(node);
            if !ctrl || !self.selected.remove(&node) {
                self.selected.insert(node);
            }
        }
    }

    pub(crate) fn row_is_selected(&self, row: usize) -> bool {
        self.node_at(row)
            .is_some_and(|node| self.selected.contains(&node))
    }

    pub(crate) fn selected_rows(&self) -> Vec<usize> {
        self.visible
            .iter()
            .enumerate()
            .filter_map(|(row, &(node, _))| self.selected.contains(&node).then_some(row))
            .collect()
    }

    fn selected_subtrees(&self, rows: &[usize]) -> Vec<usize> {
        let mut nodes: Vec<_> = rows.iter().filter_map(|&row| self.node_at(row)).collect();
        nodes.sort_unstable();
        nodes.dedup();
        let selected: HashSet<_> = nodes.iter().copied().collect();
        nodes.retain(|&node| {
            let mut parent = self.nodes[node].parent;
            while parent != 0 {
                if selected.contains(&parent) {
                    return false;
                }
                parent = self.nodes[parent].parent;
            }
            true
        });
        nodes
    }

    pub(crate) fn files_in_rows(&self, rows: &[usize]) -> Vec<usize> {
        self.selected_subtrees(rows)
            .into_iter()
            .flat_map(|node| self.subtree(node))
            .filter_map(|id| self.nodes[id].file)
            .collect()
    }

    pub(crate) fn sync_priorities(&mut self, priorities: &Arc<[FilePriority]>) {
        if self.priority_masks.len() == self.nodes.len()
            && Arc::ptr_eq(&self.priorities, priorities)
        {
            return;
        }
        self.priorities = priorities.clone();
        self.priority_masks = vec![0; self.nodes.len()];
        for id in (1..self.nodes.len()).rev() {
            let node = &self.nodes[id];
            if let Some(file) = node.file {
                let priority = priorities.get(file).copied().unwrap_or_default();
                self.priority_masks[id] = 1 << priority as u8;
            }
            self.priority_masks[node.parent] |= self.priority_masks[id];
        }
    }

    /// A visible row with more than one priority has no uniform value.
    pub(crate) fn row_priority(&self, row: usize) -> Option<FilePriority> {
        let &(node, _) = self.visible.get(row)?;
        let &mask = self.priority_masks.get(node)?;
        FilePriority::ALL
            .into_iter()
            .find(|&priority| mask == 1 << priority as u8)
    }

    pub(crate) fn toggle_folder(&mut self, index: usize) {
        if let Some(&(id, _)) = self.visible.get(index) {
            let node = &mut self.nodes[id];
            if node.file.is_none() {
                if self.matching.is_some() {
                    if !self.collapsed_matches.remove(&id) {
                        self.collapsed_matches.insert(id);
                    }
                } else {
                    node.collapsed = !node.collapsed;
                }
                self.update_visible();
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckState {
    Unchecked = 1,
    Checked = 2,
    Mixed = 3,
}

#[derive(Clone, Copy, Default)]
struct FolderTotals {
    bytes: u64,
    files: usize,
    priorities: [usize; FilePriority::ALL.len()],
}

impl FolderTotals {
    fn selected(self) -> usize {
        self.files - self.priorities[FilePriority::DoNotDownload as usize]
    }
}

#[derive(Default)]
pub(crate) struct FileSelection {
    tree: FileTree,
    totals: Vec<FolderTotals>,
    priorities: Vec<FilePriority>,
    pub(crate) matching_files: Option<usize>,
    included_bytes: u64,
    hidden: usize,
}

pub(crate) struct SelectionEntry<'a> {
    pub(crate) entry: Entry<'a>,
    pub(crate) size: u64,
    pub(crate) priority: Option<FilePriority>,
    pub(crate) check: CheckState,
}

impl FileSelection {
    pub(crate) fn new(group: Option<&str>, files: impl IntoIterator<Item = (String, u64)>) -> Self {
        let (paths, sizes): (Vec<_>, Vec<_>) = files.into_iter().unzip();
        let mut tree = FileTree::default();
        tree.rebuild(&paths.into(), group);
        let mut totals = vec![FolderTotals::default(); tree.nodes.len()];
        for id in (1..tree.nodes.len()).rev() {
            let node = &tree.nodes[id];
            if let Some(file) = node.file {
                totals[id] = FolderTotals {
                    bytes: sizes[file],
                    files: 1,
                    ..FolderTotals::default()
                };
                totals[id].priorities[FilePriority::Normal as usize] = 1;
            }
            let total = totals[id];
            let parent = &mut totals[node.parent];
            parent.bytes += total.bytes;
            parent.files += total.files;
            parent.priorities[FilePriority::Normal as usize] += total.files;
        }
        Self {
            tree,
            totals,
            priorities: vec![FilePriority::Normal; sizes.len()],
            matching_files: None,
            included_bytes: sizes.iter().sum(),
            hidden: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.tree.len()
    }

    pub(crate) fn entry(&self, row: usize) -> Option<SelectionEntry<'_>> {
        let entry = self.tree.entry(row)?;
        let (node, _) = self.tree.visible[row];
        let total = self.totals[node];
        let priority = FilePriority::ALL
            .into_iter()
            .find(|&priority| total.priorities[priority as usize] == total.files);
        let selected = total.selected();
        let check = if selected == 0 {
            CheckState::Unchecked
        } else if selected == total.files {
            CheckState::Checked
        } else {
            CheckState::Mixed
        };
        Some(SelectionEntry {
            entry,
            size: total.bytes,
            priority,
            check,
        })
    }

    pub(crate) fn priorities(&self) -> &[FilePriority] {
        &self.priorities
    }

    pub(crate) fn selected(&self) -> usize {
        self.totals.first().map_or(0, |total| total.selected())
    }

    pub(crate) fn summary(&self) -> String {
        let hidden = self.hidden;
        let size = crate::model::TorrentRow::human_bytes(self.included_bytes);
        let mut text = format!("{} of {} files included · {} content size",
            self.selected(), self.priorities.len(), size);
        if let Some(count) = self.matching_files {
            let matches = if count == 1 { "file matches" } else { "files match" };
            let files = if hidden == 1 { "file is" } else { "files are" };
            text.push_str(&format!("\r\n{count} {matches} the filter · {hidden} included {files} hidden"));
        }
        text
    }

    pub(crate) fn filter(&mut self, query: &str) {
        self.matching_files = self.tree.filter(query);
        self.hidden = self.tree.matching.as_ref().map_or(0, |mask| {
            self.tree.nodes.iter().enumerate().filter(|(id, node)| {
                !mask[*id] && node.file.is_some_and(|file| self.priorities[file].wanted())
            }).count()
        });
    }

    pub(crate) fn toggle_folder(&mut self, row: usize) {
        self.tree.toggle_folder(row);
    }

    pub(crate) fn toggle_checked(&mut self, row: usize) {
        if let Some(&(node, _)) = self.tree.visible.get(row) {
            let total = self.totals[node];
            self.set_checked(node, total.selected() != total.files);
        }
    }

    pub(crate) fn select_all(&mut self, checked: bool) {
        if !self.totals.is_empty() {
            self.set_checked(0, checked);
        }
    }

    fn set_checked(&mut self, node: usize, checked: bool) {
        self.update_priorities(node, |priority| {
            if !checked {
                FilePriority::DoNotDownload
            } else if !priority.wanted() {
                FilePriority::Normal
            } else {
                priority
            }
        });
    }

    pub(crate) fn nodes_at_rows(&self, rows: &[usize]) -> HashSet<usize> {
        rows.iter()
            .filter_map(|&row| self.tree.node_at(row))
            .collect()
    }

    pub(crate) fn rows_with_nodes(&self, nodes: &HashSet<usize>) -> Vec<usize> {
        self.tree
            .visible
            .iter()
            .enumerate()
            .filter_map(|(row, &(node, _))| nodes.contains(&node).then_some(row))
            .collect()
    }

    pub(crate) fn set_priorities(&mut self, rows: &[usize], priority: FilePriority) {
        for node in self.tree.selected_subtrees(rows) {
            self.update_priorities(node, |_| priority);
        }
    }

    fn update_priorities(
        &mut self,
        mut node: usize,
        change: impl Fn(FilePriority) -> FilePriority,
    ) {
        let before = self.totals[node].priorities;
        for id in self.tree.subtree(node) {
            let counts = &mut self.totals[id].priorities;
            let old = *counts;
            counts.fill(0);
            for priority in FilePriority::ALL {
                counts[change(priority) as usize] += old[priority as usize];
            }
            if let Some(file) = self.tree.nodes[id].file {
                let old = self.priorities[file];
                let new = change(old);
                self.priorities[file] = new;
                if old.wanted() != new.wanted() {
                    let hidden = usize::from(self.tree.matching.as_ref().is_some_and(|mask| !mask[id]));
                    if new.wanted() {
                        self.included_bytes += self.totals[id].bytes;
                        self.hidden += hidden;
                    } else {
                        self.included_bytes -= self.totals[id].bytes;
                        self.hidden -= hidden;
                    }
                }
            }
        }
        let after = self.totals[node].priorities;
        while node != 0 {
            node = self.tree.nodes[node].parent;
            for (index, count) in self.totals[node].priorities.iter_mut().enumerate() {
                *count = *count - before[index] + after[index];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: &[&str]) -> Arc<[String]> {
        paths
            .iter()
            .map(|path| path.to_string())
            .collect::<Vec<_>>()
            .into()
    }

    #[test]
    fn included_size_ignores_folders_and_filter_visibility() {
        let mut files = FileSelection::new(None, [("dir/a".into(), 10), ("dir/b".into(), 20), ("c".into(), 5)]);
        files.select_all(false);
        files.toggle_checked(0);
        files.set_priorities(&[1], FilePriority::DoNotDownload);
        let summary = files.summary();
        assert!(summary.starts_with("1 of 3 files included · 20 B"));
        files.filter("c");
        assert!(files.summary().starts_with(&summary));
        assert!(files.summary().ends_with("1 included file is hidden"));
        files.select_all(true);
        assert!(files.summary().starts_with("3 of 3 files included · 35 B"));
        assert!(files.summary().ends_with("2 included files are hidden"));
        files.select_all(false);
        assert!(files.summary().starts_with("0 of 3 files included · 0 B"));
        files.filter("");
        files.toggle_checked(0);
        files.toggle_checked(1);
        assert_eq!(files.summary(), summary);
    }

    #[test]
    fn nested_paths_share_folders_and_keep_snapshot_file_indices() {
        let mut tree = FileTree::default();
        tree.sync(&files(&[
            "root/a/one.bin",
            "root/loose.bin",
            "root\\a\\two.bin",
            "else/a.bin",
        ]));
        let entries: Vec<_> = (0..tree.len())
            .map(|i| {
                let entry = tree.entry(i).unwrap();
                (entry.name, entry.depth, entry.file)
            })
            .collect();
        assert_eq!(
            entries,
            [
                ("root", 0, None),
                ("a", 1, None),
                ("one.bin", 2, Some(0)),
                ("two.bin", 2, Some(2)),
                ("loose.bin", 1, Some(1)),
                ("else", 0, None),
                ("a.bin", 1, Some(3)),
            ]
        );
    }

    #[test]
    fn folders_collapse_without_losing_nested_state_on_progress_updates() {
        let mut tree = FileTree::default();
        let snapshot = files(&["root/sub/file.bin", "root/other.bin"]);
        tree.sync(&snapshot);
        tree.toggle_folder(1);
        tree.toggle_folder(0);
        assert_eq!(tree.len(), 1);
        tree.sync(&snapshot.clone());
        assert!(tree.entry(0).unwrap().collapsed);
        tree.toggle_folder(0);
        assert_eq!(tree.len(), 3);
        assert!(tree.entry(1).unwrap().collapsed);
        tree.sync(&files(&["single.bin"]));
        assert_eq!(tree.len(), 1);
        assert_eq!(tree.entry(0).unwrap().file, Some(0));
        assert_eq!(tree.scroll, 0);
    }

    #[test]
    fn precision_wheel_deltas_are_accumulated_and_clamped() {
        let mut tree = FileTree::default();
        tree.sync(&files(&["1", "2", "3", "4", "5", "6"]));
        for _ in 0..3 {
            tree.scroll_wheel(-10, 4);
            assert_eq!(tree.scroll, 0);
        }
        tree.scroll_wheel(-10, 4);
        assert_eq!(tree.scroll, 1);
        tree.scroll_wheel(-120, 4);
        assert_eq!(tree.scroll, 2);
        tree.scroll_wheel(120, 4);
        assert_eq!(tree.scroll, 0);
        tree.scroll_wheel(-120, 6);
        assert_eq!(tree.scroll, 0);
    }

    #[test]
    fn folder_checks_follow_descendants_even_when_collapsed_or_filtered() {
        use CheckState::{Checked, Mixed, Unchecked};
        use FilePriority::{DoNotDownload, High, Normal};

        let mut selection = FileSelection::new(
            None,
            [
                ("show/extras/notes.txt".into(), 10),
                ("show/movie.mkv".into(), 40),
                ("show/extras/art.jpg".into(), 20),
            ],
        );
        assert_eq!(selection.entry(0).unwrap().size, 70);
        assert_eq!(selection.entry(1).unwrap().size, 30);
        assert_eq!(selection.entry(0).unwrap().check, Checked);

        selection.set_priorities(&[2], High);
        selection.toggle_checked(3);
        assert_eq!(selection.entry(1).unwrap().check, Mixed);
        assert_eq!(selection.entry(0).unwrap().check, Mixed);
        selection.toggle_folder(1);
        assert_eq!(selection.len(), 3);
        assert_eq!(selection.entry(1).unwrap().check, Mixed);
        selection.toggle_checked(1);
        assert_eq!(selection.priorities(), [High, Normal, Normal]);
        assert_eq!(selection.entry(0).unwrap().check, Checked);

        selection.filter("notes");
        assert_eq!(selection.matching_files, Some(1));
        assert_eq!(selection.len(), 3);
        selection.toggle_checked(1);
        assert_eq!(
            selection.priorities(),
            [DoNotDownload, Normal, DoNotDownload]
        );
        assert_eq!(selection.entry(1).unwrap().check, Unchecked);
        assert_eq!(selection.entry(0).unwrap().check, Mixed);

        selection.filter("");
        assert!(selection.entry(1).unwrap().entry.collapsed);
        selection.select_all(false);
        assert_eq!(selection.selected(), 0);
        selection.select_all(true);
        assert_eq!(selection.priorities(), [Normal, Normal, Normal]);
    }

    #[test]
    fn bulk_priority_targets_distinct_files_in_selected_rows_and_folders() {
        use FilePriority::{Low, Normal};

        let paths = ["a/child/one", "a/two", "middle", "b/three", "last"];
        let mut tree = FileTree::default();
        tree.sync(&files(&paths));
        tree.select_row(0, false, false);
        tree.select_row(2, true, false);
        tree.select_row(2, true, false);
        assert_eq!(tree.selected_rows(), [0]);
        tree.select_row(6, false, true);
        assert_eq!(tree.selected_rows(), [2, 3, 4, 5, 6]);
        tree.select_row(0, true, false);
        tree.select_row(4, true, false);
        let mut affected = tree.files_in_rows(&tree.selected_rows());
        affected.sort_unstable();
        assert_eq!(affected, [0, 1, 3]);
        tree.toggle_folder(0);
        assert!(tree.row_is_selected(0));
        assert!(!tree.row_is_selected(1));
        assert!(tree.row_is_selected(2));

        let mut selection = FileSelection::new(None, paths.map(|path| (path.into(), 1)));
        selection.toggle_folder(0);
        selection.set_priorities(&[0, 2, 3], Low);
        assert_eq!(selection.priorities(), [Low, Low, Normal, Low, Normal]);
        assert_eq!(selection.entry(0).unwrap().priority, Some(Low));
    }

    #[test]
    fn folder_priorities_include_hidden_files_and_roll_up_to_ancestors() {
        use FilePriority::{DoNotDownload, High, Low, Normal};

        let paths = [
            "show/extras/notes.txt",
            "show/movie.mkv",
            "show/extras/art.jpg",
        ];
        let mut selection = FileSelection::new(None, paths.map(|path| (path.into(), 1)));
        selection.set_priorities(&[2], Low);
        assert_eq!(selection.entry(0).unwrap().priority, None);
        assert_eq!(selection.entry(1).unwrap().priority, None);
        assert_eq!(selection.entry(1).unwrap().check, CheckState::Checked);

        selection.filter("notes");
        selection.set_priorities(&[1], High);
        assert_eq!(selection.priorities(), [High, Normal, High]);
        assert_eq!(selection.entry(1).unwrap().priority, Some(High));
        assert_eq!(selection.entry(0).unwrap().priority, None);

        selection.toggle_folder(1);
        selection.set_priorities(&[1], DoNotDownload);
        assert_eq!(
            selection.priorities(),
            [DoNotDownload, Normal, DoNotDownload]
        );
        assert_eq!(selection.entry(1).unwrap().check, CheckState::Unchecked);
        assert_eq!(selection.entry(1).unwrap().priority, Some(DoNotDownload));

        let mut tree = FileTree::default();
        tree.sync(&files(&paths));
        tree.toggle_folder(1);
        let priorities = Arc::from(selection.priorities());
        tree.sync_priorities(&priorities);
        assert_eq!(tree.row_priority(0), None);
        assert_eq!(tree.row_priority(1), Some(DoNotDownload));
        assert_eq!(tree.files_in_rows(&[1]), [0, 2]);
        tree.sync_priorities(&Arc::from([Low, Normal, High]));
        assert_eq!(tree.row_priority(1), None);
    }
}
