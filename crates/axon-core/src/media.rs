//! Shared, SDK-free media-thumbnail types.
//!
//! [`ThumbnailMethod`] and [`ThumbnailSpec`] mirror
//! `ruma::api::client::media::get_content_thumbnail::v3::Method` and the
//! dimensions of a homeserver thumbnail request, without either `axon-api`
//! (the thumbnail port) or `axon-media` (the cache-key input) depending on
//! `matrix-sdk`/`ruma`. The conversion to/from the SDK's own `Method` type
//! happens only at the `axon-sync` fetch boundary.

/// The homeserver-side thumbnail resizing method (Matrix spec: `crop` or
/// `scale`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThumbnailMethod {
    /// Crop the original to exactly the requested dimensions.
    Crop,
    /// Scale the original to fit within the requested dimensions, preserving
    /// aspect ratio. The Matrix spec default.
    Scale,
}

impl ThumbnailMethod {
    /// Stable lowercase representation (`"crop"` / `"scale"`), matching the
    /// Matrix spec's `method` query parameter. Used as a cache-key component
    /// by `axon-media`.
    pub fn as_str(self) -> &'static str {
        match self {
            ThumbnailMethod::Crop => "crop",
            ThumbnailMethod::Scale => "scale",
        }
    }
}

impl std::fmt::Display for ThumbnailMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The dimensions and resizing method a thumbnail request needs, bundled so
/// it can be threaded through the port/cache/fetcher layers as one value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ThumbnailSpec {
    /// Desired width in pixels.
    pub width: u32,
    /// Desired height in pixels.
    pub height: u32,
    /// Resizing method.
    pub method: ThumbnailMethod,
}

/// Validate and decompose an `mxc://` URI into `(server_name, media_id)`.
///
/// Returns `None` if the URI does not start with `mxc://`, if either component
/// is empty, or if the media ID contains a `/` (which would make it ambiguous
/// in a URL path).
pub fn parse_mxc(mxc_url: &str) -> Option<(&str, &str)> {
    let rest = mxc_url.strip_prefix("mxc://")?;
    let (server, media_id) = rest.split_once('/')?;
    if server.is_empty() || media_id.is_empty() || media_id.contains('/') {
        return None;
    }
    Some((server, media_id))
}

/// The Matrix transaction id for a client's `txn_id` in `room` (ADR 0142
/// section 4). Every Axon client of an account shares one Matrix device, so
/// the prefix keeps these apart from the SDK's own random ids.
///
/// The spec scopes a transaction id to the device and the endpoint, and the
/// endpoint names the room, which is how Axon's own retry map is keyed too.
/// A homeserver that keyed on the device alone could answer a send to room B
/// with room A's event, so the id also carries a stable hash of the room id:
/// the same `txn_id` in two rooms is two transactions everywhere.
pub fn media_transaction_id(room_id: &str, txn_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let room = Sha256::digest(room_id.as_bytes());
    let room: String = room[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("axon-media-{room}-{txn_id}")
}
