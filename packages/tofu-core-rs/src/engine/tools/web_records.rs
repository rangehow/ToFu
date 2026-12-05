//! Recover the published record behind an exact public posting URL.
//! The web tool owns network access and records the API URL used as evidence.

use serde_json::Value;
use url::Url;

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
            feed: format!("https://api.ashbyhq.com/posting-api/job-board/{board}"),
            path: path.into(),
        })
    }

    pub fn evidence(&self, document: &Value) -> Option<String> {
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
        fields.push(format!("\n{description}"));
        Some(fields.join("\n"))
    }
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
        assert!(evidence.contains("Study traceable sources."));
        assert!(evidence.contains("/job-17/application"));
        assert!(!evidence.contains("Wrong team"));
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
}
