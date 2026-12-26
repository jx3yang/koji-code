//! Line-oriented terminal Markdown. All control sequences come from paint,
//! never links, code fences, model text or other untrusted data.
use unicode_segmentation::UnicodeSegmentation;

pub fn paint(text: &str, style: &str, color: bool) -> String {
    if color && !style.is_empty() && !text.is_empty() {
        format!("\x1b[{style}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

// Approximate terminal widths by grapheme, not UTF-8 bytes or scalar count.
pub fn width(g: &str) -> usize {
    let Some(c) = g.chars().next() else { return 0 };
    if c.is_ascii() && g.len() == 1 {
        return 1;
    }
    if g.contains(['\u{fe0f}', '\u{20e3}'])
        || matches!(c as u32,
        0x1100..=0x115f|0x2329..=0x232a|0x2e80..=0xa4cf|0xac00..=0xd7a3|0xf900..=0xfaff|
        0xfe10..=0xfe19|0xfe30..=0xfe6f|0xff01..=0xff60|0xffe0..=0xffe6|0x1f000..=0x1faff|0x20000..=0x3fffd)
    {
        2
    } else {
        1
    }
}
pub fn cells(s: &str) -> usize {
    s.graphemes(true).map(width).sum()
}
pub fn fit(s: &str, w: usize) -> String {
    if w == 0 {
        return String::new();
    }
    let mut col = 0;
    let mut cut = 0;
    for (i, g) in s.grapheme_indices(true) {
        col += width(g);
        if col < w {
            cut = i + g.len()
        };
        if col > w {
            return format!("{}…", &s[..cut]);
        }
    }
    s.to_owned()
}

#[derive(Clone, Copy)]
struct Glyph<'a> {
    s: &'a str,
    style: &'static str,
    literal: bool,
    n: usize,
}
type Line<'a> = Vec<Glyph<'a>>;
fn push<'a>(line: &mut Line<'a>, s: &'a str, style: &'static str, literal: bool) {
    line.extend(s.graphemes(true).map(|g| Glyph {
        s: g,
        style,
        literal,
        n: width(g),
    }));
}
fn measure(line: &[Glyph]) -> usize {
    line.iter().map(|g| g.n).sum()
}
fn draw(mut row: &[Glyph], color: bool) -> String {
    let mut out = String::new();
    while let Some(first) = row.first() {
        let n = row.iter().take_while(|g| g.style == first.style).count();
        let s = row[..n].iter().map(|g| g.s).collect::<String>();
        out.push_str(&paint(&s, first.style, color));
        row = &row[n..];
    }
    out
}
fn wrap<'a, 'b>(mut line: &'a [Glyph<'b>], w: usize) -> Vec<&'a [Glyph<'b>]> {
    let mut rows = vec![];
    while !line.is_empty() {
        let (mut used, mut end, mut space) = (0, 0, 0);
        for (i, g) in line.iter().enumerate() {
            if g.s == " " && !g.literal && i > 0 {
                space = i;
            }
            used += g.n;
            if used > w && i > 0 {
                if space > 0 {
                    end = space
                };
                break;
            }
            end = i + 1;
        }
        let mut trim = end;
        while trim > 0 && line[trim - 1].s == " " && !line[trim - 1].literal {
            trim -= 1;
        }
        if trim > 0 {
            rows.push(&line[..trim]);
        }
        line = &line[end..];
        while line.first().is_some_and(|g| g.s == " " && !g.literal) {
            line = &line[1..];
        }
    }
    if rows.is_empty() {
        rows.push(line);
    }
    rows
}
fn code_span(s: &str) -> Option<(&str, usize)> {
    let len = s.bytes().take_while(|b| *b == b'`').count();
    let mut i = len;
    while let Some(j) = s[i..].find('`') {
        i += j;
        let n = s[i..].bytes().take_while(|b| *b == b'`').count();
        if n == len {
            let raw = &s[len..i];
            let body = if raw.starts_with(' ') && raw.ends_with(' ') && !raw.trim().is_empty() {
                &raw[1..raw.len() - 1]
            } else {
                raw
            };
            return Some((body, i + n));
        }
        i += n;
    }
    None
}
fn link(s: &str) -> Option<(&str, &str, usize)> {
    let start = s.find('[')? + 1;
    let end = s.find("](")?;
    if end < start {
        return None;
    }
    let mut depth = 1;
    for (i, c) in s[end + 2..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => (),
        }
        if depth == 0 {
            return Some((&s[start..end], &s[end + 2..end + 2 + i], end + 3 + i));
        }
    }
    None
}
fn inline<'a>(mut s: &'a str, base: &'static str, depth: u8) -> Line<'a> {
    let mut out = vec![];
    if depth >= 12 {
        push(&mut out, s, base, false);
        return out;
    }
    let mut prev = None;
    // Bound lookahead on malformed, delimiter-heavy input.
    let mut budget = s.len().saturating_mul(16).max(4096);
    while !s.is_empty() {
        let n = s
            .find(['\\', '`', '[', '!', '<', '_', '*', '~'])
            .unwrap_or(s.len());
        if n > 0 {
            push(&mut out, &s[..n], base, false);
            prev = s[..n].chars().next_back();
            s = &s[n..];
            continue;
        }
        let ch = s.as_bytes()[0] as char;
        let mut len = 1;
        if ch == '\\' && s.as_bytes().get(1).is_some_and(u8::is_ascii_punctuation) {
            push(&mut out, &s[1..2], base, false);
            len = 2;
        } else if ch == '`'
            && budget > 0
            && let Some((raw, n)) = code_span(s)
        {
            push(&mut out, raw, "33", true);
            len = n;
        } else if (ch == '[' || s.starts_with("!["))
            && budget > 0
            && let Some((label, target, n)) = link(s)
        {
            out.extend(inline(label, "4;36", depth + 1));
            if label != target {
                push(&mut out, " (", base, false);
                push(&mut out, target, "36", false);
                push(&mut out, ")", base, false);
            }
            len = n;
        } else if (s.starts_with("<https://") || s.starts_with("<http://"))
            && budget > 0
            && let Some(i) = s.find('>')
        {
            push(&mut out, &s[1..i], "4;36", false);
            len = i + 1;
        } else {
            let mut matched = false;
            if matches!(ch, '*' | '_' | '~' | '`') {
                len = s.bytes().take_while(|&b| b == ch as u8).count();
                let mark = &s[..len];
                let tail = &s[len..];
                if ch != '`'
                    && (ch != '~' || len == 2)
                    && len <= 3
                    && budget > 0
                    && !tail.starts_with(char::is_whitespace)
                    && !(ch == '_'
                        && prev
                            .is_some_and(|c: char| c.is_alphanumeric() || matches!(c, '/' | '\\')))
                    && let Some(mut end) = tail.find(mark)
                {
                    while tail[end + len..].starts_with(ch) {
                        end += 1;
                    }
                    let body = &tail[..end];
                    let after = &tail[end + len..];
                    if !body.is_empty()
                        && !body.ends_with(char::is_whitespace)
                        && !(ch == '_'
                            && (after.starts_with(char::is_alphanumeric)
                                || after.starts_with('/')
                                || after
                                    .strip_prefix('.')
                                    .is_some_and(|v| v.starts_with(char::is_alphanumeric))))
                    {
                        let style = match (ch, len, base) {
                            ('~', _, _) => "9",
                            (_, 3, _) | (_, 1, "1") | (_, 2, "3") => "1;3",
                            (_, 2, _) => "1",
                            _ => "3",
                        };
                        out.extend(inline(body, style, depth + 1));
                        len += end + mark.len();
                        matched = true;
                    }
                }
            }
            if !matched {
                push(&mut out, &s[..len], base, false);
                budget = budget.saturating_sub(s.len());
            }
        }
        prev = s[..len].chars().next_back();
        s = &s[len..];
    }
    out
}

