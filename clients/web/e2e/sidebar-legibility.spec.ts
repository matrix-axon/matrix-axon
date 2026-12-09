import { expect, test, type Page } from '@playwright/test'
import {
  ROOM_URL,
  active,
  expectLive,
  expectRoomListReady,
  signIn,
} from './helpers'

/**
 * The sidebar has to stay readable on the screens people actually use.
 *
 * The bug this guards against was invisible for two reasons. It needed a second
 * account — that is what puts a user id in the row and starves the name of
 * width — and it clipped the name *without* an ellipsis, so nothing in the DOM
 * said the text had been lost. Both are now asserted directly.
 *
 * Viewport sizes are CSS pixels, which is the only thing layout sees. Windows
 * display scaling and browser zoom change the device-pixel ratio and the number
 * of CSS pixels respectively; neither adds an axis worth testing beyond the
 * sizes below, and `deviceScaleFactor` cannot affect layout at all.
 */

/** Typical laptop widths, plus 1920x1200 at Windows' 125% scaling. */
const VIEWPORTS = [
  { name: '1280x720', width: 1280, height: 720 },
  { name: '1366x768', width: 1366, height: 768 },
  { name: '1536x864 (1920x1080 @125%)', width: 1536, height: 864 },
]

/** The narrowest a room name may be and still be worth reading. */
const MIN_NAME_PX = 8 * 16

/** WCAG relative-luminance contrast ratio between two `rgb(...)` colors. */
function contrast(a: string, b: string): number {
  const luminance = (color: string) => {
    const [r, g, b2] = color.match(/\d+/g)!.slice(0, 3).map(Number)
    const channel = (v: number) => {
      const s = v / 255
      return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4
    }
    return 0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b2)
  }
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x)
  return (hi + 0.05) / (lo + 0.05)
}

async function openRooms(page: Page): Promise<void> {
  await signIn(page)
  await page.goto('/')
  await page.locator('a.room-link').first().waitFor()
}

for (const viewport of VIEWPORTS) {
  test(`room names are legible at ${viewport.name}`, async ({ page }) => {
    await page.setViewportSize(viewport)
    await openRooms(page)

    const names = await page.evaluate(() =>
      [...document.querySelectorAll<HTMLElement>('.room-name')].map((el) => ({
        text: el.textContent ?? '',
        width: el.clientWidth,
      })),
    )

    expect(names.length).toBeGreaterThan(2) // fixture has multiple accounts
    for (const name of names) {
      expect(name.text.length, 'every row names its room').toBeGreaterThan(0)
      expect(
        name.width,
        `"${name.text}" is only ${name.width}px wide`,
      ).toBeGreaterThanOrEqual(MIN_NAME_PX)
    }
  })

  test(`nothing in the sidebar is clipped without an ellipsis at ${viewport.name}`, async ({
    page,
  }) => {
    await page.setViewportSize(viewport)
    await openRooms(page)

    // Overflowing is fine — silently swallowing the overflow is not. Anything
    // wider than its box must say so with an ellipsis.
    const clipped = await page.evaluate(() =>
      [...document.querySelectorAll<HTMLElement>('.sidebar *')]
        .filter((el) => el.offsetParent !== null)
        .filter((el) => el.scrollWidth > el.clientWidth + 1)
        .filter((el) => getComputedStyle(el).textOverflow !== 'ellipsis')
        .map((el) => ({
          selector: `${el.tagName.toLowerCase()}.${el.className}`,
          text: (el.textContent ?? '').slice(0, 40),
          clientWidth: el.clientWidth,
          scrollWidth: el.scrollWidth,
        })),
    )

    expect(clipped, 'elements clipped with no ellipsis').toEqual([])
  })
}

/**
 * The room list drops its right padding on wide layouts and lets the scrollbar
 * gutter stand in for it. Overlay scrollbars (iPadOS, macOS, headless
 * browsers) reserve no gutter, so the filter box and every other control ran
 * flush against the divider. 360px is the narrowest sidebar the user can pick,
 * where the controls fill the pane.
 */
test('the room list controls keep a gap from the pane divider', async ({
  page,
}) => {
  await page.setViewportSize(VIEWPORTS[2])
  await page.addInitScript(() =>
    localStorage.setItem(
      'axon.settings',
      JSON.stringify({ version: 1, sidebarWidth: 360 }),
    ),
  )
  await openRooms(page)

  const gaps = await page.evaluate(() => {
    const divider = document
      .querySelector<HTMLElement>('#room-sidebar')!
      .getBoundingClientRect().right
    return [
      '.name-filter',
      '.room-controls .account-select select',
      '.room-controls .room-control-row',
      '.room-list-pane a.room-link',
    ].map((selector) => {
      const el = document.querySelector<HTMLElement>(selector)!
      return { selector, gap: divider - el.getBoundingClientRect().right }
    })
  })

  for (const { selector, gap } of gaps) {
    expect(
      gap,
      `${selector} is ${gap}px from the divider`,
    ).toBeGreaterThanOrEqual(6)
  }
})

