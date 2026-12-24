//! Bounded byte-to-event framing for provider Server-Sent Events
//! (`packages/tofu-core-rs/src/engine`).
//!
//! Strict incremental UTF-8, BOM stripping, CR/LF/CRLF, comments, multi-line
//! `data:`, lazy chunk consumption (never parsing past a yielded event until
//! requested), bounded diagnostics, and 1 MiB event ceiling.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

pub const MAX_SSE_EVENT_BYTES: usize = 1 << 20;
const DECODE_SLICE_BYTES: usize = 64 << 10;
pub const MAX_PENDING_DIAGNOSTICS: usize = 4;
const MAX_DIAGNOSTIC_CHARS: usize = 240;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SseEvent {
    pub data: String,
    pub event: String,
    pub event_id: String,
    pub retry_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SseFramingIssues {
    pub count: usize,
    pub diagnostics: Vec<String>,
}

pub struct SseFramer {
    max_event_bytes: usize,
    pending_utf8: Vec<u8>,
    stream_byte_offset: usize,
    at_stream_start: bool,
    swallow_lf: bool,
    line_parts: Vec<String>,
    line_has_content: bool,
    data_lines: Vec<String>,
    saw_data_field: bool,
    event_name: String,
    event_id: String,
    retry_ms: Option<i64>,
    event_bytes: usize,
    discard_event: bool,
    closed: bool,
    issue_count: usize,
    issue_diagnostics: Vec<String>,
    // Lazy chunk cursor for `iter_events`: remaining raw bytes of the current
    // chunk and any decoded text tail after a yielded event.
    active_chunk: Vec<u8>,
    active_chunk_pos: usize,
    active_decode_buf: Vec<u8>,
    active_decode_base: usize,
    active_decode_consumed: usize,
    active_text: String,
    active_text_pos: usize,
    in_active_slice: bool,
    queued_events: VecDeque<SseEvent>,
}

impl SseFramer {
    pub fn new(max_event_bytes: usize) -> Result<Self, String> {
        if max_event_bytes < 1 {
            return Err("max_event_bytes must be positive".to_owned());
        }
        Ok(Self {
            max_event_bytes,
            pending_utf8: Vec::new(),
            stream_byte_offset: 0,
            at_stream_start: true,
            swallow_lf: false,
            line_parts: Vec::new(),
            line_has_content: false,
            data_lines: Vec::new(),
            saw_data_field: false,
            event_name: String::new(),
            event_id: String::new(),
            retry_ms: None,
            event_bytes: 0,
            discard_event: false,
            closed: false,
            issue_count: 0,
            issue_diagnostics: Vec::new(),
            active_chunk: Vec::new(),
            active_chunk_pos: 0,
            active_decode_buf: Vec::new(),
            active_decode_base: 0,
            active_decode_consumed: 0,
            active_text: String::new(),
            active_text_pos: 0,
            in_active_slice: false,
            queued_events: VecDeque::new(),
        })
    }

    fn record_issue(&mut self, kind: &str, detail: &str) {
        self.issue_count += 1;
        if self.issue_diagnostics.len() >= MAX_PENDING_DIAGNOSTICS {
            return;
        }
        let normalized: String = detail.split_whitespace().collect::<Vec<_>>().join(" ");
        let diag: String = format!("{kind}: {normalized}")
            .chars()
            .take(MAX_DIAGNOSTIC_CHARS)
            .collect();
        self.issue_diagnostics.push(diag);
    }

    pub fn drain_issues(&mut self) -> SseFramingIssues {
        let issues = SseFramingIssues {
            count: self.issue_count,
            diagnostics: std::mem::take(&mut self.issue_diagnostics),
        };
        self.issue_count = 0;
        issues
    }

    fn reset_event(&mut self) {
        self.line_parts.clear();
        self.line_has_content = false;
        self.data_lines.clear();
        self.saw_data_field = false;
        self.event_name.clear();
        self.event_id.clear();
        self.retry_ms = None;
        self.event_bytes = 0;
        self.discard_event = false;
    }

    fn mark_event_oversized(&mut self) {
        if self.discard_event {
            return;
        }
        let max = self.max_event_bytes;
        self.record_issue(
            "event_too_large",
            &format!("SSE event exceeded the {max}-byte limit"),
        );
        self.discard_event = true;
        self.line_parts.clear();
        self.data_lines.clear();
        self.saw_data_field = false;
    }

    fn append_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.line_has_content = true;
        if self.discard_event {
            return;
        }
        self.event_bytes += text.len();
        if self.event_bytes > self.max_event_bytes {
            self.mark_event_oversized();
            return;
        }
        self.line_parts.push(text.to_owned());
    }

    fn parse_field_line(&mut self, line: &str) {
        if line.is_empty() || line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        if field == "data" {
            self.saw_data_field = true;
            self.data_lines.push(value.to_owned());
        } else if field == "event" {
            self.event_name = value.to_owned();
        } else if field == "id" && !value.contains('\0') {
            self.event_id = value.to_owned();
        } else if field == "retry"
            && value.is_ascii()
            && !value.is_empty()
            && value.bytes().all(|b| b.is_ascii_digit())
        {
            let digits = value.trim_start_matches('0');
            let digits = if digits.is_empty() { "0" } else { digits };
            if digits.len() <= 10 {
                if let Ok(n) = digits.parse::<i64>() {
                    if n <= 2_147_483_647 {
                        self.retry_ms = Some(n);
                    }
                }
            }
        }
    }

    fn finish_line(&mut self) -> Option<SseEvent> {
        let line_was_empty = !self.line_has_content;
        let line = if self.discard_event {
            String::new()
        } else {
            self.line_parts.concat()
        };
        self.line_parts.clear();
        self.line_has_content = false;

        if !line_was_empty {
            if !self.discard_event {
                self.event_bytes += 1;
                if self.event_bytes > self.max_event_bytes {
                    self.mark_event_oversized();
                } else {
                    self.parse_field_line(&line);
                }
            }
            return None;
        }

        if self.discard_event {
            self.reset_event();
            return None;
        }
        let event = if self.saw_data_field {
            Some(SseEvent {
                data: self.data_lines.join("\n"),
                event: std::mem::take(&mut self.event_name),
                event_id: std::mem::take(&mut self.event_id),
                retry_ms: self.retry_ms.take(),
            })
        } else {
            None
        };
        self.reset_event();
        event
    }

    /// Process active_text lazily; stops and returns the first emitted event.
    fn step_active_text(&mut self) -> Option<SseEvent> {
        if self.active_text_pos >= self.active_text.len() {
            self.active_text.clear();
            self.active_text_pos = 0;
            return None;
        }
        if self.at_stream_start {
            self.at_stream_start = false;
            if self.active_text[self.active_text_pos..].starts_with('\u{feff}') {
                self.active_text_pos += '\u{feff}'.len_utf8();
            }
        }
        if self.swallow_lf {
            self.swallow_lf = false;
            if self.active_text[self.active_text_pos..].starts_with('\n') {
                self.active_text_pos += 1;
            }
        }
        let len = self.active_text.len();
        let mut idx = self.active_text_pos;
        let mut seg_start = idx;
        while idx < len {
            let b = self.active_text.as_bytes()[idx];
            if b != b'\r' && b != b'\n' {
                idx += 1;
                continue;
            }
            let seg = self.active_text[seg_start..idx].to_owned();
            let next_is_lf =
                b == b'\r' && idx + 1 < len && self.active_text.as_bytes()[idx + 1] == b'\n';
            let at_end_cr = b == b'\r' && idx + 1 == len;
            self.append_text(&seg);
            let ev = self.finish_line();
            idx += 1;
            if next_is_lf {
                idx += 1;
            } else if at_end_cr {
                self.swallow_lf = true;
            }
            seg_start = idx;
            self.active_text_pos = idx;
            if ev.is_some() {
                return ev;
            }
        }
        if seg_start < len {
            let tail = self.active_text[seg_start..len].to_owned();
            self.append_text(&tail);
        }
        self.active_text.clear();
        self.active_text_pos = 0;
        None
    }

    /// Start lazy iteration over `chunk`.
    pub fn push_chunk(&mut self, chunk: Vec<u8>) -> Result<(), String> {
        if self.closed {
            return Err("SSEFramer is already finalized".to_owned());
        }
        self.active_chunk = chunk;
        self.active_chunk_pos = 0;
        self.active_decode_buf.clear();
        self.active_decode_consumed = 0;
        self.active_text.clear();
        self.active_text_pos = 0;
        self.in_active_slice = false;
        self.queued_events.clear();
        Ok(())
    }

    fn is_invalid_lead(b: u8) -> bool {
        (0x80..=0xc1).contains(&b) || b >= 0xf5
    }

    /// Yield the next SSEEvent lazily without parsing bytes past it.
    pub fn next_event(&mut self) -> Option<SseEvent> {
        loop {
            if let Some(ev) = self.queued_events.pop_front() {
                return Some(ev);
            }
            if !self.active_text.is_empty() {
                if let Some(ev) = self.step_active_text() {
                    return Some(ev);
                }
                continue;
            }
            if self.in_active_slice {
                if self.active_decode_buf.is_empty() {
                    self.in_active_slice = false;
                    continue;
                }
                match std::str::from_utf8(&self.active_decode_buf) {
                    Ok(valid) => {
                        self.active_text = valid.to_owned();
                        self.active_text_pos = 0;
                        self.active_decode_buf.clear();
                        self.in_active_slice = false;
                        continue;
                    }
                    Err(err) => {
                        let valid_up_to = err.valid_up_to();
                        if valid_up_to > 0 {
                            let prefix =
                                std::str::from_utf8(&self.active_decode_buf[..valid_up_to])
                                    .map(str::to_owned);
                            if let Ok(prefix) = prefix {
                                self.active_decode_buf.drain(..valid_up_to);
                                self.active_decode_consumed += valid_up_to;
                                self.active_text = prefix;
                                self.active_text_pos = 0;
                                continue;
                            }
                        }
                        if err.error_len().is_none() {
                            // Unexpected end of UTF-8 sequence at end of slice.
                            self.pending_utf8 = std::mem::take(&mut self.active_decode_buf);
                            self.in_active_slice = false;
                            continue;
                        }
                        let err_len = err.error_len().unwrap_or(1).max(1);
                        let (skip, fault_count) =
                            if Self::is_invalid_lead(self.active_decode_buf[0]) {
                                let run_end = self
                                    .active_decode_buf
                                    .iter()
                                    .take_while(|&&b| Self::is_invalid_lead(b))
                                    .count();
                                (run_end, run_end)
                            } else {
                                (err_len, 1)
                            };
                        let avail =
                            MAX_PENDING_DIAGNOSTICS.saturating_sub(self.issue_diagnostics.len());
                        let retained = fault_count.min(avail);
                        let err_offset = self.active_decode_base + self.active_decode_consumed;
                        for i in 0..retained {
                            self.record_issue(
                                "invalid_utf8",
                                &format!("invalid UTF-8 near stream byte {}", err_offset + i),
                            );
                        }
                        self.issue_count += fault_count - retained;
                        self.discard_event = true;
                        self.line_parts.clear();
                        self.data_lines.clear();
                        self.saw_data_field = false;
                        self.active_decode_consumed += skip;
                        self.active_decode_buf.drain(..skip);
                        continue;
                    }
                }
            }
            // Pull next 64 KiB slice from active_chunk
            if self.active_chunk_pos >= self.active_chunk.len() {
                self.active_chunk.clear();
                self.active_chunk_pos = 0;
                return None;
            }
            let end = (self.active_chunk_pos + DECODE_SLICE_BYTES).min(self.active_chunk.len());
            let block = &self.active_chunk[self.active_chunk_pos..end];
            let block_len = block.len();
            self.active_chunk_pos = end;

            let pending = std::mem::take(&mut self.pending_utf8);
            let pending_len = pending.len();
            self.active_decode_base = self.stream_byte_offset - pending_len;
            self.active_decode_consumed = 0;
            self.active_decode_buf = Vec::with_capacity(pending_len + block_len);
            self.active_decode_buf.extend_from_slice(&pending);
            self.active_decode_buf.extend_from_slice(block);
            self.stream_byte_offset += block_len;
            self.in_active_slice = true;
        }
    }

    pub fn feed(&mut self, chunk: Vec<u8>) -> Result<Vec<SseEvent>, String> {
        self.push_chunk(chunk)?;
        let mut out = Vec::new();
        while let Some(ev) = self.next_event() {
            out.push(ev);
        }
        Ok(out)
    }

    pub fn close(&mut self) {
        self.closed = true;
        self.pending_utf8.clear();
        self.active_chunk.clear();
        self.active_chunk_pos = 0;
        self.active_decode_buf.clear();
        self.active_text.clear();
        self.active_text_pos = 0;
        self.in_active_slice = false;
        self.queued_events.clear();
        self.reset_event();
    }

    pub fn finalize(&mut self) -> Vec<SseEvent> {
        if self.closed {
            return Vec::new();
        }
        self.closed = true;
        if !self.pending_utf8.is_empty() {
            let offset = self.stream_byte_offset - self.pending_utf8.len();
            self.record_issue(
                "invalid_utf8",
                &format!("truncated UTF-8 sequence at stream byte {offset}"),
            );
            self.discard_event = true;
            self.pending_utf8.clear();
        }
        let joined = self.line_parts.concat();
        let pending_field = joined.split(':').next().unwrap_or("");
        if self.discard_event || self.saw_data_field || pending_field == "data" {
            self.record_issue(
                "truncated_event",
                "stream ended before the SSE event delimiter",
            );
        }
        self.active_chunk.clear();
        self.active_decode_buf.clear();
        self.active_text.clear();
        self.in_active_slice = false;
        self.reset_event();
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_bom_crlf_and_lazy_stop() {
        let mut f = SseFramer::new(MAX_SSE_EVENT_BYTES).unwrap();
        let mut raw = Vec::new();
        raw.extend_from_slice(
            "\u{feff}event: msg\r\ndata: hello\r\ndata: world\r\n\r\n".as_bytes(),
        );
        raw.extend_from_slice(&[0xff, 0xfe]);
        f.push_chunk(raw).unwrap();
        let ev = f.next_event().unwrap();
        assert_eq!(ev.event, "msg");
        assert_eq!(ev.data, "hello\nworld");
        // Stopping before pulling next event must NOT record trailing invalid UTF-8!
        assert_eq!(f.drain_issues().count, 0);
        f.close();
        assert_eq!(f.drain_issues().count, 0);
    }

    #[test]
    fn test_invalid_utf8_resync() {
        let mut f = SseFramer::new(MAX_SSE_EVENT_BYTES).unwrap();
        let mut raw = b"data: bad".to_vec();
        raw.extend_from_slice(&[0xff, 0xfe]);
        raw.extend_from_slice(b"\n\ndata: good\n\n");
        let events = f.feed(raw).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "good");
        let issues = f.drain_issues();
        assert_eq!(issues.count, 2);
    }
}
