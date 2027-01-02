//! Bounded image-pack snapshots and account-scoped preview authorization.

use axon_core::image_pack::{parse_image_pack, MAX_ENABLED_PACKS, MAX_PACK_BYTES, MAX_ROOM_PACKS};
use serde_json::Value;
use sqlx_core::row::Row;
use uuid::Uuid;

use crate::spaces::{SPACE_LINK_IS_CURRENT, SPACE_PARENT_AUTHORIZED, SPACE_PARENT_POWER};
use crate::{Store, StoreError};

#[derive(Debug)]
pub struct ImagePackRow {
    /// None denotes the account's personal pack.
    pub room_id: Option<String>,
    pub event_type: String,
    pub state_key: Option<String>,
    pub event_id: Option<String>,
    pub content: Option<Value>,
    pub oversized: bool,
    /// The account's enabled list names this pack.
    pub enabled: bool,
    /// Steps up the canonical chain from the addressed room, which is 0.
    /// None for a personal pack, and for a pack offered only as enabled.
    pub depth: Option<i32>,
}

/// Discovery metadata shares the same database snapshot as the pack rows.
#[derive(Debug)]
pub struct ImagePackSnapshot {
    /// In the order the response limits are spent (ADR 0156 section 3), which
    /// is not the order packs are offered in: the personal pack, the addressed
    /// room's, the enabled packs, then its spaces' from nearest to furthest.
    pub rows: Vec<ImagePackRow>,
    /// A cycle, ancestor depth limit, enabled-list limit, or bounded source
    /// scan omitted candidates.
    pub partial: bool,
}

// One canonical chain, not the potentially exponential space graph. Sixteen
// ancestors is a discovery budget, independent of the shared pack/image caps.
const MAX_ANCESTORS: usize = 16;

// Resolve only locally verifiable parent claims. A reciprocal link or current
// permission in the parent is required by the Matrix space relationship rules.
// The lateral LIMIT selects the canonical parent deterministically before the
// recursive step; COLLATE C implements the spec's codepoint ordering.
const ANCESTORS: &str = r#",
    space_links AS NOT MATERIALIZED (
        SELECT * FROM room_state WHERE account_id=$1
            AND event_type IN ('m.space.parent','m.space.child')
            AND {space_link_is_current}
    ), ancestry(room_id, depth, visited, cycle) AS (
        SELECT $2::text, 0, ARRAY[$2::text], false
        UNION ALL
        SELECT parent.room_id, chain.depth + 1,
               chain.visited || parent.room_id, parent.room_id=ANY(chain.visited)
        FROM ancestry chain
        CROSS JOIN LATERAL (
            SELECT link.state_key AS room_id
            FROM space_links link
            JOIN joined_rooms joined ON joined.room_id=link.state_key
            JOIN room_state creation ON creation.account_id=$1
                AND creation.room_id=link.state_key
                AND creation.event_type='m.room.create' AND creation.state_key=''
                AND creation.content->>'type'='m.space'
            LEFT JOIN space_links reciprocal ON reciprocal.account_id=$1
                AND reciprocal.room_id=link.state_key
                AND reciprocal.event_type='m.space.child' AND reciprocal.state_key=chain.room_id
            LEFT JOIN room_state levels ON levels.account_id=$1
                AND levels.room_id=link.state_key
                AND levels.event_type='m.room.power_levels' AND levels.state_key=''
            LEFT JOIN room_state member ON member.account_id=$1
                AND member.room_id=link.state_key
                AND member.event_type='m.room.member' AND member.state_key=link.sender
                AND member.redacted IS DISTINCT FROM true
            {space_parent_power}
            WHERE link.account_id=$1 AND link.room_id=chain.room_id
                AND link.event_type='m.space.parent'
                AND link.content->'canonical'='true'::jsonb
                AND (reciprocal.event_id IS NOT NULL OR {space_parent_authorized})
            ORDER BY link.state_key COLLATE "C" LIMIT 1
        ) parent
        WHERE chain.depth < {max_depth} AND NOT chain.cycle
    ), hierarchy AS (
        SELECT room_id,depth FROM ancestry WHERE depth<={max_ancestors} AND NOT cycle
    ), hierarchy_status AS (
        SELECT EXISTS(SELECT 1 FROM ancestry WHERE depth={max_depth} OR cycle) AS partial
    )
"#;

