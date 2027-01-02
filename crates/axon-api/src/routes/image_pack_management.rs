//! Creating, editing and enabling image packs (ADR 0156 sections 5 and 6).
//! [`image_packs`](super::image_packs) is what the pickers read.
//!
//! Lists come from Axon's own copy of room state. Writes go through the
//! [`ImagePackSender`] port, which starts each from the homeserver's copy, and
//! run in a task of their own: several are more than one request to the
//! homeserver, and a client that disconnects must not stop one halfway.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use axon_core::image_pack::edit::{
    NewImage, NewPack, PackEdit, PackPermissions, TextChange, WrittenPack,
};
use axon_core::image_pack::{parse_image_pack, ImagePack, PackUsage, ROOM_PACK_TYPES};
use axon_store::{AccountState, ListedImagePack, Store};
use axum::extract::State;
use serde::{Deserialize, Deserializer, Serialize};
use tracing::Instrument;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use super::image_packs::{CustomEmojiDto, ImagePackUsage};
use crate::dto::StickerInfoDto;
use crate::extract::{Json, Path, Query};
use crate::response::{ApiError, ApiResponse};
use crate::sender::{ImagePackSender, SendError};
use crate::uploads::StagedUploadService;

/// An image pack, as a settings page lists it or an editor opens it.
#[derive(Debug, Serialize, ToSchema)]
pub struct ImagePackDto {
    /// The room that holds the pack. Null for the account's legacy personal
    /// pack, which can be read and not changed.
    pub room_id: Option<String>,
    /// The type it is stored as, stable or legacy.
    pub event_type: String,
    /// Null for the personal pack. An empty string is a valid key.
    pub state_key: Option<String>,
    /// Null for the personal pack, and for a pack just written when the
    /// homeserver gave no ID for it.
    pub event_id: Option<String>,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    /// Untrusted text crediting the pack's creator or source.
    pub attribution: Option<String>,
    /// What the pack is for. A legacy pack's images can each say otherwise.
    pub usage: Vec<ImagePackUsage>,
    pub image_count: usize,
    /// Only when one pack was asked for or written, and null otherwise. Each
    /// `shortcode` is the image's exact key in the pack, which an edit names it
    /// by; one from another client may have outer whitespace that
    /// `…/emoji-packs` trims.
    pub images: Option<Vec<CustomEmojiDto>>,
    /// Keys of entries that Axon cannot show, which an edit can remove. Empty
    /// when `images` is null.
    pub unusable_shortcodes: Vec<String>,
    /// It is in a pack room this account created, so it is one of the user's own
    /// packs, whether or not they have shared the room since.
    pub own: bool,
    /// The user has enabled it in every room. False for the personal pack,
    /// which is offered everywhere without being in the enabled list.
    pub enabled: bool,
    /// The account's power level lets it change the pack. False while the
    /// account is not connected. The homeserver has the last word.
    pub can_edit: bool,
    /// Some of the content is malformed or over a limit, and was left out.
    pub partial: bool,
}

