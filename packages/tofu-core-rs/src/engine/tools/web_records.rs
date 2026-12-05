//! Recover the published record behind an exact public posting URL.
//! The web tool owns network access and records the API URL used as evidence.

use serde_json::Value;
use tofu_search_native::html::entities::html_unescape;
use tofu_search_native::public_job_boards::ashby_feed_url;
use tofu_search_native::readability::extract_readability_markdown;
use url::Url;

pub(super) struct PublishedPosting {
    pub metadata: String,
    pub description: String,
}

#[derive(PartialEq, Eq)]
pub(super) struct AshbyPosting {
    pub feed: String,
    path: String,
}

impl AshbyPosting {
    pub fn from_url(raw: &str) -> Option<Self> {
        let url = Url::parse(raw).ok()?;
        if url.scheme() != "https"
            || url.host_str() != Some("jobs.ashbyhq.com")
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let path = url.path().trim_end_matches('/');
        let (board, posting) = path.strip_prefix('/')?.split_once('/')?;
        let slug = |value: &str| {
            !value.is_empty()
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        };
        if !slug(board) || !slug(posting) {
            return None;
        }
        Some(Self {
            feed: ashby_feed_url(board)?,
            path: path.into(),
        })
    }

    pub fn evidence(&self, document: &Value) -> Option<PublishedPosting> {
        let job = document.get("jobs")?.as_array()?.iter().find(|job| {
            job["isListed"] != false
                && job["jobUrl"].as_str().and_then(Self::from_url).as_ref() == Some(self)
        })?;
        let description = job["descriptionPlain"].as_str()?.trim();
        if description.is_empty() {
            return None;
        }
        let mut fields = vec![format!("Published posting: {}", job["title"].as_str()?)];
        for (key, label) in [
            ("location", "Location"),
            ("workplaceType", "Workplace"),
            ("employmentType", "Employment"),
            ("publishedAt", "Published"),
            ("jobUrl", "Posting"),
            ("applyUrl", "Application"),
        ] {
            if let Some(value) = job[key].as_str().filter(|value| !value.trim().is_empty()) {
                fields.push(format!("{label}: {value}"));
            }
        }
        let locations: Vec<_> = job["secondaryLocations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|location| location["location"].as_str())
            .collect();
        if !locations.is_empty() {
            fields.push(format!("Additional locations: {}", locations.join(", ")));
        }
        Some(PublishedPosting {
            metadata: fields.join("\n"),
            description: description.into(),
        })
    }
}

pub(super) fn greenhouse_posting(raw_url: &str, body: &[u8]) -> Option<PublishedPosting> {
    let url = Url::parse(raw_url).ok()?;
    if url.scheme() != "https" || url.host_str() != Some("boards-api.greenhouse.io") {
        return None;
    }
    let segments: Vec<_> = url.path_segments()?.collect();
    let ["v1", "boards", _, "jobs", id] = segments.as_slice() else {
        return None;
    };
    let job: Value = serde_json::from_slice(body).ok()?;
    if job["id"].as_u64()? != id.parse::<u64>().ok()? {
        return None;
    }
    let title = job["title"].as_str()?;
    let original_posting = job["absolute_url"].as_str()?;
    let location = job["location"]["name"].as_str().unwrap_or_default();
    let content = job["content"].as_str()?;
    let html = if content.trim_start().starts_with('<') {
        content.to_owned()
    } else {
        html_unescape(content)
    };
    let description = extract_readability_markdown(&html, original_posting)?;
    let mut metadata =
        format!("Published posting: {title}\nLocation: {location}\nPosting: {original_posting}");
    if let Some(updated) = job["updated_at"].as_str() {
        metadata.push_str(&format!("\nSource updated: {updated}"));
    }
    if let Some(published) = job["first_published"].as_str() {
        metadata.push_str(&format!("\nFirst published: {published}"));
    }
    let offices: Vec<_> = job["offices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|office| office["name"].as_str())
        .collect();
    if !offices.is_empty() {
        metadata.push_str(&format!("\nListed offices: {}", offices.join(", ")));
    }
    Some(PublishedPosting {
        metadata,
        description,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn isolates_the_exact_listed_ashby_record_without_an_index_dump() {
        let posting =
            AshbyPosting::from_url("https://jobs.ashbyhq.com/team/job-17?ref=web").unwrap();
        assert_eq!(
            posting.feed,
            "https://api.ashbyhq.com/posting-api/job-board/team"
        );
        let document = json!({"jobs":[
            {"jobUrl":"https://jobs.ashbyhq.com/other/job-17","title":"Wrong team","descriptionPlain":"Wrong team"},
            {"jobUrl":"https://jobs.ashbyhq.com/team/job-17","title":"Research intern","isListed":true,
             "descriptionPlain":"Study traceable sources.","applyUrl":"https://jobs.ashbyhq.com/team/job-17/application"},
        ]});
        let evidence = posting.evidence(&document).unwrap();
        assert!(evidence.description.contains("Study traceable sources."));
        assert!(evidence.metadata.contains("/job-17/application"));
        assert!(!evidence.metadata.contains("Wrong team"));
        let mut unlisted = document;
        unlisted["jobs"][1]["isListed"] = json!(false);
        assert!(posting.evidence(&unlisted).is_none());
        assert!(
            AshbyPosting::from_url("https://jobs.ashbyhq.com.example.test/team/job-17").is_none()
        );
        assert!(
            AshbyPosting::from_url("https://jobs.ashbyhq.com/team/job-17/application").is_none()
        );
    }

    #[test]
    fn extracts_greenhouse_description_as_readable_text_and_checks_identity() {
        let data = json!({"id":19,"title":"Data intern","location":{"name":"Toronto"},
            "absolute_url":"https://example.test/jobs/19",
            "content":"&lt;p&gt;Applicants must be enrolled in a quantitative graduate program.&lt;/p&gt;"});
        let body = serde_json::to_vec(&data).unwrap();
        let root = "https://boards-api.greenhouse.io/v1/boards/team/jobs/";
        let evidence = greenhouse_posting(&format!("{root}19"), &body).unwrap();
        assert!(evidence.metadata.contains("Location: Toronto"));
        assert_eq!(
            evidence.description,
            "Applicants must be enrolled in a quantitative graduate program."
        );
        assert!(greenhouse_posting(&format!("{root}18"), &body).is_none());
    }
}
