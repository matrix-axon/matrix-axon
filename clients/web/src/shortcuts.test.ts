import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  chordOf,
  currentPlatform,
  hint,
  isPrimaryModifier,
  isTypingTarget,
  keyAria,
  keyLabel,
  KEYS,
  shortcutLabel,
  SHORTCUTS,
  shortcutGroups,
} from './shortcuts'

afterEach(() => {
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

/** A keydown that only carries what `chordOf` reads. */
function key(init: KeyboardEventInit & { key: string }): KeyboardEvent {
  return new KeyboardEvent('keydown', init)
}

describe('chordOf (ADR 0078)', () => {
  it('leaves unmodified keys as their printed key', () => {
    expect(chordOf(key({ key: 'Escape' }))).toBe('Escape')
    expect(chordOf(key({ key: 'ArrowUp' }))).toBe('ArrowUp')
    // Shift alone does not prefix: `shift+/` prints `?`, and that is the chord.
    expect(chordOf(key({ key: '?', shiftKey: true }))).toBe('?')
  })

  it('matches Shift-F10 and the Menu key for space actions', () => {
    expect(KEYS.contextMenu.chords).toContain(
      chordOf(key({ key: 'F10', shiftKey: true })),
    )
    expect(KEYS.contextMenu.chords).toContain(
      chordOf(key({ key: 'ContextMenu' })),
    )
    expect(KEYS.contextMenu.chords).not.toContain(chordOf(key({ key: 'F10' })))
    expect(KEYS.contextMenu.chords).not.toContain(
      chordOf(key({ key: 'F10', shiftKey: true, ctrlKey: true })),
    )
  })

  // Readings from Safari and Chrome on macOS, in order: U.S., Dvorak, Russian,
  // Greek, and Chrome's Command+Option+F under "Dvorak - QWERTY ⌘". `code` names
  // the physical key, so it differs between the U.S. and Dvorak rows while
  // `keyCode` does not.
  it.each([
    ['ç', 67, 'KeyC', 'mod+alt+c'],
    ['´', 69, 'KeyE', 'mod+alt+e'],
    ['Dead', 69, 'KeyE', 'mod+alt+e'],
    ['ƒ', 70, 'KeyF', 'mod+alt+f'],
    ['ç', 67, 'KeyI', 'mod+alt+c'],
    ['´', 69, 'KeyD', 'mod+alt+e'],
    ['Dead', 69, 'KeyD', 'mod+alt+e'],
    ['ƒ', 70, 'KeyY', 'mod+alt+f'],
    ['c', 67, 'KeyC', 'mod+alt+c'],
    ['e', 69, 'KeyE', 'mod+alt+e'],
    ['f', 70, 'KeyF', 'mod+alt+f'],
    ['Ϊ', 69, 'KeyE', 'mod+alt+e'],
    ['Ρ', 70, 'KeyF', 'mod+alt+f'],
    ['Dead', 70, 'KeyF', 'mod+alt+f'],
  ])(
    'matches the Mac Command+Option chord for key=%s keyCode=%s code=%s',
    (value, keyCode, code, expected) => {
      vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
        'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)',
      )
      expect(
        chordOf(
          key({ key: value, keyCode, code, metaKey: true, altKey: true }),
        ),
      ).toBe(expected)
    },
  )

  it.each([
    ['¨', 85, 'KeyF'],
    ['Dead', 85, 'KeyF'],
    ['∆', 74, 'KeyC'],
    ['≥', 190, 'KeyE'],
    ['§', 85, 'KeyU'],
    ['y', 89, 'KeyY'],
    ['÷', 191, 'BracketLeft'],
    ['≠', 187, 'BracketRight'],
  ])(
    'leaves another Mac key alone for key=%s keyCode=%s code=%s',
    (value, keyCode, code) => {
      vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
        'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)',
      )
      expect(
        chordOf(
          key({ key: value, keyCode, code, metaKey: true, altKey: true }),
        ),
      ).toBe(`mod+alt+${value.toLowerCase()}`)
    },
  )

  // In Dvorak the brackets move to the Minus and Equal keys, S to Semicolon,
  // and R to KeyO. The keyCode follows the layout in the measured events.
  it.each([
    ['ß', 83, 'KeyS', false, 'mod+alt+s'],
    ['ß', 83, 'Semicolon', false, 'mod+alt+s'],
    ['µ', 77, 'KeyM', false, 'mod+alt+m'],
    ['“', 219, 'BracketLeft', false, 'mod+alt+['],
    ['“', 219, 'Minus', false, 'mod+alt+['],
    ['‘', 221, 'BracketRight', false, 'mod+alt+]'],
    ['‘', 221, 'Equal', false, 'mod+alt+]'],
    ['‰', 82, 'KeyR', true, 'mod+alt+shift+r'],
    ['‰', 82, 'KeyO', true, 'mod+alt+shift+r'],
    ['Í', 83, 'KeyS', true, 'mod+alt+shift+s'],
    ['Í', 83, 'Semicolon', true, 'mod+alt+shift+s'],
  ])(
    'matches the Mac chord for key=%s keyCode=%s code=%s shift=%s',
    (value, keyCode, code, shiftKey, expected) => {
      vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
        'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)',
      )
      expect(
        chordOf(
          key({
            key: value,
            keyCode,
            code,
            metaKey: true,
            altKey: true,
            shiftKey,
          }),
        ),
      ).toBe(expected)
    },
  )

  it.each([
    ['u', 70],
    ['U', 70],
    ['[', 221],
    [']', 219],
  ])(
    'lets the plain letter or bracket %s win over a Mac keyCode',
    (value, keyCode) => {
      vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
        'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)',
      )
      expect(
        chordOf(key({ key: value, keyCode, metaKey: true, altKey: true })),
      ).toBe(`mod+alt+${value.toLowerCase()}`)
    },
  )

  it('keeps other chords, platforms, and composition on event.key', () => {
    vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
      'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)',
    )
    const reading = { key: 'ç', keyCode: 67 }
    for (const init of [
      { key: '®', keyCode: 82, metaKey: true, altKey: true },
      { ...reading, ctrlKey: true, altKey: true },
      { ...reading, metaKey: true },
      { ...reading, metaKey: true, altKey: true, shiftKey: true },
      { ...reading, metaKey: true, altKey: true, isComposing: true },
    ]) {
      expect(chordOf(key(init))).toContain(init.key)
    }
    const altGraph = key({ ...reading, metaKey: true, altKey: true })
    Object.defineProperty(altGraph, 'getModifierState', {
      value: (modifier: string) => modifier === 'AltGraph',
    })
    expect(chordOf(altGraph)).toBe('mod+alt+ç')
    vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue(
      'Mozilla/5.0 (X11; Linux x86_64)',
    )
    expect(chordOf(key({ ...reading, metaKey: true, altKey: true }))).toBe(
      'mod+alt+ç',
    )
  })

  it('normalizes modified keys, lowercasing the key', () => {
    expect(chordOf(key({ key: 'k', ctrlKey: true }))).toBe('mod+k')
    // Ctrl+Shift+F reports `event.key === 'F'`.
    expect(chordOf(key({ key: 'F', ctrlKey: true, shiftKey: true }))).toBe(
      'mod+shift+f',
    )
    expect(chordOf(key({ key: 'ArrowDown', ctrlKey: true }))).toBe(
      'mod+arrowdown',
    )
  })

  it('treats Cmd as Ctrl so macOS gets the same chords', () => {
    expect(chordOf(key({ key: 'k', metaKey: true }))).toBe('mod+k')
    expect(chordOf(key({ key: 'b', metaKey: true }))).toBe('mod+b')
  })

  it('keeps alt distinct from mod', () => {
    expect(chordOf(key({ key: 'f', altKey: true }))).toBe('alt+f')
    expect(chordOf(key({ key: 'f', ctrlKey: true, altKey: true }))).toBe(
      'mod+alt+f',
    )
  })
})