/// A pack the user has enabled that cannot be offered now.
#[derive(Debug, Serialize, ToSchema)]
pub struct UnavailableImagePackDto {
    pub room_id: String,
    pub state_key: String,
    /// The account is in the room, so the pack was deleted from it or has not
    /// synced yet. Otherwise the account left the room, or was never in it.
    pub joined: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ImagePacksDto {
    /// The legacy personal pack first, then by room ID and state key.
    pub packs: Vec<ImagePackDto>,
    /// Enabled packs that are not in `packs`. They can still be disabled.
    pub unavailable: Vec<UnavailableImagePackDto>,
    /// There are more packs or enabled entries than are listed.
    pub partial: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RoomImagePacksDto {
    /// By state key. Only the addressed pack when `state_key` was given.
    pub packs: Vec<ImagePackDto>,
    /// The account's power level lets it add a pack to this room. False while
    /// the account is not connected.
    pub can_add: bool,
    /// The room has more packs than are listed.
    pub partial: bool,
}

/// An uploaded pack image, as `POST` and `PATCH` take it.
#[derive(Debug, Serialize, ToSchema)]
pub struct UploadedPackImageDto {
    pub url: String,
    pub info: StickerInfoDto,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UploadPackImageRequest {
    /// A staged upload of the account. It is used up when this succeeds, and
    /// can be tried again when it fails.
    pub upload_id: Uuid,
}

/// An image to put in a pack.
#[derive(Debug, Deserialize, ToSchema)]
pub struct PackImageInput {
    /// 1 to 100 ASCII letters, digits, hyphens or underscores.
    pub shortcode: String,
    /// An `mxc://` URI, such as `POST …/image-packs/images` returns.
    pub url: String,
    /// Plain-text description, at most 1,024 bytes. Omitted, an image that this
    /// one replaces keeps its description.
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub info: Option<StickerInfoDto>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateImagePackRequest {
    /// A new UUID for this pack, kept across retries of the same request: a
    /// retry returns the pack an earlier try created, and never makes a second.
    pub state_key: Uuid,
    /// The room to put the pack in, for everyone there. Omitted, the pack is
    /// the user's own, in a private room that only holds their packs, and is
    /// always enabled.
    #[serde(default)]
    pub room_id: Option<String>,
    /// Also enable the pack in every room.
    #[serde(default)]
    pub enabled: bool,
    /// At most 256 bytes.
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    /// At most 1,024 bytes.
    #[serde(default)]
    pub attribution: Option<String>,
    /// Omitted, the pack is for both.
    #[serde(default)]
    pub usage: Option<Vec<ImagePackUsage>>,
    #[serde(default)]
    pub images: Vec<PackImageInput>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct RenamePackImageRequest {
    /// The image's exact key in the pack now.
    pub from: String,
    pub to: String,
}

/// Changes to one pack. What is not named stays as it is. Removals apply first,
/// then all the renames together, then `images`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct EditImagePackRequest {
    /// The pack to change. An empty string is a valid key.
    pub state_key: String,
    /// Null or blank removes the name.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub display_name: TextChange,
    /// Null removes the avatar.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub avatar_url: TextChange,
    /// Null or blank removes the credit.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<String>)]
    pub attribution: TextChange,
    /// Also removes the usage that legacy packs keep on each image.
    #[serde(default)]
    pub usage: Option<Vec<ImagePackUsage>>,
    /// Images to add, or to change under the shortcode they have.
    #[serde(default)]
    pub images: Vec<PackImageInput>,
    /// Exact keys to remove. One the pack does not have is ignored.
    #[serde(default)]
    pub remove: Vec<String>,
    #[serde(default)]
    pub rename: Vec<RenamePackImageRequest>,
    /// Let `images` and `rename` take a shortcode that names another image.
    /// Without it that is a `409` listing the shortcodes.
    #[serde(default)]
    pub replace: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct EnableImagePackRequest {
    pub room_id: String,
    pub state_key: String,
    pub enabled: bool,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct RoomImagePacksQuery {
    /// Return only this pack, with its images. An empty value is a valid key.
    #[serde(default)]
    pub state_key: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct DeleteImagePackQuery {
    /// The pack to delete. An empty value is a valid key.
    pub state_key: String,
}

/// Tell a field that is null from one that is not there, which `default`
/// covers.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<TextChange, D::Error> {
    Option::<String>::deserialize(deserializer).map(Some)
}

/// A blank name or credit is none.
fn filled(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.trim().is_empty())
}

fn usage(names: Option<Vec<ImagePackUsage>>) -> Option<PackUsage> {
    names.map(|names| PackUsage {
        emoticon: names.contains(&ImagePackUsage::Emoticon),
        sticker: names.contains(&ImagePackUsage::Sticker),
    })
}

impl From<PackImageInput> for NewImage {
    fn from(image: PackImageInput) -> Self {
        Self {
            shortcode: image.shortcode,
            url: image.url,
            body: image.body,
            info: image
                .info
                .map(|info| serde_json::to_value(info).unwrap_or_default()),
        }
    }
}

impl From<CreateImagePackRequest> for NewPack {
    fn from(request: CreateImagePackRequest) -> Self {
        let field = |text: Option<String>| filled(text).map(Some);
        Self {
            room_id: request.room_id,
            state_key: request.state_key.to_string(),
            edit: PackEdit {
                display_name: field(request.display_name),
                avatar_url: field(request.avatar_url),
                attribution: field(request.attribution),
                usage: usage(request.usage),
                set: request.images.into_iter().map(Into::into).collect(),
                ..PackEdit::default()
            },
            enable: request.enabled,
        }
    }
}

impl From<EditImagePackRequest> for PackEdit {
    fn from(request: EditImagePackRequest) -> Self {
        Self {
            display_name: request.display_name.map(filled),
            avatar_url: request.avatar_url.map(filled),
            attribution: request.attribution.map(filled),
            usage: usage(request.usage),
            set: request.images.into_iter().map(Into::into).collect(),
            remove: request.remove,
            rename: request
                .rename
                .into_iter()
                .map(|rename| (rename.from, rename.to))
                .collect(),
            replace: request.replace,
        }
    }
}

/// Where a pack is and what the account may do with it, beside its content.
struct Listed {
    room_id: Option<String>,
    event_type: String,
    state_key: Option<String>,
    event_id: Option<String>,
    own: bool,
    enabled: bool,
    can_edit: bool,
}

/// `pack` is `None` when its content cannot be read, which is listed all the
/// same so that it can be deleted or switched off.
fn pack_dto(
    at: Listed,
    pack: Option<ImagePack>,
    image_count: usize,
    with_images: bool,
) -> ImagePackDto {
    let mut partial = pack.as_ref().is_none_or(|pack| pack.partial);
    let (display_name, avatar_url, attribution, usage, images, unusable) = match pack {
        Some(pack) => (
            pack.display_name,
            pack.avatar_url,
            pack.attribution,
            pack.usage,
            pack.images,
            pack.unusable,
        ),
        None => (None, None, None, PackUsage::BOTH, Vec::new(), Vec::new()),
    };
    let images = with_images.then(|| {
        images
            .into_iter()
            .map(|mut image| {
                image.shortcode = std::mem::take(&mut image.key);
                CustomEmojiDto::new(image, &mut partial)
            })
            .collect()
    });
    ImagePackDto {
        room_id: at.room_id,
        event_type: at.event_type,
        state_key: at.state_key,
        event_id: at.event_id,
        display_name,
        avatar_url,
        attribution,
        usage: [
            (ImagePackUsage::Emoticon, usage.emoticon),
            (ImagePackUsage::Sticker, usage.sticker),
        ]
        .into_iter()
        .filter_map(|(name, on)| on.then_some(name))
        .collect(),
        image_count,
        images,
        unusable_shortcodes: unusable,
        own: at.own,
        enabled: at.enabled,
        can_edit: at.can_edit,
        partial,
    }
}

fn listed_dto(
    listed: ListedImagePack,
    permissions: &HashMap<String, PackPermissions>,
    with_images: bool,
) -> ImagePackDto {
    let allowed = listed
        .room_id
        .as_ref()
        .and_then(|room_id| permissions.get(room_id))
        .copied()
        .unwrap_or_default();
    // For every type an edit would write.
    let can_edit = listed.room_id.is_some()
        && if listed.event_type == ROOM_PACK_TYPES[0] {
            allowed.stable && (allowed.legacy || !listed.has_legacy_copy)
        } else {
            allowed.legacy
        };
    pack_dto(
        Listed {
            room_id: listed.room_id,
            event_type: listed.event_type,
            state_key: listed.state_key,
            event_id: listed.event_id,
            own: listed.own,
            enabled: listed.enabled,
            can_edit,
        },
        listed.pack,
        listed.image_count,
        with_images,
    )
}

/// A pack that was just written, which Axon's own copy of the room may not
/// have yet.
async fn written_dto(
    store: &Store,
    account_id: Uuid,
    written: WrittenPack,
) -> Result<ImagePackDto, ApiError> {
    let own = store
        .is_own_image_pack_room(account_id, &written.room_id)
        .await?;
    let (enabled, _) = store.enabled_image_packs(account_id).await?;
    let enabled = enabled
        .iter()
        .any(|pack| pack.room_id == written.room_id && pack.state_key == written.state_key);
    let pack = parse_image_pack(&written.content);
    let image_count = pack.as_ref().map_or(0, |pack| pack.images.len());
    Ok(pack_dto(
        Listed {
            room_id: Some(written.room_id),
            event_type: written.event_type,
            state_key: Some(written.state_key),
            event_id: written.event_id,
            own,
            enabled,
            can_edit: true,
        },
        pack,
        image_count,
        true,
    ))
}

/// Run a write to its end even if the client disconnects, and log how it went.
async fn write<T, F>(
    verb: &'static str,
    account_id: Uuid,
    room_id: Option<&str>,
    work: F,
) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: Future<Output = Result<T, ApiError>> + Send + 'static,
{
    let started = Instant::now();
    let result = tokio::spawn(work.in_current_span())
        .await
        .unwrap_or_else(|err| {
            tracing::error!(%account_id, room_id, error = %err, "image packs: {verb} did not finish");
            Err(ApiError::internal())
        });
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match &result {
        Ok(_) => tracing::info!(%account_id, room_id, elapsed_ms, "image packs: {verb} succeeded"),
        Err(err) => {
            let (status, code) = err.diagnostics();
            tracing::warn!(%account_id, room_id, elapsed_ms, status, code, "image packs: {verb} failed");
        }
    }
    result
}

/// List image packs
///
/// Every pack the account can use: the legacy personal pack and the packs of
/// every joined room, without their images, and the enabled packs that are not
/// among them. A cleared pack is not listed. At most 1,000 packs and 256 enabled
/// entries are.
///
/// Read from Axon's own copy of room state, so a pack written a moment ago may
/// not be in it until it has synced; a change to what is enabled is there at
/// once. Read it again when `room_details.changed` names `image_packs` or
/// `space_graph`, or `account_data.changed` carries one of the pack types, for
/// the account.
#[utoipa::path(
    get,
    path = "/v1/accounts/{account_id}/image-packs",
    params(("account_id" = Uuid, Path, description = "Axon account id")),
    responses(
        (status = 200, description = "The account's image packs", body = ApiResponse<ImagePacksDto>),
        (status = 401, description = "Missing or invalid bearer token", body = crate::response::ErrorResponse),
        (status = 404, description = "Account unknown or inactive", body = crate::response::ErrorResponse),
    ),
    tag = "image-packs",
)]
pub async fn list_image_packs(
    State(store): State<Store>,
    State(sender): State<Arc<dyn ImagePackSender>>,
    Path(account_id): Path<Uuid>,
) -> Result<ApiResponse<ImagePacksDto>, ApiError> {
    store
        .get_account(account_id)
        .await?
        .filter(|account| account.state == AccountState::Active)
        .ok_or_else(|| ApiError::not_found("active account not found"))?;
    let (listing, enabled) = tokio::try_join!(
        store.list_image_packs(account_id, None, None, false),
        store.enabled_image_packs(account_id),
    )?;
    let (enabled, more_enabled) = enabled;
    let rooms: BTreeSet<String> = listing
        .packs
        .iter()
        .filter_map(|pack| pack.room_id.clone())
        .collect();
    let permissions = sender.permissions(account_id, &Vec::from_iter(rooms)).await;
    Ok(ApiResponse::new(ImagePacksDto {
        packs: listing
            .packs
            .into_iter()
            .map(|pack| listed_dto(pack, &permissions, false))
            .collect(),
        unavailable: enabled
            .into_iter()
            .filter(|pack| !pack.available)
            .map(|pack| UnavailableImagePackDto {
                room_id: pack.room_id,
                state_key: pack.state_key,
                joined: pack.joined,
            })
            .collect(),
        partial: listing.truncated || more_enabled,
    }))
}

/// Upload an image for a pack
///
/// Upload a staged image to the homeserver, for a pack to be saved later. A
/// PNG, JPEG, GIF or WebP, recognized by its bytes and not by its declared type,
/// of at most 10 MiB, 16,384 pixels a side and about 22 megapixels. Axon checks
/// that it is complete and reads its dimensions. Pack
/// images are never encrypted, even in an encrypted room. One that is never put
/// in a pack stays on the homeserver.
#[utoipa::path(
    post,
    path = "/v1/accounts/{account_id}/image-packs/images",
    params(("account_id" = Uuid, Path, description = "Axon account id")),
    request_body = UploadPackImageRequest,
    responses(
        (status = 200, description = "Image uploaded", body = ApiResponse<UploadedPackImageDto>),
        (status = 400, description = "Not an image a pack can hold", body = crate::response::ErrorResponse),
        (status = 403, description = "Account not active", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or upload not found", body = crate::response::ErrorResponse),
        (status = 413, description = "Image over 10 MiB, or over the account's upload limit", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121)", body = crate::response::ErrorResponse),
    ),
    tag = "image-packs",
)]
pub async fn upload_pack_image(
    State(sender): State<Arc<dyn ImagePackSender>>,
    State(uploads): State<Arc<dyn StagedUploadService>>,
    Path(account_id): Path<Uuid>,
    Json(request): Json<UploadPackImageRequest>,
) -> Result<ApiResponse<UploadedPackImageDto>, ApiError> {
    let upload_id = request.upload_id;
    write("image upload", account_id, None, async move {
        let image = uploads.claim_pack_image(account_id, upload_id).await?;
        let info = StickerInfoDto {
            w: Some(image.width),
            h: Some(image.height),
            size: Some(image.bytes.len() as u64),
            mimetype: Some(image.mimetype.to_owned()),
            is_animated: None,
        };
        let result = sender.upload_image(account_id, image).await;
        crate::uploads::settle_upload(
            uploads.as_ref(),
            account_id,
            upload_id,
            "upload pack image",
            result.is_ok(),
        )
        .await;
        Ok(UploadedPackImageDto { url: result?, info })
    })
    .await
    .map(ApiResponse::new)
}

/// Create an image pack
///
/// Create a pack for a room, or for the user alone when `room_id` is omitted.
/// The user's own packs share one private room, which Axon creates with the
/// first of them, and are always enabled.
///
/// Safe to retry with the same `state_key` and body: a pack an earlier try
/// created is returned as it is now, and enabling it is finished if that did not
/// happen. A pack for a room is written as `m.room.image_pack` only.
#[utoipa::path(
    post,
    path = "/v1/accounts/{account_id}/image-packs",
    params(("account_id" = Uuid, Path, description = "Axon account id")),
    request_body = CreateImagePackRequest,
    responses(
        (status = 200, description = "The pack, with its images", body = ApiResponse<ImagePackDto>),
        (status = 400, description = "Malformed request or shortcode, or 256 packs are enabled already. Nothing was written, unless another client took the last place meanwhile: the pack then exists and is not enabled", body = crate::response::ErrorResponse),
        (status = 403, description = "Account not active, or the room does not let it add a pack", body = crate::response::ErrorResponse),
        (status = 404, description = "Account not found", body = crate::response::ErrorResponse),
        (status = 413, description = "`image_pack_too_large`: over 512 images or the event size limit. Nothing was written", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); the pack may still have been created, and a retry finds it", body = crate::response::ErrorResponse),
    ),
    tag = "image-packs",
)]
pub async fn create_image_pack(
    State(store): State<Store>,
    State(sender): State<Arc<dyn ImagePackSender>>,
    Path(account_id): Path<Uuid>,
    Json(request): Json<CreateImagePackRequest>,
) -> Result<ApiResponse<ImagePackDto>, ApiError> {
    let pack = NewPack::from(request);
    let room_id = pack.room_id.clone();
    write("create", account_id, room_id.as_deref(), async move {
        let written = sender.create(account_id, pack).await?;
        written_dto(&store, account_id, written).await
    })
    .await
    .map(ApiResponse::new)
}

