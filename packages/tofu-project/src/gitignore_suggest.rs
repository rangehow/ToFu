//! Gitignore suggestion registry, `.gitignore` parser, depth-1 directory probe,
//! bounded eviction, footer formatting, and accept-block validation.
//!
//! Pure-Rust port of `lib/project_mod/gitignore_suggest.py`.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

const PROBE_BUDGET_S: f64 = 5.0;
const MIN_ENTRY_COUNT: usize = 1000;
const MAX_SUGGESTIONS_PER_BASE: usize = 5;
const TOP_N: usize = 2;

const SOURCE_DIR_WHITELIST: &[&str] = &[
    "lib",
    "src",
    "routes",
    "static",
    "app",
    "server",
    "client",
    "pages",
    "components",
    "test",
    "tests",
    "spec",
    "specs",
    "docs",
    "doc",
    "scripts",
    "tools",
    "bin",
    "api",
    "core",
    "public",
    "examples",
    "example",
    "samples",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SuggestionItem {
    pub dir: String,
    pub entry_count: usize,
    pub detected_at: f64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeCandidate {
    pub dir: String,
    pub entry_count: usize,
}

pub fn parse_gitignore_dir_names(text: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        let stripped = line.trim_start_matches('/');
        if stripped.contains('*') || stripped.contains('?') {
            continue;
        }
        let name = stripped.trim_end_matches('/');
        if name.contains('/') || name.is_empty() {
            continue;
        }
        names.insert(name.to_owned());
    }
    names
}

pub fn gitignore_dir_names(base: &str) -> BTreeSet<String> {
    let gi = Path::new(base).join(".gitignore");
    if !gi.is_file() {
        return BTreeSet::new();
    }
    match fs::read(&gi) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            parse_gitignore_dir_names(&text)
        }
        Err(_) => BTreeSet::new(),
    }
}

