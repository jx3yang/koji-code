"""A small, line-oriented Markdown dialect for terminal answers, not HTML.

Layout operates on plain text and terminal cells. Only the final painting step
adds SGR escapes, so color never changes line breaks or table alignment.
"""
from itertools import groupby, zip_longest
import re
import unicodedata


def _glyphs(text):
    """Keep combining marks and common multi-codepoint emoji on one line."""
    if text.isascii() and text.isprintable():
        for ch in text:
            yield ch, 1
        return
    i = 0
    while i < len(text):
        start = i
        ch = text[i]
        i += 1
        size = 2 if unicodedata.east_asian_width(ch) in 'WF' else 1
        if unicodedata.category(ch) in ('Mn', 'Me', 'Cf', 'Cc'):
            size = 0
        if '🇦' <= ch <= '🇿' and i < len(text) and '🇦' <= text[i] <= '🇿':
            i += 1
            size = 2
        while i < len(text):
            ch = text[i]
            if ch == '\u200d' and i + 1 < len(text):
                i += 2
            elif ch == '\ufe0f' or ch == '\u20e3':
                size = 2
                i += 1
            elif unicodedata.category(ch) in ('Mn', 'Me') or '🏻' <= ch <= '🏿':
                i += 1
            else:
                break
        yield text[start:i], size


def cells(text: str) -> int:
    """Approximate the terminal columns occupied by a single plain text line."""
    if text.isascii() and text.isprintable():
        return len(text)
    return sum(size for _, size in _glyphs(text))


_CODE = r'(?<!`)(?P<ticks>`+)(?!`)(?P<code>.+?)(?<!`)(?P=ticks)(?!`)'
_TOKEN = re.compile(
    r'\\(?P<escaped>[\\`*_{}\[\]()#+.!|>~-])|'
    + _CODE + r'|'
    r'!?\[(?P<label>[^\[\]]*)\]\((?P<url>(?:[^()\n]|\([^()\n]*\))+)\)|'
    r'<(?P<auto>https?://[^<> ]+)>|'
    # Keep path components like __init__.py and __pycache__/ literal.
    r'(?P<path>(?<!\w)_[\w-]*(?:\.\w+|/))|'
    r'(?P<marker>\*{1,3}|_{1,3}|~~)'
)
_EMPHASIS = {'**': '1', '__': '1', '*': '3', '_': '3', '***': '1;3', '___': '1;3', '~~': '9'}


class _InlineCode(str):
    """Mark whitespace that must survive wrapping, independent of color."""


def _inline(text, base=''):
    """Yield (literal, style) spans. Unpaired markers stay visible."""
    parts = []
    stack = []
    pos = 0
    for match in _TOKEN.finditer(text):
        start, end = match.span()
        if start > pos:
            parts.append((text[pos:start], ''))
        pos = end
        if match['marker']:
            mark = match[0]
            before = text[start - 1] if start else ' '
            after = text[end] if end < len(text) else ' '
            if mark.startswith('_') and (before == '/' or before.isalnum() and after.isalnum()):
                parts.append((mark, ''))
                continue
            # One run can close multiple spans, as in **bold *italic***.
            while stack and mark.startswith(stack[-1][0]) and not before.isspace():
                delimiter, opening = stack.pop()
                parts[opening] = ('', _EMPHASIS[delimiter])
                parts.append(('', ''))
                mark = mark[len(delimiter):]
            if mark:
                if not after.isspace() and len(stack) < 16:
                    stack.append((mark, len(parts)))
                parts.append((mark, ''))
        elif match['code']:
            code = match['code']
            if code.startswith(' ') and code.endswith(' ') and code.strip():
                code = code[1:-1]
            parts.append((_InlineCode(code), '33'))
        elif match['url']:
            label, url = match['label'], match['url']
            if label and label != url:
                parts.extend(_inline(label))
                parts.extend([(' (', ''), (url, '4;36'), (')', '')])
            else:
                parts.append((url, '4;36'))
        elif match['auto']:
            parts.append((match['auto'], '4;36'))
        else:
            parts.append((match['escaped'] or match['path'], ''))
    if pos < len(text):
        parts.append((text[pos:], ''))

    # Only matched delimiters become style changes. Compose nested styles.
    styles = [base]
    for literal, style in parts:
        if literal:
            yield literal, ';'.join(filter(None, (*styles, style)))
        elif style:
            styles.append(style)
        else:
            styles.pop()


def _measure(spans):
    return sum(cells(text) for text, _ in spans)