test('a long room name ellipsizes rather than starving the badges', async ({
  page,
}) => {
  await page.setViewportSize(VIEWPORTS[2])
  await openRooms(page)

  const long = page
    .locator('.room-row', { hasText: 'A Room With A Name Far Too Long' })
    .locator('.room-name')
  await expect(long).toBeVisible()

  const box = await long.evaluate((el) => ({
    clientWidth: el.clientWidth,
    scrollWidth: el.scrollWidth,
    ellipsis: getComputedStyle(el).textOverflow,
  }))
  expect(box.scrollWidth).toBeGreaterThan(box.clientWidth) // it really is long
  expect(box.ellipsis).toBe('ellipsis')
  expect(box.clientWidth).toBeGreaterThanOrEqual(MIN_NAME_PX)
})

test('the unnamed room falls back to its room id, ellipsized', async ({
  page,
}) => {
  await page.setViewportSize(VIEWPORTS[2])
  await openRooms(page)

  const fallback = page.locator('.room-name', {
    hasText: '!vQZGkFhTnLxWpRdCmYbA',
  })
  await expect(fallback).toBeVisible()
  expect(
    await fallback.evaluate((el) => el.clientWidth),
  ).toBeGreaterThanOrEqual(MIN_NAME_PX)
})

test('the account label shortens to its localpart', async ({ page }) => {
  await page.setViewportSize(VIEWPORTS[2])
  await openRooms(page)

  // Rows carry `@me`, not `@me:hs` — the two localparts here are unambiguous.
  const metas = await page
    .locator('.room-title-meta, .room-meta')
    .evaluateAll((els) => els.map((el) => el.textContent ?? ''))
  expect(metas.some((m) => m.includes('@me ·'))).toBe(true)
  expect(metas.some((m) => m.includes('@other ·'))).toBe(true)
  expect(metas.some((m) => m.includes(':hs'))).toBe(false)

  // The dropdown still disambiguates with full ids.
  const options = await page
    .getByLabel('Account')
    .locator('option')
    .evaluateAll((els) => els.map((el) => el.textContent ?? ''))
  expect(options).toContain('@me:hs')
  expect(options).toContain('@other:hs')
})

/**
 * The open room has to be findable at a glance. Hover is `--bg-raised`, a
 * neutral lightness shift, and the selected tint sits at almost the same
 * luminance (~1.1:1) — it differs in *hue*. So the accent bar and the semibold
 * name are load-bearing, not decoration: hue alone would fail a color-blind
 * user. These assert all three cues, in both themes.
 */
for (const theme of ['light', 'dark'] as const) {
  test(`the open room is marked with an accent, a bar and weight (${theme})`, async ({
    page,
  }) => {
    await signIn(page)
    await page.setViewportSize(VIEWPORTS[2])
    await page.goto(ROOM_URL)
    await page.evaluate(
      (t) => document.documentElement.setAttribute('data-theme', t),
      theme,
    )
    const current = page.locator('a.room-link[aria-current="page"]')
    await expect(current).toHaveCount(1)

    const style = await page.evaluate(() => {
      const sel = document.querySelector<HTMLElement>(
        'a.room-link[aria-current="page"]',
      )!
      const other = document.querySelector<HTMLElement>(
        'a.room-link:not([aria-current])',
      )!
      const cs = getComputedStyle(sel)
      return {
        background: cs.backgroundColor,
        boxShadow: cs.boxShadow,
        color: cs.color,
        weight: getComputedStyle(sel.querySelector('.room-name')!).fontWeight,
        otherBackground: getComputedStyle(other).backgroundColor,
      }
    })

    expect(style.background).not.toBe(style.otherBackground)
    expect(style.boxShadow).toContain('inset') // the left accent bar
    expect(style.weight).toBe('600')
    expect(contrast(style.color, style.background)).toBeGreaterThan(7) // AAA
  })
}

