import { randomId } from '../random-id'
import { batch, computed, signal, type ReadonlySignal } from '@preact/signals'
import { useState } from 'preact/hooks'
import {
  createAuthPersistence,
  type AuthPersistence,
  type AuthPersistenceOptions,
} from './persistence'
import type { AuthProvider } from './provider'

/**
 * `localStorage` key for the pasted token. The exposure model is the
 * GitHub-PAT one (ADR 0046): the token is self-minted (`axon token issue`)
 * and revocable (`axon token revoke`), and OAuth replaces this flow post-MVP.
 */
export const STORAGE_KEY = 'axon.token'
const READER_KEY = 'axon.token.reader'

/** The token-paste [`AuthProvider`], with the mutations the paste UI needs. */
export interface TokenPasteProvider extends AuthProvider {
  sessionId: ReadonlySignal<string>
  outboxReader: ReadonlySignal<string | null>
  ownsOutboxReader(reader: string): boolean
  /** Store a pasted token (trimmed) and switch to the signed-in state. */
  setToken(token: string): void
  /** Discard the stored token — explicit sign-out. */
  clearToken(): void
  /** Reactive signed-in flag for the app shell to branch on. */
  signedIn: ReadonlySignal<boolean>
}

/**
 * The alpha auth implementation (ADR 0046, M-W2): the user pastes a token
 * minted with `axon token issue`; it lives in `localStorage` behind this seam.
 * A 401 from the server discards it, which flips `signedIn` and puts the app
 * back on the paste form.
 */
export function createTokenPasteProvider(
  options:
    | AuthPersistence
    | AuthPersistenceOptions
    | Storage = createAuthPersistence(),
): TokenPasteProvider {
  const persistence =
    'read' in options
      ? options
      : 'getItem' in options
        ? createAuthPersistence({ persistentStorage: options })
        : createAuthPersistence(options)
  const saved = persistence.read(STORAGE_KEY)
  const token = signal<string | null>(saved?.value ?? null)
  const outboxReader = signal<string | null>(null)
  if (saved?.mode === 'persistent') {
    const reader = persistence.read(READER_KEY)?.value ?? randomId()
    try {
      if (persistence.read(READER_KEY) === null)
        persistence.write(READER_KEY, reader, 'persistent')
      outboxReader.value = reader
    } catch {
      // Token auth can still work when the optional identity cannot fit.
    }
  }
  const sessionGeneration = signal(0)

  const discard = () => {
    persistence.remove(READER_KEY)
    persistence.remove(STORAGE_KEY)
    batch(() => {
      if (token.peek() !== null) sessionGeneration.value += 1
      token.value = null
      outboxReader.value = null
    })
  }

  const provider: TokenPasteProvider = {
    sessionId: computed(() => String(sessionGeneration.value)),
    outboxReader,
    ownsOutboxReader(reader) {
      const persisted = persistence.read(STORAGE_KEY)
      return (
        persisted?.mode === 'persistent' &&
        persistence.read(READER_KEY)?.value === reader
      )
    },
    peekToken: () => token.value,
    getToken: () => token.value,
    onAuthFailure: discard,
    clearToken: discard,
    setToken(value: string) {
      const trimmed = value.trim()
      if (trimmed === '') {
        return
      }
      const persistent = persistence.rememberMe.peek()
      let reader = persistent
        ? (token.peek() === trimmed && outboxReader.peek()) || randomId()
        : null
      if (reader !== outboxReader.peek() || reader === null) {
        persistence.remove(READER_KEY)
        if (reader !== null) {
          try {
            persistence.write(READER_KEY, reader, 'persistent')
          } catch {
            reader = null
          }
        }
      }
      persistence.write(STORAGE_KEY, trimmed)
      batch(() => {
        outboxReader.value = reader
        if (token.peek() !== trimmed) sessionGeneration.value += 1
        token.value = trimmed
      })
    },
    signedIn: computed(() => token.value !== null),
    LoginBootstrap: () => <TokenPasteForm provider={provider} />,
  }
  return provider
}

function TokenPasteForm({ provider }: { provider: TokenPasteProvider }) {
  const [draft, setDraft] = useState('')

  return (
    <form
      onSubmit={(event) => {
        event.preventDefault()
        provider.setToken(draft)
      }}
    >
      <label>
        Access token
        <input
          type="password"
          value={draft}
          placeholder="paste a token from `axon token issue`"
          onInput={(event) => setDraft(event.currentTarget.value)}
        />
      </label>
      <button type="submit" disabled={draft.trim() === ''}>
        Sign in
      </button>
    </form>
  )
}