// The packs the user enabled in every room (ADR 0156 section 3). An existing
// stable list decides alone, even when it is empty. The entry limit applies in
// codepoint order before validity, and one entry past it is kept to tell that
// something was left out. PostgreSQL still expands the whole list, so the limit
// comes before the numbering to keep only that many entries. The list names
// state keys and not event types; SOURCES has already picked stable over legacy.
pub(crate) const ENABLED: &str = r#",
    enabled_list AS (
        SELECT content->'rooms' AS rooms FROM account_data
        WHERE account_id=$1 AND room_id=''
            AND event_type IN ('m.image_pack.rooms','im.ponies.emote_rooms')
        ORDER BY event_type='m.image_pack.rooms' DESC LIMIT 1
    ), enabled_entries AS MATERIALIZED (
        SELECT *, row_number() OVER (ORDER BY room_id COLLATE "C", state_key COLLATE "C") AS position
        FROM (
            SELECT room.key AS room_id, pack.key AS state_key,
                   jsonb_typeof(pack.value)='object' AS valid
            FROM enabled_list
            CROSS JOIN LATERAL jsonb_each(
                CASE WHEN jsonb_typeof(rooms)='object' THEN rooms ELSE '{}'::jsonb END) room
            CROSS JOIN LATERAL jsonb_each(
                CASE WHEN jsonb_typeof(room.value)='object' THEN room.value ELSE '{}'::jsonb END) pack
            ORDER BY room.key COLLATE "C", pack.key COLLATE "C" LIMIT {max_enabled} + 1
        ) first_entries
    ), enabled AS (
        SELECT room_id,state_key FROM enabled_entries
        WHERE valid AND position<={max_enabled}
    )
"#;

// Only attached to discovery queries when this module's DEBUG diagnostics are
// enabled. Reuse the same validated links and membership snapshot as traversal;
// do not run extra reads or return sender-controlled content to the logger.
const INHERITANCE_DIAGNOSTICS: &str = r#",
    stopped AS (SELECT * FROM ancestry ORDER BY depth DESC LIMIT 1),
    parent_evidence AS (
        SELECT count(*) AS parent_links,
            count(*) FILTER (WHERE link.content->'canonical'='true'::jsonb) AS canonical_links,
            count(*) FILTER (WHERE link.content->'canonical'='true'::jsonb AND valid.event_id IS NOT NULL) AS valid_links,
            count(*) FILTER (WHERE link.content->'canonical'='true'::jsonb AND valid.event_id IS NOT NULL AND joined.room_id IS NOT NULL) AS joined_parents,
            count(*) FILTER (WHERE link.content->'canonical'='true'::jsonb AND valid.event_id IS NOT NULL AND joined.room_id IS NOT NULL AND creation.content->>'type'='m.space') AS space_parents
        FROM room_state link JOIN stopped ON stopped.room_id=link.room_id
        LEFT JOIN space_links valid ON valid.room_id=link.room_id
            AND valid.event_type=link.event_type AND valid.state_key=link.state_key
        LEFT JOIN joined_rooms joined ON joined.room_id=link.state_key
        LEFT JOIN room_state creation ON creation.account_id=$1 AND creation.room_id=link.state_key
            AND creation.event_type='m.room.create' AND creation.state_key=''
        WHERE link.account_id=$1 AND link.event_type='m.space.parent'
    ), inheritance_diagnostics AS (
        SELECT jsonb_build_object(
            'stop_room_id', stopped.room_id,
            'ancestor_count', (SELECT count(*)-1 FROM hierarchy),
            'parent_links', evidence.parent_links,
            'canonical_links', evidence.canonical_links,
            'valid_links', evidence.valid_links,
            'joined_parents', evidence.joined_parents,
            'space_parents', evidence.space_parents,
            'stop_reason', CASE
                WHEN stopped.cycle THEN 'cycle'
                WHEN stopped.depth>{max_ancestors} THEN 'depth_limit'
                WHEN evidence.parent_links=0 THEN 'no_parent_link'
                WHEN evidence.canonical_links=0 THEN 'no_canonical_parent'
                WHEN evidence.valid_links=0 THEN 'invalid_parent_link'
                WHEN evidence.joined_parents=0 THEN 'parent_not_joined'
                WHEN evidence.space_parents=0 THEN 'parent_not_space'
                ELSE 'unverifiable_parent' END
        ) AS details FROM stopped CROSS JOIN parent_evidence evidence
    )
"#;

