//! Pure-Rust conversation-sync engine (`rlib`), standalone zero-`libpython`
//! CLI (`tofu-conversation-sync-cli`), and optional PyO3 extension (`--features python`).
//!
//! `c2` cursors carry the authority epoch and the stored change digest so a
//! cursor minted before a crash/restore cannot silently skip a replacement
//! change at the same sequence. `c1` cursors remain the lineage-free ordering
//! hint used by invalidation frames.

use sha2::{Digest, Sha256};

pub mod attempt_identity;
pub mod broker_state;
pub mod command_policy;
pub mod derived_rows;
pub mod dispatch_contract;
pub mod document_attachments;
pub mod execution_identity;
pub mod resume_plan;
pub mod rpc;
pub mod schema_validation;
pub mod settings_policy;
pub mod snapshot_admission;
pub mod sync_protocol;
pub mod tool_results;
pub mod turn_image;
pub mod usage_recovery;
pub mod worker_control;
pub mod worker_recovery;
pub mod workspace;

pub const MAX_CURSOR_CHARS: usize = 128;
const HEX_DIGITS: usize = 16;
const NO_DIGEST: &str = "-";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Position {
    pub sequence: i64,
    pub epoch: String,
    pub digest: String,
}

impl Position {
    pub fn start() -> Self {
        Self {
            sequence: 0,
            epoch: String::new(),
            digest: String::new(),
        }
    }
}

fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Whether `value` is an epoch or digest exactly as storage reports one.
pub fn is_lineage_value(value: &str) -> bool {
    is_hex(value, HEX_DIGITS)
}

/// Stable `sha256(f"{user_id}:{conversation_id}")[:16]` scope fingerprint.
pub fn scope_fingerprint(conversation_id: &str, user_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{user_id}:{conversation_id}").as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex[..16].to_owned()
}

/// Base-36 encoding; negative sequences are refused.
pub fn base36_encode(value: i64) -> Result<String, String> {
    if value < 0 {
        return Err("cursor sequence cannot be negative".to_owned());
    }
    let alphabet = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut number = value as u64;
    if number == 0 {
        return Ok("0".to_owned());
    }
    let mut encoded = Vec::new();
    while number > 0 {
        encoded.push(alphabet[(number % 36) as usize]);
        number /= 36;
    }
    encoded.reverse();
    Ok(String::from_utf8(encoded).expect("base36 is ASCII"))
}

fn base36_decode(value: &str) -> Option<i64> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase())
    {
        return None;
    }
    let mut number: i64 = 0;
    for byte in value.bytes() {
        let digit = match byte {
            b'0'..=b'9' => (byte - b'0') as i64,
            b'a'..=b'z' => (byte - b'a') as i64 + 10,
            _ => return None,
        };
        number = number.checked_mul(36)?.checked_add(digit)?;
    }
    Some(number)
}

pub fn encode_cursor(
    conversation_id: &str,
    user_id: &str,
    position: &Position,
) -> Result<String, String> {
    if !is_lineage_value(&position.epoch)
        || (!position.digest.is_empty() && !is_lineage_value(&position.digest))
    {
        return Err("a replay cursor needs its authority epoch and change digest".to_owned());
    }
    let sequence = base36_encode(position.sequence)?;
    let digest = if position.digest.is_empty() {
        NO_DIGEST
    } else {
        &position.digest
    };
    Ok(format!(
        "c2.{}.{}.{}.{}",
        scope_fingerprint(conversation_id, user_id),
        position.epoch,
        sequence,
        digest
    ))
}

pub fn decode_cursor(
    conversation_id: &str,
    user_id: &str,
    cursor: Option<&str>,
) -> Result<Position, String> {
    let Some(cursor) = cursor.filter(|value| !value.is_empty()) else {
        return Ok(Position::start());
    };
    if cursor.len() > MAX_CURSOR_CHARS {
        return Err("cursor_invalid".to_owned());
    }
    let scope = scope_fingerprint(conversation_id, user_id);
    let parts: Vec<&str> = cursor.split('.').collect();
    if parts.len() == 5
        && parts[0] == "c2"
        && parts[1] == scope
        && is_hex(parts[2], HEX_DIGITS)
        && (is_hex(parts[4], HEX_DIGITS) || parts[4] == NO_DIGEST)
    {
        if let Some(sequence) = base36_decode(parts[3]) {
            return Ok(Position {
                sequence,
                epoch: parts[2].to_owned(),
                digest: if parts[4] == NO_DIGEST {
                    String::new()
                } else {
                    parts[4].to_owned()
                },
            });
        }
    }
    if parts.len() == 3 && parts[0] == "c1" && parts[1] == scope {
        if let Some(sequence) = base36_decode(parts[2]) {
            return Ok(Position {
                sequence,
                epoch: String::new(),
                digest: String::new(),
            });
        }
    }
    Err("cursor_invalid".to_owned())
}

