use std::{collections::BTreeMap, path::PathBuf};

use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

use crate::fs::{self, Change, Kind, Snapshot};

pub struct FsWatcher {
    root: PathBuf,
    baseline: Snapshot,
    changes: Vec<Change>,
}

impl FsWatcher {
    pub fn new(root: PathBuf) -> Self {
        let baseline = fs::snapshot(&root);
        Self {
            root,
            baseline,
            changes: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.baseline = fs::snapshot(&self.root);
        self.changes.clear();
    }

    pub fn save(&mut self) {
        self.changes = fs::changes(&self.root, &self.baseline);
    }

    pub fn handle_short(&self) -> Vec<Line<'static>> {
        if self.changes.is_empty() {
            return vec![Line::raw("no filesystem changes")];
        }

        let mut tree = Tree::default();
        for change in &self.changes {
            tree.insert(change);
        }

        let mut lines = Vec::new();
        tree.render("", &mut lines);
        lines
    }

    pub fn handle_full(&self) -> Vec<Line<'static>> {
        if self.changes.is_empty() {
            return vec![Line::raw("no filesystem changes")];
        }

        let mut lines = Vec::new();
        for change in &self.changes {
            let mut header = vec![
                status(change),
                Span::raw(format!(" {} ", change.path.display())),
            ];
            header.extend(counts(change));
            lines.push(Line::from(header));

            for line in change.diff.lines() {
                let style = match line.as_bytes().first() {
                    Some(b'+') => Style::default().fg(Color::Green),
                    Some(b'-') => Style::default().fg(Color::Red),
                    _ => Style::default(),
                };
                lines.push(Line::styled(line.to_string(), style));
            }

            lines.push(Line::raw(""));
        }
        lines
    }
}

fn status(change: &Change) -> Span<'static> {
    let (marker, color) = match change.kind {
        Kind::Modified => ('M', Color::Green),
        Kind::Added => ('A', Color::Green),
        Kind::Deleted => ('D', Color::Red),
    };

    Span::styled(marker.to_string(), Style::default().fg(color))
}

fn counts(change: &Change) -> Vec<Span<'static>> {
    vec![
        Span::styled(
            format!("+{}", change.added),
            Style::default().fg(Color::Green),
        ),
        Span::raw(" "),
        Span::styled(
            format!("-{}", change.removed),
            Style::default().fg(Color::Red),
        ),
    ]
}

#[derive(Default)]
struct Tree<'a> {
    dirs: BTreeMap<String, Tree<'a>>,
    files: BTreeMap<String, &'a Change>,
}

impl<'a> Tree<'a> {
    fn insert(&mut self, change: &'a Change) {
        let mut components = change
            .path
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let Some(name) = components.pop() else {
            return;
        };

        let mut node = self;
        for dir in components {
            node = node.dirs.entry(dir).or_default();
        }
        node.files.insert(name, change);
    }

    fn render(&self, prefix: &str, lines: &mut Vec<Line<'static>>) {
        let total = self.dirs.len() + self.files.len();
        let mut index = 0;

        for (name, dir) in &self.dirs {
            index += 1;
            let last = index == total;
            lines.push(Line::raw(format!(
                "{prefix}{}{name}",
                if last { "└── " } else { "├── " }
            )));
            dir.render(
                &format!("{prefix}{}", if last { "    " } else { "│   " }),
                lines,
            );
        }
        for (name, change) in &self.files {
            index += 1;
            let last = index == total;
            let mut spans = vec![
                Span::raw(format!(
                    "{prefix}{}{name} ",
                    if last { "└── " } else { "├── " }
                )),
                status(change),
                Span::raw(" "),
            ];
            spans.extend(counts(change));
            lines.push(Line::from(spans));
        }
    }
}
