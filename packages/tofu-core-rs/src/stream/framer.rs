//! `packages/tofu-core-rs/src/engine` `SSEFramer` over one complete body.

use super::errors::{unsupported, Flow};

pub(crate) const MAX_SSE_EVENT_BYTES: usize = 1 << 20;

/// One framing result in wire order.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Frame {
    /// A complete event's joined `data:` payload.
    Event(String),
    /// One framing issue (an oversized event).
    Issue,
}

/// Borrowed framing result emitted without allocating a `String` per SSE event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameRef<'a> {
    Event(&'a str),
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
}

fn parse_field_into(line: &str, saw_data_field: &mut bool, data_buf: &mut String) {
    if line.is_empty() || line.starts_with(':') {
        return;
    }
    let (field, value) = match line.split_once(':') {
        Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
        None => (line, ""),
    };
    if field == "data" {
        if *saw_data_field {
            data_buf.push('\n');
        } else {
            *saw_data_field = true;
        }
        data_buf.push_str(value);
    }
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

    fn mark_oversized<F>(&mut self, on_frame: &mut F) -> Flow<()>
    where
        F: FnMut(FrameRef<'_>) -> Flow<()>,
    {
        if self.discard_event {
            return Ok(());
        }
        on_frame(FrameRef::Issue)?;
        self.discard_event = true;
        self.line.clear();
        self.data_buf.clear();
        self.saw_data_field = false;
        Ok(())
    }

    fn append<F>(&mut self, text: &str, on_frame: &mut F) -> Flow<()>
    where
        F: FnMut(FrameRef<'_>) -> Flow<()>,
    {
        if text.is_empty() {
            return Ok(());
        }
        self.line_has_content = true;
        if self.discard_event {
            return Ok(());
        }
        self.event_bytes += text.len();
        if self.event_bytes > MAX_SSE_EVENT_BYTES {
            self.mark_oversized(on_frame)?;
            return Ok(());
        }
        self.line.push_str(text);
        Ok(())
    }

    /// Finish a line whose final segment is `segment`. When the entire line
    /// arrived inside one chunk (`!self.line_has_content`), parses `segment`
    /// directly without copying into `self.line`.
    fn finish_line_segment<F>(&mut self, segment: &str, on_frame: &mut F) -> Flow<()>
    where
        F: FnMut(FrameRef<'_>) -> Flow<()>,
    {
        if !self.line_has_content {
            if segment.is_empty() {
                if self.discard_event {
                    self.reset_event();
                    return Ok(());
                }
                if self.saw_data_field {
                    on_frame(FrameRef::Event(&self.data_buf))?;
                }
                self.reset_event();
                return Ok(());
            }
            if !self.discard_event {
                self.event_bytes += segment.len() + 1;
                if self.event_bytes > MAX_SSE_EVENT_BYTES {
                    self.mark_oversized(on_frame)?;
                } else {
                    parse_field_into(segment, &mut self.saw_data_field, &mut self.data_buf);
                }
            }
            return Ok(());
        }

        if !segment.is_empty() {
            self.append(segment, on_frame)?;
        }
        self.line_has_content = false;
        if !self.discard_event {
            self.event_bytes += 1;
            if self.event_bytes > MAX_SSE_EVENT_BYTES {
                self.mark_oversized(on_frame)?;
            } else {
                parse_field_into(&self.line, &mut self.saw_data_field, &mut self.data_buf);
            }
        }
        self.line.clear();
        Ok(())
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

    #[cfg(test)]
    pub(crate) fn feed_bytes(&mut self, bytes: &[u8]) -> Flow<Vec<Frame>> {
        let mut frames = Vec::new();
        self.feed_bytes_each(bytes, |frame| {
            frames.push(match frame {
                FrameRef::Event(data) => Frame::Event(data.to_owned()),
                FrameRef::Issue => Frame::Issue,
            });
            Ok(())
        })?;
        Ok(frames)
    }

    pub(crate) fn feed_bytes_each<F>(&mut self, bytes: &[u8], mut on_frame: F) -> Flow<()>
    where
        F: FnMut(FrameRef<'_>) -> Flow<()>,
    {
        if bytes.is_empty() {
            return Ok(());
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
                    self.feed_str(text, &mut on_frame)?;
                    cursor = &[];
                }
                Err(error) => {
                    let valid_len = error.valid_up_to();
                    if valid_len > 0 {
                        let valid =
                            std::str::from_utf8(&cursor[..valid_len]).expect("valid UTF-8 prefix");
                        self.feed_str(valid, &mut on_frame)?;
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
        Ok(())
    }

    fn feed_str<F>(&mut self, mut text: &str, on_frame: &mut F) -> Flow<()>
    where
        F: FnMut(FrameRef<'_>) -> Flow<()>,
    {
        if !self.started {
            if text.is_empty() {
                return Ok(());
            }
            self.started = true;
            text = text.strip_prefix('\u{feff}').unwrap_or(text);
        }
        if text.is_empty() {
            return Ok(());
        }
        let bytes = text.as_bytes();
        let mut pos = 0usize;
        if self.swallow_lf {
            self.swallow_lf = false;
            if bytes[0] == b'\n' {
                pos = 1;
            }
        }
        while pos < bytes.len() {
            match memchr::memchr2(b'\r', b'\n', &bytes[pos..]) {
                Some(rel) => {
                    let idx = pos + rel;
                    self.framer.finish_line_segment(&text[pos..idx], on_frame)?;
                    let is_cr = bytes[idx] == b'\r';
                    pos = idx + 1;
                    if is_cr {
                        if pos < bytes.len() && bytes[pos] == b'\n' {
                            pos += 1;
                        } else if pos == bytes.len() {
                            self.swallow_lf = true;
                        }
                    }
                }
                None => {
                    self.framer.append(&text[pos..], on_frame)?;
                    break;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn finish_truncated(self) -> Flow<bool> {
        if !self.utf8_pending.is_empty() {
            return unsupported("invalid UTF-8 framing recovery");
        }
        let pending_field = self.framer.line.split(':').next().unwrap_or("");
        Ok(self.framer.discard_event || self.framer.saw_data_field || pending_field == "data")
    }

    #[cfg(test)]
    pub(crate) fn finish(self) -> Flow<(Vec<Frame>, bool)> {
        let truncated = self.finish_truncated()?;
        Ok((Vec::new(), truncated))
    }
}

/// Frame `body`; the flag reports EOF inside unfinished event data
/// (`SSEFramer.finalize`'s `truncated_event`), relevant only when the consumer
/// never stopped.
#[cfg(test)]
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
