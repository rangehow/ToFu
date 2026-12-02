//! Model registration metadata validation and pricing checks, ported from
//! `lib/model_routing/registration.py`.

use std::collections::BTreeSet;

use serde_json::Value;
use url::Url;

use crate::json_util::{as_finite_f64, as_plain_object, is_valid_iso_date};
use crate::rpc::RoutingError;

pub const REGISTRATION_FACT_FIELDS: &[&str] = &[
    "release_date",
    "list_pricing",
    "inference_profile",
    "capabilities",
    "context_window",
    "media_pricing",
    "media_profile",
];

pub fn validate_registration_metadata(model: &Value) -> Result<(), RoutingError> {
    let Some(obj) = as_plain_object(model) else {
        return Ok(());
    };
    let Some(metadata_val) = obj.get("registration_metadata") else {
        return Ok(());
    };
    let err = || {
        RoutingError::routing(
            "registration_metadata requires a valid release date, checked date, and 1–8 HTTPS evidence URLs",
        )
        .with_field("registration_metadata")
    };
    let Some(metadata) = as_plain_object(metadata_val) else {
        return Err(err());
    };
    for required in ["release_date", "checked_at", "source_urls"] {
        if !metadata.contains_key(required) {
            return Err(err());
        }
    }
    for key in metadata.keys() {
        if !matches!(
            key.as_str(),
            "release_date" | "checked_at" | "source_urls" | "field_sources"
        ) {
            return Err(err());
        }
    }
    let Some(released) = metadata.get("release_date").and_then(Value::as_str) else {
        return Err(err());
    };
    let released_iso = if released.len() == 7 {
        format!("{released}-01")
    } else if released.len() == 10 {
        released.to_owned()
    } else {
        return Err(err());
    };
    if !is_valid_iso_date(&released_iso) {
        return Err(err());
    }
    let Some(checked_at) = metadata.get("checked_at").and_then(Value::as_str) else {
        return Err(err());
    };
    if checked_at.len() != 10 || !is_valid_iso_date(checked_at) {
        return Err(err());
    }
    let Some(urls_arr) = metadata.get("source_urls").and_then(Value::as_array) else {
        return Err(err());
    };
    if urls_arr.is_empty() || urls_arr.len() > 8 {
        return Err(err());
    }
    let mut urls_set: BTreeSet<&str> = BTreeSet::new();
    for url_val in urls_arr {
        let Some(url_str) = url_val.as_str() else {
            return Err(err());
        };
        if url_str.chars().count() > 2048 {
            return Err(err());
        }
        let Ok(parsed) = Url::parse(url_str) else {
            return Err(err());
        };
        if parsed.scheme() != "https"
            || parsed.host_str().is_none_or(str::is_empty)
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(err());
        }
        if !urls_set.insert(url_str) {
            return Err(err());
        }
    }
    if let Some(sources_val) = metadata.get("field_sources") {
        let Some(sources) = as_plain_object(sources_val) else {
            return Err(err());
        };
        for (k, v) in sources {
            if !REGISTRATION_FACT_FIELDS.contains(&k.as_str()) {
                return Err(err());
            }
            let Some(arr) = v.as_array() else {
                return Err(err());
            };
            if arr.is_empty() || arr.len() > 8 {
                return Err(err());
            }
            for item in arr {
                let Some(s) = item.as_str() else {
                    return Err(err());
                };
                if !urls_set.contains(s) {
                    return Err(err());
                }
            }
        }
    }
    Ok(())
}

pub fn valid_price(price: Option<&Value>) -> bool {
    let Some(obj) = price.and_then(as_plain_object) else {
        return false;
    };
    if !matches!(
        obj.get("currency").and_then(Value::as_str),
        Some("USD" | "CNY")
    ) {
        return false;
    }
    if obj.get("unit").and_then(Value::as_str) != Some("per_million_tokens") {
        return false;
    }
    let mut keys = vec!["input", "output"];
    for extra in ["cache_read", "cache_write"] {
        if obj.contains_key(extra) {
            keys.push(extra);
        }
    }
    keys.into_iter()
        .all(|k| obj.get(k).and_then(as_finite_f64).is_some_and(|n| n >= 0.0))
}

pub fn model_registration_ready(model: &Value) -> bool {
    let Some(obj) = as_plain_object(model) else {
        return true;
    };
    match obj.get("registration_state") {
        None => true,
        Some(v) => v.as_str() == Some("ready"),
    }
}
