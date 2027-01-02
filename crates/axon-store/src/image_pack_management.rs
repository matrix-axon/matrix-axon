//! What managing image packs reads and keeps (ADR 0156 sections 2, 5 and 6):
//! every pack an account can see, its enabled list, and the room that holds
//! the packs it made for itself.

use axon_core::image_pack::{
    parse_image_pack, ImagePack, MAX_ENABLED_PACKS, MAX_PACK_BYTES, MAX_ROOM_PACKS,
    OWN_PACK_ROOM_TYPE, PACK_ROOM_TYPES,
};
use serde_json::Value;
use sqlx_core::row::Row;
use sqlx_postgres::Postgres;
use uuid::Uuid;

use crate::image_packs::{ENABLED, SOURCES};
use crate::{Store, StoreError};

/// The most packs one listing returns.
const MAX_LISTED_PACKS: usize = 1000;
/// Packs read at a time, each up to [`MAX_PACK_BYTES`].
const PAGE: usize = MAX_ROOM_PACKS;

/// One pack that has not been cleared.
#[derive(Debug)]
pub struct ListedImagePack {
    /// `None` for the account's legacy personal pack.
    pub room_id: Option<String>,
    pub event_type: String,
    pub state_key: Option<String>,
    pub event_id: Option<String>,
    /// A stable pack that also has a legacy copy, which an edit writes too.
    pub has_legacy_copy: bool,
    /// It is in a pack room this account created.
    pub own: bool,
    pub enabled: bool,
    /// How many usable images the pack has, whether or not they were asked for.
    pub image_count: usize,
    /// `None` when the content is not a pack, or is too large to read.
    pub pack: Option<ImagePack>,
}

#[derive(Debug, Default)]
pub struct ImagePackListing {
    /// The personal pack first, then by room ID and state key.
    pub packs: Vec<ListedImagePack>,
    /// There are more packs than one listing returns.
    pub truncated: bool,
}

/// One entry of the account's enabled list.
#[derive(Debug, PartialEq, Eq)]
pub struct EnabledImagePack {
    pub room_id: String,
    pub state_key: String,
    /// The account is in the room, which includes the room Axon made for its
    /// own packs until that has synced.
    pub joined: bool,
    /// The room has the pack, as far as Axon knows.
    pub available: bool,
}

// A cleared or redacted pack is no pack. SOURCES has already let a cleared
// stable pack hide the legacy one with the same key.
const PRESENT: &str = "content IS NOT NULL AND content <> '{}'::jsonb";

impl Store {
    /// The account's packs: all of them, those of one joined room, or one pack
    /// of that room. Without `with_images`, each pack's images are counted and
    /// left out, and read only a page at a time.
    pub async fn list_image_packs(
        &self,
        account_id: Uuid,
        room_id: Option<&str>,
        state_key: Option<&str>,
        with_images: bool,
    ) -> Result<ImagePackListing, StoreError> {
        let mut listing = ImagePackListing::default();
        let mut after: Option<(String, String)> = None;
        loop {
            let page = self
                .image_pack_page(account_id, room_id, state_key, after.as_ref())
                .await?;
            let last = page.len() < PAGE;
            for mut listed in page {
                if listing.packs.len() == MAX_LISTED_PACKS {
                    listing.truncated = true;
                    return Ok(listing);
                }
                after = Some((
                    listed.room_id.clone().unwrap_or_default(),
                    listed.state_key.clone().unwrap_or_default(),
                ));
                if let (false, Some(pack)) = (with_images, &mut listed.pack) {
                    pack.images = Vec::new();
                    pack.unusable = Vec::new();
                }
                listing.packs.push(listed);
            }
            if last {
                return Ok(listing);
            }
        }
    }