/// Enable or disable an image pack
///
/// Offer a pack in every room, or stop. Changes `m.image_pack.rooms`, and
/// `im.ponies.emote_rooms` for clients that only know that. A read straight
/// afterwards has the change. A pack that is gone can be disabled. At most 256
/// can be enabled.
#[utoipa::path(
    put,
    path = "/v1/accounts/{account_id}/image-packs/enabled",
    params(("account_id" = Uuid, Path, description = "Axon account id")),
    request_body = EnableImagePackRequest,
    responses(
        (status = 200, description = "The list is as asked", body = ApiResponse<serde_json::Value>),
        (status = 400, description = "Malformed request, or too many enabled packs", body = crate::response::ErrorResponse),
        (status = 403, description = "Account not active", body = crate::response::ErrorResponse),
        (status = 404, description = "Account not found", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); the change may still take effect", body = crate::response::ErrorResponse),
    ),
    tag = "image-packs",
)]
pub async fn set_image_pack_enabled(
    State(sender): State<Arc<dyn ImagePackSender>>,
    Path(account_id): Path<Uuid>,
    Json(request): Json<EnableImagePackRequest>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let room_id = request.room_id.clone();
    write(
        "enable or disable",
        account_id,
        Some(&room_id),
        async move {
            Ok(sender
                .set_enabled(
                    account_id,
                    &request.room_id,
                    &request.state_key,
                    request.enabled,
                )
                .await?)
        },
    )
    .await?;
    Ok(ApiResponse::new(serde_json::json!({})))
}

