//! Creating, editing and enabling image packs (ADR 0156 sections 1, 2, 5
//! and 6).
//!
//! Matrix has no way to change part of a state event or of account data, so
//! each change here reads the homeserver's current JSON, edits that and writes
//! it back, under a lock that makes Axon's own changes take turns. What remains
//! is the moment between the read and the write, when another client's change
//! can be lost; Matrix offers no conditional write to close it.
//!
//! Nothing here needs matrix-sdk to know the room: a room Axon has just created
//! takes its second pack before it has synced.

use axon_core::image_pack::edit::{
    can_enable, enables_too_many, with_enabled, NewPack, PackEdit, PackError, PackPermissions,
    PackUpload, WrittenPack,
};
use axon_core::image_pack::{
    ENABLED_PACKS_TYPES, MAX_ENABLED_PACKS, OWN_PACK_ROOM_TYPE, ROOM_PACK_TYPES,
};
use matrix_sdk::ruma::api::client::membership::get_member_events;
use matrix_sdk::ruma::api::client::state::{get_state_event_for_key, send_state_event};
use matrix_sdk::ruma::events::room::member::MembershipState;
use matrix_sdk::ruma::events::{AnyGlobalAccountDataEventContent, AnyStateEventContent};
use matrix_sdk::ruma::OwnedRoomId;
use serde_json::Map;

use super::*;

const STABLE: &str = ROOM_PACK_TYPES[0];
const LEGACY: &str = ROOM_PACK_TYPES[1];

/// What the user sees in clients that do not hide the room.
const OWN_ROOM_NAME: &str = "My emoji and stickers";
const OWN_ROOM_TOPIC: &str =
    "Holds the emoji and sticker packs you made for yourself. Leaving this room deletes them.";

/// The longest state key Matrix allows, in bytes.
const MAX_STATE_KEY: usize = 255;

/// What the homeserver says about a room that may hold the user's own packs.
#[derive(Debug)]
enum OwnRoom {
    /// The account is not in it any more.
    Gone,
    Joined {
        /// Invite-only, with nobody else joined or invited.
        private: bool,
        /// The pack being created, if an earlier try put it here.
        pack: Option<Value>,
    },
}

fn is_cleared(content: &Value) -> bool {
    content.as_object().is_some_and(Map::is_empty)
}

fn parse_target(room_id: &str, state_key: &str) -> Result<OwnedRoomId, GatewayError> {
    if state_key.len() > MAX_STATE_KEY {
        return Err(GatewayError::Invalid(format!(
            "state_key must be at most {MAX_STATE_KEY} bytes"
        )));
    }
    RoomId::parse(room_id).map_err(|e| GatewayError::Invalid(format!("room id: {e}")))
}

/// [`map_sdk_err`] for a request that carries a pack, whose refusal as too
/// large is about the pack.
fn map_pack_err(err: matrix_sdk::Error) -> GatewayError {
    if matches!(err.client_api_error_kind(), Some(ErrorKind::TooLarge)) {
        return PackError::TooLarge(
            "the homeserver refused the pack as too large; remove images or shorten their names"
                .to_owned(),
        )
        .into();
    }
    map_sdk_err(err)
}

/// A room's state content now on the homeserver, or `None` if it has none.
async fn fetch_state(
    client: &Client,
    room_id: &RoomId,
    event_type: &str,
    state_key: &str,
) -> Result<Option<Value>, GatewayError> {
    let request = get_state_event_for_key::v3::Request::new(
        room_id.to_owned(),
        event_type.into(),
        state_key.to_owned(),
    );
    match client.send(request).await {
        Ok(response) => response
            .into_content()
            .deserialize_as_unchecked::<Value>()
            .map(Some)
            .map_err(|err| GatewayError::Upstream(format!("invalid {event_type} state: {err}"))),
        Err(err) if err.client_api_error_kind() == Some(&ErrorKind::NotFound) => Ok(None),
        Err(err) => Err(map_sdk_err(err.into())),
    }
}

