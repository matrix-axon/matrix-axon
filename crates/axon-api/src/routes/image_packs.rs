//! Discovery for custom reaction and sticker pickers, backed by cached state.

use axon_core::image_pack::{parse_image_pack, PackImage, MAX_ROOM_PACKS};
use axon_store::{ImagePackRow, Store};
use axum::extract::State;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::dto::StickerInfoDto;
use crate::extract::{Path, Query};
use crate::response::{ApiError, ApiResponse};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImagePackUsage {
    #[default]
    Emoticon,
    Sticker,
}

#[derive(Debug, Default, Deserialize, IntoParams)]
pub struct ImagePackQuery {
    /// Default: emoticon. Sticker mode includes sticker-only and mixed entries.
    #[serde(default)]
    pub usage: ImagePackUsage,
}

/// Personal, enabled, current-room, and canonical ancestor image packs, as known to Axon's sync cache.
/// Empty results do not prove absence upstream while initial sync is pending.
#[derive(Debug, Serialize, ToSchema)]
pub struct RoomEmojiPacksDto {
    pub packs: Vec<EmojiPackDto>,
    /// Invalid/oversized content was omitted, a pack/image/ancestor/enabled-list limit was reached, or a cycle was found.
    pub partial: bool,
}

/// Why a pack is offered in the addressed room. Declared in the order packs
/// are offered in; a pack that qualifies more than once has the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImagePackSource {
    /// The account's legacy personal pack.
    Personal,
    /// The user enabled it in every room.
    Enabled,
    /// It belongs to the addressed room.
    Room,
    /// It belongs to a canonical ancestor space of the addressed room.
    Space,
}