describe('isTypingTarget', () => {
  it('recognizes the fields a bare-character chord must not steal', () => {
    expect(isTypingTarget(document.createElement('input'))).toBe(true)
    expect(isTypingTarget(document.createElement('textarea'))).toBe(true)
    expect(isTypingTarget(document.createElement('select'))).toBe(true)

    const editable = document.createElement('div')
    editable.contentEditable = 'true'
    // jsdom does not derive isContentEditable from the attribute.
    Object.defineProperty(editable, 'isContentEditable', { value: true })
    expect(isTypingTarget(editable)).toBe(true)
  })

  it('leaves everything else alone', () => {
    expect(isTypingTarget(document.createElement('div'))).toBe(false)
    expect(isTypingTarget(document.createElement('a'))).toBe(false)
    expect(isTypingTarget(null)).toBe(false)
  })
})

describe('SHORTCUTS', () => {
  it('is the single source the help popup renders', () => {
    const keys = SHORTCUTS.flatMap((group) =>
      group.rows.map((row) =>
        typeof row.keys === 'string' ? row.keys : row.keys.label,
      ),
    )
    expect(keys).toContain(KEYS.roomActions.label)
    expect(keys).toContain(KEYS.filterRooms.label)
    expect(keys).toContain(KEYS.cycleFilter.label)
    expect(keys).toContain(KEYS.toggleSpaces.label)
    expect(keys).toContain(KEYS.spaceStep.label)
    expect(keys).toContain(KEYS.showHelp.label)
    // Every row is documented; an empty description is a drift bug.
    for (const group of SHORTCUTS) {
      for (const row of group.rows) {
        expect(row.description.length).toBeGreaterThan(0)
      }
    }
  })

  it('documents favourite reorder on the room list', () => {
    const rooms = SHORTCUTS.find((group) => group.group === 'Rooms')
    expect(rooms?.rows.map((row) => row.keys)).toContain(KEYS.reorderFavorites)
    expect(rooms?.rows.map((row) => row.description)).toContain(
      'Move the focused room in the favorite list (Favs on, favorites not sorted by recent activity)',
    )
  })

  it('documents the Favs toggle on the room list', () => {
    const rooms = SHORTCUTS.find((group) => group.group === 'Rooms')
    expect(rooms?.rows.map((row) => row.keys)).toContain(KEYS.toggleFavorites)
    expect(keyLabel(KEYS.toggleFavorites, 'Win32')).toBe('Ctrl-Alt-F')
    expect(keyAria(KEYS.toggleFavorites, 'Win32')).toBe('Control+Alt+F')
    expect(keyLabel(KEYS.toggleFavorites, 'MacIntel')).toBe('⌘-Option-F')
    expect(keyAria(KEYS.toggleFavorites, 'MacIntel')).toBe('Meta+Alt+F')
  })

  it('groups all space actions under Spaces', () => {
    const spaces = SHORTCUTS.find((group) => group.group === 'Spaces')
    expect(spaces?.rows.map((row) => row.keys)).toEqual([
      KEYS.toggleSpaces,
      KEYS.spaceStep,
      KEYS.contextMenu,
      KEYS.reorderSpaces,
      'Alt-↑ / Alt-↓',
    ])
  })

  it('advertises the platform-specific chord for reordering spaces', () => {
    expect(keyLabel(KEYS.reorderSpaces, 'Win32')).toBe('Ctrl-Alt-R')
    expect(keyAria(KEYS.reorderSpaces, 'Win32')).toBe('Control+Alt+R')
    expect(keyLabel(KEYS.reorderSpaces, 'MacIntel')).toBe('⌘-Option-Shift-S')
    expect(keyAria(KEYS.reorderSpaces, 'MacIntel')).toBe('Meta+Alt+Shift+S')
  })
})