/// List a room's image packs
///
/// The room's own packs, without their images, and whether the account may add
/// one. With `state_key`, only that pack, with its images. Read from Axon's own
/// copy of room state, as `GET …/image-packs` is.
#[utoipa::path(
    get,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/image-packs",
    params(
        RoomImagePacksQuery,
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    responses(
        (status = 200, description = "The room's image packs", body = ApiResponse<RoomImagePacksDto>),
        (status = 401, description = "Missing or invalid bearer token", body = crate::response::ErrorResponse),
        (status = 404, description = "Account inactive, joined room not known locally, or no such pack", body = crate::response::ErrorResponse),
    ),
    tag = "image-packs",
)]
pub async fn room_image_packs(
    State(store): State<Store>,
    State(sender): State<Arc<dyn ImagePackSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Query(query): Query<RoomImagePacksQuery>,
) -> Result<ApiResponse<RoomImagePacksDto>, ApiError> {
    if !store.is_joined_room(account_id, &room_id).await? {
        return Err(ApiError::not_found("joined room not found"));
    }
    let with_images = query.state_key.is_some();
    let listing = store
        .list_image_packs(
            account_id,
            Some(&room_id),
            query.state_key.as_deref(),
            with_images,
        )
        .await?;
    if with_images && listing.packs.is_empty() {
        return Err(ApiError::not_found("image pack not found"));
    }
    let permissions = sender
        .permissions(account_id, std::slice::from_ref(&room_id))
        .await;
    Ok(ApiResponse::new(RoomImagePacksDto {
        packs: listing
            .packs
            .into_iter()
            .map(|pack| listed_dto(pack, &permissions, with_images))
            .collect(),
        can_add: permissions
            .get(&room_id)
            .is_some_and(|allowed| allowed.stable),
        partial: listing.truncated,
    }))
}