pub fn encode_sequence_hint(
    conversation_id: &str,
    user_id: &str,
    sequence: i64,
) -> Result<String, String> {
    Ok(format!(
        "c1.{}.{}",
        scope_fingerprint(conversation_id, user_id),
        base36_encode(sequence)?
    ))
}

pub fn stream_start_cursor(conversation_id: &str, user_id: &str) -> String {
    format!("c1.{}.0", scope_fingerprint(conversation_id, user_id))
}

pub fn decode_sequence_hint(
    conversation_id: &str,
    user_id: &str,
    hint: Option<&str>,
) -> Result<i64, String> {
    let Some(hint) = hint.filter(|value| !value.is_empty()) else {
        return Err("cursor_invalid".to_owned());
    };
    decode_cursor(conversation_id, user_id, Some(hint)).map(|position| position.sequence)
}

#[cfg(feature = "python")]
mod python {
    use super::*;
    use pyo3::exceptions::PyValueError;
    use pyo3::prelude::*;
    use pyo3::types::{PyAny, PyDict, PyModule};

    fn value_error(message: String) -> PyErr {
        PyValueError::new_err(message)
    }

    #[pyfunction(name = "encode_cursor")]
    #[pyo3(signature = (conversation_id, user_id, sequence, epoch, digest))]
    fn encode_cursor_py(
        conversation_id: &str,
        user_id: &str,
        sequence: i64,
        epoch: &str,
        digest: &str,
    ) -> PyResult<String> {
        encode_cursor(
            conversation_id,
            user_id,
            &Position {
                sequence,
                epoch: epoch.to_owned(),
                digest: digest.to_owned(),
            },
        )
        .map_err(value_error)
    }

    #[pyfunction(name = "decode_cursor")]
    #[pyo3(signature = (conversation_id, user_id, cursor=None))]
    fn decode_cursor_py(
        conversation_id: &str,
        user_id: &str,
        cursor: Option<&str>,
    ) -> PyResult<(i64, String, String)> {
        decode_cursor(conversation_id, user_id, cursor)
            .map(|position| (position.sequence, position.epoch, position.digest))
            .map_err(value_error)
    }

    #[pyfunction(name = "is_lineage_value")]
    fn is_lineage_value_py(value: &str) -> bool {
        is_lineage_value(value)
    }

    #[pyfunction(name = "encode_sequence_hint")]
    fn encode_sequence_hint_py(
        conversation_id: &str,
        user_id: &str,
        sequence: i64,
    ) -> PyResult<String> {
        encode_sequence_hint(conversation_id, user_id, sequence).map_err(value_error)
    }

    #[pyfunction(name = "stream_start_cursor")]
    fn stream_start_cursor_py(conversation_id: &str, user_id: &str) -> String {
        stream_start_cursor(conversation_id, user_id)
    }

    #[pyfunction(name = "decode_sequence_hint")]
    #[pyo3(signature = (conversation_id, user_id, hint=None))]
    fn decode_sequence_hint_py(
        conversation_id: &str,
        user_id: &str,
        hint: Option<&str>,
    ) -> PyResult<i64> {
        decode_sequence_hint(conversation_id, user_id, hint).map_err(value_error)
    }

    #[pyfunction(name = "encode_cancellation")]
    fn encode_cancellation_py(reason: &str, detail: &str) -> String {
        worker_control::encode_cancellation(reason, detail)
    }

    #[pyfunction(name = "decode_cancellation")]
    fn decode_cancellation_py(value: &str) -> PyResult<(String, String)> {
        worker_control::decode_cancellation(value).map_err(value_error)
    }

