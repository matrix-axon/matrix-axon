import { useEffect, useRef } from 'preact/hooks'
import { isTauriRuntime } from './platform/index.ts'

/**
 * Keyboard shortcuts (ADR 0078).
 *
 * The TUI's chords cannot be mirrored literally: its room-list bindings are
 * all `Alt`-modified (ADR 0042) because a terminal has one focused pane and
 * unmodified characters must still reach the compose box — and in a browser
 * `Alt-F` opens Chrome's menu, `Alt-D` focuses the address bar, and
 * `Ctrl-N`/`Ctrl-P` cannot be intercepted from a page at all. We keep the TUI's
 * *semantics* (cycle order, staged Escape) and pick browser-safe chords.
 *
 * `mod` is Ctrl on Windows/Linux and Command on macOS, so `mod+k` is the
 * familiar Command-K there. Bare-character chords (`?`) only fire outside text
 * fields.
 */

/** A chord: modifiers in `mod+alt+shift+` order, then the lowercased key. */
export type Chord = string

/**
 * Normalize a keydown into a chord string.
 *
 * Unmodified keys are their raw `event.key` (`Escape`, `ArrowUp`, `?`) so that
 * a shifted character stays the character it prints — `shift+/` is `?`, not
 * `shift+?`. Modified keys lowercase the key, so `Ctrl+Shift+F` is
 * `mod+shift+f` regardless of the shifted `event.key` being `F`.
 * Function keys keep Shift because it does not change their printed key.
 */
export function chordOf(event: KeyboardEvent): Chord {
  const mod = event.ctrlKey || event.metaKey
  if (!mod && !event.altKey && !(event.shiftKey && /^F\d+$/.test(event.key))) {
    return event.key
  }
  const parts: string[] = []
  if (mod) {
    parts.push('mod')
  }
  if (event.altKey) {
    parts.push('alt')
  }
  if (event.shiftKey) {
    parts.push('shift')
  }
  // macOS composes Option into `event.key` (⌘-Option-F reads `ƒ`, ⌘-Option-E
  // can read `Dead`). Use the measured `keyCode` mappings for those chords.
  // Avoid matching `event.code` because it identifies the physical key.
  // Dvorak's left bracket reports `Minus`. Prefer a plain Latin letter or
  // bracket when the browser already reports one.
  const key = event.key.toLowerCase()
  const composed =
    !/^[a-z]$/.test(key) &&
    key !== '[' &&
    key !== ']' &&
    event.metaKey &&
    event.altKey &&
    !event.ctrlKey &&
    isApplePlatform() &&
    !isComposingOrAltGraph(event)
      ? (event.shiftKey ? APPLE_SHIFTED_OPTION_KEYS : APPLE_OPTION_KEYS).get(
          event.keyCode,
        )
      : undefined
  parts.push(composed ?? key)
  return parts.join('+')
}

/** Keys used by the macOS Command+Option shortcuts, indexed by keyCode. */
const APPLE_OPTION_KEYS = new Map([
  [67, 'c'],
  [69, 'e'],
  [70, 'f'],
  [77, 'm'],
  [83, 's'],
  [219, '['],
  [221, ']'],
])

const APPLE_SHIFTED_OPTION_KEYS = new Map([
  [82, 'r'],
  [83, 's'],
])

/**
 * AltGr can present as Ctrl+Alt on international keyboards. Leave its keydowns
 * and active IME composition available to text fields.
 */
function isComposingOrAltGraph(event: KeyboardEvent): boolean {
  return (
    event.isComposing ||
    event.keyCode === 229 ||
    event.getModifierState('AltGraph')
  )
}

/**
 * Does this keydown carry any modifier?
 *
 * A handler bound to a bare key (`ArrowUp`) must check this before claiming the
 * event. `Ctrl-↑` and `↑` are different chords, but `event.key` is `ArrowUp`
 * for both — so an unguarded `key === 'ArrowUp'` swallows the chord, and
 * `preventDefault()` then hides it from `useShortcuts` entirely.
 */
export function hasModifier(event: {
  ctrlKey: boolean
  metaKey: boolean
  altKey: boolean
  shiftKey: boolean
}): boolean {
  return event.ctrlKey || event.metaKey || event.altKey || event.shiftKey
}

