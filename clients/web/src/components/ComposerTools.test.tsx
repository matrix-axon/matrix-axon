import { cleanup, fireEvent, render, screen } from '@testing-library/preact'
import { createRef } from 'preact'
import { afterEach, expect, it, vi } from 'vitest'
import { ComposerTools } from './ComposerTools'

afterEach(cleanup)

const MENU = 'Emoji or poll'

function show(
  separate = false,
  tools: { emoji?: boolean; poll?: boolean } = {},
) {
  const onInsertEmoji = vi.fn()
  const onNewPoll = vi.fn()
  const view = (tall: boolean) => (
    <ComposerTools
      separate={tall}
      emojiButton={createRef()}
      onInsertEmoji={tools.emoji === false ? undefined : onInsertEmoji}
      onNewPoll={tools.poll === false ? undefined : onNewPoll}
    />
  )
  const { rerender } = render(view(separate))
  return {
    onInsertEmoji,
    onNewPoll,
    resize: (tall: boolean) => rerender(view(tall)),
  }
}

const button = (name: string) => screen.queryByRole('button', { name })
const item = (name: string) => screen.queryByRole('menuitem', { name })

it('puts the tools in one menu that the keyboard can walk', () => {
  const { onInsertEmoji, onNewPoll } = show()
  expect(button('Emoji')).toBeNull()
  fireEvent.click(button(MENU)!)
  expect(document.activeElement).toBe(item('Emoji'))
  fireEvent.keyDown(item('Emoji')!, { key: 'ArrowDown' })
  expect(document.activeElement).toBe(item('Poll'))
  fireEvent.click(item('Poll')!)
  expect(onNewPoll).toHaveBeenCalledOnce()
  expect(onInsertEmoji).not.toHaveBeenCalled()
  expect(item('Poll')).toBeNull()
  // For the dialog to give focus back to.
  expect(document.activeElement).toBe(button(MENU))
})

it('closes the menu on Escape, and on a press elsewhere', async () => {
  show()
  fireEvent.click(button(MENU)!)
  await new Promise((resolve) => setTimeout(resolve, 20))
  fireEvent.keyDown(item('Emoji')!, { key: 'Escape' })
  expect(item('Emoji')).toBeNull()
  expect(document.activeElement).toBe(button(MENU))

  fireEvent.click(button(MENU)!)
  await new Promise((resolve) => setTimeout(resolve, 20))
  fireEvent.pointerDown(document.body)
  expect(item('Emoji')).toBeNull()
})

it('gives each tool a button when there is room, and closes the menu', () => {
  const { resize, onInsertEmoji } = show()
  fireEvent.click(button(MENU)!)
  resize(true)
  expect(button(MENU)).toBeNull()
  expect(item('Emoji')).toBeNull()
  expect(button('Create a poll')).not.toBeNull()
  fireEvent.click(button('Emoji')!)
  expect(onInsertEmoji).toHaveBeenCalledOnce()
  resize(false)
  expect(item('Emoji')).toBeNull()
})

it('needs no menu for one tool', () => {
  const { onInsertEmoji } = show(false, { poll: false })
  fireEvent.click(button('Emoji')!)
  expect(onInsertEmoji).toHaveBeenCalledOnce()
})

it('leaves focus in the draft when tapped, so the soft keyboard stays', () => {
  show()
  const draft = document.body.appendChild(document.createElement('textarea'))
  draft.focus()
  const menu = button(MENU)!
  const tap = new Event('pointerdown', { bubbles: true })
  Object.assign(tap, { pointerType: 'touch' })
  fireEvent(menu, tap)
  // `false` means the default was prevented: the browser does not move focus.
  expect(fireEvent.mouseDown(menu)).toBe(false)
  fireEvent.click(menu, { detail: 1 })
  expect(item('Emoji')).not.toBeNull()
  expect(document.activeElement).toBe(draft)
  draft.remove()
})
