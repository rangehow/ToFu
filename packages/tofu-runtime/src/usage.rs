//! Provider consumption evidence only: aliases/cache conventions and completeness.
//! Entry `observed_totals`; unsupported wide counters fail explicitly instead of
//! turning consumed tokens into zero.
use crate::execution_contract::{
    USAGE_CACHE_READ_KEYS, USAGE_CACHE_READ_NESTED, USAGE_CACHE_WRITE_KEYS, USAGE_INPUT_KEYS,
    USAGE_OUTPUT_KEYS, USAGE_THINKING_KEYS, USAGE_THINKING_NESTED,
};
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    pub tokens: u64,
    pub complete: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    CounterOverflow,
    UnsupportedNumericText,
}
fn count(value: &Value) -> Result<Option<u64>, Error> {
    match value {
        Value::Number(n) => {
            if let Some(n) = n.as_u64() {
                return Ok(Some(n));
            }
            if let Some(n) = n.as_i64() {
                return Ok((n >= 0).then_some(n as u64));
            }
            let Some(n) = n.as_f64() else {
                return Err(Error::CounterOverflow);
            };
            if n < 0.0 || n.fract() != 0.0 {
                return Ok(None);
            }
            if n >= 18446744073709551616.0 {
                return Err(Error::CounterOverflow);
            }
            Ok(Some(n as u64))
        }
        Value::String(s) => {
            let s = s.trim();
            let negative = s.starts_with('-');
            let s = s.strip_prefix(['+', '-']).unwrap_or(s);
            if s.is_empty() {
                return Ok(None);
            }
            if s.chars().any(|c| !c.is_ascii() && c.is_numeric()) {
                return Err(Error::UnsupportedNumericText);
            }
            let mut previous_digit = false;
            let mut value = 0u64;
            let mut overflow = false;
            let mut nonzero = false;
            for c in s.bytes() {
                if c == b'_' && previous_digit {
                    previous_digit = false;
                    continue;
                }
                if !c.is_ascii_digit() {
                    return Ok(None);
                }
                previous_digit = true;
                nonzero |= c != b'0';
                if let Some(n) = value
                    .checked_mul(10)
                    .and_then(|n| n.checked_add((c - b'0') as u64))
                {
                    value = n;
                } else {
                    overflow = true;
                }
            }
            if !previous_digit || (negative && nonzero) {
                return Ok(None);
            }
            if overflow {
                return Err(Error::CounterOverflow);
            }
            Ok(Some(value))
        }
        _ => Ok(None),
    }
}
#[derive(Default)]
struct Counter {
    first: u64,
    present: bool,
    invalid: bool,
}
impl Counter {
    fn add(&mut self, value: Option<&Value>) -> Result<(), Error> {
        if let Some(value) = value {
            match count(value)? {
                Some(n) => {
                    self.present = true;
                    if self.first == 0 {
                        self.first = n;
                    }
                }
                None => self.invalid = true,
            }
        }
        Ok(())
    }
    fn known(&self) -> bool {
        self.present && !self.invalid
    }
}
fn counter(
    usage: &Map<String, Value>,
    keys: &[&str],
    nested: &[(&str, &str)],
) -> Result<Counter, Error> {
    let mut c = Counter::default();
    for key in keys {
        c.add(usage.get(*key))?;
    }
    for (parent, key) in nested {
        c.add(
            usage
                .get(*parent)
                .and_then(|v| v.as_object())
                .and_then(|v| v.get(*key)),
        )?;
    }
    Ok(c)
}
fn parsed(usage: &Map<String, Value>, key: &str) -> Result<u64, Error> {
    Ok(usage
        .get(key)
        .map(count)
        .transpose()?
        .flatten()
        .unwrap_or(0))
}
struct InputObservation {
    total: u64,
    complete: bool,
}

