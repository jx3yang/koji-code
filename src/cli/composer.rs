//! The conversation thread pumps input while waiting for responses. Only
//! blocking Bash needs a helper thread: move the whole surface there and join
//! before returning to the agent. No shared editor, detached reader or stdout.
use super::{
    editor::{Editor, Input},
    markdown::{self, cells, fit, paint},
    terminal::{self, Keyboard, display},
};
use koji_code::{Cancellation, Error, Result, agent::Steering};
use std::{
    io::{self, Write},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default)]
struct Frame {
    painted: usize,
    below: usize,
}
impl Frame {
    fn erase(&mut self) -> String {
        let mut s = String::new();
        if self.below > 0 {
            s = format!("\x1b[{}B", self.below);
        }
        if self.painted > 0 {
            s.push_str("\r\x1b[K");
            s.push_str(&"\x1b[A\r\x1b[K".repeat(self.painted - 1));
        }
        self.painted = 0;
        self.below = 0;
        s
    }
    fn clear(&mut self) {
        if self.painted > 0 {
            let _ = write!(io::stderr(), "{}", self.erase());
        }
    }
    fn replace(&mut self, lines: Vec<String>, below: usize, col: usize) -> String {
        let mut out = self.erase();
        self.painted = lines.len();
        self.below = below;
        out.push_str(&lines.join("\r\n"));
        if below > 0 {
            out += &format!("\x1b[{below}A");
        }
        out + &format!("\r\x1b[{}G", col + 1)
    }
}
impl Drop for Frame {
    fn drop(&mut self) {
        self.clear();
    }
}

struct Layout {
    rows: Vec<String>,
    below: usize,
    col: usize,
}
fn layout(editor: &Editor, w: usize, h: usize, live: bool, color: bool) -> Layout {
    let prefix = if w > 7 { "koji › " } else { "" };
    let mut rows = vec![paint(prefix, "36", color)];
    let mut col = cells(prefix);
    let mut cursor = None;
    for (i, g) in editor.text.grapheme_indices(true) {
        let glyph = match g {
            "\t" => "    ".into(),
            "\n" | "\r\n" => String::new(),
            _ if g.contains('\u{200d}') => display(g).replace(r"\u200d", "\u{200d}"),
            _ => display(g),
        };
        let n = cells(&glyph);
        if col + n > w && col != 0 {
            rows.push(String::new());
            col = 0;
        }
        if i == editor.cursor {
            cursor = Some((rows.len() - 1, col));
        }
        if matches!(g, "\n" | "\r\n") {
            rows.push(String::new());
            col = 0;
        } else if n > w {
            rows.last_mut().unwrap().push('…');
            col += 1;
        } else {
            rows.last_mut().unwrap().push_str(&glyph);
            col += n;
        }
    }
    let (row, col) = cursor.unwrap_or((rows.len() - 1, col));
    if live && editor.text.is_empty() {
        rows[0].push_str(&paint(
            &fit("Enter to steer · Ctrl-G pauses · Ctrl-C stops", w - col),
            "90",
            color,
        ));
    }
    let start = row.saturating_sub(h / 2).min(rows.len().saturating_sub(h));
    let end = (start + h).min(rows.len());
    Layout {
        rows: rows.drain(start..end).collect(),
        below: end - row - 1,
        col,
    }
}

