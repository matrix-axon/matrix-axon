import { HttpResponse, http } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest'
import { createApiClient } from '../api/client'
import { POLL_ACCOUNT, POLL_ROOM } from '../test/polls'
import {
  createNewPollsStore,
  formProblem,
  newPollKey,
  type NewPollScope,
  type PollForm,
} from './new-polls'

const BASE_URL = 'http://axon.test'
const ROOM: NewPollScope = { accountId: POLL_ACCOUNT, roomId: POLL_ROOM }
const THREAD: NewPollScope = { ...ROOM, threadRoot: '$root' }
const FORM: PollForm = {
  question: ' Lunch? ',
  answers: ['Pizza ', '', 'Sushi'],
  kind: 'undisclosed',
  maxSelections: 5,
}

const server = setupServer()
beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => server.resetHandlers())
afterAll(() => server.close())

type Sent = Record<string, unknown> & { txn_id: string }

function make(answer: () => Response | Promise<Response>) {
  const sent: Sent[] = []
  server.use(
    http.post(
      `${BASE_URL}/v1/accounts/:a/rooms/:r/polls`,
      async ({ request }) => {
        sent.push((await request.json()) as Sent)
        return await answer()
      },
    ),
  )
  const store = createNewPollsStore(
    createApiClient(
      {
        getToken: () => 'tok',
        onAuthFailure: () => {},
        LoginBootstrap: () => null,
      },
      BASE_URL,
    ),
  )
  const draft = (scope = ROOM) => store.drafts.value.get(newPollKey(scope))
  const fill = (scope = ROOM, form = FORM) => {
    store.start(scope)
    store.change(scope, () => form)
  }
  return { store, sent, draft, fill }
}

const worked = () => HttpResponse.json({ data: { event_id: '$new' } })
const failed = (status: number, code = 'nope') =>
  HttpResponse.json({ error: { code, message: 'no luck' } }, { status })

describe('new polls', () => {
  it('sends what was filled in, without the blanks, and forgets it', async () => {
    const { store, sent, draft, fill } = make(worked)
    fill()
    expect(await store.send(ROOM)).toBe(true)
    expect(sent).toEqual([
      {
        question: 'Lunch?',
        answers: ['Pizza', 'Sushi'],
        kind: 'undisclosed',
        max_selections: 2,
        txn_id: expect.any(String),
      },
    ])
    expect(draft()).toBeUndefined()
    expect(store.open.value).toBeNull()
  })

  it('sends into the thread and as the reply it was started for', async () => {
    const { store, sent, draft, fill } = make(worked)
    fill()
    fill(THREAD)
    store.start(THREAD, { replyTo: '$message' })
    expect(await store.send(THREAD)).toBe(true)
    expect(sent[0]).toMatchObject({
      thread_root: '$root',
      reply_to: '$message',
    })
    // The room's own draft is another poll.
    expect(draft()?.form).toEqual(FORM)
  })

  it('keeps the form after a failure, and its transaction for a retry', async () => {
    let up = false
    const { store, sent, draft, fill } = make(() =>
      up ? worked() : failed(504),
    )
    fill()
    expect(await store.send(ROOM)).toBe(false)
    expect(draft()).toMatchObject({ form: FORM, sending: false })
    expect(draft()?.problem?.message).toMatch(/may not have been sent/)
    up = true
    expect(await store.send(ROOM)).toBe(true)
    expect(sent[1].txn_id).toBe(sent[0].txn_id)
  })

  it('takes a new transaction once the poll was changed', async () => {
    const { store, sent, fill } = make(() => failed(504))
    fill()
    await store.send(ROOM)
    store.change(ROOM, (form) => ({ ...form, question: 'Dinner?' }))
    await store.send(ROOM)
    expect(sent[1].txn_id).not.toBe(sent[0].txn_id)
  })

  it('keeps the form when no answer comes, and says so of a refusal', async () => {
    const { store, draft, fill } = make(() => HttpResponse.error())
    fill()
    await store.send(ROOM)
    expect(draft()?.problem?.message).toMatch(/may not have been sent/)

    const refused = make(() => failed(413, 'event_too_large'))
    refused.fill()
    await refused.store.send(ROOM)
    expect(refused.draft()?.problem?.message).toMatch(/was not sent: no luck/)

    const blocked = make(() => failed(409, 'own_device_not_cross_signed'))
    blocked.fill()
    await blocked.store.send(ROOM)
    expect(blocked.draft()?.problem?.trustFailure).toEqual({
      code: 'own_device_not_cross_signed',
    })
  })

  it('keeps a closed dialog’s text but not an empty form', () => {
    const { store, draft, fill } = make(worked)
    fill()
    store.close(ROOM)
    expect(store.open.value).toBeNull()
    expect(draft()?.form).toEqual(FORM)
    store.start(ROOM, { question: 'Dinner?' })
    expect(draft()?.form).toEqual({ ...FORM, question: 'Dinner?' })
    store.discard(ROOM)
    expect(draft()).toBeUndefined()

    store.start(ROOM)
    store.close(ROOM)
    expect(draft()).toBeUndefined()
  })

  it('does not carry a reply over to a later opening', () => {
    const { store, draft, fill } = make(worked)
    store.start(ROOM, { replyTo: '$message' })
    fill()
    expect(draft()?.replyTo).toBe('$message')
    store.close(ROOM)
    store.start(ROOM)
    expect(draft()?.replyTo).toBeUndefined()
  })

  it('has one poll in flight per place, and drops it at sign-out', async () => {
    let release = () => {}
    const { store, sent, draft, fill } = make(async () => {
      await new Promise<void>((resolve) => (release = resolve))
      return failed(500)
    })
    fill()
    const sending = store.send(ROOM)
    expect(store.start(ROOM)).toBe(false)
    expect(await store.send(ROOM)).toBe(false)
    store.discard(ROOM)
    expect(draft()?.sending).toBe(true)
    await expect.poll(() => sent.length).toBe(1)
    store.reset()
    release()
    expect(await sending).toBe(false)
    expect(draft()).toBeUndefined()
  })

  it('needs a question and two answers', async () => {
    const { store, sent, fill } = make(worked)
    expect(formProblem({ ...FORM, question: ' ' })).toMatch(/question/)
    expect(formProblem({ ...FORM, answers: ['a', ' '] })).toMatch(/2 answers/)
    expect(formProblem(FORM)).toBeNull()
    fill(ROOM, { ...FORM, answers: ['a', ' '] })
    expect(await store.send(ROOM)).toBe(false)
    expect(sent).toEqual([])
  })
})