/// Write one pack event and return its ID.
async fn put_pack(
    client: &Client,
    room_id: &RoomId,
    event_type: &str,
    state_key: &str,
    content: &Value,
) -> Result<String, GatewayError> {
    let body = Raw::new(content)
        .map_err(|err| GatewayError::Invalid(format!("{event_type}: {err}")))?
        .cast_unchecked::<AnyStateEventContent>();
    let request = send_state_event::v3::Request::new_raw(
        room_id.to_owned(),
        event_type.into(),
        state_key.to_owned(),
        body,
    );
    let response = client
        .send(request)
        .await
        .map_err(|err| map_pack_err(err.into()))?;
    Ok(response.event_id.to_string())
}

/// Ask the homeserver whether `room_id` can take a pack of the user's own, and
/// whether it already has the one called `state_key`. Anything but a clear
/// answer is an error, because neither using the room nor making another is
/// right then.
async fn check_own_room(
    client: &Client,
    room_id: &RoomId,
    state_key: &str,
) -> Result<OwnRoom, GatewayError> {
    let own = client
        .user_id()
        .ok_or_else(|| GatewayError::NotConnected("the client has no session".to_owned()))?;
    let mut members = get_member_events::v3::Request::new(room_id.to_owned());
    members.not_membership = Some(MembershipState::Leave);
    let (members, join_rule, pack) = tokio::join!(
        async { client.send(members).await.map_err(matrix_sdk::Error::from) },
        fetch_state(client, room_id, "m.room.join_rules", ""),
        fetch_state(client, room_id, STABLE, state_key),
    );
    let members = match members {
        Ok(members) => members.chunk,
        // Not in the room, or the homeserver does not know it.
        Err(err)
            if err.client_api_error_kind() == Some(&ErrorKind::Forbidden)
                || denies_knowing_room(&err) =>
        {
            return Ok(OwnRoom::Gone)
        }
        Err(err) => return Err(map_sdk_err(err)),
    };
    let mut joined = false;
    let mut alone = true;
    for member in members {
        let member: Value = member
            .deserialize_as_unchecked()
            .map_err(|err| GatewayError::Upstream(format!("invalid member event: {err}")))?;
        let (Some(user_id), Some(membership)) = (
            member["state_key"].as_str(),
            member["content"]["membership"].as_str(),
        ) else {
            return Err(GatewayError::Upstream(
                "a member event has no membership".to_owned(),
            ));
        };
        if user_id == own.as_str() {
            joined = membership == "join";
        } else if matches!(membership, "join" | "invite") {
            alone = false;
        }
    }
    // A homeserver shows a departed member the room as it was when they left,
    // packs included, so this comes before anything else it said.
    if !joined {
        return Ok(OwnRoom::Gone);
    }
    let invite_only = join_rule?.is_some_and(|rule| rule["join_rule"] == "invite");
    Ok(OwnRoom::Joined {
        private: invite_only && alone,
        pack: pack?.filter(|pack| !is_cleared(pack)),
    })
}

/// The request for a new room holding `content` from its first moment.
fn own_room_request(
    state_key: &str,
    content: &Value,
) -> Result<create_room::v3::Request, GatewayError> {
    fn raw<T>(value: Value) -> Result<Raw<T>, GatewayError> {
        Raw::new(&value)
            .map(Raw::cast_unchecked)
            .map_err(|err| GatewayError::Invalid(format!("create room: {err}")))
    }
    let mut request = create_room::v3::Request::new();
    request.name = Some(OWN_ROOM_NAME.to_owned());
    request.topic = Some(OWN_ROOM_TOPIC.to_owned());
    request.preset = Some(create_room::v3::RoomPreset::PrivateChat);
    request.visibility = Visibility::Private;
    request.creation_content = Some(raw(json!({ "type": OWN_PACK_ROOM_TYPE }))?);
    request.power_level_content_override = Some(raw(json!({ "events_default": 100 }))?);
    request.initial_state = vec![raw(json!({
        "type": STABLE,
        "state_key": state_key,
        "content": content,
    }))?];
    Ok(request)
}

