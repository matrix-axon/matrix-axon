import { signal } from '@preact/signals'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/preact'
import { afterEach, describe, expect, it, vi } from 'vitest'
import type { TimelineEvent, TimelineStore } from '../stores/timeline'
import { EventTime, UnsentStatus, formatEventTime } from './EventStatus'

describe('formatEventTime', () => {
  it('renders compact 12-hour row timestamps', () => {
    expect(formatEventTime(new Date(2026, 6, 16, 7, 26).getTime())).toBe(
      '7:26am',
    )
    expect(formatEventTime(new Date(2026, 6, 16, 17, 5).getTime())).toBe(
      '5:05pm',
    )
    expect(formatEventTime(new Date(2026, 6, 16, 0, 0).getTime())).toBe(
      '12:00am',
    )
    expect(formatEventTime(new Date(2026, 6, 16, 12, 0).getTime())).toBe(
      '12:00pm',
    )
  })
})

function event(overrides: Partial<TimelineEvent> = {}): TimelineEvent {
  return {
    account_id: 'acct',
    event_id: '$event',
    room_id: '!room:hs',
    sender: '@alice:hs',
    origin_ts: new Date(2026, 6, 16, 7, 26).getTime(),
    arrival_order: new Date(2026, 6, 16, 7, 26).getTime(),
    type: 'm.room.message',
    body: 'hello',
    content: { msgtype: 'm.text', body: 'hello' },
    redacted: false,
    edited: false,
    edit_count: 0,
    ...overrides,
  } as TimelineEvent
}