test('arrow-key focus stays visible on the room links', async ({ page }) => {
  await signIn(page)
  await page.setViewportSize(VIEWPORTS[2])
  await page.goto(ROOM_URL)
  // Control+K is subscribed in an effect. Pressing it the instant the
  // document loads misses the listener — Playwright hits that, a human
  // cannot. Live means first paint and effects have flushed, same as the
  // dedicated Ctrl-K coverage in `shortcuts.spec.ts`.
  await expectLive(page)
  // ArrowDown steps through the rooms that are rendered, and does nothing
  // before there are any. Live says the socket is up, not that the list has
  // loaded, so wait for rows or the key can land on an empty list and leave the
  // focus on the filter (firefox, CI 2026-12-06).
  await expectRoomListReady(page)

  await page.keyboard.press('Control+k')
  await expect.poll(() => active(page)).toContain('Filter by name')
  await page.keyboard.press('ArrowDown')
  await expect.poll(() => active(page)).toContain('room-link')

  const outline = await page.evaluate(() => {
    const el = document.activeElement as HTMLElement
    const cs = getComputedStyle(el)
    return { cls: el.className, width: cs.outlineWidth, style: cs.outlineStyle }
  })
  // `.room-list` clips overflow, so a default outline would be invisible.
  expect(outline.cls).toContain('room-link')
  expect(outline.style).toBe('solid')
  expect(parseFloat(outline.width)).toBeGreaterThanOrEqual(2)
})

/**
 * The sidebar's narrowest width has to hold the Account select *and* the Rooms
 * button inside the pane, however long the select's options get. They sit in
 * separate rows (the button in `.room-control-row`, the select beneath it), so
 * this asserts containment, not adjacency. `.room-controls` once wrapped
 * as a column, so the widest item — the select, sized to its longest option —
 * set every row's width and pushed the Rooms button past the clipped pane. That
 * only happened once an unread count lengthened the options, so the fixture's
 * short ids never showed it. The mock backend has no unread counts, so this
 * writes the text the app renders for them; the bug is pure layout, so the
 * rendered strings are what matter.
 */
test('the narrowest sidebar keeps the Rooms button and a long Account select inside the pane', async ({
  page,
}) => {
  await signIn(page)
  await page.setViewportSize({ width: 1280, height: 720 })
  // The settings envelope is flat (`stores/settings.ts`). An init script runs
  // on every document load, so a later `goto` or reload re-applies this width.
  await page.addInitScript(() => {
    const raw = localStorage.getItem('axon.settings')
    const settings = raw ? JSON.parse(raw) : { version: 1 }
    settings.sidebarWidth = 360 // SIDEBAR_WIDTH_MIN
    localStorage.setItem('axon.settings', JSON.stringify(settings))
  })
  await page.goto('/')
  await page.locator('a.room-link').first().waitFor()

  const account = page.locator('.account-select select')
  await account.evaluate((select: HTMLSelectElement) => {
    select.options[0].textContent = 'All accounts (12 unread)'
    select.options[1].textContent = '@adam:bostoncoop.net (12 unread)'
    // Chromium keeps the select's old intrinsic width until it is laid out
    // afresh; the app renders these strings from the start, so match that.
    select.style.display = 'none'
    void select.offsetHeight
    select.style.display = ''
  })

  const geometry = await page.evaluate(() => {
    const pane = document.querySelector('.room-list-pane')!
    const paneBox = pane.getBoundingClientRect()
    const rooms = document
      .querySelector('.room-actions-menu summary')!
      .getBoundingClientRect()
    const selectEl = document.querySelector<HTMLSelectElement>(
      '.account-select select',
    )!
    const select = selectEl.getBoundingClientRect()
    // The select's natural width, measured on a detached-style clone so the
    // check does not depend on how the live one was squeezed.
    const clone = selectEl.cloneNode(true) as HTMLSelectElement
    clone.style.cssText =
      'position:absolute;visibility:hidden;flex:none;width:max-content;max-width:none'
    selectEl.parentElement!.appendChild(clone)
    const naturalWidth = clone.getBoundingClientRect().width
    clone.remove()
    return {
      optionText: selectEl.options[1].textContent,
      naturalWidth,
      selectWidth: select.width,
      sidebar: document.querySelector('.sidebar')!.getBoundingClientRect()
        .width,
      paneRight: paneBox.right,
      roomsRight: rooms.right,
      selectRight: select.right,
      overflow: pane.scrollWidth - pane.clientWidth,
    }
  })
  expect(geometry.sidebar).toBe(360) // really the narrowest
  // The long text is still there, and really does not fit: a re-render that
  // wrote the short labels back would otherwise leave this test vacuous.
  expect(geometry.optionText).toBe('@adam:bostoncoop.net (12 unread)')
  expect(geometry.naturalWidth).toBeGreaterThan(geometry.selectWidth)
  expect(geometry.roomsRight).toBeLessThanOrEqual(geometry.paneRight)
  expect(geometry.selectRight).toBeLessThanOrEqual(geometry.paneRight)
  expect(geometry.overflow).toBe(0)
})
