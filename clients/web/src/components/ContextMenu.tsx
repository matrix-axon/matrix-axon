import type { ComponentChildren } from 'preact'
import { useCallback, useEffect, useRef } from 'preact/hooks'
import { useShortcuts } from '../shortcuts'
import { BodyPortal } from './BodyPortal'
import { useBackDismiss } from '../back-dismiss'

/** Kept clear between the menu and the viewport's edges. */
const EDGE_GAP_PX = 4

/** Where a context menu opens, in viewport coordinates. */
export interface MenuAnchor {
  x: number
  y: number
  /**
   * The top of the control the menu belongs to. A menu that does not fit
   * below `y` ends here instead, so it never covers that control.
   */
  above?: number
  /**
   * Opened by a touch hold, so the finger is still down. The menu then takes
   * no focus and ignores the click that ends the hold, and a tap outside only
   * closes it.
   */
  touch?: boolean
}

/**
 * Why a menu closed. The caller owns the opener, so it restores focus:
 * `escape` and `tab` before returning (Tab then moves on from the opener),
 * `done` once whatever the action changed has rendered. `outside` leaves
 * focus where the user put it.
 */
export type MenuCloseReason = 'escape' | 'tab' | 'done' | 'outside'

/**
 * The shell of a right-click or touch-hold menu: position, focus, arrow keys
 * and dismissal. Children are `role="menuitem"` (or `menuitemcheckbox`)
 * buttons. The space rail and the room list share it.
 */
export function ContextMenu({
  label,
  anchor,
  onClose,
  children,
}: {
  label: string
  anchor: MenuAnchor
  onClose: (reason: MenuCloseReason) => void
  children: ComponentChildren
}) {
  const root = useRef<HTMLDivElement>(null)
  const menu = useRef<HTMLDivElement | null>(null)
  const pressed = useRef(false)
  const touch = anchor.touch === true
  const place = useCallback(
    (element: HTMLDivElement) => {
      const { width, height } = element.getBoundingClientRect()
      const viewport = window.visualViewport
      const left = (viewport?.offsetLeft ?? 0) + EDGE_GAP_PX
      const top = (viewport?.offsetTop ?? 0) + EDGE_GAP_PX
      const maxX =
        left + (viewport?.width ?? window.innerWidth) - width - 2 * EDGE_GAP_PX
      const maxY =
        top +
        (viewport?.height ?? window.innerHeight) -
        height -
        2 * EDGE_GAP_PX
      const flipped = (anchor.above ?? -Infinity) - height
      const y = anchor.y > maxY && flipped >= top ? flipped : anchor.y
      element.style.left = `${Math.max(left, Math.min(anchor.x, maxX))}px`
      element.style.top = `${Math.max(top, Math.min(y, maxY))}px`
    },
    [anchor],
  )
  const mountMenu = useCallback(
    (element: HTMLDivElement | null) => {
      menu.current = element
      if (element === null) return
      place(element)
      if (!touch) menuItems(element)[0]?.focus()
    },
    [place, touch],
  )

  useEffect(() => {
    const outside = (event: PointerEvent) => {
      if (event.target instanceof Node && !root.current?.contains(event.target))
        onClose('outside')
    }
    const width = window.innerWidth
    const resized = () => {
      // On a phone the address bar and the soft keyboard change the height
      // alone, with the menu's finger perhaps still down.
      if (touch && window.innerWidth === width && menu.current !== null) {
        place(menu.current)
        return
      }
      onClose('outside')
    }
    document.addEventListener('pointerdown', outside)
    window.addEventListener('resize', resized)
    return () => {
      document.removeEventListener('pointerdown', outside)
      window.removeEventListener('resize', resized)
    }
  }, [onClose, place, touch])

  useBackDismiss(true, () => onClose('escape'), { overlay: true })

  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        onClose('escape')
      },
    },
    { whileTyping: true, capture: true },
  )

  const onKeyDown = (event: KeyboardEvent) => {
    // The shortcut above starts listening only after the first paint. This one
    // is here as soon as the menu is.
    if (event.key === 'Escape' && !event.defaultPrevented) {
      event.preventDefault()
      onClose('escape')
      return
    }
    if (event.key === 'Tab') {
      onClose('tab')
      return
    }
    if (menu.current !== null) moveMenuFocus(event, menu.current)
  }

  return (
    <BodyPortal>
      <div
        class="context-menu-layer"
        ref={root}
        onPointerDownCapture={() => (pressed.current = true)}
        // Android's WebView and iOS Safari hit-test a click when they
        // dispatch it, so the click that ends the hold can land on the menu
        // that opened under the finger. Only a press that began here counts. A
        // click with no `detail` came from a keyboard or assistive technology.
        onClickCapture={(event) => {
          if (!touch || pressed.current || event.detail === 0) return
          event.preventDefault()
          event.stopPropagation()
        }}
        // The Menu key's own event follows on key release, and lands on the
        // item this menu has just focused.
        onContextMenu={(event) => event.preventDefault()}
      >
        {touch && (
          // Takes the tap that dismisses the menu, which would otherwise
          // open whatever is under it.
          <div
            class="context-menu-backdrop"
            onClick={() => onClose('outside')}
          />
        )}
        <div
          class="context-menu"
          role="menu"
          aria-label={label}
          ref={mountMenu}
          onKeyDown={onKeyDown}
        >
          {children}
        </div>
      </div>
    </BodyPortal>
  )
}

/** The arrow, Home and End keys of a menu. */
export function moveMenuFocus(event: KeyboardEvent, menu: HTMLElement): void {
  const items = menuItems(menu)
  const current = items.findIndex((item) => item === document.activeElement)
  let next: number
  switch (event.key) {
    case 'ArrowDown':
      next = current + 1
      break
    case 'ArrowUp':
      next = current < 0 ? items.length - 1 : current - 1
      break
    case 'Home':
      next = 0
      break
    case 'End':
      next = items.length - 1
      break
    default:
      return
  }
  event.preventDefault()
  items[(next + items.length) % items.length]?.focus()
}

export function menuItems(menu: HTMLElement): HTMLButtonElement[] {
  return [...menu.querySelectorAll<HTMLButtonElement>('[role^=menuitem]')]
}