/// One of the account's lists of enabled packs, as the homeserver has it.
async fn fetch_enabled(
    client: &Client,
    event_type: &str,
) -> Result<Option<Map<String, Value>>, GatewayError> {
    let Some(raw) = client
        .account()
        .fetch_account_data(event_type.into())
        .await
        .map_err(map_sdk_err)?
    else {
        return Ok(None);
    };
    serde_json::from_str(raw.json().get())
        .map(Some)
        .map_err(|err| GatewayError::Upstream(format!("{event_type} is not a JSON object: {err}")))
}

impl SdkGateway {
    /// Create a pack (ADR 0156 sections 2 and 5), and enable it if asked to or
    /// if it is the user's own. Asked again with the same state key, this
    /// returns the pack the earlier call made and finishes enabling it.
    pub async fn create_image_pack(
        &self,
        account_id: Uuid,
        new: &NewPack,
    ) -> Result<WrittenPack, GatewayError> {
        let content = new.edit.new_pack()?;
        let client = self.manager.get_or_connect(account_id).await?;
        let enable = new.enable || new.room_id.is_none();
        let _enabling = if enable {
            Some(self.image_pack_locks.enabling.lock(account_id).await)
        } else {
            None
        };
        if enable {
            // Now, and not only after the pack has been written.
            let list = self.enabled_list(&client, account_id).await?;
            if !can_enable(&list, new.room_id.as_deref(), &new.state_key) {
                return Err(too_many_enabled());
            }
        }
        let written = match &new.room_id {
            Some(room_id) => {
                self.create_in_room(&client, room_id, &new.state_key, content)
                    .await?
            }
            None => {
                self.create_own(&client, account_id, &new.state_key, content)
                    .await?
            }
        };
        if enable {
            // Only another client can have filled the list since.
            self.write_enabled(&client, account_id, &written.room_id, &new.state_key, true)
                .await?;
        }
        Ok(written)
    }

    async fn create_in_room(
        &self,
        client: &Client,
        room_id: &str,
        state_key: &str,
        content: Value,
    ) -> Result<WrittenPack, GatewayError> {
        let parsed = parse_target(room_id, state_key)?;
        let _pack = self
            .image_pack_locks
            .pack
            .lock((room_id.to_owned(), state_key.to_owned()))
            .await;
        let existing = fetch_state(client, &parsed, STABLE, state_key).await?;
        let (event_id, content) = match existing.filter(|pack| !is_cleared(pack)) {
            Some(existing) => (None, existing),
            None => {
                let event_id = put_pack(client, &parsed, STABLE, state_key, &content).await?;
                (Some(event_id), content)
            }
        };
        Ok(written(room_id, STABLE, state_key, event_id, content))
    }

    /// Put a pack in the account's own pack room, creating the room only once
    /// the homeserver has ruled out every room that could be it. The caller holds
    /// the account's `enabling` lock.
    async fn create_own(
        &self,
        client: &Client,
        account_id: Uuid,
        state_key: &str,
        content: Value,
    ) -> Result<WrittenPack, GatewayError> {
        let candidates = self
            .store
            .own_image_pack_room_candidates(account_id)
            .await
            .map_err(|err| GatewayError::Internal(format!("reading own pack rooms: {err}")))?;
        let mut usable = None;
        let mut existing = None;
        // All of them are asked about the pack before any is written to: an
        // earlier try may have used a room that has since been shared.
        for room_id in candidates {
            let parsed = parse_target(&room_id, state_key)?;
            let found = check_own_room(client, &parsed, state_key).await?;
            tracing::debug!(%account_id, %room_id, found = ?OwnRoomLog(&found), "checked a room for the user's own image packs");
            match found {
                OwnRoom::Joined {
                    pack: Some(pack), ..
                } => {
                    existing = Some((parsed, pack));
                    break;
                }
                OwnRoom::Joined { private: true, .. } if usable.is_none() => usable = Some(parsed),
                _ => {}
            }
        }
        let (room_id, event_id, content) = if let Some((room_id, content)) = existing {
            // Not made the room for the next pack: it may be shared.
            return Ok(written(room_id.as_str(), STABLE, state_key, None, content));
        } else if let Some(room_id) = usable {
            let event_id = put_pack(client, &room_id, STABLE, state_key, &content).await?;
            (room_id, Some(event_id), content)
        } else {
            let room = client
                .create_room(own_room_request(state_key, &content)?)
                .await
                .map_err(map_pack_err)?;
            tracing::info!(%account_id, room_id = %room.room_id(), "created a room for the user's own image packs");
            (room.room_id().to_owned(), None, content)
        };
        if let Err(err) = self
            .store
            .set_own_image_pack_room(account_id, room_id.as_str())
            .await
        {
            // The pack exists. Once the room has synced it is found by its type.
            tracing::warn!(%account_id, %room_id, error = %err, "could not remember the room for the user's own image packs");
        }
        Ok(written(
            room_id.as_str(),
            STABLE,
            state_key,
            event_id,
            content,
        ))
    }

