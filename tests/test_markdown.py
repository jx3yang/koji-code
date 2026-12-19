import re
import unittest

from koji.markdown import cells, render


SGR = re.compile(r'\x1b\[[0-9;]+m')


class MarkdownTests(unittest.TestCase):
    def layout(self, source, width=80):
        plain = render(source, width, False)
        styled = render(source, width, True)
        self.assertNotIn('\x1b', plain)
        self.assertEqual(SGR.sub('', styled), plain)
        for line in plain.splitlines():
            self.assertLessEqual(cells(line), width, repr(line))
        for line in styled.splitlines():
            codes = SGR.findall(line)
            if codes:
                self.assertEqual(codes[-1], '\x1b[0m')
        return plain

    def test_heading_list_and_quote(self):
        text = ('## Quick **start**\n\n- Run `make test` and check it\n'
                '  - [x] green\n  - [ ] retry\n10. One two three four\n\n> **Note**: be safe')
        self.assertEqual(self.layout(text, 18),
                         'Quick start\n───────────\n\n• Run make test\n  and check it\n'
                         '  ☑ green\n  ☐ retry\n10. One two three\n    four\n\n│ Note: be safe')

    def test_heading_levels_rules_and_blank_lines(self):
        self.assertEqual(self.layout('# 測試 #\n\nTiny\n---\n### Sub\n\n* * *\n', 8),
                         '測試\n════\n\nTiny\n────\nSub\n╌╌╌\n\n────────')
        self.assertEqual(self.layout(''), '')
        self.assertEqual(self.layout('one  \ntwo\n\nthree'), 'one\ntwo\n\nthree')

    def test_heading_spacing_and_literal_hashes(self):
        self.assertEqual(self.layout('## C#   ##   '), 'C#\n──')
        self.assertEqual(self.layout('# x' + ' ' * 6000 + 'y', 12), 'x\ny\n════════════')

    def test_nested_blocks(self):
        text = '> 1. Alpha beta gamma\n>    two\n>    - nested\n> > `ok`'
        self.assertEqual(self.layout(text, 13),
                         '│ 1. Alpha\n│    beta\n│    gamma\n│    two\n│    • nested\n│ │ ok')

    def test_blank_lines_inside_and_around_nested_code(self):
        source = ('1. Run\n\n   ```py\n   def f():\n\n       return 1\n   ```\n\n'
                  '- **After**\n## Done')
        self.assertEqual(self.layout(source),
                         '1. Run\n\n   ╭─ py\n   │ def f():\n   │\n   │     return 1\n'
                         '   ╰─\n\n• After\nDone\n────')
        self.assertEqual(self.layout('    one\n \n    two\n\nend'),
                         '╭─\n│ one\n│\n│ two\n╰─\n\nend')
        self.assertEqual(self.layout('- outer\n\n  - inner\n\nnext'),
                         '• outer\n\n  • inner\n\nnext')

    def test_inline_syntax_and_literal_delimiters(self):
        text = r'**a *b***, _c_, ~~d~~, __e__, `` `x` ``, `**raw**` and \*lit\*'
        self.assertEqual(self.layout(text), 'a b, c, d, e, `x`, **raw** and *lit*')
        self.assertEqual(self.layout('snake_case_name 2 * 3 * 4 -- **open `unfinished'),
                         'snake_case_name 2 * 3 * 4 -- **open `unfinished')
        self.assertIn('\x1b[1;3mb\x1b[0m', render(text, 80, True))

    def test_underscores_in_paths_are_not_emphasis(self):
        for name in ('src/__init__.py', '__main__.py:42', '__pycache__/',
                     '_config.yml', 'src/_private and src/_utils'):
            with self.subTest(name=name):
                self.assertEqual(self.layout(f'**Check {name}** and _run_.'),
                                 f'Check {name} and run.')

    def test_links_are_visible_not_terminal_actions(self):
        text = '[**docs**](https://example.org/a_(b)) and [file](src/a.py:12)'
        self.assertEqual(self.layout(text), 'docs (https://example.org/a_(b)) and file (src/a.py:12)')
        self.assertEqual(self.layout('[same](same) <https://example.org>'), 'same https://example.org')
        self.assertEqual(self.layout('![preview](img.png)'), 'preview (img.png)')
        self.assertEqual(self.layout('[missing](target'), '[missing](target')

    def test_fences_and_indentation_are_literal(self):
        text = '~~~~python\n  a **b**\n\n# test\n~~~\n~~~~\nthen `ok`'
        self.assertEqual(self.layout(text),
                         '╭─ python\n│   a **b**\n│\n│ # test\n│ ~~~\n╰─\nthen ok')
        self.assertEqual(self.layout('    # **literal**'), '╭─\n│ # **literal**\n╰─')
        self.assertEqual(self.layout('```\n*still open*'), '╭─\n│ *still open*\n╰─')

    def test_single_line_backticks_do_not_swallow_the_next_block(self):
        self.assertEqual(self.layout('```**raw**```\n## Done'), '**raw**\nDone\n────')
        self.assertEqual(self.layout('````a ``` b````\n- **ok**'), 'a ``` b\n• ok')

    def test_wrapped_code_is_lossless_and_diff_is_colored(self):
        code = '  echo "**foo**"   測試  '
        lines = self.layout(f'```sh\n{code}\n```', 8).splitlines()
        self.assertTrue(lines[1].startswith('│ '))
        self.assertTrue(all(line.startswith('↪ ') for line in lines[2:-1]))
        self.assertEqual(''.join(line[2:] for line in lines[1:-1]), code)
        diff = render('```diff\n-old\n+new\n```', 20, True)
        self.assertIn('\x1b[31m-old\x1b[0m', diff)
        self.assertIn('\x1b[32m+new\x1b[0m', diff)

    def test_inline_code_keeps_spaces_when_wrapped(self):
        command = 'echo "a   b" --flag 界'
        for width in range(2, 25):
            with self.subTest(width=width):
                lines = self.layout(f'**`{command}`**', width).splitlines()
                self.assertEqual(''.join(lines), command)
        table = '|X|Command|\n|-|-|\n|a|`git diff --cached`|'
        self.assertEqual(self.layout(table, 14).splitlines()[2:],
                         ['a │ git diff ', '  │ --cached'])

    def test_table_alignment_with_wide_glyphs_and_pipes(self):
        table = 'Name | Qty | Unit\n:---|---:|:---:\n茶 | 9 | 円\n`a|b` | 10 | x'
        self.assertEqual(self.layout(table, 30),
                         'Name │ Qty │ Unit\n─────┼─────┼─────\n茶   │   9 │  円\na|b  │  10 │  x')
        self.assertEqual(self.layout(table, 12),
                         'Name: 茶\nQty: 9\nUnit: 円\n────────────\nName: a|b\nQty: 10\nUnit: x')
        self.assertEqual(self.layout('| A | B |\n| --- | --- |\n| a\\|b | c |'),
                         'A   │ B\n────┼──\na|b │ c')

    def test_long_table_labels_do_not_repeat_for_every_record(self):
        table = 'x' * 400 + '|value\n---|---\n' + 'a|b\n' * 400
        out = self.layout(table, 8)
        self.assertEqual(out.count('x'), 400)
        self.assertEqual(out.count('[1]: a'), 400)
        self.assertEqual(out.count('value: b'), 400)

    def test_table_wrap_and_false_positives(self):
        self.assertEqual(self.layout('| a | b |\n|---|---|\n| | |\n| 1 | 2 |', 10),
                         'a │ b\n──┼──\n  │\n1 │ 2')
        self.assertEqual(self.layout('a | b\n---|---\nlongword | c', 9),
                         'a     │ b\n──────┼──\nlongw │ c\nord   │')
        self.assertEqual(self.layout('a|**word  word**\n-|:-\ny|z', 10),
                         'a │ word\n  │ word\n──┼───────\ny │ z')
        self.assertEqual(self.layout('ls | head\nnext | line'), 'ls | head\nnext | line')

    def test_cells_and_cluster_breaks(self):
        self.assertEqual(cells(''), 0)
        self.assertEqual(cells('abc測試e\u0301'), 8)
        for glyph in ('🌱', '❤️', '🇺🇸', '👍🏽', '👩\u200d💻', '1️⃣'):
            with self.subTest(glyph=glyph):
                self.assertEqual(cells(glyph), 2)
                self.assertEqual(self.layout('x' + glyph + 'e\u0301', 2), 'x\n' + glyph + '\ne\u0301')

    def test_width_sweep(self):
        text = ('# **Header**\n\n> - [x] `file/name` 説明\n\n'
                '| **Component** | Notes |\n| --- | --- |\n| x | **long** name |\n\n'
                '```bash\necho 🌱\n```\n[docs](https://example.org/reallylong)')
        for width in range(2, 50):
            with self.subTest(width=width):
                self.layout(text, width)
        self.assertEqual(render('abc', 0, False), 'a\nb\nc')
        self.assertEqual(render('測', 1, False), '測')
