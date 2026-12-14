//! `packages/tofu-core-rs/src/engine` `SSEFramer` over one complete body.

use super::errors::{unsupported, Flow};

const MAX_SSE_EVENT_BYTES: usize = 1 << 20;

/// One framing result in wire order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Frame {
    /// A complete event's joined `data:` payload.
    Event(String),
    /// One framing issue (an oversized event).
    Issue,
}

#[derive(Default)]
struct Framer {
    line: String,
    line_has_content: bool,
    data_buf: String,
    saw_data_field: bool,
    event_bytes: usize,
    discard_event: bool,
    frames: Vec<Frame>,
}

impl Framer {
    fn reset_event(&mut self) {
        self.line.clear();
        self.line_has_content = false;
        self.data_buf.clear();
        self.saw_data_field = false;
        self.event_bytes = 0;
        self.discard_event = false;
    }

    fn mark_oversized(&mut self) {
        if self.discard_event {
            return;
        }
        self.frames.push(Frame::Issue);
        self.discard_event = true;
        self.line.clear();
        self.data_buf.clear();
        self.saw_data_field = false;
    }

    fn append(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.line_has_content = true;
        if self.discard_event {
            return;
        }
        self.event_bytes += text.len();
        if self.event_bytes > MAX_SSE_EVENT_BYTES {
            self.mark_oversized();
            return;
        }
        self.line.push_str(text);
    }

    fn parse_current_line(&mut self) {
        let line = self.line.as_str();
        if line.is_empty() || line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        if field == "data" {
            if self.saw_data_field {
                self.data_buf.push('\n');
            }
            self.saw_data_field = true;
            self.data_buf.push_str(value);
        }
    }

    fn finish_line(&mut self) {
        let line_was_empty = !self.line_has_content;
        self.line_has_content = false;
        if !line_was_empty {
            if !self.discard_event {
                self.event_bytes += 1;
                if self.event_bytes > MAX_SSE_EVENT_BYTES {
                    self.mark_oversized();
                } else {
                    self.parse_current_line();
                }
            }
            self.line.clear();
            return;
        }
        self.line.clear();
        if self.discard_event {
            self.reset_event();
            return;
        }
        if self.saw_data_field {
            let data = std::mem::take(&mut self.data_buf);
            self.frames.push(Frame::Event(data));
        }
        self.reset_event();
    }
}

/// Incremental SSE byte framer (`packages/tofu-core-rs/src/engine` `SSEFramer`) that
/// emits complete `Frame`s as chunks arrive, preserving multi-byte UTF-8
/// characters, initial BOM stripping, and CRLF pairs across chunk boundaries.
#[derive(Default)]
pub(crate) struct IncrementalFramer {
    framer: Framer,
    utf8_pending: Vec<u8>,
    started: bool,
    swallow_lf: bool,
}

impl IncrementalFramer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn feed_bytes(&mut self, bytes: &[u8]) -> Flow<Vec<Frame>> {
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        let mut combined;
        let slice = if self.utf8_pending.is_empty() {
            bytes
        } else {
            combined = std::mem::take(&mut self.utf8_pending);
            combined.extend_from_slice(bytes);
            &combined
        };
        let mut cursor = slice;
        while !cursor.is_empty() {
            match std::str::from_utf8(cursor) {
                Ok(text) => {
                    self.feed_str(text);
                    cursor = &[];
                }
                Err(error) => {
                    let valid_len = error.valid_up_to();
                    if valid_len > 0 {
                        let valid =
                            std::str::from_utf8(&cursor[..valid_len]).expect("valid UTF-8 prefix");
                        self.feed_str(valid);
                    }
                    match error.error_len() {
                        Some(_) => return unsupported("invalid UTF-8 framing recovery"),
                        None => {
                            self.utf8_pending.extend_from_slice(&cursor[valid_len..]);
                            break;
                        }
                    }
                }
            }
        }
        Ok(std::mem::take(&mut self.framer.frames))
    }

    fn feed_str(&mut self, mut text: &str) {
        if !self.started {
            if text.is_empty() {
                return;
            }
            self.started = true;
            text = text.strip_prefix('\u{feff}').unwrap_or(text);
        }
        let bytes = text.as_bytes();
        let mut segment_start = 0usize;
        let mut index = 0usize;
        if self.swallow_lf && !bytes.is_empty() {
            self.swallow_lf = false;
            if bytes[0] == b'\n' {
                segment_start = 1;
                index = 1;
            }
        }
        while let Some(rel) = bytes[index..]
            .iter()
            .position(|&b| b == b'\r' || b == b'\n')
        {
            let pos = index + rel;
            let b = bytes[pos];
            self.framer.append(&text[segment_start..pos]);
            self.framer.finish_line();
            if b == b'\r' {
                if pos + 1 < bytes.len() {
                    if bytes[pos + 1] == b'\n' {
                        index = pos + 2;
                        segment_start = index;
                        continue;
                    }
                } else {
                    self.swallow_lf = true;
                }
            }
            index = pos + 1;
            segment_start = index;
        }
        self.framer.append(&text[segment_start..]);
    }

    pub(crate) fn finish(mut self) -> Flow<(Vec<Frame>, bool)> {
        if !self.utf8_pending.is_empty() {
            return unsupported("invalid UTF-8 framing recovery");
        }
        let pending_field = self.framer.line.split(':').next().unwrap_or("");
        let truncated =
            self.framer.discard_event || self.framer.saw_data_field || pending_field == "data";
        Ok((std::mem::take(&mut self.framer.frames), truncated))
    }
}

/// Frame `body`; the flag reports EOF inside unfinished event data
/// (`SSEFramer.finalize`'s `truncated_event`), relevant only when the consumer
/// never stopped.
pub(crate) fn frame(body: &[u8]) -> Flow<(Vec<Frame>, bool)> {
    let mut incremental = IncrementalFramer::new();
    let mut frames = incremental.feed_bytes(body)?;
    let (tail, truncated) = incremental.finish()?;
    frames.extend(tail);
    Ok((frames, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crlf_comments_and_multiline_data() {
        let (frames, truncated) =
            frame(b": c\r\n\r\ndata: a\r\ndata:b\r\rdata: c\n\ndata").unwrap();
        assert_eq!(
            frames,
            vec![Frame::Event("a\nb".into()), Frame::Event("c".into())]
        );
        assert!(truncated);
    }

    #[test]
    fn incremental_framing_splits_bom_crlf_and_multibyte_utf8() {
        let raw = "\u{feff}data: 你好\r\n\r\ndata: 世界\n\ndata".as_bytes();
        let mut inc = IncrementalFramer::new();
        let mut got = Vec::new();
        for byte in raw {
            got.extend(inc.feed_bytes(std::slice::from_ref(byte)).unwrap());
        }
        let (tail, truncated) = inc.finish().unwrap();
        got.extend(tail);
        assert_eq!(
            got,
            vec![Frame::Event("你好".into()), Frame::Event("世界".into())]
        );
        assert!(truncated);
    }
}