    /// Change one pack in the form or forms the homeserver has it in (ADR 0156
    /// section 1).
    pub async fn edit_image_pack(
        &self,
        account_id: Uuid,
        room_id: &str,
        state_key: &str,
        edit: &PackEdit,
    ) -> Result<WrittenPack, GatewayError> {
        edit.validate()?;
        let parsed = parse_target(room_id, state_key)?;
        let client = self.manager.get_or_connect(account_id).await?;
        let _pack = self
            .image_pack_locks
            .pack
            .lock((room_id.to_owned(), state_key.to_owned()))
            .await;
        let (stable, legacy) = tokio::try_join!(
            fetch_state(&client, &parsed, STABLE, state_key),
            fetch_state(&client, &parsed, LEGACY, state_key),
        )?;
        // A legacy copy someone cleared stays cleared.
        let legacy = legacy.filter(|pack| !is_cleared(pack));
        let (event_type, current) = match (&stable, &legacy) {
            // The stable pack decides even when cleared, as it does for readers.
            (Some(stable), _) => (STABLE, stable),
            (None, Some(legacy)) => (LEGACY, legacy),
            (None, None) => return Err(GatewayError::ImagePackNotFound(room_id.to_owned())),
        };
        if is_cleared(current) {
            return Err(GatewayError::ImagePackNotFound(room_id.to_owned()));
        }
        let content = edit.apply(current)?;
        let event_id = if content == *current {
            None
        } else {
            Some(put_pack(&client, &parsed, event_type, state_key, &content).await?)
        };
        if event_type == STABLE && legacy.is_some_and(|legacy| legacy != content) {
            // The stable pack decides what readers of the specification see, so
            // a failure here is only logged, and the next edit tries again.
            if let Err(err) = put_pack(&client, &parsed, LEGACY, state_key, &content).await {
                tracing::warn!(%account_id, %room_id, error = %err, "changed an image pack but not its legacy copy");
            }
        }
        Ok(written(room_id, event_type, state_key, event_id, content))
    }

    /// Stop enabling a pack for this account, then clear its legacy copy, then
    /// the pack. In that order, so that stopping anywhere in between leaves a
    /// pack that can be seen and deleted again: a cleared stable pack would hide
    /// the legacy one from Axon, and other clients would still show it.
    pub async fn delete_image_pack(
        &self,
        account_id: Uuid,
        room_id: &str,
        state_key: &str,
    ) -> Result<(), GatewayError> {
        let parsed = parse_target(room_id, state_key)?;
        let client = self.manager.get_or_connect(account_id).await?;
        let _pack = self
            .image_pack_locks
            .pack
            .lock((room_id.to_owned(), state_key.to_owned()))
            .await;
        let (stable, legacy) = tokio::try_join!(
            fetch_state(&client, &parsed, STABLE, state_key),
            fetch_state(&client, &parsed, LEGACY, state_key),
        )?;
        if stable.is_none() && legacy.is_none() {
            return Err(GatewayError::ImagePackNotFound(room_id.to_owned()));
        }
        let clear_stable = stable.is_some_and(|pack| !is_cleared(&pack));
        let clear_legacy = legacy.is_some_and(|pack| !is_cleared(&pack));
        // Without this, someone who may not delete the pack would only lose
        // their use of it. The homeserver still has the last word.
        if let Some(room) = client.get_room(&parsed) {
            let allowed = permissions(&room).await;
            if allowed.is_some_and(|allowed| {
                (clear_stable && !allowed.stable) || (clear_legacy && !allowed.legacy)
            }) {
                return Err(GatewayError::Forbidden(
                    "you may not change image packs in this room".to_owned(),
                ));
            }
        }
        self.write_enabled(&client, account_id, room_id, state_key, false)
            .await?;
        let cleared = json!({});
        if clear_legacy {
            put_pack(&client, &parsed, LEGACY, state_key, &cleared).await?;
        }
        if clear_stable {
            put_pack(&client, &parsed, STABLE, state_key, &cleared).await?;
        }
        Ok(())
    }

