// ── Parse ──

#[derive(Clone, Debug)]
pub(super) enum Seg {
    Lit(String, bool),
    Var(String),
    Opaque,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Word {
    pub(super) segs: Vec<Seg>,
    pub(super) raw: String,
}

impl Word {
    pub(super) fn push_lit(&mut self, c: char, quoted: bool) {
        if let Some(Seg::Lit(text, q)) = self.segs.last_mut() {
            if *q == quoted {
                text.push(c);
                return;
            }
        }
        self.segs.push(Seg::Lit(c.to_string(), quoted));
    }

    /// The word's text when it is plain literal text.
    pub(super) fn literal(&self) -> Option<String> {
        let mut out = String::new();
        for seg in &self.segs {
            match seg {
                Seg::Lit(text, _) => out.push_str(text),
                _ => return None,
            }
        }
        Some(out)
    }

    pub(super) fn unquoted_literal(&self) -> Option<&str> {
        match self.segs.as_slice() {
            [Seg::Lit(text, false)] => Some(text),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Command {
    pub(super) words: Vec<Word>,
    pub(super) redirects: Vec<(String, Word)>,
    pub(super) heredocs: Vec<String>,
    pub(super) nested: Vec<Vec<Command>>,
    pub(super) subshell: bool,
}

impl Command {
    pub(super) fn is_empty(&self) -> bool {
        self.words.is_empty()
            && self.redirects.is_empty()
            && self.nested.is_empty()
            && !self.subshell
    }
}

pub(super) struct Unknown;

pub(super) struct Parser {
    pub(super) chars: Vec<char>,
    pub(super) pos: usize,
}

pub(super) fn parse(text: &str) -> Result<Vec<Command>, Unknown> {
    let mut parser = Parser {
        chars: text.chars().collect(),
        pos: 0,
    };
    parser.script(None)
}

impl Parser {
    pub(super) fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.pos + ahead).copied()
    }

    pub(super) fn script(&mut self, closer: Option<char>) -> Result<Vec<Command>, Unknown> {
        let mut commands: Vec<Command> = Vec::new();
        let mut current = Command::default();
        let mut heredocs: Vec<(String, bool, usize)> = Vec::new();
        loop {
            let Some(c) = self.peek(0) else {
                if closer.is_some() {
                    return Err(Unknown);
                }
                break;
            };
            match c {
                ' ' | '\t' => self.pos += 1,
                '\\' if self.peek(1) == Some('\n') => self.pos += 2,
                '#' => {
                    while self.peek(0).is_some_and(|c| c != '\n') {
                        self.pos += 1;
                    }
                }
                '\n' => {
                    self.pos += 1;
                    finish(&mut commands, &mut current);
                    for (delimiter, strip_tabs, index) in std::mem::take(&mut heredocs) {
                        let body = self.heredoc_body(&delimiter, strip_tabs);
                        if let Some(command) = commands.get_mut(index) {
                            command.heredocs.push(body);
                        }
                    }
                }
                '&' if self.peek(1) == Some('>') => {
                    self.redirect(&mut current, &mut heredocs, commands.len())?
                }
                ';' | '&' | '|' => {
                    while self.peek(0).is_some_and(|c| matches!(c, ';' | '&' | '|')) {
                        self.pos += 1;
                    }
                    finish(&mut commands, &mut current);
                }
                ')' => {
                    if closer != Some(')') {
                        return Err(Unknown);
                    }
                    self.pos += 1;
                    finish(&mut commands, &mut current);
                    return Ok(commands);
                }
                '(' => {
                    if current.words.is_empty() && current.redirects.is_empty() {
                        if self.peek(1) == Some('(') {
                            self.skip_arithmetic()?;
                            continue;
                        }
                        self.pos += 1;
                        let body = self.script(Some(')'))?;
                        commands.push(Command {
                            nested: vec![body],
                            subshell: true,
                            ..Default::default()
                        });
                    } else if self.peek(1) == Some(')') {
                        // `name()` function header: the body's commands are judged where written.
                        self.pos += 2;
                        current = Command::default();
                    } else {
                        return Err(Unknown);
                    }
                }
                '<' | '>' if self.peek(1) == Some('(') => {
                    self.pos += 2;
                    let body = self.script(Some(')'))?;
                    current.nested.push(body);
                    current.words.push(Word {
                        segs: vec![Seg::Opaque],
                        raw: String::new(),
                    });
                }
                '<' | '>' => self.redirect(&mut current, &mut heredocs, commands.len())?,
                _ => {
                    let word = self.word(&mut current.nested)?;
                    let fd = !word.raw.is_empty() && word.raw.chars().all(|c| c.is_ascii_digit());
                    if fd && matches!(self.peek(0), Some('<') | Some('>')) {
                        self.redirect(&mut current, &mut heredocs, commands.len())?;
                    } else {
                        current.words.push(word);
                    }
                }
            }
        }
        finish(&mut commands, &mut current);
        Ok(commands)
    }

    pub(super) fn skip_arithmetic(&mut self) -> Result<(), Unknown> {
        let mut depth = 0i32;
        while let Some(c) = self.peek(0) {
            self.pos += 1;
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        Err(Unknown)
    }

    pub(super) fn heredoc_body(&mut self, delimiter: &str, strip_tabs: bool) -> String {
        let mut body = String::new();
        while self.pos < self.chars.len() {
            let start = self.pos;
            while self.peek(0).is_some_and(|c| c != '\n') {
                self.pos += 1;
            }
            let line: String = self.chars[start..self.pos].iter().collect();
            if self.peek(0) == Some('\n') {
                self.pos += 1;
            }
            let compared = if strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line.as_str()
            };
            if compared == delimiter {
                break;
            }
            body.push_str(&line);
            body.push('\n');
        }
        body
    }

    pub(super) fn redirect(
        &mut self,
        current: &mut Command,
        heredocs: &mut Vec<(String, bool, usize)>,
        index: usize,
    ) -> Result<(), Unknown> {
        let start = self.pos;
        while self
            .peek(0)
            .is_some_and(|c| matches!(c, '<' | '>' | '&' | '|' | '-'))
        {
            // `-` only belongs to `<<-`.
            if self.peek(0) == Some('-')
                && !self.chars[start..self.pos]
                    .iter()
                    .collect::<String>()
                    .ends_with("<<")
            {
                break;
            }
            self.pos += 1;
        }
        let op: String = self.chars[start..self.pos].iter().collect();
        while matches!(self.peek(0), Some(' ') | Some('\t')) {
            self.pos += 1;
        }
        if self
            .peek(0)
            .is_none_or(|c| matches!(c, '\n' | ';' | '|' | '&' | '(' | ')' | '<' | '>'))
        {
            return Err(Unknown);
        }
        let target = self.word(&mut current.nested)?;
        if op == "<<" || op == "<<-" {
            let delimiter = target
                .segs
                .iter()
                .map(|s| {
                    if let Seg::Lit(t, _) = s {
                        t.as_str()
                    } else {
                        ""
                    }
                })
                .collect();
            heredocs.push((delimiter, op == "<<-", index));
        }
        current.redirects.push((op, target));
        Ok(())
    }

    pub(super) fn word(&mut self, nested: &mut Vec<Vec<Command>>) -> Result<Word, Unknown> {
        let start = self.pos;
        let mut word = Word::default();
        while let Some(c) = self.peek(0) {
            match c {
                ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>' => break,
                '\\' => {
                    match self.peek(1) {
                        Some('\n') => {}
                        Some(next) => word.push_lit(next, true),
                        None => return Err(Unknown),
                    }
                    self.pos += 2;
                }
                '\'' => {
                    self.pos += 1;
                    let close = self.chars[self.pos..]
                        .iter()
                        .position(|&c| c == '\'')
                        .ok_or(Unknown)?;
                    for i in 0..close {
                        word.push_lit(self.chars[self.pos + i], true);
                    }
                    self.pos += close + 1;
                }
                '"' => {
                    self.pos += 1;
                    loop {
                        match self.peek(0) {
                            None => return Err(Unknown),
                            Some('"') => {
                                self.pos += 1;
                                break;
                            }
                            Some('\\') => {
                                match self.peek(1) {
                                    Some('\n') => {}
                                    Some(next @ ('$' | '`' | '"' | '\\')) => {
                                        word.push_lit(next, true)
                                    }
                                    Some(next) => {
                                        word.push_lit('\\', true);
                                        word.push_lit(next, true);
                                    }
                                    None => return Err(Unknown),
                                }
                                self.pos += 2;
                            }
                            Some('$') => self.dollar(&mut word, nested, true)?,
                            Some('`') => self.backtick(&mut word, nested)?,
                            Some(other) => {
                                word.push_lit(other, true);
                                self.pos += 1;
                            }
                        }
                    }
                }
                '$' => self.dollar(&mut word, nested, false)?,
                '`' => self.backtick(&mut word, nested)?,
                other => {
                    word.push_lit(other, false);
                    self.pos += 1;
                }
            }
        }
        word.raw = self.chars[start..self.pos].iter().collect();
        Ok(word)
    }

    pub(super) fn backtick(
        &mut self,
        word: &mut Word,
        nested: &mut Vec<Vec<Command>>,
    ) -> Result<(), Unknown> {
        self.pos += 1;
        let mut body = String::new();
        loop {
            match self.peek(0) {
                None => return Err(Unknown),
                Some('`') => {
                    self.pos += 1;
                    break;
                }
                Some('\\') if matches!(self.peek(1), Some('`' | '\\' | '$')) => {
                    body.push(self.peek(1).expect("escaped"));
                    self.pos += 2;
                }
                Some(c) => {
                    body.push(c);
                    self.pos += 1;
                }
            }
        }
        nested.push(parse(&body)?);
        word.segs.push(Seg::Opaque);
        Ok(())
    }

    pub(super) fn dollar(
        &mut self,
        word: &mut Word,
        nested: &mut Vec<Vec<Command>>,
        quoted: bool,
    ) -> Result<(), Unknown> {
        match self.peek(1) {
            Some('(') if self.peek(2) == Some('(') => {
                self.pos += 1;
                self.skip_arithmetic()?;
                word.segs.push(Seg::Opaque);
            }
            Some('(') => {
                self.pos += 2;
                nested.push(self.script(Some(')'))?);
                word.segs.push(Seg::Opaque);
            }
            Some('{') => {
                self.pos += 2;
                let mut depth = 1;
                let start = self.pos;
                while depth > 0 {
                    match self.peek(0) {
                        None => return Err(Unknown),
                        Some('{') => depth += 1,
                        Some('}') => depth -= 1,
                        _ => {}
                    }
                    self.pos += 1;
                }
                let inner: String = self.chars[start..self.pos - 1].iter().collect();
                if is_name(&inner) {
                    word.segs.push(Seg::Var(inner));
                } else {
                    word.segs.push(Seg::Opaque);
                }
            }
            Some('\'') if !quoted => {
                self.pos += 2;
                loop {
                    match self.peek(0) {
                        None => return Err(Unknown),
                        Some('\'') => {
                            self.pos += 1;
                            break;
                        }
                        Some('\\') => {
                            let escaped = match self.peek(1) {
                                Some('n') => '\n',
                                Some('t') => '\t',
                                Some(other) => other,
                                None => return Err(Unknown),
                            };
                            word.push_lit(escaped, true);
                            self.pos += 2;
                        }
                        Some(c) => {
                            word.push_lit(c, true);
                            self.pos += 1;
                        }
                    }
                }
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                self.pos += 1;
                let start = self.pos;
                while self
                    .peek(0)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    self.pos += 1;
                }
                word.segs
                    .push(Seg::Var(self.chars[start..self.pos].iter().collect()));
            }
            Some(c) if c.is_ascii_digit() || "@*#?-$!".contains(c) => {
                self.pos += 2;
                word.segs.push(Seg::Var(c.to_string()));
            }
            _ => {
                word.push_lit('$', quoted);
                self.pos += 1;
            }
        }
        Ok(())
    }
}

pub(super) fn finish(commands: &mut Vec<Command>, current: &mut Command) {
    let command = std::mem::take(current);
    if !command.is_empty() {
        commands.push(command);
    }
}

pub(super) fn is_name(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
