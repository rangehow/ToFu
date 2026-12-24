//! Reviewed stateless OCI service input and the owned container identity.

use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OciServiceSpec {
    pub name: String,
    pub image: String,
    pub container_port: u16,
    #[serde(default = "default_readiness")]
    pub readiness_path: String,
}

fn default_readiness() -> String {
    "/".into()
}

impl OciServiceSpec {
    pub fn normalize(&self) -> Result<Self, String> {
        let name = self.name.trim();
        if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
            return Err("Use a service name of up to 128 UTF-8 bytes.".into());
        }
        if self.container_port == 0 {
            return Err("Specify the HTTP port that the image listens on.".into());
        }
        let image = self.image.trim();
        let Some((repository, digest)) = image.split_once("@sha256:") else {
            return Err("Pin the OCI image to its SHA-256 digest.".into());
        };
        if repository.is_empty()
            || !repository.as_bytes()[0].is_ascii_alphanumeric()
            || repository.len() > 255
            || repository
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
            || repository.contains("://")
            || !repository.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"./_:-".contains(&byte)
            })
            || digest.len() != 64
            || !digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err("Use an OCI repository followed by @sha256 and its 64 lowercase hexadecimal digits.".into());
        }
        let path = &self.readiness_path;
        if !path.starts_with('/')
            || path.starts_with("//")
            || path
                .chars()
                .any(|character| character.is_control() || matches!(character, '?' | '#' | '\\'))
        {
            return Err("Use an absolute HTTP readiness path on the container.".into());
        }
        let root = Url::parse("http://127.0.0.1").expect("local origin");
        let readiness = root
            .join(path)
            .map_err(|_| "Invalid HTTP readiness path.")?;
        if readiness.origin() != root.origin() || readiness.path().len() > 2048 {
            return Err("Use an HTTP readiness path on the container's own address.".into());
        }
        Ok(Self {
            name: name.into(),
            image: image.into(),
            container_port: self.container_port,
            readiness_path: readiness.path().into(),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OciService {
    pub container_id: String,
    pub host_port: u16,
}

impl OciService {
    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.host_port)
    }

    pub fn readiness(&self, spec: &OciServiceSpec) -> String {
        format!("{}{}", self.endpoint(), spec.readiness_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_an_immutable_image_and_a_local_readiness_path() {
        let spec = OciServiceSpec {
            name: " Metrics ".into(),
            image: format!("ghcr.io/fixture/metrics@sha256:{}", "1".repeat(64)),
            container_port: 8080,
            readiness_path: "/ready".into(),
        };
        assert_eq!(spec.normalize().unwrap().name, "Metrics");
        let mut unsuitable = spec.clone();
        unsuitable.image = "ghcr.io/fixture/metrics:latest".into();
        assert!(unsuitable.normalize().is_err());
        unsuitable.image = spec.image.clone();
        unsuitable.readiness_path = "//other.example.test/ready".into();
        assert!(unsuitable.normalize().is_err());
        unsuitable.readiness_path = "/ready".into();
        unsuitable.container_port = 0;
        assert!(unsuitable.normalize().is_err());
    }
}
