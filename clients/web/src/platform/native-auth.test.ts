import { describe, expect, it, vi } from 'vitest'
import { memoryStorage } from '../test/memory-storage'
import { NativeSignInCancelled } from './index'
import {
  KeychainStorage,
  NO_NATIVE_AUTH,
  SHARE_FILE_HEADER,
  loadNativeAuth,
  type RawInvoke,
} from './native-auth'

type Call = (command: string, args?: Record<string, unknown>) => Promise<never>

/** A plugin double: `capabilities`, a Keychain, and a scripted Apple sheet. */
function plugin({
  ios = true,
  keychain = {} as Record<string, string>,
  apple = (): Promise<unknown> => Promise.resolve({ identityToken: 'id-tok' }),
  failWrites = false,
  failLoad = false,
} = {}) {
  const writes: string[] = []
  const call = vi.fn((command: string, args?: Record<string, unknown>) => {
    switch (command) {
      case 'capabilities':
        return Promise.resolve({
          appleSignIn: ios,
          secureStorage: ios,
          shareSheet: ios,
        })
      case 'secret_load':
        if (failLoad) {
          return Promise.reject({ kind: 'failed', message: 'OSStatus -25308' })
        }
        return Promise.resolve({ entries: { ...keychain } })
      case 'secret_set':
        writes.push(`set ${String(args?.key)}`)
        if (failWrites) {
          return Promise.reject({ kind: 'failed', message: 'OSStatus -25308' })
        }
        keychain[String(args?.key)] = String(args?.value)
        return Promise.resolve(null)
      case 'secret_delete':
        writes.push(`delete ${String(args?.key)}`)
        delete keychain[String(args?.key)]
        return Promise.resolve(null)
      case 'apple_sign_in':
        return apple()
      default:
        return Promise.reject(new Error(`unexpected ${command}`))
    }
  }) as unknown as Call
  return { call, keychain, writes }
}

describe('loadNativeAuth', () => {
  it('reports nothing native off iOS', async () => {
    const { call } = plugin({ ios: false })
    const native = await loadNativeAuth(memoryStorage(), call)
    expect(native).toEqual(NO_NATIVE_AUTH)
  })

  it('falls back to the browser behaviour when the plugin cannot answer', async () => {
    const call = vi.fn(() =>
      Promise.reject(new Error('no plugin')),
    ) as unknown as Call
    const native = await loadNativeAuth(memoryStorage(), call)
    expect(native).toEqual(NO_NATIVE_AUTH)
  })

  it('serves what the Keychain holds', async () => {
    const { call } = plugin({ keychain: { 'axon.token': 'kept' } })
    const native = await loadNativeAuth(memoryStorage(), call)
    expect(native.secureStorage?.getItem('axon.token')).toBe('kept')
  })

  it('moves tokens out of localStorage into the Keychain', async () => {
    const legacy = memoryStorage({
      'axon.oauth.session': '{"accessToken":"a"}',
      'axon.other': 'untouched',
    })
    const { call, keychain } = plugin()

    const native = await loadNativeAuth(legacy, call)

    expect(keychain['axon.oauth.session']).toBe('{"accessToken":"a"}')
    expect(native.secureStorage?.getItem('axon.oauth.session')).toBe(
      '{"accessToken":"a"}',
    )
    expect(legacy.getItem('axon.oauth.session')).toBeNull()
    expect(legacy.getItem('axon.other')).toBe('untouched')
  })

  it('keeps the localStorage copy when the Keychain refuses it', async () => {
    const legacy = memoryStorage({ 'axon.token': 'only-copy' })
    const { call } = plugin({ failWrites: true })
    vi.spyOn(console, 'warn').mockImplementation(() => {})

    await loadNativeAuth(legacy, call)

    expect(legacy.getItem('axon.token')).toBe('only-copy')
  })

  it('prefers a Keychain entry over a stale localStorage one', async () => {
    const legacy = memoryStorage({ 'axon.token': 'stale' })
    const { call } = plugin({ keychain: { 'axon.token': 'current' } })

    const native = await loadNativeAuth(legacy, call)

    expect(native.secureStorage?.getItem('axon.token')).toBe('current')
    expect(legacy.getItem('axon.token')).toBeNull()
  })

  it('leaves the localStorage copy alone when the Keychain cannot be read', async () => {
    // An unreadable Keychain looks empty, so a stale legacy copy would look
    // newer than the real entry and be written over it.
    const legacy = memoryStorage({ 'axon.token': 'stale' })
    const { call, keychain, writes } = plugin({
      keychain: { 'axon.token': 'current' },
      failLoad: true,
    })
    vi.spyOn(console, 'warn').mockImplementation(() => {})

    const native = await loadNativeAuth(legacy, call)

    expect(writes).toEqual([])
    expect(keychain['axon.token']).toBe('current')
    expect(legacy.getItem('axon.token')).toBe('stale')
    expect(native.secureStorage?.getItem('axon.token')).toBeNull()
  })

  it('passes the nonce through and returns the identity token', async () => {
    const { call } = plugin()
    const native = await loadNativeAuth(memoryStorage(), call)

    await expect(native.appleSignIn?.('nonce+/=')).resolves.toBe('id-tok')
    expect(call).toHaveBeenCalledWith('apple_sign_in', { nonce: 'nonce+/=' })
  })

  it('turns a dismissed sheet into NativeSignInCancelled', async () => {
    const { call } = plugin({
      apple: () =>
        Promise.reject({ kind: 'cancelled', message: 'user cancelled' }),
    })
    const native = await loadNativeAuth(memoryStorage(), call)

    await expect(native.appleSignIn?.('n')).rejects.toBeInstanceOf(
      NativeSignInCancelled,
    )
  })

  it('reports other Apple failures as errors with their message', async () => {
    const { call } = plugin({
      apple: () => Promise.reject({ kind: 'failed', message: 'error 1000' }),
    })
    const native = await loadNativeAuth(memoryStorage(), call)

    await expect(native.appleSignIn?.('n')).rejects.toThrow('error 1000')
  })
})

