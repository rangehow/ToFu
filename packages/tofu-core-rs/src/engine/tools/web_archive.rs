//! Owner-scoped evidence archive for repeated web research.
//!
//! The archive is a reconstructible cache, not a second durable user-state
//! authority. It stores extracted source text with HTTP validators and term
//! counts under the owner's data root. Repeated reads can revalidate with
//! `If-None-Match`/`If-Modified-Since`, and a new query can search prior
//! evidence locally before spending network or model turns.
//!
//! Layout: `<data-root>/cache/search-evidence/<owner>/meta/<key>.json` and
//! `body/<key>.txt`. Writes are atomic per file; readers see either the old or
//! the new complete entry.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tofu_search_native::lexical;
use tofu_search_native::urlkey::canonical_url_key;

use super::web::WebToolConfig;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
static LAST_PRUNE: OnceLock<Mutex<HashMap<PathBuf, Instant>>> = OnceLock::new();
/// Sweep interval for the evict-only retention budget. A page write never
/// rescans the archive more often than this.
const PRUNE_INTERVAL: Duration = Duration::from_secs(600);
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;
/// Evict-only retention budget per owner. The archive is reconstructible
/// cache data; oldest entries are removed first when the budget is exceeded.
const ARCHIVE_MAX_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ArchivedMeta {
    pub url: String,
    pub final_url: String,
    pub title: String,
    pub published: String,
    pub fetched_at: u64,
    pub etag: String,
    pub last_modified: String,
    pub source: String,
    pub archived: String,
    pub body_sha256: String,
    pub body_chars: usize,
    pub terms: BTreeMap<String, u32>,
    pub title_terms: BTreeMap<String, u32>,
}

#[derive(Debug, Clone)]
pub(super) struct ArchivedPage {
    pub meta: ArchivedMeta,
    pub text: String,
}

impl ArchivedPage {
    pub(super) fn conditional_headers(&self) -> Vec<(String, String)> {
        let mut headers = Vec::new();
        if !self.meta.etag.is_empty() {
            headers.push(("If-None-Match".into(), self.meta.etag.clone()));
        }
        if !self.meta.last_modified.is_empty() {
            headers.push(("If-Modified-Since".into(), self.meta.last_modified.clone()));
        }
        headers
    }
}

#[derive(Clone)]
pub(super) struct EvidenceArchive {
    root: PathBuf,
}

impl EvidenceArchive {
    pub(super) fn open(config: &WebToolConfig) -> Option<Self> {
        let endpoint = config.home_resources.as_ref()?;
        Some(Self {
            root: endpoint
                .data_dir
                .join("cache")
                .join("search-evidence")
                .join(endpoint.owner.to_string()),
        })
    }

    fn meta_dir(&self) -> PathBuf {
        self.root.join("meta")
    }

    fn body_dir(&self) -> PathBuf {
        self.root.join("body")
    }

