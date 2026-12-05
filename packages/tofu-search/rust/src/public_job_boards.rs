//! Public posting identity and index decoding. HTTP and site admission remain
//! with the caller. Rows carry only the listing metadata, never the whole feed.

#[cfg(any(feature = "http-runtime", test))]
use crate::{
    json_lite::{self, JsonValue},
    lexical::subject_terms,
    vertical_parsers::EngineRow,
};

pub fn ashby_feed_url(board: &str) -> Option<String> {
    (!board.is_empty()
        && board
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then(|| format!("https://api.ashbyhq.com/posting-api/job-board/{board}"))
}

#[cfg(any(feature = "http-runtime", test))]
pub(crate) fn ashby_board_scope(scope: &str) -> Option<&str> {
    let board = scope
        .trim_end_matches('/')
        .strip_prefix("https://")
        .unwrap_or(scope.trim_end_matches('/'))
        .strip_prefix("jobs.ashbyhq.com/")?;
    ashby_feed_url(board).map(|_| board)
}

#[cfg(any(feature = "http-runtime", test))]
pub(crate) fn rank_ashby_postings(
    body: &str,
    board: &str,
    query: &str,
    limit: usize,
) -> Result<Vec<EngineRow>, String> {
    let document = json_lite::parse(body).map_err(|_| "Invalid public Ashby JSON")?;
    let jobs = document
        .get_array("jobs")
        .ok_or("Ashby response lacks the posting list")?;
    let prefix = format!("https://jobs.ashbyhq.com/{board}/");
    let terms = subject_terms(query);
    let mut ranked = Vec::new();
    for job in jobs {
        if matches!(job.get("isListed"), Some(JsonValue::Bool(false))) {
            continue;
        }
        let Some((title, url)) = job.get_str("title").zip(job.get_str("jobUrl")) else {
            continue;
        };
        if !url.starts_with(&prefix) || title.trim().is_empty() {
            continue;
        }
        let snippet = [
            "location",
            "workplaceType",
            "department",
            "team",
            "employmentType",
        ]
        .iter()
        .filter_map(|key| job.get_str(key))
        .filter(|field| !field.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        let score = (
            terms.intersection(&subject_terms(title)).count(),
            terms.intersection(&subject_terms(&snippet)).count(),
            terms
                .intersection(&subject_terms(
                    job.get_str("descriptionPlain").unwrap_or_default(),
                ))
                .count(),
        );
        ranked.push((
            score,
            EngineRow {
                title: title.into(),
                snippet,
                url: url.into(),
                source: "Ashby public board".into(),
                published_date: job.get_str("publishedAt").unwrap_or_default().into(),
                ..Default::default()
            },
        ));
    }
    ranked.sort_by(|(left, _), (right, _)| right.cmp(left));
    Ok(ranked.into_iter().take(limit).map(|(_, row)| row).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_company_scope_only_and_candidate_limit_after_ranking() {
        assert_eq!(
            ashby_board_scope("https://jobs.ashbyhq.com/ExampleCo/"),
            Some("ExampleCo")
        );
        assert!(ashby_board_scope("jobs.ashbyhq.com/ExampleCo/abc").is_none());
        assert!(ashby_board_scope("jobs.ashbyhq.com.example.test/ExampleCo").is_none());
        let rows = rank_ashby_postings(r#"{"jobs":[
            {"title":"Account manager","jobUrl":"https://jobs.ashbyhq.com/ExampleCo/account","descriptionPlain":"Internship program at the company","isListed":true},
            {"title":"Research Intern","jobUrl":"https://jobs.ashbyhq.com/ExampleCo/hidden","isListed":false},
            {"title":"Research Intern","jobUrl":"https://jobs.ashbyhq.com/another-company/wrong","isListed":true},
            {"title":"Research Intern","jobUrl":"https://jobs.ashbyhq.com/ExampleCo/correct","descriptionPlain":"Full original requirements","location":"Toronto","isListed":true}
        ]}"#, "ExampleCo", "research intern", 1).unwrap();
        assert_eq!(rows[0].url, "https://jobs.ashbyhq.com/ExampleCo/correct");
        assert_eq!(rows[0].snippet, "Toronto");
        assert!(rows[0].full_content.is_empty());
    }
}