describe('KeychainStorage', () => {
  it('lands writes in the order they were made', async () => {
    const { call, keychain, writes } = plugin()
    const storage = new KeychainStorage(new Map(), call)

    storage.setItem('axon.oauth.session', 'refreshed')
    storage.removeItem('axon.oauth.session')
    await storage.settled()

    expect(writes).toEqual([
      'set axon.oauth.session',
      'delete axon.oauth.session',
    ])
    expect(keychain).toEqual({})
    expect(storage.getItem('axon.oauth.session')).toBeNull()
  })

  it('reports a failed write once, and keeps writing after it', async () => {
    const { call } = plugin({ failWrites: true })
    vi.spyOn(console, 'warn').mockImplementation(() => {})
    const storage = new KeychainStorage(new Map(), call)

    storage.setItem('a', '1')
    storage.removeItem('a')
    await expect(storage.settled()).rejects.toThrow('a Keychain write failed')
    await expect(storage.settled()).resolves.toBeUndefined()
  })
})

describe('the native share sheet', () => {
  /** A raw-invoke double that records what crossed the bridge. */
  function bridge(answer: () => Promise<unknown>) {
    const sent: { command: string; body: Uint8Array; line: unknown }[] = []
    const send = (async (command, body, headers) => {
      sent.push({
        command,
        body,
        line: JSON.parse(decodeURIComponent(headers[SHARE_FILE_HEADER])),
      })
      return answer()
    }) as RawInvoke
    return { send, sent }
  }

  it('is absent where the plugin has no sheet', async () => {
    const native = await loadNativeAuth(
      memoryStorage(),
      plugin({ ios: false }).call,
    )
    expect(native.shareFile).toBeNull()
  })

  it('sends the bytes raw, with the name and the anchor in a header', async () => {
    const { send, sent } = bridge(() => Promise.resolve({ completed: true }))
    const native = await loadNativeAuth(memoryStorage(), plugin().call, send)
    const button = document.createElement('button')
    document.body.appendChild(button)
    button.getBoundingClientRect = () =>
      ({ left: 10, top: 20, width: 44, height: 44 }) as DOMRect

    try {
      const outcome = await native.shareFile!({
        blob: new Blob([new Uint8Array([1, 2, 3])]),
        filename: 'café.jpg',
        anchor: button,
      })

      expect(outcome).toBe('shared')
      expect(sent[0]?.command).toBe('share_file')
      expect(Array.from(sent[0]?.body ?? [])).toEqual([1, 2, 3])
      expect(sent[0]?.line).toEqual({
        filename: 'café.jpg',
        anchor: { x: 10, y: 20, width: 44, height: 44 },
      })
    } finally {
      button.remove()
    }
  })

  it('sends no anchor for a button the viewer has already unmounted', async () => {
    // A detached element measures as a zero rect at the origin, which would
    // aim the popover at the top-left corner.
    const { send, sent } = bridge(() => Promise.resolve({ completed: true }))
    const native = await loadNativeAuth(memoryStorage(), plugin().call, send)

    await native.shareFile!({
      blob: new Blob(['x']),
      filename: 'a.jpg',
      anchor: document.createElement('button'),
    })

    expect(sent[0]?.line).toEqual({ filename: 'a.jpg', anchor: null })
  })

  it('tells a dismissed sheet, a failed activity and no sheet apart', async () => {
    const file = { blob: new Blob(['x']), filename: 'a.jpg' }
    const outcome = async (answer: () => Promise<unknown>) => {
      const native = await loadNativeAuth(
        memoryStorage(),
        plugin().call,
        bridge(answer).send,
      )
      return native.shareFile!(file)
    }

    // Dismissed, or a second request while a sheet is already up.
    await expect(
      outcome(() => Promise.resolve({ completed: false })),
    ).resolves.toBe('cancelled')
    // Shown, but the chosen activity failed: no fallback dialog.
    await expect(
      outcome(() =>
        Promise.resolve({
          completed: false,
          error: 'ALAssetsLibraryErrorDomain -3311',
        }),
      ),
    ).resolves.toBe('failed')
    // Never shown: the caller falls back to the dialog.
    await expect(
      outcome(() =>
        Promise.reject({ kind: 'failed', message: 'Share sheet: no view' }),
      ),
    ).resolves.toBeNull()
  })
})
