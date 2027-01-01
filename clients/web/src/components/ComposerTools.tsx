import type { JSX, RefObject } from 'preact'
import { useCallback, useEffect, useRef, useState } from 'preact/hooks'
import { useBackDismiss } from '../back-dismiss'
import { useShortcuts } from '../shortcuts'
import { menuItems, moveMenuFocus } from './ContextMenu'
import { StickerPicker, type StickerPickerOptions } from './StickerPicker'

const ICON = {
  class: 'composer-attach-icon',
  viewBox: '0 0 24 24',
  fill: 'none',
  stroke: 'currentColor',
  'stroke-width': '2',
  'stroke-linecap': 'round',
  'stroke-linejoin': 'round',
  'aria-hidden': 'true',
} as const

const EmojiIcon = () => (
  <svg {...ICON}>
    <circle cx="12" cy="12" r="10" />
    <path d="M8 14s1.5 2 4 2 4-2 4-2M9 9h.01M15 9h.01" />
  </svg>
)

const StickerIcon = () => (
  <svg {...ICON}>
    <path d="M20 13V5a2 2 0 0 0-2-2H5a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2h8zM13 20v-5a2 2 0 0 1 2-2h5M7 8h2M13 8h2M7 13c1.5 2 3 2 4 1" />
  </svg>
)

const PollIcon = () => (
  <svg {...ICON}>
    <path d="M4 5h16M4 12h10M4 19h6" />
  </svg>
)

const PlusIcon = () => (
  <svg {...ICON}>
    <path d="M12 5v14M5 12h14" />
  </svg>
)

interface Tool {
  /** In the menu, and in the name of the button that opens it. */
  noun: string
  /** The name of its own button. */
  label: string
  icon: JSX.Element
  /** Opens a dialog that gives focus back to the control it was opened from. */
  dialog: boolean
  run: () => void
}

/**
 * Emoji, stickers and polls beside a composer: a button each when `separate`,
 * and otherwise one button with a menu. A lone tool is always its own button.
 */
export function ComposerTools({
  separate,
  onInsertEmoji,
  emojiButton,
  stickers,
  onNewPoll,
}: {
  separate: boolean
  onInsertEmoji?: () => void
  /** Set while emoji has its own button, which then also closes the picker. */
  emojiButton: RefObject<HTMLButtonElement>
  stickers?: StickerPickerOptions
  onNewPoll?: () => void
}) {
  const [pickingSticker, setPickingSticker] = useState(false)
  const root = useRef<HTMLSpanElement>(null)

  const tools: Tool[] = []
  if (onInsertEmoji !== undefined)
    tools.push({
      noun: 'Emoji',
      label: 'Emoji',
      icon: <EmojiIcon />,
      dialog: false,
      run: onInsertEmoji,
    })
  if (stickers !== undefined)
    tools.push({
      noun: 'Sticker',
      label: 'Send sticker',
      icon: <StickerIcon />,
      dialog: true,
      run: () => setPickingSticker(true),
    })
  if (onNewPoll !== undefined)
    tools.push({
      noun: 'Poll',
      label: 'Create a poll',
      icon: <PollIcon />,
      dialog: true,
      run: onNewPoll,
    })

  return (
    <span class="composer-tools" ref={root}>
      {separate || tools.length === 1
        ? tools.map((tool) => (
            <button
              key={tool.noun}
              ref={tool.noun === 'Emoji' ? emojiButton : undefined}
              type="button"
              class="ghost composer-attach"
              aria-label={tool.label}
              title={tool.label}
              onClick={tool.run}
            >
              {tool.icon}
            </button>
          ))
        : tools.length > 1 && <ToolsMenu tools={tools} />}
      {pickingSticker && stickers !== undefined && (
        <StickerPicker
          {...stickers}
          // The draft can change height meanwhile, and with it the buttons.
          restoreTo={() =>
            root.current?.querySelector<HTMLElement>(
              '[aria-haspopup="menu"], [aria-label="Send sticker"]',
            ) ?? null
          }
          onClose={() => setPickingSticker(false)}
          onSelect={(image) => {
            setPickingSticker(false)
            stickers.onSelect(image)
          }}
        />
      )}
    </span>
  )
}

/**
 * Positioned against its button rather than the viewport, unlike `ContextMenu`:
 * on a phone the composer moves when the soft keyboard opens or closes.
 */
function ToolsMenu({ tools }: { tools: Tool[] }) {
  const [open, setOpen] = useState(false)
  const root = useRef<HTMLSpanElement>(null)
  const button = useRef<HTMLButtonElement>(null)
  const touch = useRef(false)
  const nouns = tools.map((tool, index) =>
    index === 0 ? tool.noun : tool.noun.toLowerCase(),
  )
  const label = `${nouns.slice(0, -1).join(', ')} or ${nouns.at(-1)}`

  const dismiss = useCallback(() => {
    setOpen(false)
    button.current?.focus()
  }, [])
  useBackDismiss(open, () => setOpen(false))
  useShortcuts(
    open
      ? {
          Escape: (event) => {
            event.preventDefault()
            dismiss()
          },
        }
      : {},
    { whileTyping: true, capture: true },
  )
  useEffect(() => {
    if (!open) return
    const outside = (event: PointerEvent) => {
      if (event.target instanceof Node && !root.current?.contains(event.target))
        setOpen(false)
    }
    document.addEventListener('pointerdown', outside)
    return () => document.removeEventListener('pointerdown', outside)
  }, [open])

  // Stable, so that a render while the menu is open does not move focus.
  const mountMenu = useCallback((element: HTMLDivElement | null) => {
    if (element !== null && !touch.current) menuItems(element)[0]?.focus()
  }, [])

  return (
    <span class="composer-attach-wrap" ref={root}>
      <button
        ref={button}
        type="button"
        class="ghost composer-attach"
        aria-label={label}
        title={label}
        aria-haspopup="menu"
        aria-expanded={open}
        onPointerDown={(event) => {
          touch.current = event.pointerType === 'touch'
        }}
        // A tap leaves focus in the draft, so the soft keyboard stays up.
        onMouseDown={(event) => {
          if (touch.current) event.preventDefault()
        }}
        onClick={(event) => {
          // A click with no `detail` came from a keyboard or a screen reader.
          if (event.detail === 0) touch.current = false
          setOpen(!open)
        }}
      >
        <PlusIcon />
      </button>
      {open && (
        <div
          class="composer-tools-menu"
          role="menu"
          aria-label={label}
          ref={mountMenu}
          onKeyDown={(event) => {
            if (event.key === 'Tab') dismiss()
            else moveMenuFocus(event, event.currentTarget)
          }}
        >
          {tools.map((tool) => (
            <button
              key={tool.noun}
              type="button"
              role="menuitem"
              class="ghost"
              onMouseDown={(event) => {
                if (touch.current && !tool.dialog) event.preventDefault()
              }}
              onClick={() => {
                setOpen(false)
                // The item is about to go, so a dialog must not find it focused.
                if (tool.dialog) button.current?.focus()
                tool.run()
              }}
            >
              {tool.icon}
              {tool.noun}
            </button>
          ))}
        </div>
      )}
    </span>
  )
}