impl ImagePackSource {
    fn of(row: &ImagePackRow) -> Self {
        match (&row.room_id, row.enabled, row.depth) {
            (None, ..) => Self::Personal,
            (Some(_), true, _) => Self::Enabled,
            (Some(_), false, Some(0)) => Self::Room,
            (Some(_), false, _) => Self::Space,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct EmojiPackDto {
    /// Null for the account's personal pack; otherwise the ID of the room or space that holds it.
    pub room_id: Option<String>,
    /// Source state/account-data type, preserving stable or legacy identifiers.
    pub event_type: String,
    /// Null for personal account data. Empty string is a valid room pack key.
    pub state_key: Option<String>,
    /// Room state event ID. Personal account data has no event ID.
    pub event_id: Option<String>,
    /// Why the pack is offered here.
    pub source: ImagePackSource,
    /// The user has enabled this pack in every room. False for the personal
    /// pack, which is offered everywhere without being in the enabled list.
    pub enabled: bool,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    /// Untrusted text crediting the pack's creator or source.
    pub attribution: Option<String>,
    pub images: Vec<CustomEmojiDto>,
    pub partial: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CustomEmojiDto {
    /// Untrusted display text, not HTML. Send alongside the MXC reaction key.
    pub shortcode: String,
    /// Validated MXC URI; fetch through the authenticated media proxy.
    pub url: String,
    /// Optional plain-text description, distinct from the search shortcode.
    pub body: Option<String>,
    pub emoticon: bool,
    pub sticker: bool,
    pub info: Option<StickerInfoDto>,
}

impl CustomEmojiDto {
    /// Sets `partial` when the image's metadata had to be left out.
    pub(super) fn new(image: PackImage, partial: &mut bool) -> Self {
        Self {
            shortcode: image.shortcode,
            url: image.url,
            body: image.body,
            emoticon: image.emoticon,
            sticker: image.sticker,
            info: image
                .info
                .and_then(|info| match serde_json::from_value(info) {
                    Ok(info) => Some(info),
                    Err(_) => {
                        *partial = true;
                        None
                    }
                }),
        }
    }
}

/// List custom emoji packs
///
/// List custom emoji available from the personal pack, the packs the user enabled in every room,
/// the current room, and its canonical ancestor spaces.
/// Supports `m.room.image_pack`, legacy `im.ponies.room_emotes`, and personal
/// `im.ponies.user_emotes`. Stable room tuples supersede legacy tuples with
/// the same state key. The personal pack comes first, then enabled packs by room ID and state key,
/// the room's own packs, and spaces from nearest to furthest; `source` says which.
/// A pack that qualifies more than once appears only the first time. Names are not merged.
/// Sticker-only entries are excluded by default; `usage=sticker` selects
/// sticker-capable images instead. Up to 16 joined canonical ancestor spaces
/// are inherited through locally validated parent relationships. Enabled packs
/// come from `m.image_pack.rooms`, or from legacy `im.ponies.emote_rooms` when
/// the account has no stable list; at most 256 entries are examined, and packs
/// in rooms the user is not joined to are skipped. Requires positive joined membership.
/// This is a local cache read, not a homeserver request or an authoritative
/// statement that no packs exist upstream. Re-read on picker open/reconnect, and
/// when `room_details.changed` names `image_packs` or `space_graph`, or
/// `account_data.changed` carries one of the pack types, for the account.
/// At most 64 other packs plus one personal pack, 128 KiB per source, 512 entries
/// examined per pack, and 1000 returned images across packs. These limits are spent
/// on the current room before enabled packs, and on spaces last. `partial` signals
/// omitted invalid/oversized data or truncation. All names are untrusted text.
#[utoipa::path(
    get,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/emoji-packs",
    params(
        ImagePackQuery,
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    responses(
        (status = 200, description = "Cached personal, enabled, current-room, and canonical ancestor emoji packs", body = ApiResponse<RoomEmojiPacksDto>),
        (status = 401, description = "Missing or invalid bearer token", body = crate::response::ErrorResponse),
        (status = 404, description = "Account inactive or joined room not known locally", body = crate::response::ErrorResponse),
        (status = 500, description = "Internal database failure", body = crate::response::ErrorResponse),
    ),
    tag = "rooms",
)]
pub async fn room_emoji_packs(
    State(store): State<Store>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Query(query): Query<ImagePackQuery>,
) -> Result<ApiResponse<RoomEmojiPacksDto>, ApiError> {
    let started = std::time::Instant::now();
    let snapshot = store
        .image_pack_snapshot(account_id, &room_id)
        .await?
        .ok_or_else(|| ApiError::not_found("joined room not found"))?;
    if snapshot.partial {
        tracing::debug!(%account_id, %room_id, "image pack snapshot reached an ancestry, enabled-list or source-candidate limit");
    }
    let mut result = RoomEmojiPacksDto {
        packs: Vec::new(),
        partial: snapshot.partial,
    };
    let source_count = snapshot.rows.len();
    let mut invalid_packs = 0;
    let mut filtered_images = 0;
    let mut room_packs = 0;
    let mut remaining = 1000;
    // Rows arrive in the order the limits are spent, so enabled packs cannot
    // push out the room's own. The offered order is restored afterwards.
    for row in snapshot.rows {
        let Some(pack) = row.content.as_ref().and_then(parse_image_pack) else {
            result.partial = true;
            invalid_packs += 1;
            tracing::debug!(%account_id, %room_id, source_room_id = ?row.room_id,
                event_id = ?row.event_id, oversized = row.oversized, "omitted invalid or unavailable emoji pack");
            continue;
        };
        let source = ImagePackSource::of(&row);
        let image_count = pack.images.len();
        let selected: Vec<_> = pack
            .images
            .into_iter()
            .filter(|image| match query.usage {
                ImagePackUsage::Emoticon => image.emoticon,
                ImagePackUsage::Sticker => image.sticker,
            })
            .collect();
        filtered_images += image_count - selected.len();
        result.partial |= pack.partial;
        // Cleared packs and packs with no images for this usage neither consume
        // the returned-pack budget nor imply image truncation.
        if selected.is_empty() {
            continue;
        }
        if remaining == 0 || (row.room_id.is_some() && room_packs == MAX_ROOM_PACKS) {
            result.partial = true;
            break;
        }
        if row.room_id.is_some() {
            room_packs += 1;
        }
        let mut partial = pack.partial || selected.len() > remaining;
        let selected_count = selected.len();
        let images: Vec<_> = selected
            .into_iter()
            .take(remaining)
            .map(|image| CustomEmojiDto::new(image, &mut partial))
            .collect();
        tracing::debug!(%account_id, %room_id, source_room_id = ?row.room_id,
            event_id = ?row.event_id, ?source, usage = ?query.usage, image_count = images.len(),
            filtered_images = image_count - selected_count, partial,
            "selected image pack");
        result.partial |= partial;
        remaining -= images.len();
        result.packs.push(EmojiPackDto {
            room_id: row.room_id,
            event_type: row.event_type,
            state_key: row.state_key,
            event_id: row.event_id,
            source,
            enabled: row.enabled,
            display_name: pack.display_name,
            avatar_url: pack.avatar_url,
            attribution: pack.attribution,
            images,
            partial,
        });
    }
    // Stable, so rooms and spaces keep the order they arrived in. An enabled
    // pack of the addressed room arrived with that room and moves here.
    result.packs.sort_by(|a, b| {
        a.source.cmp(&b.source).then_with(|| match a.source {
            ImagePackSource::Enabled => (&a.room_id, &a.state_key).cmp(&(&b.room_id, &b.state_key)),
            _ => std::cmp::Ordering::Equal,
        })
    });
    let enabled_packs = result.packs.iter().filter(|pack| pack.enabled).count();
    tracing::debug!(%account_id, %room_id, usage = ?query.usage, source_count,
        pack_count = result.packs.len(), enabled_packs, image_count = 1000 - remaining,
        invalid_packs, filtered_images, partial = result.partial,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "image pack discovery completed");
    Ok(ApiResponse::new(result))
}