// Current room packs require positive membership. Stable tuples supersede
// legacy tuples with the same state key, including when the stable tuple was
// cleared/redacted. Personal account data never crosses account boundaries.
pub(crate) const SOURCES: &str = ", sources AS ( \
    SELECT rs.room_id,rs.event_type,rs.state_key,rs.event_id,rs.content \
    FROM room_state rs JOIN joined_rooms joined ON joined.room_id=rs.room_id \
    WHERE rs.account_id=$1 \
      AND rs.event_type IN ('m.room.image_pack','im.ponies.room_emotes') \
      AND rs.redacted IS DISTINCT FROM true \
      AND (rs.event_type='m.room.image_pack' OR NOT EXISTS ( \
        SELECT 1 FROM room_state stable WHERE stable.account_id=rs.account_id \
        AND stable.room_id=rs.room_id AND stable.event_type='m.room.image_pack' \
        AND stable.state_key=rs.state_key)) \
    UNION ALL \
    SELECT NULL::text,ad.event_type,NULL::text,NULL::text,ad.content \
    FROM account_data ad JOIN accounts ac ON ac.account_id=ad.account_id \
    WHERE ad.account_id=$1 AND ac.state='active' AND ad.room_id='' \
      AND ad.event_type='im.ponies.user_emotes' \
) ";