/// Edit an image pack
///
/// Change one pack. The changes are applied to what the homeserver has now, so
/// people editing different images do not undo each other, and fields Axon does
/// not know are kept. A pack is written in the form or forms it already has,
/// stable or legacy. The response is the whole pack afterwards.
///
/// Every new or renamed shortcode follows the specification's grammar. Ones
/// other clients wrote that do not are left alone, and can be renamed or
/// removed.
#[utoipa::path(
    patch,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/image-packs",
    params(
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    request_body = EditImagePackRequest,
    responses(
        (status = 200, description = "The pack, with its images", body = ApiResponse<ImagePackDto>),
        (status = 400, description = "Malformed request or shortcode", body = crate::response::ErrorResponse),
        (status = 403, description = "Account not active, or the room does not let it change packs", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or pack not found", body = crate::response::ErrorResponse),
        (status = 409, description = "`image_pack_shortcode_taken` or `image_pack_shortcode_missing`. Nothing was written", body = crate::response::ImagePackConflictResponse),
        (status = 413, description = "`image_pack_too_large`: over 512 images or the event size limit. Nothing was written", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); the change may still take effect", body = crate::response::ErrorResponse),
    ),
    tag = "image-packs",
)]
pub async fn edit_image_pack(
    State(store): State<Store>,
    State(sender): State<Arc<dyn ImagePackSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Json(mut request): Json<EditImagePackRequest>,
) -> Result<ApiResponse<ImagePackDto>, ApiError> {
    let target = room_id.clone();
    write("edit", account_id, Some(&target), async move {
        let state_key = std::mem::take(&mut request.state_key);
        let written = sender
            .edit(account_id, &room_id, &state_key, request.into())
            .await?;
        written_dto(&store, account_id, written).await
    })
    .await
    .map(ApiResponse::new)
}