fn columns(mut s: &str) -> Vec<&str> {
    s = s.trim();
    s = s.strip_prefix('|').unwrap_or(s);
    let mut result = vec![];
    let mut i = 0;
    let mut ticks = 0;
    while i < s.len() {
        match s.as_bytes()[i] {
            b'\\' => i += 2,
            b'`' => {
                let len = s[i..].bytes().take_while(|&c| c == b'`').count();
                if ticks == 0 {
                    ticks = len
                } else if ticks == len {
                    ticks = 0
                };
                i += len;
            }
            b'|' if ticks == 0 => {
                result.push(s[..i].trim());
                s = &s[i + 1..];
                i = 0;
            }
            _ => i += 1,
        }
    }
    if !s.is_empty() {
        result.push(s.trim());
    }
    result
}
struct Renderer {
    color: bool,
    rows: Vec<String>,
}
impl Renderer {
    fn lines(&mut self, line: &[Glyph], w: usize) {
        self.rows
            .extend(wrap(line, w).iter().map(|row| draw(row, self.color)));
    }
    fn table(&mut self, rows: Vec<Vec<&str>>, rules: &[&str], w: usize) {
        let data: Vec<Vec<_>> = rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                row.iter()
                    .map(|s| inline(s, if i == 0 { "1" } else { "" }, 0))
                    .collect()
            })
            .collect();
        let mut sizes: Vec<_> = (0..rules.len())
            .map(|i| data.iter().map(|r| measure(&r[i])).max().unwrap().max(1))
            .collect();
        let mut available = w.saturating_sub(3 * (sizes.len() - 1));
        if sizes.iter().map(|&n| n.min(5)).sum::<usize>() > available {
            let labels: Vec<_> = (1..=sizes.len()).map(|i| format!("[{i}]")).collect();
            let mut keys = data[0].clone();
            let mut sep = false;
            for (i, key) in keys.iter_mut().enumerate() {
                if data.len() > 2 && measure(key) > 2 * w {
                    let label = inline(&labels[i], "1", 0);
                    let mut full = label.clone();
                    push(&mut full, " ", "", false);
                    full.append(key);
                    self.lines(&full, w);
                    *key = label;
                    sep = true;
                }
            }
            for row in &data[usize::from(data.len() > 1)..] {
                if sep {
                    self.rows.push("─".repeat(w));
                }
                sep = true;
                for (key, cell) in keys.iter().zip(row) {
                    let mut pair = key.clone();
                    if data.len() > 1 {
                        push(&mut pair, ": ", "", false);
                        pair.extend(cell);
                    }
                    self.lines(&pair, w);
                }
            }
            return;
        }
        let mut order: Vec<_> = (0..sizes.len()).collect();
        order.sort_by_key(|&i| sizes[i]);
        for (n, i) in order.into_iter().enumerate() {
            sizes[i] = sizes[i].min(available / (sizes.len() - n));
            available -= sizes[i];
        }
        for (n, row) in data.iter().enumerate() {
            let parts: Vec<_> = row
                .iter()
                .zip(&sizes)
                .map(|(cell, &width)| wrap(cell, width))
                .collect();
            for j in 0..parts.iter().map(Vec::len).max().unwrap() {
                let mut text = String::new();
                for (i, lines) in parts.iter().enumerate() {
                    let part = lines.get(j).copied().unwrap_or_default();
                    let rule = rules[i];
                    let pad = sizes[i].saturating_sub(measure(part));
                    let left = if !rule.ends_with(':') {
                        0
                    } else if rule.starts_with(':') {
                        pad / 2
                    } else {
                        pad
                    };
                    if i > 0 {
                        text.push_str(" │");
                        if i + 1 == sizes.len() && part.is_empty() {
                            break;
                        }
                        text.push(' ');
                    }
                    text.push_str(&" ".repeat(left));
                    text.push_str(&draw(part, self.color));
                    if i + 1 < sizes.len() {
                        text.push_str(&" ".repeat(pad - left));
                    }
                }
                self.rows.push(text);
            }
            if n == 0 {
                self.rows.push(
                    sizes
                        .iter()
                        .map(|&n| "─".repeat(n))
                        .collect::<Vec<_>>()
                        .join("─┼─"),
                );
            }
        }
    }
    fn code(&mut self, lines: &[&str], lang: &str, w: usize) {
        let gutter = if w >= 4 { "│ " } else { "" };
        if !lang.is_empty() {
            let prefix = if w >= 5 { "╭─ " } else { "" };
            let mut label = vec![];
            push(&mut label, lang, "36", false);
            for row in wrap(&label, w - cells(prefix)) {
                self.rows.push(format!("{prefix}{}", draw(row, self.color)));
            }
        } else if w >= 4 {
            self.rows.push("╭─".into());
        }
        let diff = lang.eq_ignore_ascii_case("diff") || lang.eq_ignore_ascii_case("patch");
        for line in lines {
            let style = match (diff, line.as_bytes().first()) {
                (true, Some(b'-')) => "31",
                (true, Some(b'+')) => "32",
                (true, Some(b'@')) => "36",
                _ => "",
            };
            let mut raw = vec![];
            push(&mut raw, line, style, true);
            for (j, row) in wrap(&raw, w - cells(gutter)).iter().enumerate() {
                let prefix = if row.is_empty() {
                    gutter.trim_end()
                } else if j > 0 && w >= 4 {
                    "↪ "
                } else {
                    gutter
                };
                self.rows.push(format!("{prefix}{}", draw(row, self.color)));
            }
        }
        if w >= 4 {
            self.rows.push("╰─".into());
        }
    }
    fn nested(&mut self, block: &[&str], w: usize, depth: u8, prefix: &str, quote: bool) {
        let start = self.rows.len();
        let n = cells(prefix);
        self.blocks(block, w - n, depth + 1);
        for (i, row) in self.rows[start..].iter_mut().enumerate() {
            if quote || i == 0 {
                row.insert_str(0, &paint(prefix, "36", self.color))
            } else if !row.is_empty() {
                row.insert_str(0, &" ".repeat(n))
            }
        }
    }
    fn blocks(&mut self, lines: &[&str], w: usize, depth: u8) {
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            i += 1;
            let next = lines.get(i).copied().unwrap_or("");
            let s = line.trim();
            if s.is_empty() {
                self.rows.push(String::new());
                continue;
            }
            if let Some(code) = line.strip_prefix("    ") {
                let mut block = vec![code];
                indented(lines, &mut i, 4, &mut block);
                self.code(&block, "", w);
                continue;
            }
            let c = s.as_bytes()[0];
            let count = s.bytes().take_while(|&b| b == c).count();
            if matches!(c, b'`' | b'~') && count >= 3 && (c != b'`' || !s[count..].contains('`')) {
                let start = i;
                while i < lines.len()
                    && (lines[i].starts_with("    ")
                        || lines[i].trim().len() < count
                        || !lines[i].trim().bytes().all(|b| b == c))
                {
                    i += 1;
                }
                self.code(&lines[start..i], s[count..].trim(), w);
                i += 1;
                continue;
            }
            if depth < 16 && s.starts_with('>') {
                let mut block = vec![];
                i -= 1;
                while i < lines.len()
                    && !lines[i].starts_with("    ")
                    && let Some(q) = lines[i].trim_start().strip_prefix('>')
                {
                    block.push(q.strip_prefix(' ').unwrap_or(q));
                    i += 1;
                }
                self.nested(&block, w, depth, if w >= 4 { "│ " } else { "" }, true);
                continue;
            }
            if matches!(c, b'-' | b'_' | b'*')
                && s.bytes().all(|b| b == b' ' || b == c)
                && s.bytes().filter(|&b| b == c).count() >= 3
            {
                self.rows.push(paint(&"─".repeat(w), "90", self.color));
                continue;
            }
            if depth < 16
                && let Some((mark, body)) = line.trim_start().split_once(' ')
                && (matches!(mark, "-" | "+" | "*")
                    || mark.strip_suffix(['.', ')']).is_some_and(|v| {
                        !v.is_empty() && v.len() <= 9 && v.bytes().all(|b| b.is_ascii_digit())
                    }))
            {
                let mut marker = if mark.len() == 1 { "•" } else { mark };
                let mut body = body.trim_start();
                let offset = line.len() - body.len();
                if body.starts_with("[ ] ") || body.starts_with("[x] ") || body.starts_with("[X] ")
                {
                    marker = if body.starts_with("[ ]") {
                        "☐"
                    } else {
                        "☑"
                    };
                    body = body[4..].trim_start();
                }
                let mut prefix = format!(
                    "{}{marker} ",
                    " ".repeat(line.len() - line.trim_start().len())
                );
                if cells(&prefix) + 2 > w {
                    self.lines(&inline(marker, "36", 0), w);
                    prefix.clear();
                }
                let mut block = vec![body];
                indented(lines, &mut i, offset, &mut block);
                self.nested(&block, w, depth, &prefix, false);
                continue;
            }
            if s.contains('|') && next.contains('|') {
                let rules = columns(next);
                let header = columns(s);
                if !rules.is_empty()
                    && header.len() == rules.len()
                    && rules.iter().all(|s| {
                        let r = s.trim_matches(':');
                        !r.is_empty() && r.bytes().all(|b| b == b'-')
                    })
                {
                    i += 1;
                    let mut rows = vec![header];
                    while i < lines.len() && lines[i].contains('|') {
                        let row = columns(lines[i]);
                        if row.len() != rules.len() {
                            break;
                        }
                        rows.push(row);
                        i += 1;
                    }
                    self.table(rows, &rules, w);
                    continue;
                }
            }
            let heading = if c == b'#' && count <= 6 && s[count..].starts_with(' ') {
                let title = s[count..].trim();
                let stem = title.trim_end_matches('#');
                Some((
                    count,
                    if stem.ends_with(' ') {
                        stem.trim_end()
                    } else {
                        title
                    },
                ))
            } else if !next.trim().is_empty()
                && !next.starts_with("    ")
                && (next.trim().bytes().all(|b| b == b'-')
                    || next.trim().bytes().all(|b| b == b'='))
            {
                i += 1;
                Some((if next.contains('=') { 1 } else { 2 }, s))
            } else {
                None
            };
            if let Some((level, title)) = heading {
                let spans = inline(title, "1;36", 0);
                self.lines(&spans, w);
                let rule = ["═", "─", "╌"][level.min(3) - 1].repeat(w.min(measure(&spans)));
                self.rows.push(paint(&rule, "36", self.color));
            } else {
                self.lines(&inline(s, "", 0), w);
            }
        }
    }
}
fn indented<'a>(lines: &[&'a str], i: &mut usize, n: usize, block: &mut Vec<&'a str>) {
    let mut end = *i;
    for (j, &line) in lines[*i..].iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        if line.len() - line.trim_start_matches(' ').len() < n {
            break;
        }
        end = *i + j + 1;
    }
    block.extend(lines[*i..end].iter().map(|s| s.get(n..).unwrap_or("")));
    *i = end;
}
pub fn answer(text: &str, w: usize, color: bool) -> String {
    let mut expanded = String::with_capacity(text.len());
    let mut column = 0;
    for c in text.chars() {
        if c == '\t' {
            let pad = 4 - column % 4;
            expanded.push_str(&"    "[..pad]);
            column += pad;
        } else {
            expanded.push(c);
            column = if c == '\n' { 0 } else { column + 1 };
        }
    }
    render(&super::display(&expanded), w, color)
}

pub fn render(text: &str, w: usize, color: bool) -> String {
    let mut renderer = Renderer {
        color,
        rows: vec![],
    };
    renderer.blocks(&text.lines().collect::<Vec<_>>(), w.max(1), 0);
    renderer.rows.join("\n")
}