/**
 * Is this keydown the platform's primary modifier alone — Command on Apple
 * platforms, Ctrl elsewhere?
 *
 * `chordOf` folds both into `mod`, which is right for the browser-safe chords
 * but wrong for the platform-standard ones the shell binds (ADR 0107): on macOS
 * `Ctrl-F` and `Ctrl-N` are the Emacs cursor keys every text field honours, and
 * `Ctrl-⌘-F` is the menu's full-screen toggle. Those must reach their owners,
 * so a platform-standard chord checks the modifier it actually means.
 */
export function isPrimaryModifier(
  event: { ctrlKey: boolean; metaKey: boolean },
  apple = isApplePlatform(),
): boolean {
  return apple
    ? event.metaKey && !event.ctrlKey
    : event.ctrlKey && !event.metaKey
}

/**
 * Is the event aimed at somewhere the user is typing? Bare-character chords
 * must not fire there, or `?` could never be typed into a message.
 */
export function isTypingTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) {
    return false
  }
  return (
    target.isContentEditable ||
    target instanceof HTMLInputElement ||
    target instanceof HTMLTextAreaElement ||
    target instanceof HTMLSelectElement
  )
}

export interface ShortcutOptions {
  /**
   * Fire even when the user is typing. Chords with a modifier want this
   * (`mod+k` from the composer); bare-character chords never do.
   */
  whileTyping?: boolean
  /**
   * Listen in the capture phase, so this handler runs before bubble-phase
   * ones no matter the mount order. Modals use it to claim Escape first.
   */
  capture?: boolean
}

export interface ShortcutKey {
  label: string
  aria: string
  appleLabel?: string
  appleAria?: string
  /**
   * The chord inside the native shell (ADR 0107), where the browser no longer
   * reserves the platform's standard keys. Absent when the shell binds the
   * same chord as the browser.
   */
  native?: Omit<ShortcutKey, 'native'>
}

/** App-wide event used by composer commands to request the shell help dialog. */
export const SHOW_HELP_EVENT = 'axon:show-help'

/**
 * Bind chords to handlers for as long as the component is mounted.
 *
 * A handler that acts should `preventDefault()`; other handlers skip an event
 * that is already `defaultPrevented`, which is how the staged Escape resolves
 * (modal, then thread panel, then composer) without any of them knowing about
 * the others.
 */
export function useShortcuts(
  bindings: Record<Chord, (event: KeyboardEvent) => void>,
  options: ShortcutOptions = {},
): void {
  const { whileTyping = false, capture = false } = options

  // Subscribe once and read the newest bindings through a ref. Re-subscribing
  // per render looks equivalent but is not: Preact flushes effects *after
  // paint*, so a key pressed before the flush would run the previous render's
  // closure over stale state — a toggle bound this way would refuse to toggle
  // back.
  const latest = useRef(bindings)
  latest.current = bindings

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (
        event.defaultPrevented ||
        (event.altKey &&
          (event.ctrlKey || event.metaKey) &&
          isComposingOrAltGraph(event))
      ) {
        return
      }
      const handler = latest.current[chordOf(event)]
      if (handler === undefined) {
        return
      }
      if (!whileTyping && isTypingTarget(event.target)) {
        return
      }
      handler(event)
    }
    document.addEventListener('keydown', onKeyDown, capture)
    return () => document.removeEventListener('keydown', onKeyDown, capture)
  }, [whileTyping, capture])
}

/** One row of the help popup. */
export interface ShortcutHelp {
  keys: string | ShortcutKey
  description: string
  /**
   * Bound only in the native shell (`native`), or only where the platform can
   * set the page zoom (`zoom`: a desktop shell). Hidden elsewhere (ADR 0107).
   */
  requires?: 'native' | 'zoom'
}

const CONTEXT_MENU_KEY = 'F10'
const CONTEXT_MENU_ALTERNATE = 'ContextMenu'

/**
 * The chords a control can advertise on itself, each with the label we print
 * and the `aria-keyshortcuts` spelling ARIA requires. Tooltips, the help popup
 * and the bindings all read these, so a chord cannot be renamed in one place
 * and left stale in another.
 */