afterEach(() => {
  cleanup()
  vi.useRealTimers()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

describe('EventTime event permalink copy', () => {
  it('copies a Matrix.to room-event link from confirmed timestamps', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    const { getByRole, findByRole } = render(<EventTime event={event()} />)

    fireEvent.click(getByRole('button', { name: 'Copy link' }))

    await waitFor(() =>
      expect(writeText).toHaveBeenCalledWith(
        'https://matrix.to/#/!room%3Ahs/%24event?via=hs',
      ),
    )
    expect((await findByRole('status')).textContent).toBe('Copied')
  })

  it('shows copy failure feedback', async () => {
    vi.stubGlobal('navigator', {
      clipboard: { writeText: vi.fn().mockRejectedValue(new Error('denied')) },
    })
    const { getByRole, findByRole } = render(<EventTime event={event()} />)

    fireEvent.click(getByRole('button', { name: 'Copy link' }))

    expect((await findByRole('status')).textContent).toBe('Copy failed')
  })

  it('copies the message body on an enabled timestamp hold without copying the link', async () => {
    vi.useFakeTimers()
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    const { getByRole, findByText } = render(
      <EventTime event={event()} touchHoldEnabled />,
    )
    const timestamp = getByRole('button', {
      name: 'Copy link',
    })

    fireEvent.pointerDown(timestamp, {
      pointerId: 1,
      pointerType: 'touch',
      isPrimary: true,
      clientX: 20,
      clientY: 20,
    })
    await act(async () => {
      vi.advanceTimersByTime(550)
      await Promise.resolve()
    })
    fireEvent.pointerUp(timestamp, {
      pointerId: 1,
      pointerType: 'touch',
      isPrimary: true,
      clientX: 20,
      clientY: 20,
    })
    fireEvent.click(timestamp)

    expect(await findByText('Text copied')).toBeTruthy()
    expect(writeText).toHaveBeenCalledOnce()
    expect(writeText).toHaveBeenCalledWith('hello')
  })

  it('defers the hold copy to release, where the gesture grants clipboard access', async () => {
    vi.useFakeTimers()
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    const { getByRole } = render(<EventTime event={event()} touchHoldEnabled />)
    const timestamp = getByRole('button', { name: 'Copy link' })
    const touch = {
      pointerId: 1,
      pointerType: 'touch',
      isPrimary: true,
      clientX: 20,
      clientY: 20,
    }

    fireEvent.pointerDown(timestamp, touch)
    await act(async () => {
      vi.advanceTimersByTime(550)
      await Promise.resolve()
    })
    expect(writeText).not.toHaveBeenCalled()
    fireEvent.pointerUp(timestamp, touch)
    // Release alone is not an activating event in WKWebView; the click is.
    expect(writeText).not.toHaveBeenCalled()
    fireEvent.click(timestamp)
    expect(writeText).toHaveBeenCalledOnce()
    await act(async () => {
      vi.advanceTimersByTime(1000)
      await Promise.resolve()
    })
    expect(writeText).toHaveBeenCalledOnce()
  })

  it('copies on touchend, once, whichever of it and pointerup comes first', async () => {
    for (const touchEndFirst of [false, true]) {
      vi.useFakeTimers()
      const writeText = vi.fn().mockResolvedValue(undefined)
      vi.stubGlobal('navigator', { clipboard: { writeText } })
      const { getByRole, unmount } = render(
        <EventTime event={event()} touchHoldEnabled />,
      )
      const timestamp = getByRole('button', { name: 'Copy link' })
      const touch = {
        pointerId: 1,
        pointerType: 'touch',
        isPrimary: true,
        clientX: 20,
        clientY: 20,
      }

      fireEvent.pointerDown(timestamp, touch)
      await act(async () => {
        vi.advanceTimersByTime(550)
        await Promise.resolve()
      })
      if (touchEndFirst) fireEvent.touchEnd(timestamp)
      fireEvent.pointerUp(timestamp, touch)
      if (!touchEndFirst) fireEvent.touchEnd(timestamp)
      expect(writeText).toHaveBeenCalledOnce()
      await act(async () => {
        vi.advanceTimersByTime(1000)
        await Promise.resolve()
      })
      expect(writeText).toHaveBeenCalledOnce()
      unmount()
      vi.useRealTimers()
    }
  })

  it('offers a tap-to-copy retry after a refused hold copy, and keeps it up', async () => {
    vi.useFakeTimers()
    const writeText = vi
      .fn()
      .mockRejectedValueOnce(new Error('NotAllowedError'))
      .mockResolvedValueOnce(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    const { getByRole, findByRole, findByText } = render(
      <EventTime event={event()} touchHoldEnabled />,
    )
    const timestamp = getByRole('button', { name: 'Copy link' })
    const touch = {
      pointerId: 1,
      pointerType: 'touch',
      isPrimary: true,
      clientX: 20,
      clientY: 20,
    }
    fireEvent.pointerDown(timestamp, touch)
    await act(async () => {
      vi.advanceTimersByTime(550)
      await Promise.resolve()
    })
    fireEvent.pointerUp(timestamp, touch)
    fireEvent.touchEnd(timestamp)
    await act(async () => {
      vi.advanceTimersByTime(5000)
      await Promise.resolve()
    })

    const retry = await findByRole('button', { name: 'Tap to copy' })
    fireEvent.click(retry)
    expect(await findByText('Text copied')).toBeTruthy()
    expect(writeText).toHaveBeenCalledTimes(2)
    expect(writeText).toHaveBeenLastCalledWith('hello')
  })

  it('drops a pending hold copy when a new press starts', async () => {
    vi.useFakeTimers()
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    const { getByRole } = render(<EventTime event={event()} touchHoldEnabled />)
    const timestamp = getByRole('button', { name: 'Copy link' })
    const touch = {
      pointerId: 1,
      pointerType: 'touch',
      isPrimary: true,
      clientX: 20,
      clientY: 20,
    }

    fireEvent.pointerDown(timestamp, touch)
    await act(async () => {
      vi.advanceTimersByTime(550)
      await Promise.resolve()
    })
    fireEvent.pointerUp(timestamp, touch)
    // Pressed again inside the 400 ms wait, then released as a short tap.
    fireEvent.pointerDown(timestamp, { ...touch, pointerId: 2 })
    fireEvent.touchEnd(timestamp)
    await act(async () => {
      vi.advanceTimersByTime(1000)
      await Promise.resolve()
    })
    expect(writeText).not.toHaveBeenCalled()
  })

  it('copies after release when no click follows', async () => {
    vi.useFakeTimers()
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    const { getByRole } = render(<EventTime event={event()} touchHoldEnabled />)
    const timestamp = getByRole('button', { name: 'Copy link' })
    const touch = {
      pointerId: 1,
      pointerType: 'touch',
      isPrimary: true,
      clientX: 20,
      clientY: 20,
    }

    fireEvent.pointerDown(timestamp, touch)
    await act(async () => {
      vi.advanceTimersByTime(550)
      await Promise.resolve()
    })
    fireEvent.pointerUp(timestamp, touch)
    await act(async () => {
      vi.advanceTimersByTime(400)
      await Promise.resolve()
    })
    expect(writeText).toHaveBeenCalledOnce()
  })

  it('still copies when the browser cancels a completed hold', async () => {
    vi.useFakeTimers()
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    const { getByRole } = render(<EventTime event={event()} touchHoldEnabled />)
    const timestamp = getByRole('button', { name: 'Copy link' })
    const touch = {
      pointerId: 1,
      pointerType: 'touch',
      isPrimary: true,
      clientX: 20,
      clientY: 20,
    }

    fireEvent.pointerDown(timestamp, touch)
    await act(async () => {
      vi.advanceTimersByTime(550)
      await Promise.resolve()
    })
    fireEvent.pointerCancel(timestamp, touch)
    await act(async () => {
      vi.advanceTimersByTime(400)
      await Promise.resolve()
    })
    expect(writeText).toHaveBeenCalledWith('hello')
  })

  it('keeps the primary timestamp hold active through a second touch', async () => {
    vi.useFakeTimers()
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    const { getByRole } = render(<EventTime event={event()} touchHoldEnabled />)
    const timestamp = getByRole('button', { name: 'Copy link' })

    fireEvent.pointerDown(timestamp, {
      pointerId: 1,
      pointerType: 'touch',
      isPrimary: true,
      clientX: 20,
      clientY: 20,
    })
    fireEvent.pointerDown(timestamp, {
      pointerId: 2,
      pointerType: 'touch',
      isPrimary: false,
      clientX: 24,
      clientY: 20,
    })
    fireEvent.pointerUp(timestamp, {
      pointerId: 2,
      pointerType: 'touch',
      isPrimary: false,
      clientX: 24,
      clientY: 20,
    })
    await act(async () => {
      vi.advanceTimersByTime(550)
      await Promise.resolve()
    })
    fireEvent.pointerUp(timestamp, {
      pointerId: 1,
      pointerType: 'touch',
      isPrimary: true,
      clientX: 20,
      clientY: 20,
    })
    fireEvent.click(timestamp)

    expect(writeText).toHaveBeenCalledOnce()
    expect(writeText).toHaveBeenCalledWith('hello')
  })

  it('copies the message body on a desktop double-click without copying the link', async () => {
    vi.useFakeTimers()
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    const { getByRole, getByText } = render(
      <EventTime event={event()} touchHoldEnabled />,
    )
    const timestamp = getByRole('button', {
      name: 'Copy link',
    })

    fireEvent.pointerDown(timestamp, {
      pointerId: 1,
      pointerType: 'mouse',
      isPrimary: true,
    })
    fireEvent.click(timestamp, { detail: 1 })
    fireEvent.pointerDown(timestamp, {
      pointerId: 1,
      pointerType: 'mouse',
      isPrimary: true,
    })
    fireEvent.click(timestamp, { detail: 2 })
    fireEvent(
      timestamp,
      new MouseEvent('dblclick', {
        bubbles: true,
        cancelable: true,
        detail: 2,
      }),
    )
    await act(async () => await Promise.resolve())

    expect(writeText).toHaveBeenCalledOnce()
    expect(writeText).toHaveBeenCalledWith('hello')
    expect(getByText('Text copied')).toBeTruthy()
    act(() => {
      vi.advanceTimersByTime(300)
    })
    expect(writeText).toHaveBeenCalledOnce()
  })

  it('copies the event link after a desktop single-click settles', async () => {
    vi.useFakeTimers()
    const writeText = vi.fn().mockResolvedValue(undefined)
    vi.stubGlobal('navigator', { clipboard: { writeText } })
    const { getByRole } = render(<EventTime event={event()} />)
    const timestamp = getByRole('button', {
      name: 'Copy link',
    })

    fireEvent.pointerDown(timestamp, {
      pointerId: 1,
      pointerType: 'mouse',
      isPrimary: true,
    })
    fireEvent.click(timestamp, { detail: 1 })
    expect(writeText).not.toHaveBeenCalled()

    await act(async () => {
      vi.advanceTimersByTime(300)
      await Promise.resolve()
    })
    expect(writeText).toHaveBeenCalledWith(
      'https://matrix.to/#/!room%3Ahs/%24event?via=hs',
    )
  })

  it('keeps the timestamp native context menu on desktop when hold is enabled', () => {
    const { getByRole } = render(<EventTime event={event()} touchHoldEnabled />)
    const timestamp = getByRole('button', {
      name: 'Copy link',
    })
    const contextMenu = new MouseEvent('contextmenu', {
      bubbles: true,
      cancelable: true,
    })

    timestamp.dispatchEvent(contextMenu)

    expect(contextMenu.defaultPrevented).toBe(false)
  })

  it('suppresses the timestamp context menu during an enabled touch hold', () => {
    const { getByRole } = render(<EventTime event={event()} touchHoldEnabled />)
    const timestamp = getByRole('button', {
      name: 'Copy link',
    })
    fireEvent.pointerDown(timestamp, {
      pointerId: 1,
      pointerType: 'touch',
      isPrimary: true,
    })
    const contextMenu = new MouseEvent('contextmenu', {
      bubbles: true,
      cancelable: true,
    })

    timestamp.dispatchEvent(contextMenu)

    expect(contextMenu.defaultPrevented).toBe(true)
  })

  it('does not offer a copy control for local echoes', () => {
    const { queryByRole, getByText } = render(
      <EventTime
        event={event({
          event_id: 'local:1',
          localEcho: {
            status: 'failed',
            body: 'hello',
            options: {},
            began: { arrival: -1, at: 0 },
          },
        })}
      />,
    )

    expect(queryByRole('button', { name: 'Copy link' })).toBeNull()
    expect(getByText('7:26am')).toBeTruthy()
  })
})

describe('a media send in progress (ADR 0150 § 5)', () => {
  const pending = event({
    event_id: 'local:1',
    localEcho: {
      status: 'pending',
      body: 'cat.png',
      options: {},
      began: { arrival: -1, at: 0 },
    },
  })

  it('shows the percentage while the original uploads, then "Sending…"', async () => {
    const uploadProgress = signal<ReadonlyMap<string, number>>(new Map())
    const { container } = render(
      <EventTime event={pending} uploadProgress={uploadProgress} />,
    )
    const status = () => container.querySelector('.local-echo-status')
    expect(status()?.textContent).toBe('Sending…')

    act(() => {
      uploadProgress.value = new Map([['local:1', 42]])
    })
    expect(status()?.textContent).toBe('Uploading 42%')
    // Announcing every percent would drown out everything else.
    expect(status()?.closest('[role="status"], [aria-live]')).toBeNull()

    act(() => {
      uploadProgress.value = new Map([['local:other', 50]])
    })
    expect(status()?.textContent).toBe('Sending…')
  })

  it('says that an upload stalled, and offers Retry', () => {
    const retrySend = vi.fn(() => Promise.resolve(true))
    const { getByRole, getByText } = render(
      <UnsentStatus
        event={event({
          event_id: 'local:1',
          localEcho: {
            status: 'failed',
            body: 'cat.png',
            options: {},
            began: { arrival: -1, at: 0 },
            uploadStalled: true,
          },
        })}
        timeline={{ retrySend } as unknown as TimelineStore}
      />,
    )
    expect(getByText(/Upload stalled\. Check your connection/)).toBeTruthy()
    fireEvent.click(getByRole('button', { name: 'Retry' }))
    expect(retrySend).toHaveBeenCalledWith('local:1')
  })
})

describe('a send whose outcome is unknown (issue #1379)', () => {
  const unsent = (echo: object) =>
    event({
      event_id: 'local:1',
      localEcho: {
        status: 'unknown',
        body: 'hi',
        options: {},
        began: { arrival: -1, at: 0 },
        ...echo,
      },
    })

  it('does not say it failed, and offers to send again last', () => {
    const retrySend = vi.fn(() => Promise.resolve(true))
    const discardSend = vi.fn()
    const { getAllByRole, getByText, queryByText } = render(
      <UnsentStatus
        event={unsent({})}
        timeline={{ retrySend, discardSend } as unknown as TimelineStore}
      />,
    )
    expect(getByText(/May not have been sent/)).toBeTruthy()
    expect(queryByText(/Failed to send/)).toBeNull()
    const buttons = getAllByRole('button')
    expect(buttons.map((button) => button.textContent)).toEqual([
      'Discard',
      'Send again anyway',
    ])
    fireEvent.click(buttons[0])
    expect(discardSend).toHaveBeenCalledWith('local:1')
    fireEvent.click(buttons[1])
    expect(retrySend).toHaveBeenCalledWith('local:1')
  })

  it('gives the reason and Retry once it reads as failed', () => {
    const { getByRole, getByText } = render(
      <UnsentStatus
        event={unsent({ status: 'failed', unknownReason: 'send timed out' })}
        timeline={{} as TimelineStore}
      />,
    )
    expect(getByText('Failed to send: send timed out')).toBeTruthy()
    expect(getByRole('button', { name: 'Retry' })).toBeTruthy()
  })
})