describe('help chords', () => {
  it('Ctrl-/ normalizes across the layouts that report ? for shift-slash', () => {
    // A US layout reports `?` for Ctrl+Shift+/; others report `/`.
    expect(chordOf(key({ key: '/', ctrlKey: true }))).toBe('mod+/')
    expect(chordOf(key({ key: '/', ctrlKey: true, shiftKey: true }))).toBe(
      'mod+shift+/',
    )
    expect(chordOf(key({ key: '?', ctrlKey: true, shiftKey: true }))).toBe(
      'mod+shift+?',
    )
  })

  it('advertises both spellings, because ? cannot fire while typing', () => {
    expect(KEYS.showHelp.label).toContain('?')
    expect(KEYS.showHelp.label).toContain('Ctrl-/')
    // A bare `?` is withheld in a text field; the modifier chord is not.
    expect(isTypingTarget(document.createElement('textarea'))).toBe(true)
  })
})

describe('hint', () => {
  it('suffixes a label with its chord', () => {
    expect(hint('Hide rooms', KEYS.toggleSidebar)).toBe('Hide rooms (Ctrl-B)')
  })

  it('formats shortcut labels for Apple platforms', () => {
    expect(shortcutLabel(KEYS.toggleSidebar.label, 'MacIntel')).toBe('⌘-B')
    expect(keyLabel(KEYS.showHelp, 'iPhone')).toBe('? or ⌘-/')
    expect(keyLabel(KEYS.search, 'MacIntel')).toBe('/ or ⌘-G')
    expect(keyLabel(KEYS.roomStep, 'MacIntel')).toBe('⌘-Option-↑ / ⌘-Option-↓')
    expect(keyLabel(KEYS.spaceStep, 'MacIntel')).toBe('⌘-Option-[ / ⌘-Option-]')
    expect(shortcutLabel(KEYS.toggleSidebar.label, 'Win32')).toBe('Ctrl-B')
    expect(keyLabel(KEYS.roomStep, 'Win32')).toBe('Ctrl-↑ / Ctrl-↓')
  })

  it('prefers User-Agent Client Hints when available', () => {
    vi.stubGlobal('navigator', {
      ...navigator,
      userAgent: 'Mozilla/5.0 (X11; Linux x86_64)',
      userAgentData: { platform: 'macOS' },
    })

    expect(currentPlatform()).toBe('macOS')
    expect(shortcutLabel(KEYS.toggleSidebar.label)).toBe('⌘-B')
  })
})

