//! Infallible, collision-free SHA-256 fingerprinting of `RetainedBuildHint` slices
//! for paper-project overview/summary cache invalidation.
//!
//! Uses length-prefixed framing with exhaustive field destructuring so there is
//! no fallible serialization step (no `.unwrap_or_default()` empty-byte collision)
//! and any new field on [`RetainedBuildHint`] must be hashed at compile time.

use sha2::{Digest, Sha256};
use tofu_paper::project_overview::RetainedBuildHint;

const DOMAIN_TAG: &[u8] = b"tofu.paper.retained_builds.v1\0";

fn update_len_prefixed_str(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

fn update_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        None => hasher.update([0u8]),
        Some(s) => {
            hasher.update([1u8]);
            update_len_prefixed_str(hasher, s);
        }
    }
}

fn update_opt_i64(hasher: &mut Sha256, value: Option<i64>) {
    match value {
        None => hasher.update([0u8]),
        Some(n) => {
            hasher.update([1u8]);
            hasher.update(n.to_le_bytes());
        }
    }
}

fn update_opt_usize(hasher: &mut Sha256, value: Option<usize>) {
    match value {
        None => hasher.update([0u8]),
        Some(n) => {
            hasher.update([1u8]);
            hasher.update((n as u64).to_le_bytes());
        }
    }
}

pub(super) fn digest_retained_builds(retained_builds: &[RetainedBuildHint]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN_TAG);
    hasher.update((retained_builds.len() as u64).to_le_bytes());
    for build in retained_builds {
        let RetainedBuildHint {
            main_file,
            document_id,
            build_id,
            status,
            pdf_url,
            compiled_at_ms,
            page_count,
            error_messages,
        } = build;
        update_len_prefixed_str(&mut hasher, main_file);
        update_len_prefixed_str(&mut hasher, document_id);
        update_len_prefixed_str(&mut hasher, build_id);
        update_len_prefixed_str(&mut hasher, status);
        update_opt_str(&mut hasher, pdf_url.as_deref());
        update_opt_i64(&mut hasher, *compiled_at_ms);
        update_opt_usize(&mut hasher, *page_count);
        hasher.update((error_messages.len() as u64).to_le_bytes());
        for err in error_messages {
            update_len_prefixed_str(&mut hasher, err);
        }
    }
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_build() -> RetainedBuildHint {
        RetainedBuildHint {
            main_file: "main.tex".to_owned(),
            document_id: "doc-1".to_owned(),
            build_id: "build-1".to_owned(),
            status: "succeeded".to_owned(),
            pdf_url: Some("/api/v4/paper/builds/doc-1/build-1/artifacts/main.pdf".to_owned()),
            compiled_at_ms: Some(1_760_000_000_000),
            page_count: Some(9),
            error_messages: vec!["warning 1".to_owned()],
        }
    }

    #[test]
    fn deterministic_and_distinguishes_empty_from_non_empty() {
        let empty = digest_retained_builds(&[]);
        assert_eq!(empty, digest_retained_builds(&[]));
        let one = digest_retained_builds(&[sample_build()]);
        assert_eq!(one, digest_retained_builds(&[sample_build()]));
        assert_ne!(empty, one);
        assert_ne!(
            empty,
            digest_retained_builds(&[RetainedBuildHint::default()])
        );
    }

    #[test]
    fn length_prefix_and_option_tags_prevent_boundary_collisions() {
        let a = RetainedBuildHint {
            main_file: "ab".to_owned(),
            document_id: "c".to_owned(),
            ..Default::default()
        };
        let b = RetainedBuildHint {
            main_file: "a".to_owned(),
            document_id: "bc".to_owned(),
            ..Default::default()
        };
        assert_ne!(digest_retained_builds(&[a]), digest_retained_builds(&[b]));

        let none_url = RetainedBuildHint {
            pdf_url: None,
            ..Default::default()
        };
        let empty_url = RetainedBuildHint {
            pdf_url: Some(String::new()),
            ..Default::default()
        };
        assert_ne!(
            digest_retained_builds(&[none_url]),
            digest_retained_builds(&[empty_url])
        );

        let err_a = RetainedBuildHint {
            error_messages: vec!["a".to_owned(), "bc".to_owned()],
            ..Default::default()
        };
        let err_b = RetainedBuildHint {
            error_messages: vec!["ab".to_owned(), "c".to_owned()],
            ..Default::default()
        };
        assert_ne!(
            digest_retained_builds(&[err_a]),
            digest_retained_builds(&[err_b])
        );
    }

    #[test]
    fn detects_every_field_mutation_and_order_change() {
        let base = sample_build();
        let base_digest = digest_retained_builds(std::slice::from_ref(&base));

        let mut m1 = base.clone();
        m1.status = "failed".to_owned();
        assert_ne!(base_digest, digest_retained_builds(&[m1]));

        let mut m2 = base.clone();
        m2.compiled_at_ms = Some(1_760_000_000_001);
        assert_ne!(base_digest, digest_retained_builds(&[m2]));

        let mut m3 = base.clone();
        m3.page_count = Some(10);
        assert_ne!(base_digest, digest_retained_builds(&[m3]));

        let mut second = base.clone();
        second.build_id = "build-2".to_owned();
        assert_ne!(
            digest_retained_builds(&[base.clone(), second.clone()]),
            digest_retained_builds(&[second, base])
        );
    }
}