def _wrap(spans, width, literal=False):
    """Break at spaces if possible, otherwise between whole glyphs."""
    row = []
    # Break before row[cut], continuing at row[resume]. Only prose can
    # discard the spaces between them; inline code keeps every character.
    used = cut = resume = 0
    for text, style in spans:
        inline = isinstance(text, _InlineCode)
        for glyph, size in _glyphs(text):
            space = not literal and not inline and glyph == ' '
            if space:
                if not row:
                    continue
                if resume != len(row):
                    cut = len(row)
                resume = len(row) + 1
            if row and used + size > width:
                if resume:
                    yield row[:cut]
                    row = row[resume:]
                else:
                    yield row
                    row = []
                used = sum(item[2] for item in row)
                cut = resume = 0
                if space:
                    continue
            row.append((glyph, style, size))
            used += size
            if inline and glyph == ' ' and len(row) > 1:
                cut = resume = len(row)
    if row:
        yield row[:cut] if resume == len(row) else row


_FENCE = re.compile(r' {0,3}(`{3,}|~{3,})(.*)')
_HEADING = re.compile(r' {0,3}(#{1,6}) +(.+)')
_ITEM = re.compile(r'( {0,3})([-+*]|\d{1,9}[.)]) +(.*)')
_QUOTE = re.compile(r' {0,3}> ?(.*)')
_RULE = re.compile(r' {0,3}([-_*])(?: *\1){2,} *$')
_PIPE = re.compile(_CODE + r'|\\.|\|')


def _indented_end(lines, start, offset):
    """Blank lines belong to the block only between indented lines."""
    prefix = ' ' * offset
    end = start
    for i in range(start, len(lines)):
        if not lines[i].strip():
            continue
        if not lines[i].startswith(prefix):
            break
        end = i + 1
    return end


def _columns(line):
    """Split a table row, ignoring escaped pipes and pipes inside code."""
    line = line.strip()
    cuts = [m.start() for m in _PIPE.finditer(line) if m[0] == '|']
    if not cuts:
        return []
    bounds = [-1, *cuts, len(line)]
    if cuts[0] == 0:
        bounds.pop(0)
    if cuts[-1] == len(line) - 1:
        bounds.pop()
    return [line[a + 1:b].strip() for a, b in zip(bounds, bounds[1:])]