#[derive(Default)]
pub struct Surface {
    pub editor: Editor,
    pub settings: Option<String>,
    pub context: Option<String>,
    keyboard: Option<Keyboard>,
    frame: Frame,
    preview: String,
    progress: Option<(String, Instant)>,
    last: Option<Instant>,
    cached: Option<((usize, usize), Layout)>,
}
impl Surface {
    pub fn read(&mut self) -> Result<Option<String>> {
        let mut keyboard = Keyboard::new()?;
        let mut data = vec![];
        let mut size = None;
        loop {
            terminal::check_interrupt()?;
            match self.editor.feed(&data, false)? {
                Input::Eof => {
                    self.frame.clear();
                    return Ok(None);
                }
                Input::Line(line) => {
                    self.frame.clear();
                    writeln!(io::stderr(), "koji › {}", display(&line))?;
                    return Ok(Some(line));
                }
                Input::More => (),
            }
            let dims = terminal::size(false);
            if !data.is_empty() || size != Some(dims) {
                size = Some(dims);
                self.cached = None;
                self.draw(dims)?;
            }
            data = keyboard.read(40)?;
        }
    }
    pub fn preview(&mut self, delta: &str) {
        self.preview.push_str(&display(delta));
        if let Some((i, _)) = self.preview.char_indices().rev().nth(1023) {
            self.preview.drain(..i);
        }
    }
    pub fn clear(&mut self) {
        self.frame.clear();
        self.preview.clear();
        self.progress = None;
        self.cached = None;
    }
    pub fn release(&mut self) {
        self.clear();
        self.keyboard = None;
    }
    pub fn before_approval(&mut self) -> Result<()> {
        // If a paste straddled the response boundary, consume its closing
        // marker with the original decoder. Never give its tail to confirm.
        let start = Instant::now();
        while self.editor.incomplete() && start.elapsed() < Duration::from_secs(5) {
            let Some(keyboard) = &mut self.keyboard else {
                break;
            };
            let bytes = keyboard.read(40)?;
            self.editor.feed(&bytes, true)?;
        }
        self.release();
        if self.editor.queue.pause || !self.editor.queue.messages.is_empty() {
            return Err(Error::Protocol(
                "Input arrived during approval handoff. No tool executed.".into(),
            ));
        }
        if self.editor.incomplete() {
            return Err(Error::Protocol(
                "Incomplete terminal paste. No tool executed.".into(),
            ));
        }
        Ok(())
    }
    pub fn start(&mut self, label: String) -> Result<()> {
        self.clear();
        if self.keyboard.is_none() {
            self.keyboard = Some(Keyboard::new()?);
        }
        self.progress = Some((label, Instant::now()));
        self.last = None;
        Ok(())
    }
    fn pump(&mut self) -> Result<()> {
        terminal::check_interrupt()?;
        if let Some(keyboard) = &mut self.keyboard {
            // Consume typeahead left by the idle reader, then drain the tty.
            self.editor.feed(&[], true)?;
            // Fail closed on a continuous flood rather than stranding join or
            // silently accepting a proposal with unread steering instructions.
            let mut drained = 0;
            loop {
                let data = keyboard.read(0)?;
                if data.is_empty() {
                    break;
                }
                drained += data.len();
                if drained > 16 * 1024 * 1024 {
                    return Err(Error::Protocol("Terminal input overflow.".into()));
                }
                self.editor.feed(&data, true)?;
                self.cached = None;
            }
        }
        if let Some((_, start)) = &self.progress
            && start.elapsed() >= Duration::from_millis(90)
            && self
                .last
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(65))
        {
            self.draw(terminal::size(false))?;
            self.last = Some(Instant::now());
        }
        Ok(())
    }
    pub fn steer(&mut self) -> Result<Steering> {
        self.pump()?;
        let queued = self.editor.drain();
        if queued.pause || !queued.messages.is_empty() {
            self.clear();
        }
        Ok(queued)
    }
    fn draw(&mut self, dims: (usize, usize)) -> Result<()> {
        let out = self.compose(dims, std::env::var_os("NO_COLOR").is_none());
        io::stderr().write_all(out.as_bytes())?;
        Ok(())
    }
    fn compose(&mut self, dims: (usize, usize), color: bool) -> String {
        let w = dims.0.saturating_sub(1).max(1);
        let h = dims.1.max(1);
        let working = self.progress.is_some();
        let status = self
            .editor
            .notice
            .clone()
            .or_else(|| {
                self.progress.as_ref().map(|(label, t)| {
                    let elapsed = t.elapsed();
                    let icon = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"
                        .chars()
                        .nth((elapsed.as_millis() / 100 % 10) as usize)
                        .unwrap();
                    let state = if self.editor.queue.pause {
                        "Pausing · ".into()
                    } else if !self.editor.queue.messages.is_empty() {
                        format!("{} queued · ", self.editor.queue.messages.len())
                    } else {
                        String::new()
                    };
                    format!("{state}{icon} {label} · {}s", elapsed.as_secs())
                })
            })
            .or_else(|| self.settings.clone())
            .map(|line| match (&self.context, &self.editor.notice) {
                (Some(context), None) if working => format!("{line} · {context}"),
                (Some(context), None) => format!("{context} · {line}"),
                _ => line,
            });
        if self.cached.as_ref().is_none_or(|(size, _)| *size != dims) {
            let height = h.saturating_sub(usize::from(status.is_some())).max(1);
            let draft = layout(&self.editor, w, height, working, color);
            self.cached = Some((dims, draft));
        }
        let (_, draft) = self.cached.as_ref().unwrap();
        let mut lines = vec![];
        if let Some(status) = status
            && h > draft.rows.len()
        {
            let count = (h - draft.rows.len() - 1).min(5).min(h / 3);
            if w > 12 && count > 0 && !self.preview.is_empty() {
                let text = markdown::render(&self.preview, (w - 4).min(110), color);
                let parts: Vec<_> = text.lines().rev().take(count).collect();
                for line in parts.into_iter().rev() {
                    lines.push(format!("  │ {line}"));
                }
            }
            lines.push(paint(&fit(&status, w), "36", color));
            if working && lines.len() + draft.rows.len() < h {
                lines.push(String::new());
            }
        }
        lines.extend(draft.rows.iter().cloned());
        self.frame.replace(lines, draft.below, draft.col)
    }
}

