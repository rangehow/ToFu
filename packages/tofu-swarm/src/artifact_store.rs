//! Stateful in-memory artifact store with TTL expiration, oldest-first size
//! eviction, tag filtering, and human-readable summary formatting.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::result_format::format_commas;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactEntry {
    pub content: String,
    pub writer: String,
    pub timestamp: f64,
    pub size: usize,
    pub tags: Vec<String>,
}

/// Pure-Rust implementation of `ArtifactStore` (mirrors `lib/swarm/artifact_store.py`).
#[derive(Debug, Clone)]
pub struct ArtifactStoreEngine {
    entries: HashMap<String, ArtifactEntry>,
    order: Vec<String>,
    total_chars: usize,
    max_total_chars: usize,
    max_age_seconds: f64,
}

impl ArtifactStoreEngine {
    pub fn new(max_total_chars: usize, max_age_seconds: f64) -> Self {
        Self {
            entries: HashMap::new(),
            order: Vec::new(),
            total_chars: 0,
            max_total_chars,
            max_age_seconds,
        }
    }

    pub fn evict_expired(&mut self, now: f64) -> usize {
        if self.max_age_seconds <= 0.0 {
            return 0;
        }
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| (now - e.timestamp) > self.max_age_seconds)
            .map(|(k, _)| k.clone())
            .collect();
        let count = expired.len();
        for k in expired {
            if let Some(removed) = self.entries.remove(&k) {
                self.total_chars = self.total_chars.saturating_sub(removed.size);
            }
            self.order.retain(|item| item != &k);
        }
        count
    }

    pub fn put(
        &mut self,
        key: String,
        content: String,
        writer: String,
        tags: Vec<String>,
        now: f64,
    ) {
        self.evict_expired(now);
        let size = content.chars().count();
        let entry = ArtifactEntry {
            content,
            writer,
            timestamp: now,
            size,
            tags,
        };
        if let Some(old) = self.entries.insert(key.clone(), entry) {
            self.total_chars = self.total_chars.saturating_sub(old.size);
        } else {
            self.order.push(key.clone());
        }
        self.total_chars += size;

        while self.total_chars > self.max_total_chars && !self.entries.is_empty() {
            let oldest = self
                .order
                .iter()
                .filter_map(|k| self.entries.get(k).map(|e| (k.as_str(), e.timestamp)))
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(k, _)| k.to_owned());
            let Some(oldest_key) = oldest else {
                break;
            };
            if oldest_key == key {
                break;
            }
            if let Some(removed) = self.entries.remove(&oldest_key) {
                self.total_chars = self.total_chars.saturating_sub(removed.size);
            }
            self.order.retain(|item| item != &oldest_key);
        }
    }

    pub fn get(&mut self, key: &str, now: f64) -> Option<String> {
        let entry = self.entries.get(key)?;
        let age = now - entry.timestamp;
        if self.max_age_seconds > 0.0 && age > self.max_age_seconds {
            if let Some(removed) = self.entries.remove(key) {
                self.total_chars = self.total_chars.saturating_sub(removed.size);
            }
            self.order.retain(|item| item != key);
            return None;
        }
        Some(entry.content.clone())
    }

    pub fn list_keys(&mut self, tag: Option<&str>, now: f64) -> Vec<String> {
        self.evict_expired(now);
        match tag {
            None | Some("") => self.order.clone(),
            Some(t) => self
                .order
                .iter()
                .filter(|k| {
                    self.entries
                        .get(*k)
                        .map(|e| e.tags.iter().any(|x| x == t))
                        .unwrap_or(false)
                })
                .cloned()
                .collect(),
        }
    }

    pub fn summary(&mut self, max_preview: usize, now: f64) -> String {
        self.evict_expired(now);
        let items: Vec<(String, ArtifactEntry)> = self
            .order
            .iter()
            .filter_map(|k| self.entries.get(k).map(|e| (k.clone(), e.clone())))
            .collect();
        format_artifact_summary(&items, max_preview)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_chars = 0;
    }

    pub fn stats(&self) -> Value {
        json!({
            "len": self.entries.len(),
            "total_chars": self.total_chars,
        })
    }
}

/// Format artifact items into the canonical multi-line summary.
pub fn format_artifact_summary(items: &[(String, ArtifactEntry)], max_preview: usize) -> String {
    if items.is_empty() {
        return "(no shared artifacts)".to_owned();
    }
    let mut lines = Vec::with_capacity(items.len());
    for (k, v) in items {
        let mut preview: String = v
            .content
            .chars()
            .take(max_preview)
            .map(|c| if c == '\n' { ' ' } else { c })
            .collect();
        if v.content.chars().count() > max_preview {
            preview.push('…');
        }
        let tag_str = if v.tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", v.tags.join(", "))
        };
        lines.push(format!(
            "  • [{k}]{tag_str} ({} chars, by {}): {preview}",
            format_commas(v.size as i64),
            v.writer
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_oldest_and_expired_entries() {
        let mut store = ArtifactStoreEngine::new(10, 60.0);
        store.put(
            "a".into(),
            "123456".into(),
            "w1".into(),
            vec!["t1".into()],
            100.0,
        );
        store.put("b".into(), "123456".into(), "w2".into(), vec![], 101.0);
        assert_eq!(store.get("a", 102.0), None);
        assert_eq!(store.get("b", 102.0), Some("123456".to_owned()));
        assert_eq!(store.get("b", 200.0), None);
    }
}
