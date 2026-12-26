//! Bounded per-session build log buffers (in memory, sanitized).

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct LogView {
    pub lines: Vec<String>,
    pub bytes: usize,
    pub total_lines: u64,
    pub truncated: bool,
}

struct LogEntry {
    lines: VecDeque<String>,
    bytes: usize,
    total_lines: u64,
    truncated: bool,
}

pub struct LogStore {
    max_lines: usize,
    max_bytes: usize,
    max_sessions: usize,
    entries: HashMap<String, LogEntry>,
    order: VecDeque<String>,
}

impl LogStore {
    pub fn new(max_lines: usize, max_bytes: usize, max_sessions: usize) -> LogStore {
        LogStore {
            max_lines: max_lines.max(1),
            max_bytes: max_bytes.max(1),
            max_sessions: max_sessions.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    pub fn append(&mut self, session_id: &str, line: String) {
        if !self.entries.contains_key(session_id) {
            while self.entries.len() >= self.max_sessions {
                match self.order.pop_front() {
                    Some(old) => {
                        self.entries.remove(&old);
                    }
                    None => break,
                }
            }
            self.order.push_back(session_id.to_string());
            self.entries.insert(
                session_id.to_string(),
                LogEntry {
                    lines: VecDeque::new(),
                    bytes: 0,
                    total_lines: 0,
                    truncated: false,
                },
            );
        }
        let Some(entry) = self.entries.get_mut(session_id) else {
            return;
        };
        entry.total_lines += 1;
        let mut line = line;
        // The byte budget counts one trailing newline per stored line.
        let budget = self.max_bytes.saturating_sub(1);
        if line.len() > budget {
            let mut end = if budget >= 4 { budget - '…'.len_utf8() } else { budget };
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
            if budget >= 4 {
                line.push('…');
            }
            entry.truncated = true;
        }
        let added = line.len() + 1;
        while !entry.lines.is_empty()
            && (entry.lines.len() >= self.max_lines || entry.bytes + added > self.max_bytes)
        {
            if let Some(old) = entry.lines.pop_front() {
                entry.bytes = entry.bytes.saturating_sub(old.len() + 1);
                entry.truncated = true;
            }
        }
        entry.lines.push_back(line);
        entry.bytes += added;
    }

    pub fn view(&self, session_id: &str) -> LogView {
        match self.entries.get(session_id) {
            Some(entry) => LogView {
                lines: entry.lines.iter().cloned().collect(),
                bytes: entry.bytes,
                total_lines: entry.total_lines,
                truncated: entry.truncated,
            },
            None => LogView::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_by_lines_and_bytes_and_marks_truncation() {
        let mut store = LogStore::new(3, 64, 2);
        for i in 0..5 {
            store.append("s-1", format!("line {i}"));
        }
        let view = store.view("s-1");
        assert_eq!(view.lines, vec!["line 2", "line 3", "line 4"]);
        assert_eq!(view.total_lines, 5);
        assert!(view.truncated);
        assert!(view.bytes <= 64);

        // Byte bound: long lines push old ones out.
        let mut store = LogStore::new(100, 20, 2);
        store.append("s-2", "aaaaaaaaaa".to_string());
        store.append("s-2", "bbbbbbbbbb".to_string());
        let view = store.view("s-2");
        assert_eq!(view.lines, vec!["bbbbbbbbbb"]);
        assert!(view.truncated);
        assert!(view.bytes <= 20);

        // Overlong single line is truncated to fit.
        let mut store = LogStore::new(10, 8, 2);
        store.append("s-3", "abcdefghijklmnop".to_string());
        let view = store.view("s-3");
        assert_eq!(view.lines.len(), 1);
        assert!(view.lines[0].len() <= 8);
        assert!(view.lines[0].ends_with('…'));

        // Missing sessions return an empty view; old sessions are evicted.
        assert_eq!(store.view("missing"), LogView::default());
        store.append("s-4", "x".to_string());
        store.append("s-5", "y".to_string());
        store.append("s-6", "z".to_string());
        assert_eq!(store.view("s-3").lines.len(), 0);
        assert_eq!(store.view("s-6").lines, vec!["z"]);
    }
}