    #[pyfunction(name = "is_conversation_attempt")]
    fn is_conversation_attempt_py(
        turn_id: Option<&str>,
        attempt_id: Option<&str>,
        inline_messages: bool,
        virtual_user_subtask: bool,
    ) -> bool {
        attempt_identity::is_conversation_attempt(
            turn_id,
            attempt_id,
            inline_messages,
            virtual_user_subtask,
        )
    }

    #[pyfunction(name = "persisted_result_is_conversation_attempt")]
    fn persisted_result_is_conversation_attempt_py(
        turn_id: Option<&str>,
        attempt_id: Option<&str>,
    ) -> bool {
        attempt_identity::persisted_result_is_conversation_attempt(turn_id, attempt_id)
    }

    #[pyfunction(name = "public_conversation_settings")]
    fn public_conversation_settings_py<'py>(
        py: Python<'py>,
        settings: &Bound<'py, PyDict>,
        private_keys: Vec<String>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let private: std::collections::BTreeSet<String> = private_keys.into_iter().collect();
        let filtered = PyDict::new(py);
        for (key, value) in settings.iter() {
            let public = key
                .extract::<String>()
                .map_or(true, |name| !private.contains(&name));
            if public {
                filtered.set_item(key, value)?;
            }
        }
        Ok(filtered)
    }

    #[pyfunction(name = "public_execution_fields")]
    fn public_execution_fields_py<'py>(
        py: Python<'py>,
        value: &Bound<'py, PyDict>,
        reserved_keys: Vec<String>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let reserved: std::collections::BTreeSet<String> = reserved_keys.into_iter().collect();
        let filtered = PyDict::new(py);
        for (key, item) in value.iter() {
            let public = key
                .extract::<String>()
                .map_or(true, |name| !reserved.contains(&name));
            if public {
                filtered.set_item(key, item)?;
            }
        }
        Ok(filtered)
    }

    #[allow(clippy::too_many_arguments)]
    #[pyfunction(name = "bind_accepted_capabilities")]
    fn bind_accepted_capabilities_py<'py>(
        py: Python<'py>,
        config: &Bound<'py, PyAny>,
        envelope_key: &str,
        binding_field: &str,
        binding_fields: Vec<String>,
        conversation_id: &Bound<'py, PyAny>,
        turn_id: &Bound<'py, PyAny>,
        attempt_id: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let Some(config_dict) = config.cast::<PyDict>().ok() else {
            return Ok(config.clone());
        };
        let Some(envelope) = config_dict.get_item(envelope_key)? else {
            return Ok(config.clone());
        };
        let Ok(envelope_dict) = envelope.cast::<PyDict>() else {
            return Ok(config.clone());
        };
        let Some(binding) = envelope_dict.get_item(binding_field)? else {
            return Ok(config.clone());
        };
        if !binding.is_none() {
            return Ok(config.clone());
        }
        let bound = PyDict::new(py);
        for (field, identity) in binding_fields
            .iter()
            .zip([conversation_id, turn_id, attempt_id])
        {
            bound.set_item(field.as_str(), identity.clone())?;
        }
        let new_envelope = PyDict::new(py);
        for (key, item) in envelope_dict.iter() {
            new_envelope.set_item(key, item)?;
        }
        new_envelope.set_item(binding_field, bound)?;
        let new_config = PyDict::new(py);
        for (key, item) in config_dict.iter() {
            new_config.set_item(key, item)?;
        }
        new_config.set_item(envelope_key, new_envelope)?;
        Ok(new_config.into_any())
    }

    #[pyfunction(name = "decode_stored_turn_image")]
    fn decode_stored_turn_image_py(value: &str) -> PyResult<(Vec<u8>, String, String)> {
        turn_image::decode_stored_turn_image(value)
            .map(|image| (image.content, image.media_type.to_owned(), image.digest))
            .map_err(|error| PyValueError::new_err(error.message()))
    }

    #[pyfunction(name = "turn_image_owner_scope")]
    fn turn_image_owner_scope_py(user_id: i64, conversation_id: &str) -> PyResult<String> {
        turn_image::turn_image_owner_scope(user_id, conversation_id).map_err(value_error)
    }

    #[pymodule]
    fn tofu_conversation_sync(module: &Bound<'_, PyModule>) -> PyResult<()> {
        module.add_function(wrap_pyfunction!(encode_cursor_py, module)?)?;
        module.add_function(wrap_pyfunction!(decode_cursor_py, module)?)?;
        module.add_function(wrap_pyfunction!(is_lineage_value_py, module)?)?;
        module.add_function(wrap_pyfunction!(encode_sequence_hint_py, module)?)?;
        module.add_function(wrap_pyfunction!(stream_start_cursor_py, module)?)?;
        module.add_function(wrap_pyfunction!(decode_sequence_hint_py, module)?)?;
        module.add_function(wrap_pyfunction!(encode_cancellation_py, module)?)?;
        module.add_function(wrap_pyfunction!(decode_cancellation_py, module)?)?;
        module.add_function(wrap_pyfunction!(is_conversation_attempt_py, module)?)?;
        module.add_function(wrap_pyfunction!(
            persisted_result_is_conversation_attempt_py,
            module
        )?)?;
        module.add_function(wrap_pyfunction!(public_conversation_settings_py, module)?)?;
        module.add_function(wrap_pyfunction!(decode_stored_turn_image_py, module)?)?;
        module.add_function(wrap_pyfunction!(turn_image_owner_scope_py, module)?)?;
        module.add_function(wrap_pyfunction!(derived_rows::derive_rows, module)?)?;
        module.add_function(wrap_pyfunction!(public_execution_fields_py, module)?)?;
        module.add_function(wrap_pyfunction!(bind_accepted_capabilities_py, module)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPOCH: &str = "0123456789abcdef";
    const DIGEST: &str = "fedcba9876543210";

    #[test]
    fn scope_is_the_stable_sha256_prefix() {
        let scope = scope_fingerprint("conv", "7");
        assert_eq!(scope.len(), 16);
        assert!(is_hex(&scope, 16));
        assert_eq!(scope, scope_fingerprint("conv", "7"));
        assert_ne!(scope, scope_fingerprint("conv", "8"));
    }

    #[test]
    fn base36_round_trips_and_refuses_negatives() {
        for value in [0, 1, 35, 36, 1295, i64::MAX / 37] {
            let encoded = base36_encode(value).unwrap();
            assert_eq!(base36_decode(&encoded), Some(value));
        }
        assert!(base36_encode(-1).is_err());
        assert_eq!(base36_decode(""), None);
        assert_eq!(base36_decode("A"), None);
    }

    #[test]
    fn c2_round_trips_scope_epoch_sequence_and_digest() {
        let encoded = encode_cursor(
            "conv",
            "7",
            &Position {
                sequence: 42,
                epoch: EPOCH.into(),
                digest: DIGEST.into(),
            },
        )
        .unwrap();
        assert!(encoded.starts_with("c2."));
        assert_eq!(
            decode_cursor("conv", "7", Some(&encoded)).unwrap(),
            Position {
                sequence: 42,
                epoch: EPOCH.into(),
                digest: DIGEST.into()
            }
        );
        assert_eq!(
            decode_cursor("other", "7", Some(&encoded)),
            Err("cursor_invalid".to_owned())
        );
    }

    #[test]
    fn c1_and_stream_start_are_lineage_free() {
        let hint = encode_sequence_hint("conv", "7", 9).unwrap();
        assert!(hint.starts_with("c1."));
        assert_eq!(
            decode_cursor("conv", "7", Some(&hint)).unwrap(),
            Position {
                sequence: 9,
                epoch: String::new(),
                digest: String::new()
            }
        );
        assert_eq!(
            stream_start_cursor("conv", "7"),
            format!("c1.{}.0", scope_fingerprint("conv", "7"))
        );
        assert_eq!(
            decode_sequence_hint("conv", "7", None),
            Err("cursor_invalid".to_owned())
        );
        assert_eq!(
            decode_sequence_hint("conv", "7", Some("c1.bad.0")),
            Err("cursor_invalid".to_owned())
        );
    }

    #[test]
    fn malformed_inputs_fail_closed() {
        assert!(decode_cursor("c", "1", Some("c2.bad")).is_err());
        assert!(decode_cursor("c", "1", Some(&"x".repeat(129))).is_err());
        assert!(encode_cursor(
            "c",
            "1",
            &Position {
                sequence: -1,
                epoch: EPOCH.into(),
                digest: String::new()
            }
        )
        .is_err());
        assert!(encode_cursor(
            "c",
            "1",
            &Position {
                sequence: 1,
                epoch: "short".into(),
                digest: String::new()
            }
        )
        .is_err());
    }
}
