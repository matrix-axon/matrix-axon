//! Sign in with Apple and Keychain storage for the iOS shell (ADR 0054).
//!
//! Two things the webview cannot do for itself on iOS:
//!
//! - **Native Sign in with Apple.** `ASAuthorizationController` is the only
//!   way to get an Apple identity token without a browser round trip and a
//!   registered web callback, and it is what App Review expects of an iOS app
//!   offering Apple sign-in. The server contract is `docs/apple-oauth-native.md`:
//!   the page asks the Axon server for a challenge, hands its `nonce` to
//!   [`apple_sign_in`] *verbatim*, and redeems the identity token that comes
//!   back. Nothing here talks to the Axon server, and nothing here keeps the
//!   identity token: it goes back to the page and nowhere else.
//! - **Keychain storage** for Axon's own access and refresh tokens, so they are
//!   held by the OS credential store rather than in the webview's
//!   `localStorage`. Only Axon-issued credentials pass through here; Apple's
//!   upstream tokens are never stored anywhere (ADR 0054).
//!
//! - **The share sheet** for a saved photo or file ([`share_file`]), anchored
//!   to the button that asked for it. `navigator.share` cannot be anchored:
//!   WebKit pins its sheet to the middle of the screen, which on iPad is a
//!   floating sheet far from the button and on an iOS 26 iPhone hangs off the
//!   bottom-right corner. It also needs transient activation, which a slow
//!   media fetch outlasts.
//!
//! The commands exist on every platform so that one capability file serves all
//! of them, but only iOS implements them. Everywhere else [`capabilities`]
//! answers `false` for both and the rest answer [`ErrorKind::Unsupported`], and
//! the page never calls them.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{
    ipc::{InvokeBody, Request},
    plugin::{Builder, TauriPlugin},
    Runtime,
};

#[cfg(target_os = "ios")]
tauri::ios_plugin_binding!(init_plugin_native_auth);

/// What this platform can do, asked once at startup.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    apple_sign_in: bool,
    secure_storage: bool,
    share_sheet: bool,
}