describe('native-shell chords (ADR 0107)', () => {
  it('swaps in the platform-standard chord only inside the shell', () => {
    expect(keyLabel(KEYS.search, 'Win32', false)).toBe('/ or Ctrl-Shift-F')
    expect(keyLabel(KEYS.search, 'Win32', true)).toBe('/ or Ctrl-F')
    expect(keyLabel(KEYS.search, 'MacIntel', false)).toBe('/ or ⌘-G')
    expect(keyLabel(KEYS.search, 'MacIntel', true)).toBe('/ or ⌘-F')
    expect(keyAria(KEYS.search, 'MacIntel', true)).toBe('/ Meta+F')
    expect(keyLabel(KEYS.startDm, 'Linux x86_64', true)).toBe('Ctrl-N')
    expect(keyLabel(KEYS.startDm, 'MacIntel', true)).toBe('⌘-N')
    expect(keyLabel(KEYS.showHelp, 'Win32', true)).toBe('? or F1')
    expect(keyLabel(KEYS.showHelp, 'MacIntel', true)).toBe('? or ⌘-?')
    // No override: the shell binds the same chord the browser does.
    expect(keyLabel(KEYS.toggleSidebar, 'MacIntel', true)).toBe('⌘-B')
  })

  it('hides rows the runtime cannot bind', () => {
    const rows = (native: boolean, zoom: boolean) =>
      shortcutGroups({ native, zoom }).flatMap(({ rows }) => rows)
    const has = (key: object, native: boolean, zoom: boolean) =>
      rows(native, zoom).some((row) => row.keys === key)
    expect(has(KEYS.openSettings, true, true)).toBe(true)
    expect(has(KEYS.openSettings, false, false)).toBe(false)
    // A mobile shell: native, but no page zoom to set.
    expect(has(KEYS.openSettings, true, false)).toBe(true)
    expect(has(KEYS.zoom, true, false)).toBe(false)
    expect(has(KEYS.zoomReset, true, false)).toBe(false)
    expect(has(KEYS.zoom, true, true)).toBe(true)
    expect(rows(true, true).length).toBe(rows(false, false).length + 3)
  })

  it('reads the primary modifier the platform actually means', () => {
    const cmd = { ctrlKey: false, metaKey: true }
    const ctrl = { ctrlKey: true, metaKey: false }
    const both = { ctrlKey: true, metaKey: true }
    expect(isPrimaryModifier(cmd, true)).toBe(true)
    expect(isPrimaryModifier(ctrl, true)).toBe(false)
    expect(isPrimaryModifier(both, true)).toBe(false)
    expect(isPrimaryModifier(ctrl, false)).toBe(true)
    expect(isPrimaryModifier(cmd, false)).toBe(false)
  })
})