    /// Enable a pack in every room, or stop (ADR 0156 section 6). The pack need
    /// not exist, so that one that is gone can be switched off.
    pub async fn set_image_pack_enabled(
        &self,
        account_id: Uuid,
        room_id: &str,
        state_key: &str,
        enabled: bool,
    ) -> Result<(), GatewayError> {
        parse_target(room_id, state_key)?;
        let client = self.manager.get_or_connect(account_id).await?;
        let _enabling = if enabled {
            Some(self.image_pack_locks.enabling.lock(account_id).await)
        } else {
            None
        };
        self.write_enabled(&client, account_id, room_id, state_key, enabled)
            .await
    }

    /// The list that decides what is enabled: the stable one, or the legacy one
    /// if that is all there is.
    async fn enabled_list(
        &self,
        client: &Client,
        account_id: Uuid,
    ) -> Result<Map<String, Value>, GatewayError> {
        let [stable_type, legacy_type] = ENABLED_PACKS_TYPES;
        let _enabled = self.image_pack_locks.enabled.lock(account_id).await;
        Ok(match fetch_enabled(client, stable_type).await? {
            Some(list) => list,
            None => fetch_enabled(client, legacy_type)
                .await?
                .unwrap_or_default(),
        })
    }

    /// Make the same single change to each of the account's two lists. The
    /// stable one decides the result; the legacy one only keeps other clients
    /// in step.
    async fn write_enabled(
        &self,
        client: &Client,
        account_id: Uuid,
        room_id: &str,
        state_key: &str,
        enabled: bool,
    ) -> Result<(), GatewayError> {
        let [stable_type, legacy_type] = ENABLED_PACKS_TYPES;
        let _enabled = self.image_pack_locks.enabled.lock(account_id).await;
        let (stable, legacy) = tokio::join!(
            fetch_enabled(client, stable_type),
            fetch_enabled(client, legacy_type),
        );
        let stable = stable?;
        let had_stable = stable.is_some();
        let base = match stable {
            Some(stable) => stable,
            // The first stable list starts as a copy, or every pack enabled
            // only in the legacy one would stop being offered.
            None => match &legacy {
                Ok(legacy) => legacy.clone().unwrap_or_default(),
                Err(_) => return legacy.map(|_| ()),
            },
        };
        if let Some(list) = with_enabled(&base, room_id, state_key, enabled) {
            if enabled && enables_too_many(&list) {
                return Err(too_many_enabled());
            }
            self.put_enabled(client, account_id, stable_type, list)
                .await?;
        } else if had_stable {
            // An earlier try can have timed out after its write, leaving Axon's
            // copy behind the homeserver's.
            self.store_enabled(account_id, stable_type, Value::Object(base))
                .await;
        }
        let legacy = match legacy {
            Ok(legacy) => with_enabled(&legacy.unwrap_or_default(), room_id, state_key, enabled),
            Err(err) => {
                tracing::warn!(%account_id, error = %err, "changed the enabled image packs but could not read the legacy list");
                return Ok(());
            }
        };
        if let Some(list) = legacy {
            if let Err(err) = self
                .put_enabled(client, account_id, legacy_type, list)
                .await
            {
                tracing::warn!(%account_id, error = %err, "changed the enabled image packs but not the legacy list");
            }
        }
        Ok(())
    }

