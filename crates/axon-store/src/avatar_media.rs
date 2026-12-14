//! Authorize avatar URLs from current room state and disclosed SDK profiles.

use uuid::Uuid;

use crate::event_visibility::{active_join_memberships, media_authorization};
use crate::{Store, StoreError};

const MAX_AVATAR_MXC_BYTES: usize = 2048;

/// A profile read ordered before contacting the SDK and tied to one room join.
pub struct MemberAvatarLookup {
    account_id: Uuid,
    room_id: String,
    join_event_id: String,
    version: i64,
}

/// The profile result for a member whose observed state had no avatar URL.
pub struct MemberAvatarObservation<'a> {
    pub state_key: &'a str,
    pub member_event_id: &'a str,
    pub avatar_url: Option<&'a str>,
}

impl Store {
    /// Reserve an observation version for a currently joined room.
    pub async fn begin_member_avatar_lookup(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<Option<MemberAvatarLookup>, StoreError> {
        let joined = active_join_memberships("$1", Some("$2"));
        let sql = format!(
            "SELECT event_id, nextval('member_profile_avatar_lookup_seq') FROM ({joined}) joined"
        );
        let snapshot: Option<(String, i64)> = sqlx_core::query_as::query_as(&sql)
            .bind(account_id)
            .bind(room_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(snapshot.map(|(join_event_id, version)| MemberAvatarLookup {
            account_id,
            room_id: room_id.to_owned(),
            join_event_id,
            version,
        }))
    }

    /// Register the fallback URLs the route can disclose. An absent profile
    /// clears the previous URL and retains the version so an older fetch
    /// cannot restore it. An older fetch can return an identical authorization
    /// without lowering the stored version. Sync changes invalidate the link
    /// at read time.
    pub async fn record_member_avatar_observations(
        &self,
        lookup: &MemberAvatarLookup,
        observations: &[MemberAvatarObservation<'_>],
    ) -> Result<Vec<(String, String)>, StoreError> {
        let joined = active_join_memberships("$1", Some("$2"));
        let sql = format!(
            "WITH recorded AS ( \
               INSERT INTO member_profile_avatars \
                   (account_id, room_id, state_key, member_event_id, join_event_id, lookup_version, avatar_url) \
               SELECT $1, $2, member.state_key, member.event_id, joined.event_id, $4, observed.avatar_url \
               FROM jsonb_to_recordset($5) AS observed(state_key text, member_event_id text, avatar_url text) \
               JOIN room_state member ON member.account_id = $1 AND member.room_id = $2 \
                 AND member.event_type = 'm.room.member' AND member.state_key = observed.state_key \
                 AND member.event_id = observed.member_event_id \
               CROSS JOIN ({joined}) joined \
               WHERE joined.event_id = $3 AND member.redacted IS DISTINCT FROM true \
                 AND jsonb_typeof(member.content->'avatar_url') IS DISTINCT FROM 'string' \
               ORDER BY member.state_key \
               ON CONFLICT (account_id, room_id, state_key) DO UPDATE \
                 SET member_event_id = EXCLUDED.member_event_id, join_event_id = EXCLUDED.join_event_id, \
                     lookup_version = GREATEST(member_profile_avatars.lookup_version, EXCLUDED.lookup_version), \
                     avatar_url = EXCLUDED.avatar_url \
                 WHERE member_profile_avatars.lookup_version < EXCLUDED.lookup_version \
                    OR (EXCLUDED.avatar_url IS NOT NULL \
                        AND (member_profile_avatars.member_event_id, member_profile_avatars.join_event_id, \
                             member_profile_avatars.avatar_url) = \
                            (EXCLUDED.member_event_id, EXCLUDED.join_event_id, EXCLUDED.avatar_url)) \
               RETURNING state_key, avatar_url \
             ) SELECT state_key, avatar_url FROM recorded WHERE avatar_url IS NOT NULL"
        );
        let observations: Vec<_> = observations
            .iter()
            .map(|observation| {
                serde_json::json!({
                    "state_key": observation.state_key,
                    "member_event_id": observation.member_event_id,
                    "avatar_url": observation.avatar_url.filter(|url| valid_avatar_mxc(url)),
                })
            })
            .collect();
        let rows = sqlx_core::query_as::query_as(&sql)
            .bind(lookup.account_id)
            .bind(&lookup.room_id)
            .bind(&lookup.join_event_id)
            .bind(lookup.version)
            .bind(serde_json::Value::Array(observations))
            .fetch_all(&self.pool)
            .await?;
        Ok(rows)
    }

    /// Whether a current state avatar or a published member profile names this
    /// MXC for the active, joined account. Length checks match the partial indexes.
    pub async fn room_state_authorizes_avatar(
        &self,
        account_id: Uuid,
        mxc_url: &str,
    ) -> Result<bool, StoreError> {
        if !valid_avatar_mxc(mxc_url) {
            return Ok(false);
        }
        let joined = active_join_memberships("$1", Some("avatar.room_id"));
        let eligible = crate::room_detail_acquisition::joined_epoch_sql("snap.room_id");
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM ( \
                 SELECT room_id, NULL::text AS join_event_id, state_key, event_id, origin_ts FROM room_state \
                 WHERE account_id = $1 AND redacted IS DISTINCT FROM true \
                   AND ((event_type = 'm.room.avatar' AND state_key = '' \
                         AND octet_length(content->>'url') <= 2048 AND content->>'url' = $2) \
                     OR (event_type = 'm.room.member' \
                         AND octet_length(content->>'avatar_url') <= 2048 AND content->>'avatar_url' = $2)) \
                 UNION ALL \
                 SELECT profile.room_id, profile.join_event_id, profile.state_key, profile.member_event_id, member.origin_ts FROM member_profile_avatars profile \
                 JOIN room_state member USING (account_id, room_id, event_type, state_key) \
                 WHERE profile.account_id = $1 AND profile.avatar_url = $2 \
                   AND member.event_id = profile.member_event_id AND member.redacted IS DISTINCT FROM true \
                   AND jsonb_typeof(member.content->'avatar_url') IS DISTINCT FROM 'string' \
             ) avatar WHERE EXISTS (SELECT 1 FROM ({joined}) joined \
                 WHERE avatar.join_event_id IS NULL OR joined.event_id = avatar.join_event_id)
                 AND NOT EXISTS (
                     SELECT FROM room_member_snapshots s
                     WHERE s.account_id = $1 AND s.room_id = avatar.room_id AND s.state_key = avatar.state_key
                       AND ((s.event_id = avatar.event_id AND s.redacted)
                            OR (s.event_id <> avatar.event_id AND s.origin_ts >= avatar.origin_ts))))
             OR EXISTS (
                 SELECT FROM room_member_snapshots snap
                 WHERE snap.account_id = $1 AND octet_length(snap.avatar_url) <= 2048
                   AND snap.avatar_url = $2 AND NOT snap.redacted
                   AND EXISTS ({eligible})
                   AND NOT EXISTS (
                       SELECT FROM room_state p WHERE p.account_id = $1 AND p.room_id = snap.room_id
                         AND p.event_type = 'm.room.member' AND p.state_key = snap.state_key
                         AND (p.origin_ts > snap.origin_ts OR (p.event_id = snap.event_id AND p.redacted))))"
        );
        media_authorization("room avatar", async {
            Ok(sqlx_core::query_scalar::query_scalar(&sql)
                .bind(account_id)
                .bind(mxc_url)
                .fetch_one(&self.read_pool)
                .await?)
        })
        .await
    }
}

fn valid_avatar_mxc(url: &str) -> bool {
    url.len() <= MAX_AVATAR_MXC_BYTES && axon_core::media::parse_mxc(url).is_some()
}
