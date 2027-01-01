import {
  apiErrorCode,
  apiErrorMessage,
  requestFailureMessage,
  type ApiClient,
} from './client'
import type { components } from './schema'

export type SendTrustFailure =
  | { code: 'cross_signing_not_set_up' | 'own_device_not_cross_signed' }
  | { code: 'verified_user_changed_identity'; userIds: readonly string[] }

export function sendTrustFailure(
  status: number | undefined,
  body: unknown,
): SendTrustFailure | undefined {
  if (status !== 409) return
  const code = apiErrorCode(body)
  if (
    code === 'cross_signing_not_set_up' ||
    code === 'own_device_not_cross_signed'
  )
    return { code }
  if (code !== 'verified_user_changed_identity') return
  const ids: unknown = (body as components['schemas']['SendConflictResponse'])
    .user_ids
  return {
    code,
    userIds:
      Array.isArray(ids) &&
      ids.every((id): id is string => typeof id === 'string' && id !== '')
        ? [...new Set(ids)]
        : [],
  }
}

/** Why a poll, a vote or a poll's end was not sent, as the user is told it. */
export interface SendProblem {
  message: string
  trustFailure?: SendTrustFailure
}

/**
 * The problem an error answer names. `what` is the subject of the sentence. A
 * `5xx`, or a `409` that is no refusal, leaves open whether it was sent.
 */
export function sendProblem(
  what: string,
  status: number,
  error: unknown,
): SendProblem {
  const trustFailure = sendTrustFailure(status, error)
  const unknown =
    status >= 500 || (status === 409 && trustFailure === undefined)
  return {
    message: `${what} ${unknown ? 'may not have been' : 'was not'} sent: ${apiErrorMessage(error)}`,
    trustFailure,
  }
}

/** The problem when no answer came at all. */
export function sendUnanswered(what: string, cause: unknown): SendProblem {
  return {
    message: `${what} may not have been sent: ${requestFailureMessage(cause)}`,
  }
}

export type IdentityChange = components['schemas']['RoomIdentityChangeDto']

export async function acknowledgeIdentity(
  api: ApiClient,
  accountId: string,
  change: IdentityChange,
  signal?: AbortSignal,
): Promise<{ ok: true } | { ok: false; status: number; message: string }> {
  const { error, response } = await api.POST(
    change.kind === 'verification_violation'
      ? '/v1/accounts/{account_id}/users/{user_id}/identity/withdraw_verification'
      : '/v1/accounts/{account_id}/users/{user_id}/identity/accept',
    {
      params: { path: { account_id: accountId, user_id: change.user_id } },
      body: { fingerprint: change.fingerprint },
      signal,
    },
  )
  return response.ok
    ? { ok: true }
    : { ok: false, status: response.status, message: apiErrorMessage(error) }
}
