import { act, fireEvent, render, waitFor } from '@testing-library/preact'
import { useState } from 'preact/hooks'
import { describe, expect, it, vi } from 'vitest'
import { bindBackButton, useBackDismiss } from './back-dismiss'
import { useModalFocus } from './components/use-modal-focus'
import { useShortcuts } from './shortcuts'
import { fakeBackButton } from './test/back-button'

function Popup({ name, onClose }: { name: string; onClose: () => void }) {
  useBackDismiss(true, onClose)
  return <p>{name}</p>
}

function Modal({ busy, onClose }: { busy: boolean; onClose: () => void }) {
  const { containerRef } = useModalFocus<HTMLDivElement>()
  useShortcuts(
    {
      Escape: (event) => {
        event.preventDefault()
        if (!busy) onClose()
      },
    },
    { whileTyping: true, capture: true },
  )
  return (
    <div ref={containerRef} role="dialog">
      <input aria-label="name" />
    </div>
  )
}

function TwoPopups() {
  const [open, setOpen] = useState<string[]>([])
  const close = (name: string) =>
    setOpen((current) => current.filter((other) => other !== name))
  return (
    <>
      {['first', 'second'].map((name) => (
        <button key={name} onClick={() => setOpen((c) => [...c, name])}>
          open {name}
        </button>
      ))}
      {open.map((name) => (
        <Popup key={name} name={name} onClose={() => close(name)} />
      ))}
    </>
  )
}

function ModalHost({
  busy = false,
  behind,
}: {
  busy?: boolean
  behind: () => void
}) {
  const [open, setOpen] = useState(true)
  useShortcuts({ Escape: behind }, { whileTyping: true })
  return open ? <Modal busy={busy} onClose={() => setOpen(false)} /> : <p />
}

describe('Android Back (#1590)', () => {
  it('listens only while something is open, and closes the newest first', async () => {
    const back = fakeBackButton()
    const view = render(<TwoPopups />)
    expect(back.listening()).toBe(false)

    fireEvent.click(view.getByText('open first'))
    await waitFor(() => expect(back.listening()).toBe(true))
    fireEvent.click(view.getByText('open second'))
    await view.findByText('second')

    back.press()
    await waitFor(() => expect(view.queryByText('second')).toBeNull())
    expect(view.queryByText('first')).not.toBeNull()
    expect(back.listening()).toBe(true)

    back.press()
    await waitFor(() => expect(view.queryByText('first')).toBeNull())
    await waitFor(() => expect(back.listening()).toBe(false))
    expect(back.listens()).toBe(1)
  })

  it('closes a modal before a panel that mounted behind it later', async () => {
    const back = fakeBackButton()
    const panelClosed = vi.fn()
    const modalClosed = vi.fn()
    // A notification tap can mount the thread panel under an open dialog.
    const page = (panel: boolean) => (
      <>
        <Modal busy={false} onClose={modalClosed} />
        {panel && <Popup name="panel" onClose={panelClosed} />}
      </>
    )
    const view = render(page(false))
    await waitFor(() => expect(back.listening()).toBe(true))
    view.rerender(page(true))
    await view.findByText('panel')
    // The panel registers in an effect, after its text is on screen.
    await act(async () => {})

    back.press()

    expect(modalClosed).toHaveBeenCalledTimes(1)
    expect(panelClosed).not.toHaveBeenCalled()
  })

  it('closes a modal through its own Escape, leaving what is behind alone', async () => {
    const back = fakeBackButton()
    const behind = vi.fn()
    const view = render(<ModalHost behind={behind} />)
    await waitFor(() => expect(back.listening()).toBe(true))

    back.press()
    await waitFor(() => expect(view.queryByRole('dialog')).toBeNull())
    expect(behind.mock.calls.every(([event]) => event.defaultPrevented)).toBe(
      true,
    )
  })

  it('leaves a modal up when its Escape refuses to close it', async () => {
    const back = fakeBackButton()
    const view = render(<ModalHost busy behind={() => {}} />)
    await waitFor(() => expect(back.listening()).toBe(true))

    back.press()
    expect(view.queryByRole('dialog')).not.toBeNull()
  })

  it('tries to listen again after a failure', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const listen = vi.fn(() => Promise.reject(new Error('denied')))
    const disconnect = bindBackButton(listen)
    const view = render(<TwoPopups />)

    fireEvent.click(view.getByText('open first'))
    await waitFor(() => expect(warn).toHaveBeenCalled())
    fireEvent.click(view.getByText('open second'))
    await waitFor(() => expect(listen).toHaveBeenCalledTimes(2))

    disconnect()
    warn.mockRestore()
  })
})
