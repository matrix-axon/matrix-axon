import type { ComponentChildren } from 'preact'
import { useCallback, useLayoutEffect, useRef, useState } from 'preact/hooks'
import type { components } from '../api/schema'
import { rowWindow } from './virtual-window'

type PageMember = components['schemas']['PageMember']

const WINDOW_THRESHOLD = 100
const OVERSCAN = 8
const INITIAL_ROWS = 24

/**
 * Keep regular rows for short rosters. A long roster uses fixed-height rows
 * in the panel's own scrollport, with at most one extra row to retain focus
 * when the user scrolls it away. The full roster still drives search counts.
 */
export function RoomMemberList({
  members,
  ownUserId,
  renderMember,
}: {
  members: readonly PageMember[]
  ownUserId: string | null
  renderMember(member: PageMember): ComponentChildren
}) {
  const list = useRef<HTMLOListElement>(null)
  const panel = useRef<HTMLElement | null>(null)
  const [geometry, setGeometry] = useState({ offset: 0, viewport: 0, pitch: 0 })
  const [focusedId, setFocusedId] = useState<string | undefined>()
  const pendingFocus = useRef<{ index: number; backwards: boolean } | null>(
    null,
  )
  const windowed = members.length > WINDOW_THRESHOLD

  const measure = useCallback(() => {
    const container = panel.current
    const element = list.current
    const row = element?.firstElementChild
    if (container === null || element === null || row == null) return
    const offset =
      container.getBoundingClientRect().top +
      container.clientTop -
      element.getBoundingClientRect().top
    const viewport = container.clientHeight
    const pitch = row.getBoundingClientRect().height
    setGeometry((previous) =>
      previous.offset === offset &&
      previous.viewport === viewport &&
      previous.pitch === pitch
        ? previous
        : { offset, viewport, pitch },
    )
  }, [])

  useLayoutEffect(() => {
    if (!windowed) return
    const container = list.current?.closest<HTMLElement>('.room-info-panel')
    if (!container) return
    panel.current = container
    let frame = 0
    const schedule = () => {
      if (frame) return
      frame = requestAnimationFrame(() => {
        frame = 0
        measure()
      })
    }
    container.addEventListener('scroll', schedule, { passive: true })
    const observer =
      typeof ResizeObserver === 'undefined'
        ? null
        : new ResizeObserver(schedule)
    observer?.observe(container)
    // Details, status text and other sections above the list can resize
    // independently of the panel. Recompute where the list begins.
    for (const section of container.children) observer?.observe(section)
    return () => {
      if (frame) cancelAnimationFrame(frame)
      container.removeEventListener('scroll', schedule)
      observer?.disconnect()
      panel.current = null
    }
  }, [windowed, measure])

  useLayoutEffect(() => {
    if (windowed) measure()
    const target = pendingFocus.current
    if (!target) return
    const buttons = list.current?.querySelectorAll<HTMLButtonElement>(
      `[data-member-index="${target.index}"] button:enabled`,
    )
    const button = target.backwards
      ? buttons?.[buttons.length - 1]
      : buttons?.[0]
    if (button) {
      pendingFocus.current = null
      button.focus()
    }
  })

  const { offset, viewport, pitch } = geometry
  const { start, end } = !windowed
    ? { start: 0, end: members.length }
    : pitch > 0 && viewport > 0
      ? rowWindow(
          members.length,
          pitch,
          Math.min(offset, (members.length - 1) * pitch),
          viewport,
          OVERSCAN,
        )
      : { start: 0, end: Math.min(INITIAL_ROWS, members.length) }
  const indexes = Array.from(
    { length: end - start },
    (_, index) => start + index,
  )
  if (windowed && focusedId !== undefined) {
    const focused = members.findIndex((member) => member.user_id === focusedId)
    if (focused >= 0 && focused < start) indexes.unshift(focused)
    if (focused >= end) indexes.push(focused)
  }

  return (
    <ol
      class={windowed ? 'member-list member-list-windowed' : 'member-list'}
      role="list"
      ref={list}
      style={windowed ? { '--member-count': members.length } : undefined}
      onFocusIn={(event) => {
        const row = (event.target as HTMLElement).closest<HTMLElement>(
          '.member-row',
        )
        setFocusedId(row?.dataset.memberId)
      }}
      onFocusOut={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget as Node | null)) {
          setFocusedId(undefined)
        }
      }}
      onKeyDown={(event) => {
        const container = panel.current
        if (
          event.key !== 'Tab' ||
          event.defaultPrevented ||
          !windowed ||
          !container ||
          pitch <= 0
        )
          return
        const row = (event.target as HTMLElement).closest<HTMLElement>(
          '.member-row',
        )
        if (row === null) return
        const buttons = row.querySelectorAll('button:enabled')
        const backwards = event.shiftKey
        if (
          event.target !==
          (backwards ? buttons[0] : buttons[buttons.length - 1])
        )
          return

        const step = backwards ? -1 : 1
        let next = Number(row.dataset.memberIndex) + step
        // The viewer's own row has no DM button.
        if (
          members[next]?.user_id === ownUserId &&
          members[next]?.membership !== 'invite'
        )
          next += step
        if (next < 0 || next >= members.length || (next >= start && next < end))
          return
        event.preventDefault()
        pendingFocus.current = { index: next, backwards }
        const rowTop = next * pitch
        const nextOffset = backwards ? rowTop : rowTop + pitch - viewport
        container.scrollTop += nextOffset - offset
        measure()
      }}
    >
      {indexes.map((index) => {
        const member = members[index]!
        return (
          <li
            key={member.user_id}
            class="member-row"
            data-member-id={member.user_id}
            data-member-index={index}
            aria-posinset={windowed ? index + 1 : undefined}
            aria-setsize={windowed ? members.length : undefined}
            style={windowed ? { '--member-index': index } : undefined}
          >
            {renderMember(member)}
          </li>
        )
      })}
    </ol>
  )
}