    fn key(url: &str) -> String {
        let canonical = canonical_url_key(url);
        let digest = Sha256::digest(canonical.as_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Mark a revalidated entry as recently used without rewriting its body.
    pub(super) fn touch(&self, url: &str) {
        let key = Self::key(url);
        let path = self.meta_dir().join(format!("{key}.json"));
        let Ok(bytes) = fs::read(&path) else {
            return;
        };
        let Ok(mut meta) = serde_json::from_slice::<ArchivedMeta>(&bytes) else {
            return;
        };
        meta.fetched_at = now_unix();
        if let Ok(bytes) = serde_json::to_vec(&meta) {
            let _ = write_atomic(&path, &bytes);
        }
    }

    pub(super) fn get(&self, url: &str) -> Option<ArchivedPage> {
        let key = Self::key(url);
        let meta_bytes = fs::read(self.meta_dir().join(format!("{key}.json"))).ok()?;
        let meta: ArchivedMeta = serde_json::from_slice(&meta_bytes).ok()?;
        let text = fs::read_to_string(self.body_dir().join(format!("{key}.txt"))).ok()?;
        if text_sha256(&text) != meta.body_sha256 {
            return None;
        }
        Some(ArchivedPage { meta, text })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record(
        &self,
        url: &str,
        final_url: &str,
        title: &str,
        published: &str,
        text: &str,
        etag: &str,
        last_modified: &str,
        source: &str,
        archived: &str,
    ) -> Option<()> {
        if text.trim().is_empty() {
            return None;
        }
        let key = Self::key(url);
        let terms = term_counts(&lexical::tokenize(text));
        let title_terms = term_counts(&lexical::tokenize(title));
        let meta = ArchivedMeta {
            url: url.to_string(),
            final_url: final_url.to_string(),
            title: title.to_string(),
            published: published.to_string(),
            fetched_at: now_unix(),
            etag: etag.to_string(),
            last_modified: last_modified.to_string(),
            source: source.to_string(),
            archived: archived.to_string(),
            body_sha256: text_sha256(text),
            body_chars: text.chars().count(),
            terms,
            title_terms,
        };
        let meta_bytes = serde_json::to_vec(&meta).ok()?;
        fs::create_dir_all(self.meta_dir()).ok()?;
        fs::create_dir_all(self.body_dir()).ok()?;
        write_atomic(&self.body_dir().join(format!("{key}.txt")), text.as_bytes()).ok()?;
        write_atomic(&self.meta_dir().join(format!("{key}.json")), &meta_bytes).ok()?;
        self.maybe_prune();
        Some(())
    }

    fn maybe_prune(&self) {
        let now = Instant::now();
        let mut last = LAST_PRUNE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if last
            .get(&self.root)
            .is_some_and(|previous| now.duration_since(*previous) < PRUNE_INTERVAL)
        {
            return;
        }
        last.insert(self.root.clone(), now);
        drop(last);
        self.prune_to(ARCHIVE_MAX_BYTES);
    }

    fn prune_to(&self, max_bytes: u64) {
        let Ok(dir) = fs::read_dir(self.meta_dir()) else {
            return;
        };
        let mut entries: Vec<(u64, String, u64)> = Vec::new();
        let mut total = 0u64;
        for entry in dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(meta) = serde_json::from_slice::<ArchivedMeta>(&bytes) else {
                continue;
            };
            let key = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_string();
            let body_bytes = fs::metadata(self.body_dir().join(format!("{key}.txt")))
                .map(|meta| meta.len())
                .unwrap_or(0);
            let entry_bytes = bytes.len() as u64 + body_bytes;
            total += entry_bytes;
            entries.push((meta.fetched_at, key, entry_bytes));
        }
        if total <= max_bytes {
            return;
        }
        entries.sort_by_key(|(fetched_at, _, _)| *fetched_at);
        for (_, key, entry_bytes) in entries {
            let _ = fs::remove_file(self.meta_dir().join(format!("{key}.json")));
            let _ = fs::remove_file(self.body_dir().join(format!("{key}.txt")));
            total = total.saturating_sub(entry_bytes);
            if total <= max_bytes {
                break;
            }
        }
    }

    /// Local BM25 over stored term counts. Bodies are loaded only for the
    /// highest-scoring entries, so a large archive does not resend every page
    /// through the model or disk cache.
    pub(super) fn search(&self, query: &str, limit: usize) -> Vec<ArchivedPage> {
        if limit == 0 {
            return Vec::new();
        }
        let query_terms: Vec<String> = lexical::subject_terms(query).into_iter().collect();
        if query_terms.is_empty() {
            return Vec::new();
        }
        let mut entries: Vec<(ArchivedMeta, f64)> = Vec::new();
        let Ok(dir) = fs::read_dir(self.meta_dir()) else {
            return Vec::new();
        };
        for entry in dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(meta) = serde_json::from_slice::<ArchivedMeta>(&bytes) else {
                continue;
            };
            let length = meta.terms.values().map(|count| *count as f64).sum::<f64>();
            entries.push((meta, length));
        }
        if entries.is_empty() {
            return Vec::new();
        }
        let total = entries.len() as f64;
        let average = entries.iter().map(|(_, length)| *length).sum::<f64>() / total.max(1.0);
        let mut document_frequency: BTreeMap<&str, usize> = BTreeMap::new();
        for term in &query_terms {
            let count = entries
                .iter()
                .filter(|(meta, _)| {
                    meta.terms.contains_key(term) || meta.title_terms.contains_key(term)
                })
                .count();
            document_frequency.insert(term.as_str(), count);
        }
        let mut scored: Vec<(f64, ArchivedMeta)> = entries
            .into_iter()
            .map(|(meta, length)| {
                let mut score = 0.0;
                for term in &query_terms {
                    let frequency = meta.terms.get(term).copied().unwrap_or(0) as f64
                        + 2.0 * meta.title_terms.get(term).copied().unwrap_or(0) as f64;
                    if frequency <= 0.0 {
                        continue;
                    }
                    let df = document_frequency.get(term.as_str()).copied().unwrap_or(0) as f64;
                    let idf = (1.0 + (total - df + 0.5) / (df + 0.5)).ln();
                    let denominator =
                        frequency + BM25_K1 * (1.0 - BM25_B + BM25_B * length / average.max(1.0));
                    score += idf * frequency * (BM25_K1 + 1.0) / denominator.max(1e-9);
                }
                (score, meta)
            })
            .filter(|(score, _)| *score > 0.0)
            .collect();
        scored.sort_by(|left, right| {
            right
                .0
                .partial_cmp(&left.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right.1.fetched_at.cmp(&left.1.fetched_at))
        });
        scored
            .into_iter()
            .take(limit)
            .filter_map(|(_, meta)| {
                let key = Self::key(&meta.url);
                let text = fs::read_to_string(self.body_dir().join(format!("{key}.txt"))).ok()?;
                if text_sha256(&text) != meta.body_sha256 {
                    return None;
                }
                Some(ArchivedPage { meta, text })
            })
            .collect()
    }
}

fn term_counts(tokens: &[String]) -> BTreeMap<String, u32> {
    let mut counts = BTreeMap::new();
    for token in tokens {
        *counts.entry(token.clone()).or_insert(0) += 1;
    }
    counts
}

fn text_sha256(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let suffix = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_extension(format!("tmp.{}.{}", std::process::id(), suffix));
    fs::write(&temp, bytes)?;
    match fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tools::web::HomeResourceEndpoint;

    fn archive(name: &str) -> (EvidenceArchive, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "tofu-evidence-archive-{}-{name}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let config = WebToolConfig {
            home_resources: Some(HomeResourceEndpoint {
                data_dir: root.clone(),
                owner: 7,
            }),
            ..WebToolConfig::default()
        };
        (EvidenceArchive::open(&config).unwrap(), root)
    }

