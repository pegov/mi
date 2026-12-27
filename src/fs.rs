use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use ignore::WalkBuilder;
use similar::{ChangeTag, TextDiff};

pub type Snapshot = BTreeMap<PathBuf, Vec<u8>>;

pub fn snapshot(root: &Path) -> Snapshot {
    WalkBuilder::new(root)
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let path = entry.path().strip_prefix(root).ok()?.to_path_buf();
            let content = fs::read(entry.path()).ok()?;
            Some((path, content))
        })
        .collect()
}

pub enum Kind {
    Modified,
    Added,
    Deleted,
}

pub struct Change {
    pub path: PathBuf,
    pub kind: Kind,
    pub added: usize,
    pub removed: usize,
    pub diff: String,
}

pub fn changes(root: &Path, baseline: &Snapshot) -> Vec<Change> {
    let current = snapshot(root);

    let mut changes = Vec::new();
    for (path, old) in baseline {
        match current.get(path) {
            Some(new) if new != old => {
                changes.push(change(path, Kind::Modified, Some(old), Some(new)))
            }
            None => changes.push(change(path, Kind::Deleted, Some(old), None)),
            Some(_) => {}
        }
    }
    for (path, new) in &current {
        if !baseline.contains_key(path) {
            changes.push(change(path, Kind::Added, None, Some(new)));
        }
    }
    changes.sort_by(|a, b| a.path.cmp(&b.path));

    changes
}

fn change(path: &Path, kind: Kind, old: Option<&Vec<u8>>, new: Option<&Vec<u8>>) -> Change {
    let text = |bytes: Option<&Vec<u8>>| {
        bytes.map_or_else(String::new, |bytes| {
            String::from_utf8_lossy(bytes).into_owned()
        })
    };
    let old = text(old);
    let new = text(new);

    let diff = TextDiff::from_lines(&old, &new);
    let mut added = 0;
    let mut removed = 0;
    for part in diff.iter_all_changes() {
        match part.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }

    let display = path.display();
    let old_header = match kind {
        Kind::Added => "/dev/null".to_owned(),
        _ => format!("a/{display}"),
    };
    let new_header = match kind {
        Kind::Deleted => "/dev/null".to_owned(),
        _ => format!("b/{display}"),
    };
    let diff = diff
        .unified_diff()
        .context_radius(3)
        .header(&old_header, &new_header)
        .to_string();

    Change {
        path: path.to_path_buf(),
        kind,
        added,
        removed,
        diff,
    }
}
