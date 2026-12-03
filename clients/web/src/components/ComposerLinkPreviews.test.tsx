import { render } from '@testing-library/preact'
import { describe, expect, it } from 'vitest'
import type { ComposerPreviewCard } from '../composer-link-previews'
import { ComposerLinkPreviews } from './ComposerLinkPreviews'

const ready: ComposerPreviewCard['state'] = {
  status: 'ready',
  result: {
    title: 'An article',
    description: null,
    siteName: null,
    image: null,
    imageLost: false,
  },
}

const card = (
  host: string,
  state: ComposerPreviewCard['state'],
): ComposerPreviewCard => ({
  identity: `https://${host}/`,
  matchedUrl: `https://${host}/`,
  hostname: host,
  state,
  canAskHomeserver: false,
})

const strip = (cards: ComposerPreviewCard[]) => (
  <ComposerLinkPreviews
    cards={cards}
    onDiscard={() => {}}
    onAskHomeserver={() => {}}
  />
)

describe('ComposerLinkPreviews', () => {
  it('flashes only a card it watched turn ready, not one ready when it appeared', () => {
    // A draft restored on remount (room switch, thread open): already ready.
    const { container, rerender } = render(
      strip([card('a.example.org', ready)]),
    )
    const item = (host: string) =>
      [...container.querySelectorAll('li')].find((li) =>
        li.textContent?.includes(host),
      )!
    expect(item('a.example.org').dataset.state).toBe('ready')
    expect(item('a.example.org').hasAttribute('data-turned-ready')).toBe(false)

    const loading = card('b.example.org', {
      status: 'loading',
      source: 'device',
    })
    rerender(strip([card('a.example.org', ready), loading]))
    expect(item('b.example.org').hasAttribute('data-turned-ready')).toBe(false)

    rerender(
      strip([card('a.example.org', ready), card('b.example.org', ready)]),
    )
    expect(item('b.example.org').hasAttribute('data-turned-ready')).toBe(true)
    expect(item('a.example.org').hasAttribute('data-turned-ready')).toBe(false)

    // A later render (more typing) keeps the mark, so the flash is not cut.
    rerender(
      strip([card('a.example.org', ready), card('b.example.org', ready)]),
    )
    expect(item('b.example.org').hasAttribute('data-turned-ready')).toBe(true)

    // Removed and pasted again from the cache: ready on arrival, no flash.
    rerender(strip([card('a.example.org', ready)]))
    rerender(
      strip([card('a.example.org', ready), card('b.example.org', ready)]),
    )
    expect(item('b.example.org').hasAttribute('data-turned-ready')).toBe(false)
  })
})