/// How a command failed, in a shape the page can branch on.
///
/// `message` never carries a token, nonce, or Keychain value: the Swift side
/// reports only Apple's error codes and OSStatus numbers, and nothing here
/// adds to them.
#[derive(Debug, Serialize)]
pub struct Error {
    kind: ErrorKind,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorKind {
    /// The user dismissed the Apple sheet. Not a failure to report.
    Cancelled,
    /// This platform has no implementation.
    Unsupported,
    Failed,
}

impl Error {
    #[cfg_attr(target_os = "ios", allow(dead_code))]
    fn unsupported() -> Self {
        Self {
            kind: ErrorKind::Unsupported,
            message: "not available on this platform".into(),
            code: None,
        }
    }
}

#[cfg(target_os = "ios")]
impl From<tauri::plugin::mobile::PluginInvokeError> for Error {
    fn from(error: tauri::plugin::mobile::PluginInvokeError) -> Self {
        use tauri::plugin::mobile::PluginInvokeError;
        match error {
            PluginInvokeError::InvokeRejected(response) => Self {
                code: response.code.clone(),
                kind: if response.code.as_deref() == Some("cancelled") {
                    ErrorKind::Cancelled
                } else {
                    ErrorKind::Failed
                },
                message: response
                    .message
                    .unwrap_or_else(|| "native sign-in failed".into()),
            },
            PluginInvokeError::UnreachableWebview => Self {
                code: Some("unreachable_webview".into()),
                kind: ErrorKind::Failed,
                message: "native webview is unavailable".into(),
            },
            PluginInvokeError::CannotDeserializeResponse(_) => Self {
                code: Some("invalid_response".into()),
                kind: ErrorKind::Failed,
                message: "native response could not be decoded".into(),
            },
            PluginInvokeError::CannotSerializePayload(_) => Self {
                code: Some("invalid_request".into()),
                kind: ErrorKind::Failed,
                message: "native request could not be encoded".into(),
            },
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppleSignInResponse {
    identity_token: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SecretEntries {
    entries: HashMap<String, String>,
}

#[cfg(target_os = "ios")]
struct Native<R: Runtime>(tauri::plugin::PluginHandle<R>);

#[cfg(target_os = "ios")]
fn native<R: Runtime>(app: &tauri::AppHandle<R>) -> &tauri::plugin::PluginHandle<R> {
    use tauri::Manager as _;
    &app.state::<Native<R>>().inner().0
}

#[tauri::command]
fn capabilities() -> Capabilities {
    let ios = cfg!(target_os = "ios");
    Capabilities {
        apple_sign_in: ios,
        secure_storage: ios,
        share_sheet: ios,
    }
}

/// Present the Sign in with Apple sheet and return Apple's identity token.
///
/// `nonce` is the Axon server's challenge nonce, which the Swift side passes to
/// `ASAuthorizationAppleIDRequest.nonce` unchanged. It is already a digest of
/// server randomness; hashing it again here would make the signed claim
/// disagree with what the server expects, and every sign-in would fail.
#[tauri::command]
async fn apple_sign_in<R: Runtime>(
    app: tauri::AppHandle<R>,
    nonce: String,
) -> Result<AppleSignInResponse> {
    #[cfg(target_os = "ios")]
    {
        #[derive(Serialize)]
        struct Args {
            nonce: String,
        }
        Ok(native(&app)
            .run_mobile_plugin_async("appleSignIn", Args { nonce })
            .await?)
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = (app, nonce);
        Err(Error::unsupported())
    }
}

/// Every entry this app keeps in the Keychain, read once at startup.
#[tauri::command]
async fn secret_load<R: Runtime>(app: tauri::AppHandle<R>) -> Result<SecretEntries> {
    #[cfg(target_os = "ios")]
    {
        Ok(native(&app)
            .run_mobile_plugin_async("secretLoad", ())
            .await?)
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = app;
        Err(Error::unsupported())
    }
}

#[tauri::command]
async fn secret_set<R: Runtime>(
    app: tauri::AppHandle<R>,
    key: String,
    value: String,
) -> Result<()> {
    #[cfg(target_os = "ios")]
    {
        #[derive(Serialize)]
        struct Args {
            key: String,
            value: String,
        }
        native(&app)
            .run_mobile_plugin_async::<serde_json::Value>("secretSet", Args { key, value })
            .await?;
        Ok(())
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = (app, key, value);
        Err(Error::unsupported())
    }
}

#[tauri::command]
async fn secret_delete<R: Runtime>(app: tauri::AppHandle<R>, key: String) -> Result<()> {
    #[cfg(target_os = "ios")]
    {
        #[derive(Serialize)]
        struct Args {
            key: String,
        }
        native(&app)
            .run_mobile_plugin_async::<serde_json::Value>("secretDelete", Args { key })
            .await?;
        Ok(())
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = (app, key);
        Err(Error::unsupported())
    }
}

/// Bounded native incoming-share operations. Credentials never enter files.
#[tauri::command]
async fn share<R: Runtime>(
    app: tauri::AppHandle<R>,
    request: serde_json::Value,
) -> Result<serde_json::Value> {
    if serde_json::to_vec(&request).map_or(true, |v| v.len() > 1024 * 1024) {
        return Err(Error {
            kind: ErrorKind::Failed,
            message: "Incoming share: invalid".into(),
            code: Some("invalid".into()),
        });
    }
    #[cfg(target_os = "ios")]
    {
        Ok(native(&app)
            .run_mobile_plugin_async("share", request)
            .await?)
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = (app, request);
        Err(Error::unsupported())
    }
}

/// The invoke header that carries [`ShareFileLine`], as
/// `encodeURIComponent(JSON.stringify(line))`. The bytes are the raw body, so
/// a photo crosses the IPC once and not as a JSON array of numbers.
pub const SHARE_FILE_HEADER: &str = "axon-share-file";

/// Where the button that asked for the sheet sits, in CSS pixels of the
/// *document* (client rect plus scroll), so the Swift side can map it into the
/// web view's scroll view without knowing about safe-area insets.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct ShareAnchor {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Debug, Deserialize)]
struct ShareFileLine {
    filename: String,
    #[serde(default)]
    anchor: Option<ShareAnchor>,
}

/// What the Swift side is handed: a file it can put in the sheet, and where.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
#[derive(Debug, Serialize)]
struct ShareFileRequest {
    path: String,
    anchor: Option<ShareAnchor>,
}

/// How the sheet ended: `completed` is false when it was dismissed, and also
/// when it was never shown because another one is already up. `error` is set
/// when the sheet was shown but the activity the user chose failed (a Photos
/// permission refused, say): the page reports that, rather than falling back
/// to the save dialog over a sheet the user has already used.
#[derive(Debug, Serialize, Deserialize)]
pub struct ShareFileResponse {
    completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Whether a share is between staging and its sheet closing.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
static SHARE_OPEN: AtomicBool = AtomicBool::new(false);

/// The one share in flight, released when dropped. Claimed before staging,
/// because staging removes the previous share's file: a second request while
/// a sheet is up must not delete the file that sheet is still offering.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
struct ShareInFlight(&'static AtomicBool);

#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
impl ShareInFlight {
    fn claim(flag: &'static AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(flag))
    }
}

impl Drop for ShareInFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn invalid_share() -> Error {
    Error {
        kind: ErrorKind::Failed,
        message: "Share sheet: invalid request".into(),
        code: Some("invalid".into()),
    }
}

fn share_line(headers: &tauri::http::HeaderMap) -> Result<ShareFileLine> {
    let encoded = headers
        .get(SHARE_FILE_HEADER)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(invalid_share)?;
    let json = percent_encoding::percent_decode_str(encoded)
        .decode_utf8()
        .map_err(|_| invalid_share())?;
    serde_json::from_str(&json).map_err(|_| invalid_share())
}

/// A name that is safe to join onto a directory: the last segment for either
/// separator, never empty, `.` or `..`. The page already reduces the name, but
/// it came from a room event, so this side does not take that on trust.
fn share_filename(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if last.is_empty() || last == "." || last == ".." || last.contains('\0') {
        "download".into()
    } else {
        last.into()
    }
}

/// The bytes, from either IPC path: raw (borrowed, so a large video is not
/// copied again), or a JSON array of numbers where the platform's IPC cannot
/// carry raw bytes.
fn share_bytes(body: &InvokeBody) -> Result<Cow<'_, [u8]>> {
    let bytes = match body {
        InvokeBody::Raw(bytes) => Cow::Borrowed(bytes.as_slice()),
        InvokeBody::Json(value @ serde_json::Value::Array(_)) => {
            Cow::Owned(Vec::<u8>::deserialize(value).map_err(|_| invalid_share())?)
        }
        InvokeBody::Json(_) => Cow::Borrowed(&[][..]),
    };
    if bytes.is_empty() {
        return Err(invalid_share());
    }
    Ok(bytes)
}

/// Remove every staged share under `root`. Called at launch, when no sheet
/// can be up, so a file shared from an encrypted room does not sit in `tmp`
/// until the next share or until iOS gets round to clearing it.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
fn clear_staged_shares(root: &std::path::Path) -> std::io::Result<()> {
    let shares = root.join("axon-share");
    if shares.exists() {
        std::fs::remove_dir_all(&shares)?;
    }
    Ok(())
}

/// Write the file where the sheet can read it, under a directory of its own.
///
/// One sheet is up at a time ([`ShareInFlight`]), so every earlier share's
/// directory is removed first rather than after the sheet closes: "Save to
/// Files" and AirDrop may still be reading when the completion handler runs.
/// Launch clears them too ([`clear_staged_shares`]).
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
fn stage_share(root: &std::path::Path, filename: &str, bytes: &[u8]) -> std::io::Result<String> {
    clear_staged_shares(root)?;
    let shares = root.join("axon-share");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let dir = shares.join(stamp.to_string());
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(filename);
    std::fs::write(&path, bytes)?;
    Ok(path.to_string_lossy().into_owned())
}

/// Offer a file to the iOS share sheet, anchored to `anchor` (ADR 0081,
/// amended 2026-11-29). The body is the file's bytes; [`SHARE_FILE_HEADER`] carries its
/// name and the anchor.
#[tauri::command]
async fn share_file<R: Runtime>(
    app: tauri::AppHandle<R>,
    request: Request<'_>,
) -> Result<ShareFileResponse> {
    let line = share_line(request.headers())?;
    let bytes = share_bytes(request.body())?;
    let filename = share_filename(&line.filename);
    #[cfg(target_os = "ios")]
    {
        let Some(_in_flight) = ShareInFlight::claim(&SHARE_OPEN) else {
            // A sheet is already up. The page keeps its button disabled while
            // a save is pending and the sheet is modal, so this is a stray
            // request; ignore it like a dismissal rather than report a failure
            // the page would answer with the save dialog over the open sheet.
            return Ok(ShareFileResponse {
                completed: false,
                error: None,
            });
        };
        let path =
            stage_share(&std::env::temp_dir(), &filename, &bytes).map_err(|error| Error {
                kind: ErrorKind::Failed,
                message: format!("Share sheet: could not stage the file ({})", error.kind()),
                code: Some("stage".into()),
            })?;
        Ok(native(&app)
            .run_mobile_plugin_async(
                "shareFile",
                ShareFileRequest {
                    path,
                    anchor: line.anchor,
                },
            )
            .await?)
    }
    #[cfg(not(target_os = "ios"))]
    {
        let _ = (app, filename, bytes, line.anchor);
        Err(Error::unsupported())
    }
}

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("native-auth")
        .invoke_handler(tauri::generate_handler![
            capabilities,
            apple_sign_in,
            secret_load,
            secret_set,
            secret_delete,
            share,
            share_file
        ])
        .setup(|_app, _api| {
            #[cfg(target_os = "ios")]
            {
                use tauri::Manager as _;
                let handle = _api.register_ios_plugin(init_plugin_native_auth)?;
                _app.manage(Native(handle));
                // Best effort: a leftover file is still removed by the next
                // share, or by iOS.
                let _ = clear_staged_shares(&std::env::temp_dir());
            }
            Ok(())
        })
        .build()
}

#[cfg(test)]
mod tests {
    #[test]
    fn native_draft_timestamp_survives_json_bridge_round_trips() {
        // This realistic fractional Unix timestamp changed by one ULP with
        // serde_json's default parser, making ShareStore.update reject close,
        // keep-draft, autosave and heartbeat as stale.
        let created_at = 1_794_060_000.000_002_1_f64;
        let original = format!(r#"{{"manifest":{{"createdAt":{created_at}}},"release":true}}"#);
        let mut wire = original;
        for _ in 0..4 {
            let value: serde_json::Value = serde_json::from_str(&wire).unwrap();
            assert_eq!(
                value["manifest"]["createdAt"].as_f64().unwrap().to_bits(),
                created_at.to_bits()
            );
            wire = serde_json::to_string(&value).unwrap();
        }
    }

    use super::*;

    fn headers(value: &str) -> tauri::http::HeaderMap {
        let mut map = tauri::http::HeaderMap::new();
        map.insert(SHARE_FILE_HEADER, value.parse().unwrap());
        map
    }

    #[test]
    fn share_line_reads_the_percent_encoded_header() {
        // encodeURIComponent('{"filename":"café.jpg","anchor":{"x":1,"y":2,"width":3,"height":4}}')
        let line = share_line(&headers(
            "%7B%22filename%22%3A%22caf%C3%A9.jpg%22%2C%22anchor%22%3A%7B%22x%22%3A1%2C%22y%22%3A2%2C%22width%22%3A3%2C%22height%22%3A4%7D%7D",
        ))
        .unwrap();
        assert_eq!(line.filename, "café.jpg");
        assert_eq!(
            line.anchor,
            Some(ShareAnchor {
                x: 1.0,
                y: 2.0,
                width: 3.0,
                height: 4.0
            })
        );
        assert!(share_line(&tauri::http::HeaderMap::new()).is_err());
        assert!(share_line(&headers("not-json")).is_err());
    }

    #[test]
    fn share_filename_never_leaves_the_staging_directory() {
        // The name comes off a room event.
        assert_eq!(share_filename("../../Library/evil.plist"), "evil.plist");
        assert_eq!(share_filename("C:\\Windows\\hosts"), "hosts");
        assert_eq!(share_filename(".."), "download");
        assert_eq!(share_filename("dir/"), "download");
        assert_eq!(share_filename("IMG_0001.jpg"), "IMG_0001.jpg");
    }

    #[test]
    fn share_bytes_refuses_an_empty_body() {
        assert_eq!(
            share_bytes(&InvokeBody::Raw(vec![1, 2])).unwrap(),
            vec![1, 2]
        );
        assert_eq!(
            share_bytes(&InvokeBody::Json(serde_json::json!([3, 4]))).unwrap(),
            vec![3, 4]
        );
        assert!(share_bytes(&InvokeBody::Raw(Vec::new())).is_err());
        assert!(share_bytes(&InvokeBody::Json(serde_json::json!({}))).is_err());
    }

    #[test]
    fn share_bytes_borrows_a_raw_body() {
        // A raw body is already in memory twice (page and IPC); a third copy
        // of a large video is the one to avoid.
        let body = InvokeBody::Raw(vec![1, 2]);
        assert!(matches!(share_bytes(&body).unwrap(), Cow::Borrowed(_)));
    }

    #[test]
    fn a_second_share_is_refused_until_the_first_closes() {
        static FLAG: AtomicBool = AtomicBool::new(false);
        let first = ShareInFlight::claim(&FLAG).unwrap();
        // Refused before staging, so the open sheet's file survives.
        assert!(ShareInFlight::claim(&FLAG).is_none());
        drop(first);
        assert!(ShareInFlight::claim(&FLAG).is_some());
    }

    #[test]
    fn launch_clears_staged_shares() {
        let root =
            std::env::temp_dir().join(format!("native-auth-launch-test-{}", std::process::id()));
        let staged = stage_share(&root, "a.jpg", b"one").unwrap();
        clear_staged_shares(&root).unwrap();
        assert!(!std::path::Path::new(&staged).exists());
        // Nothing staged is not an error.
        clear_staged_shares(&root).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_share_replaces_the_previous_share() {
        let root = std::env::temp_dir().join(format!("native-auth-test-{}", std::process::id()));
        let first = stage_share(&root, "a.jpg", b"one").unwrap();
        let second = stage_share(&root, "b.jpg", b"two").unwrap();
        assert!(!std::path::Path::new(&first).exists());
        assert_eq!(std::fs::read(&second).unwrap(), b"two");
        assert!(second.ends_with("b.jpg"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