fn observe_input(usage: &Map<String, Value>) -> Result<InputObservation, Error> {
    let input = counter(usage, USAGE_INPUT_KEYS, &[])?;
    let write = counter(usage, USAGE_CACHE_WRITE_KEYS, &[])?;
    let read = counter(usage, USAGE_CACHE_READ_KEYS, USAGE_CACHE_READ_NESTED)?;
    let cached = write
        .first
        .checked_add(read.first)
        .ok_or(Error::CounterOverflow)?;
    let cache_fallback = input.first == 0 && cached != 0;
    let mut anthropic = USAGE_CACHE_READ_KEYS[1..2]
        .iter()
        .chain(USAGE_CACHE_WRITE_KEYS[1..2].iter())
        .chain(std::iter::once(&"cache_creation"))
        .any(|k| usage.get(*k).is_some_and(|v| !v.is_null()));
    if !anthropic {
        if usage.get(USAGE_INPUT_KEYS[0]).is_some_and(|v| !v.is_null()) {
            // The impossible-cache guard uses canonical flat cache then vendor
            // spellings/nested evidence, rather than residual keys.
            let canonical = parsed(usage, USAGE_CACHE_READ_KEYS[0])?;
            let fallback =
                counter(usage, &USAGE_CACHE_READ_KEYS[2..], USAGE_CACHE_READ_NESTED)?.first;
            let cached_guard = if canonical != 0 { canonical } else { fallback };
            let written = parsed(usage, USAGE_CACHE_WRITE_KEYS[0])?;
            anthropic = cached_guard
                .checked_add(written)
                .ok_or(Error::CounterOverflow)?
                > parsed(usage, USAGE_INPUT_KEYS[0])?;
        } else if usage.get(USAGE_INPUT_KEYS[1]).is_some_and(|v| !v.is_null()) {
            // Matches `tofu_contracts::usage::usage_cache_convention_map`:
            // OpenAI Responses / Codex usage uses inclusive `input_tokens`
            // paired with `input_tokens_details` instead of Anthropic residual keys.
            if usage
                .get("input_tokens_details")
                .is_some_and(Value::is_object)
            {
                let cached_guard =
                    counter(usage, &USAGE_CACHE_READ_KEYS[2..], USAGE_CACHE_READ_NESTED)?.first;
                let written = parsed(usage, USAGE_CACHE_WRITE_KEYS[0])?;
                anthropic = cached_guard
                    .checked_add(written)
                    .ok_or(Error::CounterOverflow)?
                    > parsed(usage, USAGE_INPUT_KEYS[1])?;
            } else {
                anthropic = true;
            }
        }
    }
    let total_input = if cached == 0 {
        input.first
    } else if anthropic {
        let residual = if usage.contains_key(USAGE_INPUT_KEYS[1]) {
            parsed(usage, USAGE_INPUT_KEYS[1])?
        } else {
            input.first
        };
        residual.checked_add(cached).ok_or(Error::CounterOverflow)?
    } else if input.first == 0 {
        cached
    } else {
        input.first
    };
    Ok(InputObservation {
        total: total_input,
        complete: input.known()
            && !cache_fallback
            && ((!read.invalid && !write.invalid) || !anthropic),
    })
}