    async fn image_pack_page(
        &self,
        account_id: Uuid,
        room_id: Option<&str>,
        state_key: Option<&str>,
        after: Option<&(String, String)>,
    ) -> Result<Vec<ListedImagePack>, StoreError> {
        let joined = crate::event_visibility::active_join_memberships("$1", None);
        let enabled = enabled_cte();
        let position = "COALESCE(room_id,'') COLLATE \"C\", COALESCE(state_key,'') COLLATE \"C\"";
        let sql = format!(
            "WITH joined_rooms AS MATERIALIZED ({joined}) {SOURCES}{enabled}, \
             page AS MATERIALIZED (SELECT * FROM sources \
               WHERE {PRESENT} AND ($2::text IS NULL OR room_id=$2) \
                 AND ($3::text IS NULL OR state_key=$3) \
                 AND ($4::text IS NULL OR ({position}) > ($4,$5)) \
               ORDER BY {position} LIMIT $6), \
             measured AS MATERIALIZED (SELECT *, CASE WHEN pg_column_size(content) > {MAX_PACK_BYTES} \
               THEN true ELSE octet_length(content::text) > {MAX_PACK_BYTES} END AS oversized FROM page) \
             SELECT room_id,event_type,state_key,event_id, \
               CASE WHEN NOT oversized THEN content END AS content, \
               EXISTS (SELECT 1 FROM enabled WHERE enabled.room_id=measured.room_id \
                 AND enabled.state_key=measured.state_key) AS enabled, \
               event_type='m.room.image_pack' AND EXISTS (SELECT 1 FROM ( \
                 SELECT content FROM room_state legacy WHERE legacy.account_id=$1 \
                   AND legacy.room_id=measured.room_id AND legacy.event_type='im.ponies.room_emotes' \
                   AND legacy.state_key=measured.state_key AND legacy.redacted IS DISTINCT FROM true \
                 ) copy WHERE {PRESENT}) AS has_legacy_copy, \
               EXISTS (SELECT 1 FROM room_state creation JOIN accounts ON accounts.account_id=$1 \
                 WHERE creation.account_id=$1 AND creation.room_id=measured.room_id \
                   AND creation.event_type='m.room.create' AND creation.state_key='' \
                   AND creation.sender=accounts.user_id \
                   AND creation.content->>'type'=ANY($7)) AS own \
             FROM measured ORDER BY {position}"
        );
        let rows = sqlx_core::query::query(&sql)
            .bind(account_id)
            .bind(room_id)
            .bind(state_key)
            .bind(after.map(|(room_id, _)| room_id.as_str()))
            .bind(after.map(|(_, state_key)| state_key.as_str()))
            .bind(PAGE as i64)
            .bind(&PACK_ROOM_TYPES[..])
            .fetch_all(&self.read_pool)
            .await?;
        rows.iter()
            .map(|row| {
                let content: Option<Value> = row.try_get("content")?;
                let pack = content.as_ref().and_then(parse_image_pack);
                Ok(ListedImagePack {
                    room_id: row.try_get("room_id")?,
                    event_type: row.try_get("event_type")?,
                    state_key: row.try_get("state_key")?,
                    event_id: row.try_get("event_id")?,
                    has_legacy_copy: row.try_get("has_legacy_copy")?,
                    own: row.try_get("own")?,
                    enabled: row.try_get("enabled")?,
                    image_count: pack.as_ref().map_or(0, |pack| pack.images.len()),
                    pack,
                })
            })
            .collect()
    }

    /// The account's enabled list, and whether it has more entries than are
    /// read. Ordered by room ID and then state key.
    pub async fn enabled_image_packs(
        &self,
        account_id: Uuid,
    ) -> Result<(Vec<EnabledImagePack>, bool), StoreError> {
        let joined = crate::event_visibility::active_join_memberships("$1", None);
        let enabled = enabled_cte();
        let sql = format!(
            "WITH joined_rooms AS MATERIALIZED ({joined}) {SOURCES}{enabled} \
             SELECT room_id,state_key,valid,position, \
               room_id IN (SELECT room_id FROM joined_rooms) OR EXISTS ( \
                 SELECT 1 FROM own_image_pack_rooms own \
                 WHERE own.account_id=$1 AND own.room_id=enabled_entries.room_id \
                   AND NOT EXISTS (SELECT 1 FROM room_state me JOIN accounts ON accounts.account_id=$1 \
                     WHERE me.account_id=$1 AND me.room_id=own.room_id \
                       AND me.event_type='m.room.member' AND me.state_key=accounts.user_id) \
                 ) AS joined, \
               EXISTS (SELECT 1 FROM sources WHERE sources.room_id=enabled_entries.room_id \
                 AND sources.state_key=enabled_entries.state_key AND {PRESENT}) AS available \
             FROM enabled_entries ORDER BY position"
        );
        let rows = sqlx_core::query::query(&sql)
            .bind(account_id)
            .fetch_all(&self.read_pool)
            .await?;
        let mut packs = Vec::new();
        let mut truncated = false;
        for row in rows {
            if row.try_get::<i64, _>("position")? > MAX_ENABLED_PACKS as i64 {
                truncated = true;
            } else if row.try_get::<Option<bool>, _>("valid")? == Some(true) {
                packs.push(EnabledImagePack {
                    room_id: row.try_get("room_id")?,
                    state_key: row.try_get("state_key")?,
                    joined: row.try_get("joined")?,
                    available: row.try_get("available")?,
                });
            }
        }
        Ok((packs, truncated))
    }