class _Renderer:
    def __init__(self, styled):
        self.styled = styled

    def paint(self, text, style='90'):
        if self.styled and style and text:
            return f'\033[{style}m{text}\033[0m'
        return text

    def draw(self, row):
        return ''.join(self.paint(''.join(item[0] for item in group), style)
                       for style, group in groupby(row, key=lambda item: item[1]))

    def table(self, rows, rules, width):
        data = [[list(_inline(value, '1' if i == 0 else '')) for value in row]
                for i, row in enumerate(rows)]
        sizes = [max(1, max(map(_measure, column))) for column in zip(*data)]
        available = width - 3 * (len(sizes) - 1)
        if sum(min(5, n) for n in sizes) > available:
            # A grid would leave too little room to read. Show labelled records.
            # Show oversized keys once, rather than reprinting an arbitrarily
            # long header for each short record on a narrow terminal.
            labels = data[0].copy()
            if len(data) > 2:
                for index, key in enumerate(data[0]):
                    if _measure(key) > 2 * width:
                        label = [(f'[{index + 1}]', '1')]
                        yield from map(self.draw, _wrap(label + [(' ', '')] + key, width))
                        labels[index] = label
            for i, row in enumerate(data[1:] or [data[0]]):
                if i or labels != data[0]:
                    yield self.paint('─' * width)
                for key, value in zip(labels, row):
                    spans = key + [(': ', '')] + value if len(data) > 1 else key
                    yield from map(self.draw, _wrap(spans, width))
            return
        # Share remaining space fairly, letting short columns keep their size.
        for count, index in enumerate(sorted(range(len(sizes)), key=sizes.__getitem__)):
            sizes[index] = min(sizes[index], available // (len(sizes) - count))
            available -= sizes[index]
        separator = ' ' + self.paint('│')
        for i, row in enumerate(data):
            columns = [_wrap(value, n) if value else [()] for value, n in zip(row, sizes)]
            for line in zip_longest(*columns, fillvalue=()):
                fields = []
                for part, rule, n in zip(line, rules, sizes):
                    pad = n - sum(item[2] for item in part)
                    left = 0
                    if rule.endswith(':'):
                        left = pad // 2 if rule.startswith(':') else pad
                    last = len(fields) == len(sizes) - 1
                    prefix = ' ' if fields else ''
                    field = prefix + ' ' * left + self.draw(part)
                    if not last:
                        field += ' ' * (pad - left)
                    fields.append('' if last and not part else field)
                yield separator.join(fields)
            if i == 0:
                yield self.paint('─┼─'.join('─' * n for n in sizes))

    def code(self, lines, language, width):
        gutter = '│ ' if width >= 4 else ''
        if language:
            prefix = '╭─ ' if width >= 5 else ''
            for row in _wrap([(language, '36')], width - len(prefix)):
                yield self.paint(prefix) + self.draw(row)
        elif gutter:
            yield self.paint('╭─')
        diff = language.lower() in ('diff', 'patch')
        for line in lines:
            style = ''
            if diff:
                style = {'+': '32', '-': '31', '@': '36'}.get(line[:1], '')
            if not line:
                yield self.paint(gutter.rstrip())
            for i, row in enumerate(_wrap([(line, style)], width - len(gutter), literal=True)):
                yield self.paint('↪ ' if i and gutter else gutter) + self.draw(row)

        if gutter:
            yield self.paint('╰─')

    def blocks(self, lines, width, depth=0):
        i = 0
        while i < len(lines):
            line = lines[i]
            i += 1
            following = lines[i] if i < len(lines) else ''
            if not line.strip():
                yield ''
            # A backtick info string cannot contain backticks: ```x``` is inline.
            elif (fence := _FENCE.fullmatch(line)) and not (fence[1][0] == '`' and '`' in fence[2]):
                marker, language = fence.groups()
                closing = re.compile(r' {0,3}' + marker[0] + '{%d,} *' % len(marker))
                start = i
                while i < len(lines) and not closing.fullmatch(lines[i]):
                    i += 1
                yield from self.code(lines[start:i], language.strip(), width)
                i += 1
            elif line.startswith('    '):
                end = _indented_end(lines, i, 4)
                yield from self.code((s[4:] for s in lines[i - 1:end]), '', width)
                i = end
            elif depth < 16 and _QUOTE.match(line):
                quoted = []
                i -= 1
                while i < len(lines) and (quote := _QUOTE.match(lines[i])):
                    quoted.append(quote[1])
                    i += 1
                prefix = '│ ' if width >= 4 else ''
                for part in self.blocks(quoted, width - len(prefix), depth + 1):
                    yield self.paint(prefix, '36') + part
            elif _RULE.fullmatch(line):
                yield self.paint('─' * width)
            elif depth < 16 and (item := _ITEM.match(line)):
                indent, marker, body = item.groups()
                marker = marker if len(marker) > 1 else '•'
                if task := re.match(r'\[([ xX])\] +(.*)', body):
                    marker = '☐' if task[1] == ' ' else '☑'
                    body = task[2]
                prefix = indent + marker + ' '
                offset = item.start(3)
                end = _indented_end(lines, i, offset)
                block = [body] + [s[offset:] for s in lines[i:end]]
                i = end
                if len(prefix) + 2 > width:
                    yield from map(self.draw, _wrap([(marker, '36')], width))
                    prefix = ''
                for j, part in enumerate(self.blocks(block, width - len(prefix), depth + 1)):
                    lead = self.paint(prefix, '36') if not j else ' ' * len(prefix)
                    yield lead + part if part or not j else ''
            elif ('|' in line and '|' in following and (rules := _columns(following))
                  and all(re.fullmatch(r':?-+:?', rule) for rule in rules)
                  and len(header := _columns(line)) == len(rules)):
                rows = [header]
                i += 1
                while i < len(lines) and len(row := _columns(lines[i])) == len(header):
                    rows.append(row)
                    i += 1
                yield from self.table(rows, rules, width)
            elif (heading := _HEADING.match(line)) or re.fullmatch(r' {0,3}(?:=+|-+) *', following):
                if heading:
                    level = len(heading[1])
                    title = heading[2].rstrip()
                    # Avoid backtracking over long runs of spaces in a heading.
                    stem = title.rstrip('#')
                    if stem.endswith(' '):
                        title = stem.rstrip()
                else:
                    level = 1 if '=' in following else 2
                    title = line.strip()
                    i += 1
                spans = list(_inline(title, '1;36'))
                yield from map(self.draw, _wrap(spans, width))
                length = min(width, _measure(spans))
                yield self.paint('═─╌'[min(level, 3) - 1] * length, '36')
            else:
                yield from map(self.draw, _wrap(_inline(line.strip()), width))


def render(text: str, width: int, styled: bool) -> str:
    """Render sanitized Markdown; the caller owns terminal detection and I/O.

    Preserve explicit line breaks. A two-cell glyph is indivisible even if the
    requested width is one. Unsupported Markdown stays ordinary text.
    """
    lines = text.expandtabs(4).splitlines()
    return '\n'.join(_Renderer(styled).blocks(lines, max(1, width)))