/// Delete an image pack
///
/// Stop enabling a pack for this account, then clear it for everyone. Matrix
/// cannot remove a state event, so the pack is left empty, which every client
/// reads as no pack. A legacy copy is cleared too, and first. When a write
/// fails, the pack is still listed and can be deleted again. Deleting a pack
/// that is already cleared succeeds.
#[utoipa::path(
    delete,
    path = "/v1/accounts/{account_id}/rooms/{room_id}/image-packs",
    params(
        DeleteImagePackQuery,
        ("account_id" = Uuid, Path, description = "Axon account id"),
        ("room_id" = String, Path, description = "Matrix room id"),
    ),
    responses(
        (status = 200, description = "Pack deleted", body = ApiResponse<serde_json::Value>),
        (status = 400, description = "Malformed request", body = crate::response::ErrorResponse),
        (status = 403, description = "Account not active, or the room does not let it change packs", body = crate::response::ErrorResponse),
        (status = 404, description = "Account or pack not found", body = crate::response::ErrorResponse),
        (status = 502, description = "Upstream homeserver error", body = crate::response::ErrorResponse),
        (status = 503, description = "Account not reachable", body = crate::response::ErrorResponse),
        (status = 504, description = "The homeserver did not answer in time (ADR 0121); the change may still take effect", body = crate::response::ErrorResponse),
    ),
    tag = "image-packs",
)]
pub async fn delete_image_pack(
    State(sender): State<Arc<dyn ImagePackSender>>,
    Path((account_id, room_id)): Path<(Uuid, String)>,
    Query(query): Query<DeleteImagePackQuery>,
) -> Result<ApiResponse<serde_json::Value>, ApiError> {
    let target = room_id.clone();
    write("delete", account_id, Some(&target), async move {
        sender
            .delete(account_id, &room_id, &query.state_key)
            .await
            .map_err(|err: SendError| err.into())
    })
    .await?;
    Ok(ApiResponse::new(serde_json::json!({})))
}