#[derive(Default)]
pub struct Live {
    pub surface: Surface,
    worker: Option<(mpsc::Sender<()>, thread::JoinHandle<Result<Surface>>)>,
}
impl Live {
    pub fn command(&mut self, cancel: Cancellation) -> Result<()> {
        self.surface.start("Running Bash".into())?;
        let mut surface = std::mem::take(&mut self.surface);
        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("composer".into())
            .spawn(move || {
                loop {
                    if let Err(err) = surface.pump() {
                        cancel.cancel();
                        return Err(err);
                    }
                    if cancel.is_cancelled()
                        || !matches!(
                            rx.recv_timeout(Duration::from_millis(30)),
                            Err(mpsc::RecvTimeoutError::Timeout)
                        )
                    {
                        break;
                    }
                }
                surface.clear();
                Ok(surface)
            })?;
        self.worker = Some((tx, handle));
        Ok(())
    }
    pub fn join(&mut self) -> Result<()> {
        if let Some((tx, handle)) = self.worker.take() {
            drop(tx);
            self.surface = handle.join().map_err(|_| Error::Interrupted)??;
        }
        Ok(())
    }
    pub fn finish(&mut self) -> Result<()> {
        let result = self.join();
        self.surface.release();
        result
    }
}
impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_settings_yield_to_progress_and_return() {
        let mut s = Surface {
            settings: Some("model | effort:medium".into()),
            context: Some("ctx ~100/32768".into()),
            ..Default::default()
        };
        assert!(s.compose((80, 8), false).contains("effort:medium"));
        s.progress = Some(("Thinking".into(), Instant::now()));
        let active = s.compose((80, 8), false);
        assert!(active.contains("Thinking") && active.contains("ctx ~100/32768"));
        s.frame.erase();
        s.clear();
        assert!(s.compose((80, 8), false).contains("effort:medium"));
        s.frame.erase();
    }
    #[test]
    fn wrapped_cursor_preview_and_resize() {
        let mut s = Surface::default();
        s.editor.insert("1234567你e\u{301}👩\u{200d}💻xyz");
        let draft = layout(&s.editor, 15, 7, false, false);
        assert_eq!(draft.rows, ["koji › 1234567", "你e\u{301}👩\u{200d}💻xyz"]);
        assert_eq!((draft.col, draft.below), (8, 0));
        s.editor.feed(b"\x01", false).unwrap();
        let first = s.compose((16, 7), false);
        assert!(first.ends_with("\x1b[1A\r\x1b[8G"));
        let next = s.compose((70, 7), false);
        assert!(next.starts_with("\x1b[1B\r\x1b[K"));
        s.frame.erase();
        s.clear();
        s.progress = Some(("Thinking".into(), Instant::now()));
        s.preview(&"界".repeat(3000));
        s.preview("\n**tail**\x1b[2J");
        assert_eq!(s.preview.chars().count(), 1024);
        let text = s.compose((50, 10), false);
        assert!(text.contains(r"tail\x1b[2J") && !text.contains("\x1b[2J"));
        s.frame.erase();
        s.clear();
        assert!(s.preview.is_empty());
    }
    #[test]
    fn progress_shows_steering_prompt_and_draft() {
        let mut s = Surface {
            progress: Some(("Running Bash".into(), Instant::now())),
            ..Default::default()
        };
        let frame = s.compose((80, 6), false);
        assert!(frame.contains("Running Bash") && frame.contains("Enter to steer"));
        s.frame.erase();
        s.clear();
        s.editor.insert("keep this draft");
        s.progress = Some(("Thinking".into(), Instant::now()));
        assert!(s.compose((80, 6), false).contains("keep this draft"));
        s.frame.erase();
    }
}
