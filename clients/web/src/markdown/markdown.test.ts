import { describe, expect, it } from 'vitest'
import {
  markdownCodeRanges,
  markdownToHtmlIfFormatted,
  markdownToPlainText,
} from './markdown'

describe('markdownToHtmlIfFormatted', () => {
  it('returns null for plain prose (TUI parity)', () => {
    expect(markdownToHtmlIfFormatted('hello world')).toBeNull()
    expect(markdownToHtmlIfFormatted('line one\nline two')).toBeNull()
    // Multiple paragraphs are still plain prose.
    expect(markdownToHtmlIfFormatted('para one\n\npara two')).toBeNull()
    // Escaped markdown reads as plain text.
    expect(markdownToHtmlIfFormatted('not \\*bold\\*')).toBeNull()
  })

  it('converts emphasis, code, links, and headings', () => {
    expect(markdownToHtmlIfFormatted('**bold** and _italic_')).toBe(
      '<p><strong>bold</strong> and <em>italic</em></p>',
    )
    expect(markdownToHtmlIfFormatted('`code`')).toBe('<p><code>code</code></p>')
    expect(markdownToHtmlIfFormatted('[x](https://example.org)')).toBe(
      '<p><a href="https://example.org">x</a></p>',
    )
    expect(markdownToHtmlIfFormatted('# heading')).toBe('<h1>heading</h1>')
  })

  it('preserves line breaks around links and other inline formatting', () => {
    expect(
      markdownToHtmlIfFormatted('First line\nSecond line\nhttps://example.org'),
    ).toBe(
      '<p>First line<br>Second line<br><a href="https://example.org">https://example.org</a></p>',
    )
    expect(markdownToHtmlIfFormatted('**First line**\nSecond line')).toBe(
      '<p><strong>First line</strong><br>Second line</p>',
    )
  })

  it('renders single line breaks in list items and block quotes', () => {
    expect(markdownToHtmlIfFormatted('- a\n  b\n- c')).toBe(
      '<ul>\n<li>a<br>b</li>\n<li>c</li>\n</ul>',
    )
    expect(markdownToHtmlIfFormatted('> a\n> b')).toBe(
      '<blockquote>\n<p>a<br>b</p>\n</blockquote>',
    )
  })

  it('keeps literal newlines in fenced code blocks', () => {
    const fenced = markdownToHtmlIfFormatted(
      '```rust\nfn main() {\n    // code\n}\n```',
    )
    expect(fenced).toBe(
      '<pre><code class="language-rust">fn main() {\n    // code\n}\n</code></pre>',
    )
  })

  it('converts GFM strikethrough and tables', () => {
    expect(markdownToHtmlIfFormatted('~~gone~~')).toContain('<del>gone</del>')
    expect(
      markdownToHtmlIfFormatted('| a | b |\n| - | - |\n| 1 | 2 |'),
    ).toContain('<table>')
  })

  it('escapes raw inline HTML instead of passing it through', () => {
    const out = markdownToHtmlIfFormatted('**x** <script>alert(1)</script>')
    expect(out).not.toContain('<script>')
    expect(out).toContain('&lt;script&gt;')
  })

  it('never emits an active URI scheme in an outgoing href (WCR-15)', () => {
    const out = markdownToHtmlIfFormatted('[click](javascript:alert(1))')
    expect(out).not.toContain('javascript:')
    expect(out).toContain('click')

    // Ordinary links survive the outgoing sanitize untouched.
    expect(markdownToHtmlIfFormatted('[ok](https://example.org)')).toContain(
      'href="https://example.org"',
    )
  })
})

describe('markdownToPlainText', () => {
  it('strips Markdown syntax for one-line display', () => {
    expect(
      markdownToPlainText(
        '**bold** and _italic_ with [a link](https://e.test)',
      ),
    ).toBe('bold and italic with a link')
    expect(markdownToPlainText('- one\n- two')).toBe('one two')
    expect(markdownToPlainText('`code` and ~~gone~~')).toBe('code and gone')
  })

  it('keeps raw HTML-looking prose as text', () => {
    expect(markdownToPlainText('**x** <script>alert(1)</script>')).toBe(
      'x <script>alert(1)</script>',
    )
  })

  it('uses a space for each rendered line break', () => {
    expect(markdownToPlainText('first\nsecond  \nthird')).toBe(
      'first second third',
    )
  })
})

describe('markdownCodeRanges', () => {
  it('finds code spans and fenced and indented blocks, in order', () => {
    const text = 'a `b` c\n\n```\nd\n```\n\n    e\n\n`f`'
    const ranges = markdownCodeRanges(text)
    expect(ranges.map(({ start, end }) => text.slice(start, end))).toEqual([
      '`b`',
      '```\nd\n```',
      '    e',
      '`f`',
    ])
  })
  it('finds none in prose', () => {
    expect(markdownCodeRanges('plain https://a.org text')).toEqual([])
  })
  it.each([
    ['a quote', '> ```\n> Https://x.org\n> ```', '```\n> Https://x.org\n> ```'],
    [
      'a list item',
      '- item\n\n  ```\n  Https://x.org\n  ```',
      '```\n  Https://x.org\n  ```',
    ],
    [
      'a quote in a list item',
      '1. a\n   > ```\n   > Https://x.org\n   > ```',
      '```\n   > Https://x.org\n   > ```',
    ],
    ['a quote, as a span', '> `Https://x.org`', '`Https://x.org`'],
  ])('finds a block inside %s', (_, text, code) => {
    const ranges = markdownCodeRanges(text)
    expect(ranges.map(({ start, end }) => text.slice(start, end))).toEqual([
      code,
    ])
  })
})