export const KEYS = {
  insertEmoji: { label: 'Ctrl-;', aria: 'Control+;' },
  roomActions: { label: '+', aria: '+' },
  contextMenu: {
    label: `Shift-${CONTEXT_MENU_KEY}`,
    aria: `Shift+${CONTEXT_MENU_KEY} ${CONTEXT_MENU_ALTERNATE}`,
    chords: [
      `shift+${CONTEXT_MENU_KEY.toLowerCase()}`,
      CONTEXT_MENU_ALTERNATE,
    ] as readonly Chord[],
  },
  filterRooms: { label: 'Ctrl-K', aria: 'Control+K' },
  cycleFilter: { label: 'Ctrl-Shift-Y', aria: 'Control+Shift+Y' },
  cycleSort: { label: 'Ctrl-Shift-S', aria: 'Control+Shift+S' },
  toggleFavorites: {
    label: 'Ctrl-Alt-F',
    aria: 'Control+Alt+F',
    appleLabel: '⌘-Option-F',
    appleAria: 'Meta+Alt+F',
  },
  /**
   * `Ctrl-N`/`⌘-N` is the platform's "new" and what chat apps use for a new
   * conversation, but a browser will not let a page have it (new window). The
   * shell can, and keeps `Ctrl-Alt-M` bound as well.
   */
  startDm: {
    label: 'Ctrl-Alt-M',
    aria: 'Control+Alt+M',
    appleLabel: '⌘-Option-M',
    appleAria: 'Meta+Alt+M',
    native: {
      label: 'Ctrl-N',
      aria: 'Control+N',
      appleLabel: '⌘-N',
      appleAria: 'Meta+N',
    },
  },
  toggleSidebar: { label: 'Ctrl-B', aria: 'Control+B' },
  /**
   * Plain `Ctrl-B` is bold while the composer has focus (ADR 0123), so the
   * shifted twin is the toggle that works from there too. The help popup lists
   * both; the toggle's own tooltip keeps the short one.
   */
  toggleSidebarAnywhere: {
    label: 'Ctrl-B or Ctrl-Shift-B',
    aria: 'Control+B Control+Shift+B',
  },
  bold: { label: 'Ctrl-B', aria: 'Control+B' },
  italic: { label: 'Ctrl-I', aria: 'Control+I' },
  strike: { label: 'Ctrl-Shift-X', aria: 'Control+Shift+X' },
  code: { label: 'Ctrl-E', aria: 'Control+E' },
  quote: { label: 'Ctrl-Shift-Enter', aria: 'Control+Shift+Enter' },
  link: { label: 'Ctrl-Shift-K', aria: 'Control+Shift+K' },
  collapseMedia: {
    label: 'Ctrl-Alt-C',
    aria: 'Control+Alt+C',
    appleLabel: '⌘-Option-C',
    appleAria: 'Meta+Alt+C',
  },
  expandMedia: {
    label: 'Ctrl-Alt-E',
    aria: 'Control+Alt+E',
    appleLabel: '⌘-Option-E',
    appleAria: 'Meta+Alt+E',
  },
  toggleSpaces: {
    label: 'Ctrl-Alt-S',
    aria: 'Control+Alt+S',
    appleLabel: '⌘-Option-S',
    appleAria: 'Meta+Alt+S',
  },
  /**
   * Reordering controls are hidden by default: the rail is deliberately narrow
   * and a per-space pair of arrows would cost every row vertical space for a
   * rare action. This chord surfaces them for pointer and touch users; keyboard
   * users can move a focused space with Alt-↑/↓ without leaving it on.
   */
  reorderSpaces: {
    label: 'Ctrl-Alt-R',
    aria: 'Control+Alt+R',
    appleLabel: '⌘-Option-Shift-S',
    appleAria: 'Meta+Alt+Shift+S',
  },
  /**
   * Favourite reorder is a separate chord from `reorderSpaces`. The room list
   * is present in single-pane chat, so this one is not limited to the rail.
   */
  reorderFavorites: {
    label: 'Ctrl-Alt-Shift-R',
    aria: 'Control+Alt+Shift+R',
    appleLabel: '⌘-Option-Shift-R',
    appleAria: 'Meta+Alt+Shift+R',
  },
  spaceStep: {
    label: 'Ctrl-Alt-[ / Ctrl-Alt-]',
    aria: 'Control+Alt+[ Control+Alt+]',
    appleLabel: '⌘-Option-[ / ⌘-Option-]',
    appleAria: 'Meta+Alt+[ Meta+Alt+]',
  },
  /**
   * `?` cannot fire while typing — it has to reach the composer as a character
   * — and the composer is where focus usually is. So help also answers to
   * `Ctrl-/`, a modifier chord that survives a text field.
   */
  showHelp: {
    label: '? or Ctrl-/',
    aria: '? Control+/',
    // The shell advertises the platform's help key instead — F1, or ⌘-? on
    // macOS — which browsers keep for their own help. `Ctrl-/` stays bound.
    native: {
      label: '? or F1',
      aria: '? F1',
      appleLabel: '? or ⌘-?',
      appleAria: '? Meta+Shift+?',
    },
  },
  /**
   * Search follows the same bare-plus-modifier-twin pattern (ADR 0066): `/`
   * is the GitHub/Zulip convention but can never fire from the composer, so
   * the modifier twin has to be browser-safe too. Windows/Linux can use
   * `Ctrl-Shift-F`; macOS keeps `Cmd-G` because `Cmd-Shift-F` is already
   * claimed in modern browsers. The shell has no browser find bar to defer
   * to, so there the twin is the platform's own Find (ADR 0107).
   */
  search: {
    label: '/ or Ctrl-Shift-F',
    aria: '/ Control+Shift+F',
    appleLabel: '/ or ⌘-G',
    appleAria: '/ Meta+G',
    native: {
      label: '/ or Ctrl-F',
      aria: '/ Control+F',
      appleLabel: '/ or ⌘-F',
      appleAria: '/ Meta+F',
    },
  },
  /**
   * Shell only: `Ctrl-,`/`⌘-,` is the platform's Settings (Preferences) key,
   * which a browser keeps for its own settings page.
   */
  openSettings: {
    label: 'Ctrl-,',
    aria: 'Control+,',
    appleLabel: '⌘-,',
    appleAria: 'Meta+,',
  },
  /**
   * Desktop shell only: a browser already zooms on these, and its own zoom is
   * the one a web user should get.
   */
  zoom: {
    label: 'Ctrl-+ / Ctrl--',
    aria: 'Control+= Control+-',
    appleLabel: '⌘-+ / ⌘--',
    appleAria: 'Meta+= Meta+-',
  },
  zoomReset: {
    label: 'Ctrl-0',
    aria: 'Control+0',
    appleLabel: '⌘-0',
    appleAria: 'Meta+0',
  },
  roomStep: {
    label: 'Ctrl-↑ / Ctrl-↓',
    aria: 'Control+ArrowUp Control+ArrowDown',
    appleLabel: '⌘-Option-↑ / ⌘-Option-↓',
    appleAria: 'Meta+Alt+ArrowUp Meta+Alt+ArrowDown',
  },
} as const

