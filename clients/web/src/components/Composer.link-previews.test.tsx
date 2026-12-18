import {
  act,
  fireEvent,
  render,
  screen,
  waitFor,
} from '@testing-library/preact'
import { signal } from '@preact/signals'
import { afterEach, describe, expect, it, vi } from 'vitest'
import type { CompositeAuthProvider } from '../auth/composite'
import { connectLinkPreviewCacheReset } from '../services'
import { Composer, type ComposerLinkPreviewOptions } from './Composer'
import {
  createLinkPreviewCache,
  type PreviewSources,
} from '../composer-link-previews'
import { LinkPreviewError, type DeviceLinkPreview } from '../platform'
import { messageCards, type EditPreviewSeed } from '../edit-link-previews'

/** The composer's link-preview cards (ADR 0132 § 5), driven as a user would. */

const A = 'https://a.example.org/x'
const B = 'https://b.example.org/y'

afterEach(() => vi.useRealTimers())

function deferredDevice() {
  const pending: {
    url: string
    signal: AbortSignal
    resolve: (preview: DeviceLinkPreview) => void
    reject: (error: unknown) => void
  }[] = []
  const device = vi.fn(
    (url: string, signal: AbortSignal) =>
      new Promise<DeviceLinkPreview>((resolve, reject) =>
        pending.push({ url, signal, resolve, reject }),
      ),
  )
  return { device, pending }
}

function setup({
  sources,
  initialValue = '',
  markerFits = vi.fn(async () => true),
  attachments,
  onCommand,
  edit,
}: {
  sources: PreviewSources
  initialValue?: string
  markerFits?: ComposerLinkPreviewOptions['markerFits']
  attachments?: Parameters<typeof Composer>[0]['attachments']
  onCommand?: Parameters<typeof Composer>[0]['onCommand']
  edit?: ComposerLinkPreviewOptions['edit']
}) {
  const onSubmit = vi.fn(async () => true)
  const linkPreviews: ComposerLinkPreviewOptions = {
    sources,
    cache: createLinkPreviewCache(),
    markerFits,
    edit,
  }
  const view = (value: string) => (
    <Composer
      placeholder="Message"
      initialValue={value}
      onSubmit={onSubmit}
      linkPreviews={linkPreviews}
      attachments={attachments}
      onCommand={onCommand}
    />
  )
  const utils = render(view(initialValue))
  const textarea = utils.getByRole('textbox') as HTMLTextAreaElement
  const type = (value: string) =>
    fireEvent.input(textarea, { target: { value } })
  /** Types `value` a character at a time after `from`, as a keyboard does. */
  const typeOut = (value: string, from = '') => {
    for (let i = from.length + 1; i <= value.length; i += 1)
      type(value.slice(0, i))
  }
  const paste = (value: string) =>
    fireEvent.input(textarea, {
      target: { value },
      inputType: 'insertFromPaste',
    })
  const send = () => fireEvent.submit(textarea.closest('form')!)
  const syncDraft = (value: string) => utils.rerender(view(value))
  return {
    ...utils,
    onSubmit,
    textarea,
    type,
    typeOut,
    paste,
    send,
    markerFits,
    syncDraft,
  }
}

const cards = () =>
  screen.queryByRole('list', { name: 'Link previews to send' })