    #[test]
    fn round_trips_body_and_metadata() {
        let (archive, root) = archive("roundtrip");
        let text = "The default target size is 24 by 24 CSS pixels.";
        archive
            .record(
                "https://w3.org/a",
                "https://w3.org/a",
                "WCAG target size",
                "2026-01-02",
                text,
                "\"etag-1\"",
                "Wed, 01 Jan 2026 00:00:00 GMT",
                "search",
                "",
            )
            .unwrap();
        let page = archive.get("https://w3.org/a").unwrap();
        assert_eq!(page.text, text);
        assert_eq!(page.meta.etag, "\"etag-1\"");
        assert_eq!(
            page.conditional_headers(),
            vec![
                ("If-None-Match".into(), "\"etag-1\"".into()),
                (
                    "If-Modified-Since".into(),
                    "Wed, 01 Jan 2026 00:00:00 GMT".into()
                )
            ]
        );
        let hits = archive.search("WCAG target size", 3);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, text);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn search_ignores_unrelated_and_missing_bodies() {
        let (archive, root) = archive("search");
        archive
            .record(
                "https://a.example/doc",
                "https://a.example/doc",
                "PostgreSQL isolation",
                "",
                "Repeatable Read prevents phantom reads in PostgreSQL.",
                "",
                "",
                "search",
                "",
            )
            .unwrap();
        archive
            .record(
                "https://b.example/doc",
                "https://b.example/doc",
                "Cooking pasta",
                "",
                "Boil water and add salt.",
                "",
                "",
                "search",
                "",
            )
            .unwrap();
        let hits = archive.search("PostgreSQL phantom", 4);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].text.contains("phantom"));
        assert!(archive.search("unrelated vocabulary", 4).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retention_evicts_oldest_entries_first() {
        let (archive, root) = archive("prune");
        archive
            .record(
                "https://example.test/old",
                "https://example.test/old",
                "old",
                "",
                "old evidence body",
                "",
                "",
                "search",
                "",
            )
            .unwrap();
        archive
            .record(
                "https://example.test/new",
                "https://example.test/new",
                "new",
                "",
                "newer evidence body",
                "",
                "",
                "search",
                "",
            )
            .unwrap();
        // Deterministically stamp `old` as older than `new` without sleeping.
        let old_key = EvidenceArchive::key("https://example.test/old");
        let new_key = EvidenceArchive::key("https://example.test/new");
        let old_meta_path = archive.meta_dir().join(format!("{old_key}.json"));
        let new_meta_path = archive.meta_dir().join(format!("{new_key}.json"));
        let mut old_meta: ArchivedMeta =
            serde_json::from_slice(&fs::read(&old_meta_path).unwrap()).unwrap();
        let mut new_meta: ArchivedMeta =
            serde_json::from_slice(&fs::read(&new_meta_path).unwrap()).unwrap();
        old_meta.fetched_at = 1_000;
        new_meta.fetched_at = 2_000;
        fs::write(&old_meta_path, serde_json::to_vec(&old_meta).unwrap()).unwrap();
        fs::write(&new_meta_path, serde_json::to_vec(&new_meta).unwrap()).unwrap();

        let new_entry_bytes = fs::metadata(&new_meta_path).unwrap().len()
            + fs::metadata(archive.body_dir().join(format!("{new_key}.txt")))
                .unwrap()
                .len();
        archive.prune_to(new_entry_bytes);
        assert!(
            archive.get("https://example.test/old").is_none(),
            "oldest entry must be evicted when total exceeds budget"
        );
        assert!(
            !old_meta_path.exists() && !archive.body_dir().join(format!("{old_key}.txt")).exists(),
            "evicted entry files must be removed from disk"
        );
        let surviving = archive
            .get("https://example.test/new")
            .expect("newest entry must survive budget sized for it");
        assert_eq!(surviving.text, "newer evidence body");
        assert_eq!(surviving.meta.title, "new");

        // Tampering with body bytes breaks SHA-256 integrity and refuses reads.
        fs::write(
            archive.body_dir().join(format!("{new_key}.txt")),
            "tampered body",
        )
        .unwrap();
        assert!(
            archive.get("https://example.test/new").is_none(),
            "corrupted body hash must refuse archive read"
        );
        assert!(
            archive.search("newer evidence", 4).is_empty(),
            "corrupted body hash must refuse archive search"
        );

        archive.prune_to(1);
        assert!(!new_meta_path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn owners_do_not_share_archives() {
        let root = std::env::temp_dir().join(format!(
            "tofu-evidence-archive-owner-{}",
            std::process::id()
        ));
        let first = WebToolConfig {
            home_resources: Some(HomeResourceEndpoint {
                data_dir: root.clone(),
                owner: 7,
            }),
            ..WebToolConfig::default()
        };
        let second = WebToolConfig {
            home_resources: Some(HomeResourceEndpoint {
                data_dir: root.clone(),
                owner: 8,
            }),
            ..WebToolConfig::default()
        };
        let one = EvidenceArchive::open(&first).unwrap();
        let two = EvidenceArchive::open(&second).unwrap();
        one.record(
            "https://example.test/a",
            "https://example.test/a",
            "secret",
            "",
            "owner seven evidence",
            "",
            "",
            "search",
            "",
        )
        .unwrap();
        assert!(one.get("https://example.test/a").is_some());
        assert!(two.get("https://example.test/a").is_none());
        assert!(two.search("owner seven evidence", 1).is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}