pub fn probe_top_dirs(base: &str, already_ignored: &HashSet<String>) -> Vec<ProbeCandidate> {
    let mut results: Vec<ProbeCandidate> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs_f64(PROBE_BUDGET_S);
    let Ok(entries) = fs::read_dir(base) else {
        return results;
    };
    let subs: Vec<_> = entries
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    for entry in subs {
        if Instant::now() > deadline {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if already_ignored.contains(&name) || SOURCE_DIR_WHITELIST.contains(&name.as_str()) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let mut count = 0usize;
        if let Ok(sub_it) = fs::read_dir(entry.path()) {
            for _ in sub_it {
                count += 1;
                if count > 50_000 || Instant::now() > deadline {
                    break;
                }
            }
        } else {
            continue;
        }
        if count >= MIN_ENTRY_COUNT {
            results.push(ProbeCandidate {
                dir: name,
                entry_count: count,
            });
        }
    }
    results.sort_by_key(|a| std::cmp::Reverse(a.entry_count));
    results
}

pub fn format_footer(suggestions: &[SuggestionItem]) -> String {
    if suggestions.is_empty() {
        return String::new();
    }
    let items: Vec<String> = suggestions
        .iter()
        .take(TOP_N)
        .map(|s| format!("{}/ (~{} entries)", s.dir, s.entry_count))
        .collect();
    format!(
        "\nLikely culprits not in .gitignore: {}. Review and add via POST /api/project/gitignore/accept (Settings UI).",
        items.join(", ")
    )
}

#[derive(Debug, Default)]
pub struct GitignoreSuggestionRegistry {
    buckets: BTreeMap<String, Vec<SuggestionItem>>,
}

impl GitignoreSuggestionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.buckets.clear();
    }

    fn prune(&mut self, now: f64, ttl_s: f64) {
        self.buckets.retain(|_, bucket| {
            bucket.retain(|item| now - item.detected_at < ttl_s);
            !bucket.is_empty()
        });
    }

    fn admit_base(&mut self, base: &str, max_bases: usize) {
        if self.buckets.contains_key(base) || self.buckets.len() < max_bases {
            return;
        }
        let oldest = self
            .buckets
            .iter()
            .min_by(|(_, a), (_, b)| {
                let max_a = a.iter().map(|i| i.detected_at).fold(0.0f64, f64::max);
                let max_b = b.iter().map(|i| i.detected_at).fold(0.0f64, f64::max);
                max_a
                    .partial_cmp(&max_b)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(k, _)| k.clone());
        if let Some(key) = oldest {
            self.buckets.remove(&key);
        }
    }

    pub fn record_candidates(
        &mut self,
        base: &str,
        candidates: &[ProbeCandidate],
        reason: &str,
        now: f64,
        max_bases: usize,
        ttl_s: f64,
    ) -> (Vec<SuggestionItem>, usize) {
        self.prune(now, ttl_s);
        let mut bucket = self.buckets.get(base).cloned().unwrap_or_default();
        let mut new_entries = 0usize;
        for cand in candidates.iter().take(TOP_N) {
            if let Some(existing) = bucket.iter_mut().find(|item| item.dir == cand.dir) {
                existing.entry_count = cand.entry_count;
                existing.detected_at = now;
                existing.reason = reason.to_owned();
            } else {
                bucket.push(SuggestionItem {
                    dir: cand.dir.clone(),
                    entry_count: cand.entry_count,
                    detected_at: now,
                    reason: reason.to_owned(),
                });
                new_entries += 1;
            }
        }
        if bucket.len() > MAX_SUGGESTIONS_PER_BASE {
            bucket.sort_by_key(|a| std::cmp::Reverse(a.entry_count));
            bucket.truncate(MAX_SUGGESTIONS_PER_BASE);
        }
        if !bucket.is_empty() {
            self.admit_base(base, max_bases);
            self.buckets.insert(base.to_owned(), bucket.clone());
        } else {
            self.buckets.remove(base);
        }
        (bucket, new_entries)
    }

    pub fn get_suggestions(&mut self, base: &str, now: f64, ttl_s: f64) -> Vec<SuggestionItem> {
        self.prune(now, ttl_s);
        self.buckets.get(base).cloned().unwrap_or_default()
    }

    pub fn dismiss(&mut self, base: &str, dirs: &[String]) -> usize {
        let drop_set: HashSet<&str> = dirs.iter().map(String::as_str).collect();
        let Some(bucket) = self.buckets.get_mut(base) else {
            return 0;
        };
        let before = bucket.len();
        bucket.retain(|item| !drop_set.contains(item.dir.as_str()));
        let removed = before - bucket.len();
        if bucket.is_empty() {
            self.buckets.remove(base);
        }
        removed
    }

    pub fn plan_accept(
        &mut self,
        base: &str,
        dirs: &[String],
        now: f64,
        ttl_s: f64,
        already_ignored: &HashSet<String>,
    ) -> (Vec<String>, Vec<String>, Vec<String>, Vec<String>) {
        let known: HashSet<String> = self
            .get_suggestions(base, now, ttl_s)
            .into_iter()
            .map(|s| s.dir)
            .collect();
        let mut valid = Vec::new();
        let mut unknown = Vec::new();
        for raw in dirs {
            let d = raw.trim().trim_end_matches('/');
            if d.is_empty() || d.contains('/') || d.starts_with('.') {
                unknown.push(d.to_owned());
                continue;
            }
            if known.contains(d) {
                valid.push(d.to_owned());
            } else {
                unknown.push(d.to_owned());
            }
        }
        let to_add: Vec<String> = valid
            .iter()
            .filter(|d| !already_ignored.contains(d.as_str()))
            .cloned()
            .collect();
        let skipped_existing: Vec<String> = valid
            .iter()
            .filter(|d| already_ignored.contains(d.as_str()))
            .cloned()
            .collect();
        (valid, to_add, skipped_existing, unknown)
    }

    pub fn snapshot(&self) -> &BTreeMap<String, Vec<SuggestionItem>> {
        &self.buckets
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_eviction_and_ttl() {
        let mut reg = GitignoreSuggestionRegistry::new();
        let c1 = vec![ProbeCandidate {
            dir: "gen-a".into(),
            entry_count: 2000,
        }];
        let c2 = vec![ProbeCandidate {
            dir: "gen-b".into(),
            entry_count: 2000,
        }];
        let c3 = vec![ProbeCandidate {
            dir: "gen-c".into(),
            entry_count: 2000,
        }];
        reg.record_candidates("/a", &c1, "grep_timeout", 100.0, 2, 1000.0);
        reg.record_candidates("/b", &c2, "grep_timeout", 101.0, 2, 1000.0);
        reg.record_candidates("/c", &c3, "grep_timeout", 102.0, 2, 1000.0);
        assert!(reg.get_suggestions("/a", 103.0, 1000.0).is_empty());
        assert_eq!(reg.get_suggestions("/b", 103.0, 1000.0).len(), 1);
        assert_eq!(reg.get_suggestions("/c", 103.0, 1000.0).len(), 1);
    }
}