describe('Composer link previews', () => {
  it('shows a card for a typed link once it is complete, and sends it', async () => {
    vi.useFakeTimers()
    const { device, pending } = deferredDevice()
    const { type, typeOut, send, onSubmit } = setup({
      sources: { setting: 'device', device },
    })
    typeOut(`read ${A}`)
    expect(cards()).toBeNull()
    type(`read ${A} `)
    expect(screen.getByText('Loading preview…')).toBeTruthy()
    await act(async () => {
      await vi.advanceTimersByTimeAsync(400)
    })
    expect(device).toHaveBeenCalledWith(A, expect.any(AbortSignal))
    pending[0].resolve({ url: A, title: 'An article', imageUnavailable: false })
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0)
    })
    expect(screen.getByText('An article')).toBeTruthy()
    expect(screen.getByText('a.example.org')).toBeTruthy()

    send()
    expect(onSubmit).toHaveBeenCalledWith(`read ${A}`, undefined, {
      draft: {
        cards: [
          {
            matchedUrl: A,
            title: 'An article',
            description: null,
            siteName: null,
            image: null,
          },
        ],
        discarded: new Set(),
        askFirst: false,
        asked: new Set([A]),
        kept: [],
        opened: new Set(),
      },
      allowUnmarked: false,
    })
    // The next draft starts clean.
    expect(cards()).toBeNull()
  })

  it('previews a capitalized link and sends it with a lowercase scheme', async () => {
    // A keyboard capitalizes a message's first word: `Https://…`.
    const { device, pending } = deferredDevice()
    const { type, send, onSubmit } = setup({
      sources: { setting: 'device', device },
    })
    type(`Https://a.example.org/x`)
    type(`Https://a.example.org/x `)
    await waitFor(() =>
      expect(device).toHaveBeenCalledWith(A, expect.any(AbortSignal)),
    )
    pending[0].resolve({ url: A, title: 'An article', imageUnavailable: false })
    await screen.findByText('An article')
    send()
    expect(onSubmit).toHaveBeenCalledWith(A, undefined, {
      draft: {
        cards: [
          {
            matchedUrl: A,
            title: 'An article',
            description: null,
            siteName: null,
            image: null,
          },
        ],
        discarded: new Set(),
        askFirst: false,
        asked: new Set([A]),
        kept: [],
        opened: new Set(),
      },
      allowUnmarked: false,
    })
  })

  it('leaves a capitalized scheme alone in code inside a quote or list', () => {
    const { type, send, onSubmit } = setup({ sources: { setting: 'off' } })
    const text =
      '> ```\n> Https://a.example.org/x\n> ```\n\n- item\n\n  ```\n  Https://b.example.org/y\n  ```\n\nHttps://c.example.org/z'
    type(text)
    send()
    expect(onSubmit).toHaveBeenCalledWith(
      text.replace('Https://c.', 'https://c.'),
      undefined,
      expect.anything(),
    )
  })

  it('looks a pasted link up at once', () => {
    const { device } = deferredDevice()
    const { paste } = setup({ sources: { setting: 'device', device } })
    paste(A)
    expect(device).toHaveBeenCalledTimes(1)
  })

  it("looks up at once a link a soft keyboard's clipboard inserts as typing", () => {
    const { device } = deferredDevice()
    const { textarea } = setup({ sources: { setting: 'device', device } })
    fireEvent.input(textarea, { target: { value: 'see ' } })
    fireEvent.input(textarea, {
      target: { value: `see ${A}` },
      inputType: 'insertText',
    })
    expect(device).toHaveBeenCalledWith(A, expect.any(AbortSignal))
  })

  it('forgets that a ready link is complete once it leaves the draft', async () => {
    const { device, pending } = deferredDevice()
    const { type } = setup({ sources: { setting: 'device', device } })
    type(`${A} `)
    await waitFor(() => expect(device).toHaveBeenCalledTimes(1))
    pending[0].resolve({ url: A, title: 'An article', imageUnavailable: false })
    await screen.findByText('An article')

    type(`[An article](${A})`)
    expect(screen.getByText('An article')).toBeTruthy()
    type(`[An article](${B})`)
    expect(cards()).toBeNull()
    type(`[An article](${A})`)
    expect(cards()).toBeNull()
    type(`[An article](${A}) `)
    expect(screen.getByText('An article')).toBeTruthy()
    type(`[An article](${A})`)
    expect(screen.getByText('An article')).toBeTruthy()
    expect(device).toHaveBeenCalledTimes(1)
  })

  it('discards a card with its X and sends the discard record', async () => {
    const { device, pending } = deferredDevice()
    const { paste, send, onSubmit } = setup({
      sources: { setting: 'device', device },
    })
    paste(`${A} `)
    fireEvent.click(
      screen.getByRole('button', {
        name: 'Remove the preview of a.example.org',
      }),
    )
    expect(pending[0].signal.aborted).toBe(true)
    expect(cards()).toBeNull()
    send()
    // A discarded link in the body waits for the marker check (§ 6).
    await waitFor(() =>
      expect(onSubmit).toHaveBeenCalledWith(A, undefined, {
        draft: {
          cards: [],
          discarded: new Set([A]),
          askFirst: false,
          asked: new Set(),
          kept: [],
          opened: new Set(),
        },
        allowUnmarked: false,
      }),
    )
  })

  it('never looks up a link in a restored draft', async () => {
    vi.useFakeTimers()
    const { device } = deferredDevice()
    const { type } = setup({
      sources: { setting: 'device', device },
      initialValue: `restored ${A} `,
    })
    type(`restored ${A} and more `)
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000)
    })
    expect(device).not.toHaveBeenCalled()
    expect(cards()).toBeNull()
  })

  it('clears a ready card when it restores a replacement draft with the same link', async () => {
    const { device, pending } = deferredDevice()
    const { type, textarea, syncDraft } = setup({
      sources: { setting: 'device', device },
    })
    type(`${A} `)
    await waitFor(() => expect(device).toHaveBeenCalledTimes(1))
    pending[0].resolve({ url: A, title: 'An article', imageUnavailable: false })
    await screen.findByText('An article')

    const labeled = `[An article](${A})`
    type(labeled)
    syncDraft(labeled)
    expect(screen.getByText('An article')).toBeTruthy()

    const restored = `Read ${labeled}`
    syncDraft(restored)
    expect(textarea.value).toBe(restored)
    expect(cards()).toBeNull()
    type(`${restored} later `)
    expect(cards()).toBeNull()
    expect(device).toHaveBeenCalledTimes(1)
  })

  it('shows no cards while a file is staged', () => {
    const { device } = deferredDevice()
    const { paste } = setup({
      sources: { setting: 'device', device },
      attachments: {
        items: [
          {
            id: '1',
            file: new File(['x'], 'a.txt', { type: 'text/plain' }),
            previewUrl: null,
          },
        ],
        skipped: 0,
        skippedReason: null,
        totalBytes: 1,
        onRemove: () => {},
      },
    })
    paste(A)
    expect(device).not.toHaveBeenCalled()
    expect(cards()).toBeNull()
  })

  it('never looks up a link in a pasted slash command', () => {
    // `/spoiler <link>` must not reach the site, not even for a lookup that
    // is cancelled a moment later (review of PR 3).
    const { device } = deferredDevice()
    const { paste, type } = setup({
      sources: { setting: 'device', device },
      onCommand: () => true,
    })
    paste(`/spoiler ${A}`)
    type(`/spoiler ${A} more `)
    expect(device).not.toHaveBeenCalled()
    expect(cards()).toBeNull()
    // Leaving the command behind makes the link an ordinary added one.
    type(`spoiler ${A} more `)
    expect(cards()).not.toBeNull()
  })

  it('keeps a result that lands during sign-out out of the shared cache', async () => {
    const signedIn = signal(true)
    const cache = createLinkPreviewCache()
    const stop = connectLinkPreviewCacheReset(
      { signedIn } as unknown as CompositeAuthProvider,
      cache,
    )
    const { device, pending } = deferredDevice()
    const Host = () =>
      signedIn.value ? (
        <Composer
          placeholder="Message"
          onSubmit={async () => true}
          linkPreviews={{
            sources: { setting: 'device', device },
            cache,
            markerFits: async () => true,
          }}
        />
      ) : (
        <p>Signed out</p>
      )
    render(<Host />)
    fireEvent.input(screen.getByRole('textbox'), {
      target: { value: A },
      inputType: 'insertFromPaste',
    })
    pending[0].resolve({
      url: A,
      title: 'Previous session',
      imageUnavailable: false,
    })
    await Promise.resolve()
    signedIn.value = false
    await Promise.resolve()
    await Promise.resolve()
    await waitFor(() => expect(screen.getByText('Signed out')).toBeTruthy())
    stop()
    expect(cache.get(A)).toBeUndefined()
  })

  it('explains a failed lookup and offers the homeserver only on request', async () => {
    const { device, pending } = deferredDevice()
    const homeserver = vi.fn(async () => ({
      title: 'From the homeserver',
      description: null,
      siteName: null,
      image: null,
      imageLost: false,
    }))
    const { paste } = setup({
      sources: { setting: 'device+homeserver', device, homeserver },
    })
    paste(A)
    pending[0].reject(new LinkPreviewError('public_ipv4_required'))
    await waitFor(() =>
      expect(screen.getByText(/No IPv4 address was found/)).toBeTruthy(),
    )
    // The homeserver can still attach it: not the final wording.
    expect(screen.getByText('Not attached')).toBeTruthy()
    expect(screen.queryByText('Preview won’t be sent')).toBeNull()
    expect(homeserver).not.toHaveBeenCalled()
    fireEvent.click(screen.getByRole('button', { name: 'Try homeserver' }))
    expect(homeserver).toHaveBeenCalledWith(A, expect.any(AbortSignal))
    await waitFor(() =>
      expect(screen.getByText('From the homeserver')).toBeTruthy(),
    )
  })

  it('draws a card a send would not carry as unfinished, and says so', async () => {
    const { device, pending } = deferredDevice()
    const { paste } = setup({ sources: { setting: 'device', device } })
    const card = (host: string) =>
      screen.getByText(host).closest('li') as HTMLElement
    paste(`${A} ${B}`)
    // Loading: unfinished, and the strip's bar says not every card goes.
    expect(card('a.example.org').dataset.state).toBe('loading')
    expect(screen.getAllByText('Not attached yet')).toHaveLength(2)
    expect(cards()!.hasAttribute('data-pending')).toBe(true)

    pending[0].resolve({ url: A, title: 'An article', imageUnavailable: false })
    await waitFor(() =>
      expect(card('a.example.org').dataset.state).toBe('ready'),
    )
    expect(screen.getAllByText('Not attached yet')).toHaveLength(1)
    expect(cards()!.hasAttribute('data-pending')).toBe(true)
    // It was drawn dashed, so it flashes as it turns solid.
    expect(card('a.example.org').hasAttribute('data-turned-ready')).toBe(true)

    pending[1].reject(new LinkPreviewError('timeout'))
    await waitFor(() =>
      expect(card('b.example.org').dataset.state).toBe('failed'),
    )
    expect(screen.getByText('Preview won’t be sent')).toBeTruthy()
    expect(screen.queryByText('Not attached yet')).toBeNull()
    expect(cards()!.hasAttribute('data-pending')).toBe(true)

    fireEvent.click(
      screen.getByRole('button', {
        name: 'Remove the preview of b.example.org',
      }),
    )
    // Every card left goes with the message: the bar is solid again.
    expect(cards()!.hasAttribute('data-pending')).toBe(false)
  })

  it('starts a browser card at the homeserver offer', () => {
    const homeserver = vi.fn()
    const { paste } = setup({
      sources: { setting: 'device+homeserver', homeserver },
    })
    paste(A)
    expect(screen.getByText(/It will see the link/)).toBeTruthy()
    // Nothing is loading: no "yet", which would have the user wait.
    expect(screen.getByText('Not attached')).toBeTruthy()
    expect(screen.queryByText('Not attached yet')).toBeNull()
    expect(screen.getByRole('button', { name: 'Try homeserver' })).toBeTruthy()
    expect(homeserver).not.toHaveBeenCalled()
  })

  it('asks before sending a message too long for its marker, keeping the draft', async () => {
    const { device } = deferredDevice()
    const markerFits = vi.fn(async () => false)
    const { paste, send, onSubmit, textarea } = setup({
      sources: { setting: 'device', device },
      markerFits,
    })
    paste(`${A} ${B} `)
    fireEvent.click(
      screen.getByRole('button', {
        name: 'Remove the preview of a.example.org',
      }),
    )
    send()
    await waitFor(() => expect(screen.getByRole('alert')).toBeTruthy())
    expect(markerFits).toHaveBeenCalledWith(`${A} ${B}`, undefined, {
      cards: [],
      discarded: new Set([A]),
      askFirst: false,
      asked: new Set(),
      kept: [],
      opened: new Set(),
    })
    expect(onSubmit).not.toHaveBeenCalled()
    expect(textarea.value).toBe(`${A} ${B} `)

    fireEvent.click(screen.getByRole('button', { name: 'Send anyway' }))
    expect(onSubmit).toHaveBeenCalledWith(`${A} ${B}`, undefined, {
      draft: {
        cards: [],
        discarded: new Set([A]),
        askFirst: false,
        asked: new Set(),
        kept: [],
        opened: new Set(),
      },
      allowUnmarked: true,
    })
    expect(textarea.value).toBe('')
  })

  it('sends without asking when the marker fits', async () => {
    const { device } = deferredDevice()
    const { paste, send, onSubmit } = setup({
      sources: { setting: 'device', device },
    })
    paste(`${A} `)
    fireEvent.click(
      screen.getByRole('button', {
        name: 'Remove the preview of a.example.org',
      }),
    )
    send()
    await waitFor(() => expect(onSubmit).toHaveBeenCalledTimes(1))
    expect(screen.queryByRole('alert')).toBeNull()
  })

  it('does not ask about a message with no discarded link', () => {
    const { device } = deferredDevice()
    const markerFits = vi.fn(async () => false)
    const { paste, send, onSubmit } = setup({
      sources: { setting: 'device', device },
      markerFits,
    })
    paste(`${A} `)
    send()
    expect(markerFits).not.toHaveBeenCalled()
    expect(onSubmit).toHaveBeenCalledTimes(1)
  })

  it('says why a plain http:// link has no card', () => {
    const { device } = deferredDevice()
    const { type, typeOut } = setup({ sources: { setting: 'device', device } })
    const note = () => screen.queryByText('Only https:// links are previewed')
    typeOut('see http://plain.example.org/page')
    expect(note()).toBeNull()
    type('see http://plain.example.org/page ')
    expect(note()).toBeTruthy()
    expect(device).not.toHaveBeenCalled()
    type('see ')
    expect(note()).toBeNull()
  })

  it("re-seeds an edit's cards from a new seed, whatever the text", () => {
    const { device } = deferredDevice()
    const body = `see ${A}`
    const seedWith = (titles: string[]): EditPreviewSeed => {
      const content = {
        msgtype: 'm.text',
        body,
        'm.url_previews': titles.map((title) => ({
          'matrix:matched_url': A,
          'og:title': title,
        })),
      }
      return {
        originalText: body,
        cards: messageCards(content, body),
        addNew: true,
      }
    }
    const options = (seed: EditPreviewSeed): ComposerLinkPreviewOptions => ({
      sources: { setting: 'device', device },
      cache: createLinkPreviewCache(),
      markerFits: async () => true,
      edit: { seed, accountId: 'acct', hasField: true },
    })
    const view = (seed: EditPreviewSeed, initialValue = body) => (
      <Composer
        placeholder="Message"
        initialValue={initialValue}
        onSubmit={vi.fn(async () => true)}
        linkPreviews={options(seed)}
      />
    )
    const { rerender, getByRole } = render(view(seedWith(['Old article'])))
    expect(screen.getByText('Old article')).toBeTruthy()

    // A reopen after a 409: the same text, the message as it now is.
    rerender(view(seedWith([])))
    expect(cards()).toBeNull()

    // A field the user typed in since keeps their text, and still re-seeds.
    fireEvent.input(getByRole('textbox'), {
      target: { value: `typed ${A} ` },
    })
    rerender(view(seedWith(['Restored article']), 'something else'))
    expect((getByRole('textbox') as HTMLTextAreaElement).value).toBe(
      `typed ${A} `,
    )
    expect(screen.getByText('Restored article')).toBeTruthy()
    expect(device).not.toHaveBeenCalled()
  })

  it('submits both the original and newly ready cards after labeling links in edit mode', async () => {
    const { device, pending } = deferredDevice()
    const { type, send, onSubmit } = setup({
      sources: { setting: 'device', device },
      initialValue: A,
      edit: {
        accountId: 'acct',
        hasField: true,
        seed: {
          originalText: A,
          cards: messageCards(
            {
              'm.url_previews': [
                { 'matrix:matched_url': A, 'og:title': 'Original article' },
              ],
            },
            A,
          ),
          addNew: true,
        },
      },
    })
    const originalLink = `[Original](${A})`
    type(originalLink)
    expect(screen.getByText('Original article')).toBeTruthy()
    expect(device).not.toHaveBeenCalled()

    type(`${originalLink} ${B} `)
    await waitFor(() => expect(device).toHaveBeenCalledTimes(1))
    expect(pending[0].url).toBe(B)
    pending[0].resolve({
      url: B,
      title: 'New article',
      imageUnavailable: false,
    })
    await screen.findByText('New article')

    const labeled = `${originalLink} [New](${B})`
    type(labeled)
    expect(screen.getByText('New article')).toBeTruthy()
    send()
    await waitFor(() =>
      expect(onSubmit).toHaveBeenCalledWith(labeled, undefined, {
        draft: {
          cards: [
            {
              matchedUrl: B,
              title: 'New article',
              description: null,
              siteName: null,
              image: null,
            },
          ],
          kept: [A],
          opened: new Set([A]),
          discarded: new Set(),
          askFirst: false,
          asked: new Set([B]),
        },
        allowUnmarked: false,
      }),
    )
    expect(device).toHaveBeenCalledTimes(1)
  })

  it('makes no cards when previews are off', () => {
    const { device } = deferredDevice()
    const { paste, send, onSubmit } = setup({
      sources: { setting: 'off', device },
    })
    paste(`${A} `)
    expect(device).not.toHaveBeenCalled()
    send()
    // Still a preview-authoring composer: the parent decides the field.
    expect(onSubmit).toHaveBeenCalledWith(A, undefined, {
      draft: {
        cards: [],
        discarded: new Set(),
        askFirst: false,
        asked: new Set(),
        kept: [],
        opened: new Set(),
      },
      allowUnmarked: false,
    })
  })
})
