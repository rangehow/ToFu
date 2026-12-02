//! Terminal-output normalization for PTY-backed run_command streaming.
//!
//! Pure-Rust port of `lib/project_mod/ansi_normalize.py`.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

fn csi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\x1b\[([0-9;?]*)([ -/]*)([@-~])").expect("csi regex"))
}

fn osc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").expect("osc regex"))
}

fn esc_single_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\x1b[@-Z\\\-_=>78Mc]").expect("esc single regex"))
}

fn partial_csi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\x1b\[[0-9;?]*[ -/]*\z").expect("partial csi"))
}

fn partial_osc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\x1b\][^\x07\x1b]*\z").expect("partial osc"))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AnsiState {
    pub cur: Vec<char>,
    pub col: usize,
    pub pending: String,
}

impl AnsiState {
    pub fn new() -> Self {
        Self::default()
    }

    fn write_char(&mut self, ch: char) {
        if self.col < self.cur.len() {
            self.cur[self.col] = ch;
        } else {
            while self.cur.len() < self.col {
                self.cur.push(' ');
            }
            self.cur.push(ch);
        }
        self.col += 1;
    }

    fn erase_from_cursor(&mut self) {
        if self.col < self.cur.len() {
            self.cur.truncate(self.col);
        }
    }

    fn handle_escape(&mut self, rest: &str) -> usize {
        if let Some(caps) = csi_re().captures(rest) {
            let param = caps.get(1).map_or("", |m| m.as_str());
            let final_ch = caps.get(3).map_or("", |m| m.as_str());
            if final_ch == "K" {
                if param.is_empty() || param == "0" {
                    self.erase_from_cursor();
                } else if param == "2" {
                    self.cur.clear();
                    self.col = 0;
                }
            }
            return caps.get(0).expect("full match").end();
        }
        if let Some(m) = osc_re().find(rest) {
            return m.end();
        }
        if let Some(m) = esc_single_re().find(rest) {
            return m.end();
        }
        if rest == "\x1b"
            || rest == "\x1b]"
            || partial_csi_re().is_match(rest)
            || partial_osc_re().is_match(rest)
        {
            return 0;
        }
        1
    }

    pub fn feed(&mut self, raw: &str) -> (String, String) {
        if raw.is_empty() {
            return (String::new(), self.cur.iter().collect());
        }
        let owned;
        let text: &str = if !self.pending.is_empty() {
            let mut combined = std::mem::take(&mut self.pending);
            combined.push_str(raw);
            owned = combined;
            &owned
        } else {
            raw
        };

        let mut committed = String::new();
        let mut i = 0;
        let n = text.len();
        while i < n {
            let rest = &text[i..];
            let ch = rest.chars().next().expect("non-empty slice");
            if ch == '\x1b' {
                let consumed = self.handle_escape(rest);
                if consumed == 0 {
                    self.pending = rest.to_owned();
                    break;
                }
                i += consumed;
                continue;
            }
            let ch_len = ch.len_utf8();
            match ch {
                '\n' => {
                    committed.extend(self.cur.iter());
                    committed.push('\n');
                    self.cur.clear();
                    self.col = 0;
                }
                '\r' => {
                    self.col = 0;
                }
                '\x08' => {
                    if self.col > 0 {
                        self.col -= 1;
                    }
                }
                '\t' => {
                    let target = (self.col / 8 + 1) * 8;
                    while self.col < target {
                        self.write_char(' ');
                    }
                }
                c if (c as u32) < 0x20 => {}
                c => self.write_char(c),
            }
            i += ch_len;
        }
        (committed, self.cur.iter().collect())
    }

    pub fn flush(&mut self) -> String {
        self.pending.clear();
        if !self.cur.is_empty() {
            let mut tail: String = self.cur.iter().collect();
            self.cur.clear();
            self.col = 0;
            tail.push('\n');
            tail
        } else {
            String::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ansi_cr_and_split_escape() {
        let mut s = AnsiState::new();
        let (c, cur) = s.feed("Epoch: 12%\rEpoch: 84%\n");
        assert_eq!(c, "Epoch: 84%\n");
        assert_eq!(cur, "");

        let (c1, cur1) = s.feed("val=\x1b[3");
        assert_eq!(c1, "");
        assert_eq!(cur1, "val=");
        let (c2, _) = s.feed("1mGREEN\x1b[0m\n");
        assert_eq!(c2, "val=GREEN\n");
    }
}