pub(crate) fn observed_totals(usage: &Value) -> Result<Observation, Error> {
    let Some(usage) = usage.as_object() else {
        return Ok(Observation {
            tokens: 0,
            complete: false,
        });
    };
    let input = observe_input(usage)?;
    let output = counter(usage, USAGE_OUTPUT_KEYS, &[])?;
    // Thinking is already within output totals, but its representation is validated.
    counter(usage, USAGE_THINKING_KEYS, USAGE_THINKING_NESTED)?;
    let tokens = input
        .total
        .checked_add(output.first)
        .ok_or(Error::CounterOverflow)?;
    Ok(Observation {
        tokens,
        complete: input.complete && output.known(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn observed_totals_handles_openai_anthropic_and_impossible_cache_guard() {
        // Non-object returns zero, incomplete
        assert_eq!(
            observed_totals(&json!(null)),
            Ok(Observation {
                tokens: 0,
                complete: false
            })
        );
        assert_eq!(
            observed_totals(&json!([])),
            Ok(Observation {
                tokens: 0,
                complete: false
            })
        );

        // OpenAI inclusive convention with nested prompt_tokens_details & completion_tokens_details
        let openai = json!({
            "prompt_tokens": 1000,
            "completion_tokens": 250,
            "prompt_tokens_details": {"cached_tokens": 600},
            "completion_tokens_details": {"reasoning_tokens": 80},
        });
        assert_eq!(
            observed_totals(&openai),
            Ok(Observation {
                tokens: 1250,
                complete: true
            })
        );

        // Anthropic residual convention adds cache read/write on top of input_tokens
        let anthropic = json!({
            "input_tokens": 200,
            "output_tokens": 50,
            "cache_creation_input_tokens": 300,
            "cache_read_input_tokens": 1500,
        });
        assert_eq!(
            observed_totals(&anthropic),
            Ok(Observation {
                tokens: 2050,
                complete: true
            })
        );

        // Impossible cache guard on OpenAI keys (cache_read + cache_write > prompt_tokens) switches to residual
        let impossible = json!({
            "prompt_tokens": 100,
            "completion_tokens": 40,
            "cache_read_tokens": 500,
            "cache_write_tokens": 200,
        });
        assert_eq!(
            observed_totals(&impossible),
            Ok(Observation {
                tokens: 840,
                complete: true
            })
        );

        // Cache fallback when input is 0 but cache > 0 marks complete=false
        let fallback = json!({
            "prompt_tokens": 0,
            "completion_tokens": 25,
            "cache_read_tokens": 400,
        });
        assert_eq!(
            observed_totals(&fallback),
            Ok(Observation {
                tokens: 425,
                complete: false
            })
        );

        // Invalid cache under Anthropic makes observation incomplete, whereas OpenAI stays complete
        let bad_anth_cache = json!({
            "input_tokens": 100,
            "output_tokens": 20,
            "cache_read_input_tokens": -5,
        });
        assert_eq!(
            observed_totals(&bad_anth_cache),
            Ok(Observation {
                tokens: 120,
                complete: false
            })
        );

        // OpenAI Responses / Codex inclusive convention must NOT double-count cached_tokens
        let responses = json!({
            "input_tokens": 1000,
            "output_tokens": 200,
            "input_tokens_details": { "cached_tokens": 800 },
        });
        let responses_input = observe_input(responses.as_object().unwrap()).unwrap();
        assert_eq!(responses_input.total, 1000);
        assert!(responses_input.complete);
        assert_eq!(
            observed_totals(&responses),
            Ok(Observation {
                tokens: 1200,
                complete: true
            })
        );

        // Impossible cache on OpenAI Responses (cached > input) falls back to residual sum
        let responses_impossible = json!({
            "input_tokens": 100,
            "output_tokens": 50,
            "input_tokens_details": { "cached_tokens": 800 },
        });
        assert_eq!(
            observed_totals(&responses_impossible),
            Ok(Observation {
                tokens: 950,
                complete: true
            })
        );
    }

    #[test]
    fn observed_totals_parses_numeric_strings_and_rejects_overflow_and_non_ascii_digits() {
        // Underscored positive strings, "+0", "-0", integral floats
        let parsed = json!({
            "prompt_tokens": " +1_000 ",
            "completion_tokens": "2_50",
            "cache_read_tokens": "-0",
            "reasoning_tokens": 40.0,
        });
        assert_eq!(
            observed_totals(&parsed),
            Ok(Observation {
                tokens: 1250,
                complete: true
            })
        );

        // Negative or fractional counters mark field invalid -> incomplete
        assert_eq!(
            observed_totals(&json!({"prompt_tokens": -1, "completion_tokens": 10})),
            Ok(Observation {
                tokens: 10,
                complete: false
            })
        );
        assert_eq!(
            observed_totals(&json!({"prompt_tokens": 1.5, "completion_tokens": 10})),
            Ok(Observation {
                tokens: 10,
                complete: false
            })
        );
        assert_eq!(
            observed_totals(&json!({"prompt_tokens": "1__0", "completion_tokens": 10})),
            Ok(Observation {
                tokens: 10,
                complete: false
            })
        );

        // CounterOverflow from u64 addition, float >= 2^64, and >u64::MAX string
        assert_eq!(
            observed_totals(&json!({"prompt_tokens": u64::MAX, "completion_tokens": 1})),
            Err(Error::CounterOverflow)
        );
        assert_eq!(
            observed_totals(&json!({"prompt_tokens": 1e20, "completion_tokens": 1})),
            Err(Error::CounterOverflow)
        );
        assert_eq!(
            observed_totals(
                &json!({"prompt_tokens": "99999999999999999999999", "completion_tokens": 1})
            ),
            Err(Error::CounterOverflow)
        );

        // Non-ASCII numeric text (Arabic-Indic digits) rejected explicitly, including in thinking field
        assert_eq!(
            observed_totals(&json!({"prompt_tokens": "١٢٣", "completion_tokens": 1})),
            Err(Error::UnsupportedNumericText)
        );
        assert_eq!(
            observed_totals(
                &json!({"prompt_tokens": 10, "completion_tokens": 5, "reasoning_tokens": "٢"})
            ),
            Err(Error::UnsupportedNumericText)
        );
    }
}