    /// Rooms that may hold the packs this account made for itself, in the order
    /// to try them: the stored one, whether or not it has synced, then every
    /// other joined room of that type the account created, by room ID. The
    /// homeserver has to confirm each before it is used.
    pub async fn own_image_pack_room_candidates(
        &self,
        account_id: Uuid,
    ) -> Result<Vec<String>, StoreError> {
        let joined = crate::event_visibility::active_join_memberships("$1", None);
        let sql = format!(
            "SELECT room_id FROM ( \
               SELECT room_id,0 AS rank FROM own_image_pack_rooms WHERE account_id=$1 \
               UNION ALL \
               SELECT creation.room_id,1 FROM room_state creation \
                 JOIN ({joined}) joined ON joined.room_id=creation.room_id \
                 JOIN accounts ON accounts.account_id=$1 AND accounts.user_id=creation.sender \
                 WHERE creation.account_id=$1 AND creation.event_type='m.room.create' \
                   AND creation.state_key='' AND creation.content->>'type'=$2 \
             ) candidates GROUP BY room_id ORDER BY min(rank),room_id COLLATE \"C\""
        );
        Ok(
            sqlx_core::query_scalar::query_scalar::<Postgres, String>(&sql)
                .bind(account_id)
                .bind(OWN_PACK_ROOM_TYPE)
                // The write pool: the stored room may be from a moment ago.
                .fetch_all(&self.pool)
                .await?,
        )
    }

    /// Whether the room is a pack room this account created, which the room
    /// stored by [`set_own_image_pack_room`](Self::set_own_image_pack_room) is
    /// before it has synced.
    pub async fn is_own_image_pack_room(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<bool, StoreError> {
        Ok(sqlx_core::query_scalar::query_scalar::<Postgres, bool>(
            "SELECT EXISTS (SELECT 1 FROM own_image_pack_rooms WHERE account_id=$1 AND room_id=$2) \
             OR EXISTS (SELECT 1 FROM room_state creation JOIN accounts ON accounts.account_id=$1 \
               WHERE creation.account_id=$1 AND creation.room_id=$2 \
                 AND creation.event_type='m.room.create' AND creation.state_key='' \
                 AND creation.sender=accounts.user_id AND creation.content->>'type'=ANY($3))",
        )
        .bind(account_id)
        .bind(room_id)
        .bind(&PACK_ROOM_TYPES[..])
        .fetch_one(&self.pool)
        .await?)
    }

    /// Remember the room that took this account's latest pack of its own.
    pub async fn set_own_image_pack_room(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<(), StoreError> {
        sqlx_core::query::query(
            "INSERT INTO own_image_pack_rooms (account_id,room_id) VALUES ($1,$2) \
             ON CONFLICT (account_id) DO UPDATE SET room_id=EXCLUDED.room_id \
             WHERE own_image_pack_rooms.room_id<>EXCLUDED.room_id",
        )
        .bind(account_id)
        .bind(room_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Whether the account is active and joined to the room, as far as Axon
    /// knows.
    pub async fn is_joined_room(
        &self,
        account_id: Uuid,
        room_id: &str,
    ) -> Result<bool, StoreError> {
        let joined = crate::event_visibility::active_join_memberships("$1", Some("$2"));
        Ok(
            sqlx_core::query_scalar::query_scalar::<Postgres, bool>(&format!(
                "SELECT EXISTS ({joined})"
            ))
            .bind(account_id)
            .bind(room_id)
            .fetch_one(&self.read_pool)
            .await?,
        )
    }
}

fn enabled_cte() -> String {
    ENABLED.replace("{max_enabled}", &MAX_ENABLED_PACKS.to_string())
}