type NavigatorWithUserAgentData = Navigator & {
  userAgentData?: {
    platform?: string
  }
}

export function currentPlatform(): string {
  return (
    (navigator as NavigatorWithUserAgentData).userAgentData?.platform ??
    navigator.userAgent
  )
}

export function isApplePlatform(
  platform = currentPlatform(),
  touchPoints = navigator.maxTouchPoints ?? 0,
): boolean {
  return (
    /\b(Mac|iPhone|iPad|iPod|macOS|iOS)/i.test(platform) ||
    (/Macintosh/i.test(platform) && touchPoints > 1)
  )
}

export function shortcutLabel(
  label: string,
  platform = currentPlatform(),
): string {
  return isApplePlatform(platform) ? label.replaceAll('Ctrl', '⌘') : label
}

export function keyLabel(
  key: ShortcutKey,
  platform = currentPlatform(),
  native = isTauriRuntime(),
): string {
  if (native && key.native !== undefined) {
    return keyLabel(key.native, platform, false)
  }
  if (isApplePlatform(platform)) {
    return key.appleLabel ?? shortcutLabel(key.label, platform)
  }
  return key.label
}

export function keyAria(
  key: ShortcutKey,
  platform = currentPlatform(),
  native = isTauriRuntime(),
): string {
  if (native && key.native !== undefined) {
    return keyAria(key.native, platform, false)
  }
  if (isApplePlatform(platform)) {
    return key.appleAria ?? key.aria.replaceAll('Control', 'Meta')
  }
  return key.aria
}

/** `hint('Hide rooms', KEYS.toggleSidebar)` → `Hide rooms (Ctrl-B)`. */
export function hint(text: string, key: ShortcutKey): string {
  return `${text} (${keyLabel(key)})`
}

/**
 * The canonical, user-facing shortcut list. `ShortcutsHelp` renders exactly
 * this (less the rows a runtime cannot bind, via `shortcutGroups`), so the help popup cannot drift from what is bound — the web analogue
 * of the TUI's `popup_shortcuts_lines` (ui.rs), which has to be kept in sync
 * by hand.
 */
