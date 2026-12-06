import { apiErrorCode, apiErrorMessage, type ApiClient } from './client'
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
