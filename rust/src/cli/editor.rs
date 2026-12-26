//! One draft (including unsubmitted images) survives idle/live handoffs. Input
//! is incremental: neither a short UTF-8 read nor a partial paste is a key.
use super::{
    COMMANDS,
    images::{self, Attachments},
    terminal::display,
};
use koji_code::{Content, Error, Result, agent::Steering};
use unicode_segmentation::UnicodeSegmentation;

const OPEN: &[u8] = b"\x1b[200~";
const CLOSE: &[u8] = b"\x1b[201~";

#[derive(Default)]
pub struct Editor {
    pub text: String,
    pub cursor: usize,
    pub notice: Option<String>,
    pub images: Attachments,
    pub clipboard: images::Clipboard,
    history: Vec<String>,
    recall: usize,
    saved: String,
    bytes: Vec<u8>,
    paste: bool,
    scanned: usize,
    pub queue: Steering,
}

pub enum Input {
    More,
    Line(String),
    Eof,
}

fn commands() -> impl Iterator<Item = &'static str> {
    COMMANDS
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|s| s.starts_with('/'))
}

impl Editor {
    pub fn restore(&mut self, history: &[Content]) {
        self.history.extend(
            history
                .iter()
                .filter(|item| item["role"] == "user")
                .map(|item| images::prompt(&item["content"])),
        );
    }
    pub fn remember(&mut self, line: &str) {
        if !line.is_empty() && !commands().any(|s| s == line) {
            self.history.push(line.into());
        }
    }
    pub fn clear(&mut self) {
        self.history.clear();
        self.images.clear();
        self.reset_recall();
    }
    fn reset_recall(&mut self) {
        self.recall = 0;
        self.saved.clear();
    }
    pub fn drain(&mut self) -> Steering {
        if !self.queue.messages.is_empty() {
            self.reset_recall();
        }
        std::mem::take(&mut self.queue)
    }
    pub fn incomplete(&self) -> bool {
        self.paste || (!self.bytes.is_empty() && OPEN.starts_with(&self.bytes))
    }
    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }
    fn next(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }
    pub fn insert(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
        if self.cursor < self.text.len() && self.cursor > 0 {
            // Inserting a joiner before an existing glyph may merge clusters.
            let prev = self.previous();
            self.cursor = prev + self.text[prev..].graphemes(true).next().unwrap().len();
        }
    }
    pub fn image_command(&mut self, line: &str) -> bool {
        let (command, draft) = super::split_word(super::input_text(line));
        if command != "/image" {
            return false;
        }
        self.insert(draft);
        self.image();
        true
    }
    fn image(&mut self) {
        let png = (self.clipboard.0)();
        match png.and_then(|data| self.images.add(data)) {
            Ok(marker) => {
                if self.cursor > 0 && !self.text[..self.cursor].ends_with(char::is_whitespace) {
                    self.insert(" ");
                }
                self.insert(&marker);
            }
            Err(e) => self.notice = Some(e.into()),
        }
    }
    fn recall(&mut self, live: bool, up: bool) {
        let count = if live {
            self.queue.messages.len()
        } else {
            self.history.len()
        };
        if self.recall == 0 {
            self.saved = self.text.clone();
        }
        if up && self.recall < count {
            self.recall += 1;
        } else if !up && self.recall > 0 {
            self.recall -= 1;
        } else {
            return;
        }
        self.text = if self.recall == 0 {
            self.saved.clone()
        } else if live {
            images::prompt(&self.queue.messages[count - self.recall])
        } else {
            self.history[count - self.recall].clone()
        };
        self.cursor = self.text.len();
    }
    fn complete(&mut self) {
        let prefix = &self.text[..self.cursor];
        let matches: Vec<_> = commands().filter(|s| s.starts_with(prefix)).collect();
        match matches.as_slice() {
            [] => (),
            [one] => {
                let suffix = &one[prefix.len()..];
                self.insert(suffix);
                self.insert(" ");
            }
            _ => {
                let mut common = matches[0];
                while !matches.iter().all(|s| s.starts_with(common)) {
                    common = &common[..common.len() - 1];
                }
                self.insert(&common[prefix.len()..]);
                self.notice = Some(matches.join("  "));
            }
        }
    }
    pub fn feed(&mut self, data: &[u8], live: bool) -> Result<Input> {
        self.bytes.extend_from_slice(data);
        let bytes = std::mem::take(&mut self.bytes);
        let mut rest = bytes.as_slice();
        let mut input = Input::More;
        while !rest.is_empty() {
            if self.paste {
                let Some(i) = rest[self.scanned..]
                    .windows(CLOSE.len())
                    .position(|s| s == CLOSE)
                else {
                    self.scanned = rest.len().saturating_sub(CLOSE.len() - 1);
                    break;
                };
                let i = i + self.scanned;
                let text = String::from_utf8_lossy(&rest[..i])
                    .replace("\r\n", "\n")
                    .replace('\r', "\n");
                self.insert(&sanitize_paste(&text));
                rest = &rest[i + CLOSE.len()..];
                self.paste = false;
                self.notice = None;
                self.scanned = 0;
                continue;
            }
            self.notice = None;
            if rest[0] >= 32 && rest[0] != 127 {
                let n = rest
                    .iter()
                    .position(|&b| b < 32 || b == 127)
                    .unwrap_or(rest.len());
                let (chunk, used) = match std::str::from_utf8(&rest[..n]) {
                    Ok(s) => (s, n),
                    Err(e) if e.valid_up_to() > 0 => {
                        let len = e.valid_up_to();
                        (std::str::from_utf8(&rest[..len]).unwrap(), len)
                    }
                    Err(e) if e.error_len().is_none() && n == rest.len() => break,
                    Err(e) => ("�", e.error_len().unwrap_or(n)),
                };
                self.insert(chunk);
                rest = &rest[used..];
                continue;
            }
            let mut len = 1;
            if rest[0] == 27 {
                if rest.len() == 1 {
                    break;
                }
                // A repeated escape can be the start of a paste marker. Never
                // eat the next control or the lead byte of a UTF-8 character.
                if !(32..127).contains(&rest[1]) {
                    rest = &rest[1..];
                    continue;
                }
                len = 2;
                if matches!(rest[1], b'[' | b'O') {
                    while len < rest.len()
                        && len < 24
                        && matches!(rest[len], b'0'..=b'9' | b';' | b'?')
                    {
                        len += 1;
                    }
                    if len == rest.len() {
                        break;
                    }
                    if !(32..127).contains(&rest[len]) {
                        rest = &rest[len..];
                        continue;
                    }
                    len += 1;
                }
            }
            let key = &rest[..len];
            rest = &rest[len..];
            match key {
                OPEN => {
                    self.paste = true;
                    self.notice = Some("Pasting…".into());
                }
                b"\x03" => return Err(Error::Interrupted),
                b"\x07" if live => self.queue.pause = true,
                b"\x16" | b"\x1bv" | b"\x1bV" => self.image(),
                b"\t" if !live => self.complete(),
                b"\r" | b"\n" => {
                    let line = std::mem::take(&mut self.text);
                    self.cursor = 0;
                    self.reset_recall();
                    if !live {
                        input = Input::Line(line);
                        break;
                    }
                    if super::settings::is_command(super::input_text(&line)) {
                        self.notice = Some("Change settings at the idle prompt.".into());
                    } else if line.trim().is_empty() {
                        self.images.clear();
                    } else {
                        self.queue.messages.push(self.images.submit(line));
                    }
                }
                b"\x1b[A" | b"\x1bOA" | b"\x10" => self.recall(live, true),
                b"\x1b[B" | b"\x1bOB" | b"\x0e" => self.recall(live, false),
                b"\x7f" | b"\x08" => {
                    let p = self.previous();
                    self.text.drain(p..self.cursor);
                    self.cursor = p;
                }
                b"\x04" | b"\x1a" if !live && self.text.is_empty() => {
                    input = Input::Eof;
                    break;
                }
                b"\x1b[3~" | b"\x04" => {
                    self.text.drain(self.cursor..self.next());
                }
                b"\x1b[D" | b"\x1bOD" | b"\x02" => self.cursor = self.previous(),
                b"\x1b[C" | b"\x1bOC" | b"\x06" => self.cursor = self.next(),
                b"\x1b[H" | b"\x1bOH" | b"\x1b[1~" | b"\x01" => self.cursor = 0,
                b"\x1b[F" | b"\x1bOF" | b"\x1b[4~" | b"\x05" => self.cursor = self.text.len(),
                b"\x15" => {
                    self.text.drain(..self.cursor);
                    self.cursor = 0;
                }
                b"\x0b" => self.text.truncate(self.cursor),
                b"\x17" => {
                    let start = self.text[..self.cursor]
                        .trim_end()
                        .trim_end_matches(|c: char| !c.is_whitespace())
                        .len();
                    self.text.drain(start..self.cursor);
                    self.cursor = start;
                }
                _ => (),
            }
        }
        let used = bytes.len() - rest.len();
        if !rest.is_empty() {
            self.bytes = bytes;
            self.bytes.drain(..used);
        }
        Ok(input)
    }
}

fn sanitize_paste(s: &str) -> String {
    let mut result = String::new();
    for c in s.chars() {
        if c.is_ascii_graphic() || matches!(c, ' ' | '\t' | '\n' | '\u{200d}') {
            result.push(c)
        } else {
            result.push_str(&display(c.encode_utf8(&mut [0; 4])));
        }
    }
    result
}