export const SHORTCUTS: { group: string; rows: ShortcutHelp[] }[] = [
  {
    group: 'Rooms',
    rows: [
      { keys: KEYS.roomActions, description: 'Open room actions' },
      { keys: KEYS.filterRooms.label, description: 'Filter rooms by name' },
      { keys: '↑ / ↓', description: 'Move through the room list' },
      { keys: 'Enter', description: 'Open the selected room' },
      {
        keys: KEYS.contextMenu,
        description: 'Open actions for the focused room',
      },
      { keys: KEYS.roomStep, description: 'Previous / next room' },
      { keys: KEYS.startDm, description: 'Start direct message' },
      {
        keys: KEYS.cycleFilter,
        description: 'Cycle filter: all, DMs, groups, unread',
      },
      {
        keys: KEYS.cycleSort,
        description: 'Cycle sort: recent, oldest, A–Z, Z–A',
      },
      {
        keys: KEYS.toggleFavorites,
        description: 'Turn Favs (favorites at top) on or off',
      },
      {
        keys: KEYS.toggleSidebarAnywhere,
        description: 'Show or hide the room list',
      },
      {
        keys: KEYS.reorderFavorites,
        description:
          'Show or hide favorite reordering controls (Favs on, favorites not sorted by recent activity)',
      },
      {
        keys: 'Alt-↑ / Alt-↓',
        description:
          'Move the focused room in the favorite list (Favs on, favorites not sorted by recent activity)',
      },
    ],
  },
  {
    group: 'Spaces',
    rows: [
      { keys: KEYS.toggleSpaces, description: 'Show or hide spaces' },
      { keys: KEYS.spaceStep, description: 'Previous / next space' },
      {
        keys: KEYS.contextMenu,
        description: 'Open actions for the focused space',
      },
      {
        keys: KEYS.reorderSpaces,
        description: 'Show or hide the space reordering controls',
      },
      {
        keys: 'Alt-↑ / Alt-↓',
        description: 'Move the focused space up or down',
      },
    ],
  },
  {
    group: 'Messages',
    rows: [
      {
        keys: KEYS.collapseMedia,
        description: 'Hide timeline images and preview cards',
      },
      {
        keys: KEYS.expandMedia,
        description: 'Show timeline images and preview cards',
      },
      { keys: 'Shift-Enter', description: 'Insert a line break' },
      { keys: ':emoji-shortcode:', description: 'Insert an emoji' },
      {
        keys: KEYS.insertEmoji,
        description: 'Open the emoji picker in the composer',
      },
      { keys: '↑', description: 'Edit your last message (empty composer)' },
      { keys: 'Escape', description: 'Cancel reply or edit' },
      { keys: KEYS.bold, description: 'Bold the selection' },
      { keys: KEYS.italic, description: 'Italicize the selection' },
      { keys: KEYS.strike, description: 'Strike through the selection' },
      { keys: KEYS.code, description: 'Format the selection as code' },
      {
        keys: KEYS.quote,
        description: 'Quote selected lines or the current line',
      },
      { keys: KEYS.link, description: 'Turn the selection into a link' },
      {
        keys: 'Ctrl-Shift-. / Ctrl-Shift-,',
        description: 'Grow / shrink the message box',
      },
      { keys: 'Ctrl-Shift-0', description: 'Reset the message box height' },
    ],
  },
  {
    group: 'Image viewer',
    rows: [
      { keys: '← / →', description: 'Previous / next image' },
      { keys: '+ / - / 0', description: 'Zoom in, zoom out, fit to screen' },
      {
        keys: 'Ctrl-scroll or pinch',
        description: 'Zoom where you point; drag or scroll to pan',
      },
      {
        keys: 'Escape',
        description: 'Fit a zoomed image, then close the viewer',
      },
    ],
  },
  {
    group: 'Everywhere',
    rows: [
      {
        keys: 'Escape',
        description: 'Close the open panel, then return to the composer',
      },
      { keys: KEYS.search, description: 'Search messages' },
      {
        keys: KEYS.openSettings,
        description: 'Open settings',
        requires: 'native',
      },
      { keys: KEYS.zoom, description: 'Zoom in / out', requires: 'zoom' },
      { keys: KEYS.zoomReset, description: 'Reset zoom', requires: 'zoom' },
      { keys: KEYS.showHelp, description: 'Show this list' },
    ],
  },
]

/** What this runtime can bind beyond a browser's chords (ADR 0107). */
export interface ShortcutCapabilities {
  native: boolean
  zoom: boolean
}

/** `SHORTCUTS` as bound in this runtime: rows it cannot bind drop out. */
export function shortcutGroups(
  can: ShortcutCapabilities,
): { group: string; rows: ShortcutHelp[] }[] {
  return SHORTCUTS.map(({ group, rows }) => ({
    group,
    rows: rows.filter((row) => row.requires === undefined || can[row.requires]),
  }))
}