impl Store {
    /// Joined-room check and pack discovery share one statement snapshot.
    pub async fn image_pack_snapshot(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<Option<ImagePackSnapshot>, StoreError> {
        let (joined, rows, partial) = self
            .image_pack_source_page(account_id, Some(room_id), None, None)
            .await?;
        Ok(joined.then_some(ImagePackSnapshot { rows, partial }))
    }

    // Only the selected page is measured and transferred: an enabled list can
    // name hundreds of large packs. Keep each transfer bounded, but allow
    // authorization to continue past sticker-only or invalid matching packs.
    // A cursor avoids OFFSET rescans.
    async fn image_pack_source_page(
        &self,
        account_id: Uuid,
        room_id: Option<&str>,
        mxc: Option<&str>,
        after: Option<&(String, String, String)>,
    ) -> Result<(bool, Vec<ImagePackRow>, bool), StoreError> {
        let hierarchy = if room_id.is_some() {
            ANCESTORS
                .replace("{space_link_is_current}", SPACE_LINK_IS_CURRENT)
                .replace("{space_parent_power}", SPACE_PARENT_POWER)
                .replace("{space_parent_authorized}", SPACE_PARENT_AUTHORIZED)
                .replace("{max_depth}", &(MAX_ANCESTORS + 1).to_string())
                .replace("{max_ancestors}", &MAX_ANCESTORS.to_string())
        } else {
            String::new()
        };
        let enabled = if room_id.is_some() {
            ENABLED.replace("{max_enabled}", &MAX_ENABLED_PACKS.to_string())
        } else {
            String::new()
        };
        let diagnostics_enabled = room_id.is_some() && tracing::enabled!(tracing::Level::DEBUG);
        let diagnostics = if diagnostics_enabled {
            INHERITANCE_DIAGNOSTICS.replace("{max_ancestors}", &MAX_ANCESTORS.to_string())
        } else {
            String::new()
        };
        let diagnostic_details = if diagnostics_enabled {
            "(SELECT details FROM inheritance_diagnostics)"
        } else {
            "NULL::jsonb"
        };
        // The media check asks about every joined room, so it has no hierarchy
        // or enabled list to place a pack in.
        let scoped = if room_id.is_some() {
            "SELECT sources.*,hierarchy.depth,enabled.room_id IS NOT NULL AS enabled, \
             CASE WHEN sources.room_id IS NULL THEN 0 WHEN hierarchy.depth=0 THEN 1 \
             WHEN enabled.room_id IS NOT NULL THEN 2 ELSE hierarchy.depth+2 END AS source_rank \
             FROM sources LEFT JOIN hierarchy ON hierarchy.room_id=sources.room_id \
             LEFT JOIN enabled ON enabled.room_id=sources.room_id AND enabled.state_key=sources.state_key \
             WHERE sources.room_id IS NULL OR hierarchy.room_id IS NOT NULL OR enabled.room_id IS NOT NULL"
        } else {
            "SELECT *,NULL::int AS depth,false AS enabled,0 AS source_rank FROM sources"
        };
        // Enabled packs go by room ID and then state key. The other ranks hold
        // one room each and keep their event-type order.
        let order = "source_rank,CASE WHEN source_rank=2 THEN room_id END COLLATE \"C\", \
             CASE WHEN source_rank=2 THEN state_key END COLLATE \"C\", \
             COALESCE(room_id,''),event_type,COALESCE(state_key,'')";
        let partial = if room_id.is_some() {
            format!(
                "((SELECT partial FROM hierarchy_status) \
                 OR EXISTS (SELECT 1 FROM enabled_entries WHERE position>{MAX_ENABLED_PACKS}) \
                 OR EXISTS (SELECT 1 FROM candidates OFFSET $7 LIMIT 1))"
            )
        } else {
            "false".to_owned()
        };
        let joined = crate::event_visibility::active_join_memberships("$1", None);
        let sql = format!(
            "WITH RECURSIVE joined_rooms AS MATERIALIZED ({joined}) \
             {SOURCES}{hierarchy}{enabled}{diagnostics}, scoped AS ({scoped}), authorized AS (SELECT $2::text IS NULL OR EXISTS ( \
             SELECT 1 FROM joined_rooms WHERE room_id=$2) AS joined), \
             candidates AS MATERIALIZED (SELECT * FROM scoped \
             WHERE ($4::text IS NULL OR (COALESCE(room_id,''),event_type,COALESCE(state_key,'')) > ($4,$5,$6)) \
             AND ($3::text IS NULL OR content#>>'{{pack,avatar_url}}'=$3 OR \
             jsonb_path_exists(content,'$.images.*.url ? (@ == $mxc)',jsonb_build_object('mxc',$3::text)))), \
             selected AS MATERIALIZED (SELECT * FROM candidates ORDER BY {order} LIMIT $7), \
             measured AS MATERIALIZED (SELECT *, CASE WHEN pg_column_size(content) > {MAX_PACK_BYTES} \
             THEN true ELSE COALESCE(octet_length(content::text) > {MAX_PACK_BYTES},false) END AS oversized \
             FROM selected), \
             bounded AS (SELECT room_id,event_type,state_key,event_id, \
             CASE WHEN NOT oversized THEN content END AS content,oversized,enabled,depth,source_rank FROM measured) \
             SELECT authorized.joined,{partial} AS snapshot_partial,{diagnostic_details} AS diagnostic_details,bounded.* FROM authorized LEFT JOIN bounded ON authorized.joined \
             ORDER BY {order}"
        );
        let rows = sqlx_core::query::query(&sql)
            .bind(account_id)
            .bind(room_id)
            .bind(mxc)
            .bind(after.map(|v| v.0.as_str()))
            .bind(after.map(|v| v.1.as_str()))
            .bind(after.map(|v| v.2.as_str()))
            .bind((MAX_ROOM_PACKS + 2) as i64)
            .fetch_all(&self.read_pool)
            .await?;
        if let Some(row) = rows.first() {
            if row.try_get::<bool, _>("joined")? {
                if let Some(details) = row.try_get::<Option<Value>, _>("diagnostic_details")? {
                    tracing::debug!(%account_id, room_id, stop_room_id = details["stop_room_id"].as_str(),
                        stop_reason = details["stop_reason"].as_str(),
                        ancestor_count = details["ancestor_count"].as_i64(),
                        parent_links = details["parent_links"].as_i64(),
                        canonical_links = details["canonical_links"].as_i64(),
                        valid_links = details["valid_links"].as_i64(),
                        joined_parents = details["joined_parents"].as_i64(),
                        space_parents = details["space_parents"].as_i64(),
                        "image pack inheritance stopped");
                }
            }
        }
        let mut joined = false;
        let mut sources = Vec::new();
        let mut partial = false;
        for r in rows {
            joined = r.try_get("joined")?;
            partial = r.try_get("snapshot_partial")?;
            let Some(event_type) = r.try_get::<Option<String>, _>("event_type")? else {
                continue;
            };
            sources.push(ImagePackRow {
                room_id: r.try_get("room_id")?,
                event_type,
                state_key: r.try_get("state_key")?,
                event_id: r.try_get("event_id")?,
                content: r.try_get("content")?,
                oversized: r.try_get("oversized")?,
                enabled: r.try_get("enabled")?,
                depth: r.try_get("depth")?,
            });
        }
        Ok((joined, sources, partial))
    }

    /// Scan bounded pages until a parsed image/avatar matches. Exhaustion is
    /// the only negative answer: a deadline is an operational error, not 404.
    pub async fn image_pack_authorizes_media(
        &self,
        account_id: Uuid,
        mxc: &str,
    ) -> Result<bool, StoreError> {
        if axon_core::media::parse_mxc(mxc).is_none() {
            return Ok(false);
        }
        crate::event_visibility::media_authorization("image pack", async {
            let mut after = None;
            loop {
                let (_, rows, _) = self
                    .image_pack_source_page(account_id, None, Some(mxc), after.as_ref())
                    .await?;
                let exhausted = rows.len() < MAX_ROOM_PACKS + 2;
                for row in rows {
                    after = Some((
                        row.room_id.unwrap_or_default(),
                        row.event_type,
                        row.state_key.unwrap_or_default(),
                    ));
                    if row
                        .content
                        .and_then(|c| parse_image_pack(&c))
                        .is_some_and(|pack| {
                            pack.avatar_url.as_deref() == Some(mxc)
                                || pack.images.iter().any(|image| image.url == mxc)
                        })
                    {
                        return Ok(true);
                    }
                }
                if exhausted {
                    return Ok(false);
                }
            }
        })
        .await
    }
}