    /// Write one list to the homeserver, and then to Axon's own copy, so that a
    /// read straight afterwards does not have to wait for sync.
    async fn put_enabled(
        &self,
        client: &Client,
        account_id: Uuid,
        event_type: &str,
        list: Map<String, Value>,
    ) -> Result<(), GatewayError> {
        let content = Value::Object(list);
        let raw = Raw::new(&content)
            .map_err(|err| GatewayError::Invalid(format!("{event_type}: {err}")))?
            .cast_unchecked::<AnyGlobalAccountDataEventContent>();
        client
            .account()
            .set_account_data_raw(event_type.into(), raw)
            .await
            .map_err(map_sdk_err)?;
        self.store_enabled(account_id, event_type, content).await;
        Ok(())
    }

    /// Bring Axon's own copy of one list in line with the homeserver's, and
    /// announce it if that changed it.
    async fn store_enabled(&self, account_id: Uuid, event_type: &str, content: Value) {
        let current = self.store.account_data(account_id, None, event_type).await;
        if matches!(current, Ok(Some(row)) if row.content == content) {
            return;
        }
        persist_local_account_data(&self.store, &self.live_tx, account_id, event_type, content)
            .await;
    }

    /// Upload an image for a pack and return its `mxc://` URI. Never encrypted:
    /// everyone who can see the pack has to be able to load it.
    pub async fn upload_pack_image(
        &self,
        account_id: Uuid,
        image: PackUpload,
    ) -> Result<String, GatewayError> {
        let client = self.manager.get_or_connect(account_id).await?;
        let content_type = image
            .mimetype
            .parse::<mime::Mime>()
            .map_err(|err| GatewayError::Invalid(format!("content type: {err}")))?;
        let upload = client
            .media()
            .upload(&content_type, image.bytes, None)
            .await
            .map_err(|err| map_upload_err(err, &self.upload_refusals(account_id, &client)))?;
        Ok(upload.content_uri.to_string())
    }

    /// Which kinds of pack state the account may send in each of `room_ids`,
    /// from the power levels matrix-sdk has. A room is left out when that is
    /// not known, and every room is while the account is not connected: this
    /// only decorates a list, and never connects or asks the homeserver.
    pub async fn image_pack_permissions(
        &self,
        account_id: Uuid,
        room_ids: &[String],
    ) -> HashMap<String, PackPermissions> {
        let mut known = HashMap::new();
        let Some(client) = self.manager.cached(account_id) else {
            return known;
        };
        for room_id in room_ids {
            let Some(room) = RoomId::parse(room_id)
                .ok()
                .and_then(|id| client.get_room(&id))
            else {
                continue;
            };
            if let Some(allowed) = permissions(&room).await {
                known.insert(room_id.clone(), allowed);
            }
        }
        known
    }
}

fn too_many_enabled() -> GatewayError {
    GatewayError::Invalid(format!(
        "at most {MAX_ENABLED_PACKS} packs can be enabled; disable one first"
    ))
}

async fn permissions(room: &Room) -> Option<PackPermissions> {
    if room.state() != RoomState::Joined {
        return None;
    }
    let levels = room.power_levels().await.ok()?;
    let may = |event_type: &str| {
        levels.user_can_send_state(room.own_user_id(), StateEventType::from(event_type))
    };
    Some(PackPermissions {
        stable: may(STABLE),
        legacy: may(LEGACY),
    })
}

fn written(
    room_id: &str,
    event_type: &str,
    state_key: &str,
    event_id: Option<String>,
    content: Value,
) -> WrittenPack {
    WrittenPack {
        room_id: room_id.to_owned(),
        event_type: event_type.to_owned(),
        state_key: state_key.to_owned(),
        event_id,
        content,
    }
}

/// An [`OwnRoom`] without the pack's content, which does not belong in a log.
struct OwnRoomLog<'a>(&'a OwnRoom);

impl std::fmt::Debug for OwnRoomLog<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            OwnRoom::Gone => "gone",
            OwnRoom::Joined { pack: Some(_), .. } => "has the pack",
            OwnRoom::Joined { private: true, .. } => "private",
            OwnRoom::Joined { private: false, .. } => "shared",
        })
    }
}
