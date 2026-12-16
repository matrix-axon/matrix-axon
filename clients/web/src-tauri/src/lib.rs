//! The Axon native shell (ADR 0102, M-W12).
//!
//! This process owns two things the webview cannot do for itself.
//!
//! **Transport.** The page loads from a custom scheme, so every `/v1` call is
//! cross-origin, and the server serves no CORS headers (ADR 0046's M-W1.5 was
//! designed and never built; ADR 0052 § 5 chose a same-origin front door
//! instead). The in-repo `axon-http` plugin (ADR 0127) and
//! `tauri-plugin-websocket` move those calls into this process, where CORS does
//! not apply and a plain-http LAN server is reachable — see ADR 0102 § 2.
//!
//! **Serving the bundle**, so an unknown path can fall back to the app instead
//! of 404ing. See `route`.
//!
//! **Two affordances the webview has no working default for.** Saving a file:
//! `<a download>` is inert from a custom scheme, so the app asks the OS for a
//! path and writes the bytes itself. Opening an external link: left alone it
//! navigates the *app window* to that page, and there is no back button to
//! return with, so links are handed to the user's real browser.
//!
//! **Reading a dropped file, on Linux.** WebKitGTK hands the page a
//! `text/uri-list` and no `File`, so HTML5 drag-and-drop there gives the app a
//! path it cannot open. This process takes the drag at the window instead and
//! reads the bytes — see `read_dropped_file`.

#[cfg(target_os = "linux")]
mod clipboard_image;
mod icon_badge;

/// Wire up and run the shell.
///
/// `pub` and in the library rather than `main.rs` because the mobile targets
/// (M-W13) link this crate and call in through their own generated entry
/// point; the desktop binary is a one-line caller of the same function.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Before anything touches the webview: WebKitGTK has to be told not to use
    // its DMA-BUF renderer, or it draws nothing where a `<canvas>` should be.
    #[cfg(target_os = "linux")]
    keep_canvas_content();
    // Before the webview exists, too: WebKit reads its text-checking defaults
    // once, the first time it needs them.
    #[cfg(target_os = "macos")]
    macos_text::enable_spell_checking_by_default();
    // Before the window can be hidden: App Nap starts timing a backgrounded
    // app from the moment it loses the screen.
    #[cfg(target_os = "macos")]
    macos_activity::keep_awake_in_background();

    let builder = tauri::Builder::default();

    // Must be the *first* plugin registered, per its own documentation: it
    // decides whether this process lives at all, and anything set up before it
    // would be initialised in a process about to exit.
    //
    // Windows and Linux answer a deep link by spawning a new process with the
    // URL as a CLI argument, rather than signalling the running app. Left
    // alone, the OAuth callback would arrive in a second instance — one whose
    // webview has never seen the PKCE verifier, which lives in the *first*
    // instance's sessionStorage — and the exchange would fail with the sign-in
    // apparently having worked. Its `deep-link` feature hands the URL to the
    // running instance instead, which is where the flow started.
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
        // The URL has already been dispatched to the deep-link plugin by
        // the time this runs. All that is left is to raise the window the
        // user was last looking at, since they are coming back from a
        // browser and expect to land in the app.
        use tauri::Manager as _;
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.set_focus();
        }
    }));

    let builder = builder
        .manage(DroppedPaths::default())
        .invoke_handler(tauri::generate_handler![
            read_dropped_file,
            set_icon_badge,
            #[cfg(target_os = "linux")]
            clipboard_image::read_clipboard_image,
        ])
        // Transport. Both are granted by capability files under
        // `capabilities/`, not here — what the page may reach is
        // security-relevant and belongs somewhere reviewable.
        //
        // `axon-http` is the shell's own pooled HTTP client (ADR 0127), which
        // every `/v1` and media request uses.
        .plugin(tauri_plugin_axon_http::init())
        .plugin(tauri_plugin_websocket::init())
        // The composer's link previews (ADR 0132): a restricted reader of
        // public HTTPS pages, separate from `axon-http` so it neither borrows
        // that transport's reach nor stands in the way of narrowing it.
        .plugin(tauri_plugin_axon_link_preview::init())
        // Saving an attachment: a save dialog and a real write, because
        // `<a download>` does nothing from a custom scheme.
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        // External links, opened in the user's browser rather than in place.
        .plugin(tauri_plugin_opener::init())
        // Copying text. The webview's own clipboard API is refused whenever
        // WKWebView does not count the end of a long touch as a user gesture
        // (the timestamp hold), so `copy-text.ts` writes through this instead.
        // Write only; the capability file grants nothing else.
        .plugin(tauri_plugin_clipboard_manager::init())
        // Local notifications while this process is running. One plugin for
        // every OS the shell ships; the capability file grants the check, the
        // request, the post, the click listener and the Android channel, and
        // not the plugin's full default set.
        .plugin(tauri_plugin_notification::init())
        // APNs and FCM device tokens. After the notification plugin so the
        // iOS delegate wrap sees the plugin's delegate. Inert on desktop:
        // `capabilities` says so. See `remote-push/src/lib.rs`.
        .plugin(tauri_plugin_remote_push::init())
        // The OAuth callback. Sign-in happens in the user's real browser
        // (RFC 8252), which redirects to this app's registered scheme.
        .plugin(tauri_plugin_deep_link::init())
        // Native Sign in with Apple and Keychain token storage, on iOS. Inert
        // elsewhere: its `capabilities` command says so and the page never
        // calls the rest. See `native-auth/src/lib.rs`.
        .plugin(tauri_plugin_native_auth::init())
        // Serve the bundle ourselves, so an unknown path can fall back to the
        // app instead of 404ing. See `route`.
        .register_uri_scheme_protocol(APP_SCHEME, |ctx, request| {
            serve(ctx.app_handle(), request.uri().path())
        });

    // The macOS menu bar: Tauri's default, plus the app's own Help items.
    #[cfg(target_os = "macos")]
    let builder = builder
        .menu(app_menu)
        .on_menu_event(|app, event| forward_menu_command(app, event.id().as_ref()));

    builder
        .setup(|app| {
            let window = main_window(app.handle())?;
            allow_camera_capture(&window);
            enable_spell_checking(&window);
            watch_dropped_paths(&window);
            claim_deep_link_schemes(app.handle());
            // The menu bar is already installed by now: Tauri sets it while
            // building the app, before this hook runs.
            #[cfg(target_os = "macos")]
            macos_text::add_text_service_menus();
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running the Axon shell");
}

/// Keeps macOS from napping the app while its window is hidden.
///
/// App Nap throttles timers and I/O in an app that is not visible, so the
/// page's live socket stalls and the dock badge (and toasts) wait until the
/// window comes back. A chat client has to hear the server while it is in the
/// background, so this holds a user-initiated activity for the life of the
/// process.
///
/// `UserInitiatedAllowingIdleSystemSleep` rather than `UserInitiated`: it stops
/// App Nap and leaves the Mac free to sleep when it is idle. It must not hold
/// a display or system-sleep assertion.
#[cfg(target_os = "macos")]
mod macos_activity {
    use objc2_foundation::{ns_string, NSActivityOptions, NSProcessInfo};

    pub(super) fn keep_awake_in_background() {
        let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
            NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
            ns_string!("Axon listens for new messages while in the background"),
        );
        // The activity ends when the token is released, and the token is
        // never released: the assertion is meant to last until exit.
        std::mem::forget(activity);
    }
}

/// The text services a Mac user expects in a text field, which a WKWebView app
/// has to switch on for itself (ADR 0107).
///
/// WebKit takes most of them from the system settings already: autocorrect,
/// smart quotes and dashes, and text replacement each follow System Settings →
/// Keyboard until the app overrides them (`TextCheckerMac.mm`). The exception
/// is spell checking while typing, which it reads only from the app's own
/// `WebContinuousSpellCheckingEnabled` default and which is therefore off in any
/// app that never sets it. Autocorrect works through the spell checker, so it
/// was off too, even with "Correct spelling automatically" on. Safari sets that
/// default; this shell now does the same.
#[cfg(target_os = "macos")]
mod macos_text {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Sel};
    use objc2::{sel, MainThreadMarker, MainThreadOnly as _};
    use objc2_app_kit::{NSApplication, NSMenu, NSMenuItem};
    use objc2_foundation::{ns_string, NSDictionary, NSNumber, NSString, NSUserDefaults};

    /// Turn on spell checking while typing, unless the user has turned it off.
    ///
    /// Registered, not written: the registration domain sits below the app's
    /// own defaults, so once the user toggles "Check Spelling While Typing" in
    /// the Edit menu (WebKit saves that choice), their choice wins.
    pub(super) fn enable_spell_checking_by_default() {
        let on = NSNumber::new_bool(true);
        let value: &AnyObject = &on;
        let defaults =
            NSDictionary::from_slices(&[ns_string!("WebContinuousSpellCheckingEnabled")], &[value]);
        // SAFETY: `registerDefaults` wants property-list values, and a boolean
        // `NSNumber` is one.
        unsafe { NSUserDefaults::standardUserDefaults().registerDefaults(&defaults) };
    }

    /// Add Spelling and Grammar and Substitutions to the Edit menu, as Safari and
    /// every AppKit text app have them.
    ///
    /// Tauri's menu library has no such items, so they are AppKit items with no
    /// target: the action goes to the first responder, which is the webview when
    /// a text field has focus. WKWebView implements every one of these actions,
    /// ticks the items to match its current state, and saves a toggle as the
    /// app's own default.
    pub(super) fn add_text_service_menus() {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        let Some(edit) = app
            .mainMenu()
            .and_then(|bar| bar.itemWithTitle(ns_string!("Edit")))
            .and_then(|item| item.submenu())
        else {
            return;
        };

        edit.addItem(&NSMenuItem::separatorItem(mtm));
        edit.addItem(&submenu(
            mtm,
            "Spelling and Grammar",
            &[
                Some(("Show Spelling and Grammar", sel!(showGuessPanel:), ":")),
                Some(("Check Document Now", sel!(checkSpelling:), ";")),
                None,
                Some((
                    "Check Spelling While Typing",
                    sel!(toggleContinuousSpellChecking:),
                    "",
                )),
                Some((
                    "Check Grammar With Spelling",
                    sel!(toggleGrammarChecking:),
                    "",
                )),
                Some((
                    "Correct Spelling Automatically",
                    sel!(toggleAutomaticSpellingCorrection:),
                    "",
                )),
            ],
        ));
        edit.addItem(&submenu(
            mtm,
            "Substitutions",
            &[
                Some((
                    "Show Substitutions",
                    sel!(orderFrontSubstitutionsPanel:),
                    "",
                )),
                None,
                Some(("Smart Copy/Paste", sel!(toggleSmartInsertDelete:), "")),
                Some(("Smart Quotes", sel!(toggleAutomaticQuoteSubstitution:), "")),
                Some(("Smart Dashes", sel!(toggleAutomaticDashSubstitution:), "")),
                Some(("Smart Links", sel!(toggleAutomaticLinkDetection:), "")),
                Some((
                    "Text Replacement",
                    sel!(toggleAutomaticTextReplacement:),
                    "",
                )),
            ],
        ));
    }

    /// A menu item holding a submenu of `items`, where `None` is a separator.
    fn submenu(
        mtm: MainThreadMarker,
        title: &str,
        items: &[Option<(&str, Sel, &str)>],
    ) -> Retained<NSMenuItem> {
        let title = NSString::from_str(title);
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &title);
        for item in items {
            match item {
                Some((label, action, key)) => menu.addItem(&action_item(mtm, label, *action, key)),
                None => menu.addItem(&NSMenuItem::separatorItem(mtm)),
            }
        }
        let holder = NSMenuItem::new(mtm);
        holder.setTitle(&title);
        holder.setSubmenu(Some(&menu));
        holder
    }

    /// An item that sends `action` down the responder chain. `key` is its ⌘
    /// key equivalent, or empty for none.
    fn action_item(
        mtm: MainThreadMarker,
        label: &str,
        action: Sel,
        key: &str,
    ) -> Retained<NSMenuItem> {
        // SAFETY: `action` names a standard AppKit editing action, and a nil
        // target sends it to whichever responder implements it; a responder
        // that does not simply leaves the item disabled.
        unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(label),
                Some(action),
                &NSString::from_str(key),
            )
        }
    }

    #[cfg(test)]
    mod tests {
        use objc2_foundation::{ns_string, NSUserDefaults};

        #[test]
        fn spell_checking_defaults_on_but_yields_to_the_users_choice() {
            let defaults = NSUserDefaults::standardUserDefaults();
            let key = ns_string!("WebContinuousSpellCheckingEnabled");
            // The test binary's own domain; nothing else in it sets this key.
            defaults.removeObjectForKey(key);

            super::enable_spell_checking_by_default();
            assert!(defaults.boolForKey(key));

            // A choice the user saved (WebKit writes one when the Edit menu
            // item is toggled) sits above the registration domain.
            defaults.setBool_forKey(false, key);
            assert!(!defaults.boolForKey(key));
            defaults.removeObjectForKey(key);
        }
    }
}

/// The event the page listens on for menu commands (`platform/tauri.ts`).
#[cfg(target_os = "macos")]
const MENU_EVENT: &str = "axon://menu";

/// Menu item ids. Each one is forwarded to the page as the payload of
/// [`MENU_EVENT`], which is where the action lives: the page already has help
/// and the privacy policy, and the menu is only another way to reach them.
#[cfg(target_os = "macos")]
const MENU_HELP: &str = "help";
#[cfg(target_os = "macos")]
const MENU_PRIVACY: &str = "privacy";
#[cfg(target_os = "macos")]
const MENU_ZOOM_IN: &str = "zoom-in";
#[cfg(target_os = "macos")]
const MENU_ZOOM_OUT: &str = "zoom-out";
#[cfg(target_os = "macos")]
const MENU_ZOOM_RESET: &str = "zoom-reset";
#[cfg(target_os = "macos")]
const MENU_COMMANDS: [&str; 5] = [
    MENU_HELP,
    MENU_PRIVACY,
    MENU_ZOOM_IN,
    MENU_ZOOM_OUT,
    MENU_ZOOM_RESET,
];

/// The macOS menu bar: Tauri's default, with zoom in View and the app's own
/// entries in Help.
///
/// macOS apps are expected to put their help, and App Store apps their privacy
/// policy, in the Help menu, which Tauri's default leaves empty (the system
/// adds only its search field). Windows and Linux get no menu bar at all from
/// Tauri, and adding one only for this would be an odd look for a chat app, so
/// there the page's own Settings footer and help dialog link to both.
#[cfg(target_os = "macos")]
fn app_menu<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> tauri::Result<tauri::menu::Menu<R>> {
    use tauri::menu::{Menu, MenuItem, MenuItemKind, PredefinedMenuItem, HELP_SUBMENU_ID};

    let menu = Menu::default(app)?;
    // Zoom at the top of View, as every Mac app with zoom has it. The page binds
    // the same keys, and a key the page handles never reaches the menu, so the
    // two cannot both fire; this is the route that still works if the webview
    // ever stops handing ⌘= and friends to the page (ADR 0107).
    let view = menu.items()?.into_iter().find_map(|item| match item {
        MenuItemKind::Submenu(submenu) if submenu.text().ok().as_deref() == Some("View") => {
            Some(submenu)
        }
        _ => None,
    });
    if let Some(view) = view {
        view.insert_items(
            &[
                &MenuItem::with_id(app, MENU_ZOOM_IN, "Zoom In", true, Some("CmdOrCtrl+="))?,
                &MenuItem::with_id(app, MENU_ZOOM_OUT, "Zoom Out", true, Some("CmdOrCtrl+-"))?,
                &MenuItem::with_id(
                    app,
                    MENU_ZOOM_RESET,
                    "Actual Size",
                    true,
                    Some("CmdOrCtrl+0"),
                )?,
                &PredefinedMenuItem::separator(app)?,
            ],
            0,
        )?;
    }
    if let Some(MenuItemKind::Submenu(help)) = menu.get(HELP_SUBMENU_ID) {
        help.append_items(&[
            // ⇧⌘/ is ⌘? — the Mac's help key, which the page binds as well.
            &MenuItem::with_id(app, MENU_HELP, "Axon Help", true, Some("CmdOrCtrl+Shift+/"))?,
            &PredefinedMenuItem::separator(app)?,
            &MenuItem::with_id(app, MENU_PRIVACY, "Privacy Policy", true, None::<&str>)?,
        ])?;
    }
    Ok(menu)
}

/// Hand a menu command to the page. Ids that are not ours (the predefined
/// items handle themselves) are ignored.
#[cfg(target_os = "macos")]
fn forward_menu_command<R: tauri::Runtime>(app: &tauri::AppHandle<R>, id: &str) {
    use tauri::Emitter as _;

    if !MENU_COMMANDS.contains(&id) {
        return;
    }
    if let Err(error) = app.emit_to("main", MENU_EVENT, id) {
        eprintln!("could not forward the {id} menu command: {error}");
    }
}

/// Claim the OAuth deep-link scheme with the OS — in development builds only.
///
/// The scheme is `org.matrixaxon.axon`, named once in
/// `tauri.conf.json`'s `plugins.deep-link.desktop.schemes` and read from there;
/// nothing here hard-codes it. Reverse-domain per RFC 8252 § 7.1, because a
/// private-use scheme is claimed first-come on every desktop OS and a short one
/// is trivial to collide with or impersonate.
///
/// Not to be confused with [`APP_SCHEME`], which is also spelled `axon` and is
/// a different thing entirely: an in-webview protocol handler that serves the
/// bundle, never registered with the OS, taking no part in OAuth.
/// Answer WebKitGTK's camera permission request, on Linux only.
///
/// Every desktop webview gates `getUserMedia`, and they disagree on the
/// default. WebView2 *prompts the user*, which is why Windows works with no
/// code. WKWebView asks its UI delegate, and wry answers `Grant`, so macOS
/// needs nothing here either. WebKitGTK emits `permission-request` and
/// **denies** when nothing handles the signal — and wry's GTK backend handles
/// no permissions at all, so the request was refused before any prompt could
/// exist. What the user saw was the browser's own wording for a denial they
/// were never asked about, after granting camera access at the OS level and
/// even adding themselves to the `video` group, neither of which WebKit
/// consults.
///
/// Granting without prompting is the right answer *here* specifically. The
/// webview loads one thing — this app's own bundle, from its own scheme — so
/// there is no third-party page to protect the camera from. And the request
/// only ever follows the user pressing "Start camera", which is the consent; a
/// second dialog asking whether they meant it would be noise.
///
/// That premise is enforced by `main_window`'s navigation guard, not by the
/// CSP. `default-src 'self'` says where resources may be *fetched* from and
/// says nothing about where the top-level document may *navigate* — so a CSP
/// alone would leave this grant resting on the client never following an
/// off-origin link, which is a property of today's code rather than of the
/// window. See `main_window`.
///
/// Narrow twice over. Only user-media requests are answered, so geolocation,
/// notifications and the rest keep WebKit's deny-by-default; and within those,
/// only video. System notifications do not come through this request. The
/// shell posts them with `tauri-plugin-notification`, whose commands do not
/// ask WebKit, so this deny stays.
#[cfg(target_os = "linux")]
fn allow_camera_capture<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) {
    use webkit2gtk::glib::prelude::Cast as _;
    use webkit2gtk::{
        PermissionRequestExt, UserMediaPermissionRequest, UserMediaPermissionRequestExt, WebViewExt,
    };

    let result = window.with_webview(|webview| {
        webview.inner().connect_permission_request(|_, request| {
            let Some(media) = request.downcast_ref::<UserMediaPermissionRequest>() else {
                // Not ours to answer; WebKit's default (deny) stands.
                return false;
            };
            // The camera, and only the camera. One request type covers both
            // devices, so answering it wholesale handed over the microphone
            // too -- a permission nothing in this app asks for. `browser-qr.ts`
            // requests `audio: false`, so a request naming audio is not this
            // app's QR scanner and is refused rather than left to a default.
            //
            // A request for *both* is therefore denied whole, and cannot be
            // otherwise: `PermissionRequest` offers `allow()` and `deny()` and
            // nothing between them, so there is no way to grant the video half
            // and withhold the audio. A future feature wanting both on Linux
            // has to ask twice — once per device — rather than expecting this
            // to split a combined request. Windows and macOS do not share the
            // limitation, so it would present as Linux-only; hence this note
            // rather than leaving it to be rediscovered.
            if media.is_for_video_device() && !media.is_for_audio_device() {
                media.allow();
            } else {
                media.deny();
            }
            true
        });
    });
    if let Err(error) = result {
        eprintln!(
            "could not install the camera permission handler ({error}); QR scanning will not work"
        );
    }
}

/// Everywhere else the webview already resolves this for itself: WebView2
/// prompts, and WKWebView asks a delegate wry answers.
#[cfg(not(target_os = "linux"))]
fn allow_camera_capture<R: tauri::Runtime>(_window: &tauri::WebviewWindow<R>) {}

/// Turn on spell checking while typing, which WebKitGTK ships switched off
/// (ADR 0107).
///
/// WebKitGTK leaves it to the embedding application: Epiphany switches it on,
/// and neither Tauri nor wry does, so the composer never underlined anything on
/// Linux while macOS and Windows did. WebView2 has its own checker and macOS is
/// handled by `macos_text`.
///
/// Two settings, and both are needed. Switching it on alone underlines
/// nothing: WebKit does not fall back to the locale when no languages are set,
/// it just has no dictionary. So the languages are set from the user's locale
/// too (see [`spell_checking_languages`]). The checking itself is done by
/// enchant, so a machine with no dictionary installed still underlines nothing;
/// the `.deb` recommends one for that reason.
///
/// These are settings on the web *context*, not the view, and they can be set
/// after the view exists: WebKit consults them when text is next checked. They
/// reach the main window's context, which is the only webview the shell opens
/// (`main_window`); a second window with its own context or data directory
/// would need this called for it too. The locale is read once, here, so a
/// change of language needs a restart.
#[cfg(target_os = "linux")]
fn enable_spell_checking<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) {
    use webkit2gtk::{WebContextExt, WebViewExt};

    let result = window.with_webview(|webview| {
        let Some(context) = webview.inner().context() else {
            eprintln!("the webview has no web context; the composer will not underline typos");
            return;
        };
        context.set_spell_checking_enabled(true);
        let names = webkit2gtk::glib::language_names();
        let languages = spell_checking_languages(&names);
        if languages.is_empty() {
            // `LANG=C` or unset, as in a container or a minimal session. There
            // is no language to guess, and WebKit has no dictionary without
            // one, so say why nothing is underlined rather than leave it a
            // mystery.
            eprintln!(
                "the locale ({names:?}) names no language; the composer will not underline \
                 typos until LANG or LANGUAGE does"
            );
            return;
        }
        let languages: Vec<&str> = languages.iter().map(String::as_str).collect();
        context.set_spell_checking_languages(&languages);
    });
    if let Err(error) = result {
        eprintln!(
            "could not turn on spell checking ({error}); the composer will not underline typos"
        );
    }
}

/// The dictionaries to ask enchant for, from the names GLib derives from the
/// user's locale (`LANGUAGE`, `LC_ALL`, `LANG`), most specific first.
///
/// GLib returns `["en_US.UTF-8", "en_US", "en", "C"]` for `en_US.UTF-8`. Enchant
/// names dictionaries `en_US`, so the encoding and `@modifier` are dropped, the
/// repeats that leaves are folded away, and the `C`/`POSIX` locale, which names
/// no language, is skipped. WebKit ignores a name that has no dictionary, so
/// listing `en` after `en_US` costs nothing where only `en_US` is installed.
#[cfg(target_os = "linux")]
fn spell_checking_languages<S: AsRef<str>>(names: &[S]) -> Vec<String> {
    let mut languages: Vec<String> = Vec::new();
    for name in names {
        let name = name.as_ref();
        let base = name.split(['.', '@']).next().unwrap_or_default();
        if base.is_empty() || base == "C" || base == "POSIX" {
            continue;
        }
        if !languages.iter().any(|seen| seen == base) {
            languages.push(base.to_string());
        }
    }
    languages
}

/// macOS switches it on through `macos_text` and WebView2 checks spelling on
/// its own.
#[cfg(not(target_os = "linux"))]
fn enable_spell_checking<R: tauri::Runtime>(_window: &tauri::WebviewWindow<R>) {}

/// The paths the user has actually dropped on this window.
///
/// This is the whole authorization story for `read_dropped_file`, and the
/// reason the command exists at all rather than the page using the fs plugin's
/// `readFile`. A dropped file can be anywhere on disk, so an fs-plugin route
/// would need a scope covering the entire filesystem — a standing, permanent
/// grant to read any file, held by the webview, to support a gesture. Here the
/// only readable paths are ones the user physically dragged onto this window.
///
/// Bounded rather than cleared per drag. Clearing on each new drop would be
/// tighter, but the page reads the bytes *after* the event, one file at a
/// time, so a second drop landing mid-read would revoke the first drop's paths
/// and lose files the user did drop. The cap keeps the set from growing for
/// the life of the process instead.
#[derive(Default)]
struct DroppedPaths(std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>);

/// How many dropped paths stay readable. Comfortably above `MAX_BATCH_FILES`
/// (10, in `media/attachment-staging.ts`), so a drag is never truncated.
///
/// Gated like the listener that is its only reader. Everywhere else the page
/// handles the drag itself and nothing is ever recorded, so an ungated
/// constant is dead code on Windows and macOS — which is how it was reported.
#[cfg(target_os = "linux")]
const DROPPED_PATHS_REMEMBERED: usize = 64;

/// Record what the user drops, so the page can ask for its bytes.
///
/// Listening for Tauri's own `tauri://drag-drop` rather than reading the drag
/// twice: the page receives the same event and asks for each path over IPC,
/// which is necessarily a later round trip, so the paths are always recorded
/// before the first request for them arrives.
#[cfg(target_os = "linux")]
fn watch_dropped_paths<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) {
    use tauri::{Listener as _, Manager as _};

    let app = window.app_handle().clone();
    window.listen("tauri://drag-drop", move |event| {
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(event.payload()) else {
            return;
        };
        let Some(paths) = payload.get("paths").and_then(serde_json::Value::as_array) else {
            return;
        };
        let state = app.state::<DroppedPaths>();
        let mut allowed = state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if allowed.len() >= DROPPED_PATHS_REMEMBERED {
            allowed.clear();
        }
        allowed.extend(
            paths
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(std::path::PathBuf::from),
        );
    });
}

/// Everywhere else the page handles the drag itself and already has the bytes;
/// see `main_window` for why the two channels are exclusive.
#[cfg(not(target_os = "linux"))]
fn watch_dropped_paths<R: tauri::Runtime>(_window: &tauri::WebviewWindow<R>) {}

/// Read one file the user dropped on this window.
///
/// Refuses any path that was not dropped, which is what keeps this from being
/// a general "read any file" capability — see `DroppedPaths`. The bytes come
/// back raw (`ipc::Response`) rather than as JSON, so a 20 MB photo crosses the
/// bridge as 20 MB and not as a base64 string half again its size.
///
/// `async` so this does not run on the UI thread. A sync Tauri command runs on
/// the main thread, so reading a multi-gigabyte video — or anything on a slow
/// network mount — would freeze the window for as long as the read took.
///
/// `max_bytes` is checked against the file's *metadata*, before any of it is
/// read. Staging enforces the same limit on the far side, but it only sees a
/// `File` after the whole thing has been read into memory and pushed across
/// the bridge, so an oversized drop would be paid for in full and then
/// rejected. The limit is passed in rather than defined here so that
/// `MAX_UPLOAD_BYTES` stays its single definition: a copy on this side is a
/// copy that drifts.
/// Whether a dropped file is small enough to be worth reading into memory.
///
/// Its own function so the boundary can be tested without standing up a
/// webview, and so it is stated once. The comparison has to agree with the
/// page's: `attachment-staging.ts` refuses a batch only when it goes *over*
/// `MAX_UPLOAD_BYTES`, so a single file of exactly that size is accepted
/// there. Refusing it here would reject a drop the page would have taken.
fn within_upload_limit(size: u64, max_bytes: u64) -> bool {
    size <= max_bytes
}

/// Set or clear the shell's icon badge.
///
/// `None`, zero, and negative clear. The page sends `null` for those, and
/// this repeats the check so a stray zero cannot paint a "0".
///
/// Synchronous on purpose. `#[tauri::command(async)]` runs the body on the
/// blocking pool, so two calls in flight can post their window messages out
/// of order and the icon keeps the older total. A plain command runs on the
/// main thread in arrival order. That is also the thread the Dock tile, the
/// taskbar overlay, and UIKit expect, so iOS does not hop again.
/// Windows COM is already initialized on that thread. The overlay path does
/// not call `CoInitializeEx`. An async command would run `CoCreateInstance`
/// on a worker with no apartment.
///
/// The notification plugin has no badge command. macOS and Linux call
/// `WebviewWindow::set_badge_count`: the Dock tile, or the Unity launcher
/// count (a no-op unless that launcher is running). That method is compiled
/// only into Tauri's desktop builds. iOS sets the icon number itself.
/// Windows ignores the count. It paints an overlay and passes the unread
/// count as that overlay's accessible name, which Narrator reads. Android
/// has no badge API in this stack. The page does not call this there
/// (`setIconBadge` is null); the arm exists so this target does not type-check
/// a method it cannot see.
#[tauri::command]
fn set_icon_badge(app: tauri::AppHandle, count: Option<i64>) -> Result<(), String> {
    let count = icon_badge::visible_count(count);

    // Each arm is the function's value. A `return` would be
    // `clippy::needless_return` on the targets where the other arms are
    // compiled out (the Android bundle job, `-D warnings`).
    #[cfg(target_os = "android")]
    {
        let _ = (app, count);
        Ok(())
    }

    #[cfg(target_os = "ios")]
    {
        let _ = app;
        paint_ios_badge(count)
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        // Only this arm asks the window for a handle. Importing `Manager`
        // above the arms is an unused import on Android and iOS, which the
        // Android bundle job rejects (`-D warnings`).
        use tauri::Manager as _;

        let window = app
            .get_webview_window("main")
            .ok_or_else(|| "icon badge: no main window".to_string())?;

        #[cfg(target_os = "windows")]
        {
            paint_windows_badge(&window, count)
        }

        // macOS and Linux. `set_badge_count` exists on these targets.
        #[cfg(not(target_os = "windows"))]
        {
            window
                .set_badge_count(count)
                .map_err(|error| format!("icon badge: {error}"))
        }
    }
}

/// iOS keeps the number on the process, not on the window.
///
/// `WebviewWindow::set_badge_count` is behind Tauri's `desktop` cfg, which an
/// iOS build does not set, so the call does not compile there. The command
/// is already on the main thread. `NSInteger` is `isize` on every iOS target;
/// passing `i32` leaves the upper half of the argument register unspecified.
#[cfg(target_os = "ios")]
fn paint_ios_badge(count: Option<i64>) -> Result<(), String> {
    let shown = count.map_or(0, |count| count.min(isize::MAX as i64) as isize);
    set_ios_application_badge(shown);
    Ok(())
}

#[cfg(target_os = "ios")]
fn set_ios_application_badge(count: isize) {
    use std::ffi::CStr;

    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};

    // iOS 16 sets the number without removing delivered notifications.
    // `UIApplication.setApplicationIconBadgeNumber:0` also clears Notification
    // Center, which a badge clear is not. The shell still supports iOS 15,
    // where that older setter is the only one.
    // Already on the main thread. `notification_center` returns an
    // autoreleased singleton and does not retain it, so the pointer is used
    // for this one message and then dropped.
    unsafe {
        if let Some(center) = notification_center() {
            let selector = Sel::register(
                CStr::from_bytes_with_nul(b"setBadgeCount:withCompletionHandler:\0").unwrap(),
            );
            let responds: Bool = msg_send![center, respondsToSelector: selector];
            if responds.as_bool() {
                // `None` is a null block (`@?`). A null object pointer is a
                // different encoding, and objc2's debug build rejects that
                // mismatch when the selector's parameter is a block.
                let handler: Option<&block2::Block<dyn Fn(*mut AnyObject)>> = None;
                let _: () = msg_send![center, setBadgeCount: count, withCompletionHandler: handler];
                return;
            }
        }

        let Some(class) = AnyClass::get(CStr::from_bytes_with_nul(b"UIApplication\0").unwrap())
        else {
            eprintln!("icon badge: UIApplication is unavailable");
            return;
        };
        let app: *mut AnyObject = msg_send![class, sharedApplication];
        if app.is_null() {
            eprintln!("icon badge: UIApplication.sharedApplication returned null");
            return;
        }
        let _: () = msg_send![app, setApplicationIconBadgeNumber: count];
    }
}

/// The process-wide notification center, or `None` when it cannot be reached.
///
/// # Safety
///
/// The caller is on the main thread and uses the pointer for one message
/// before returning. `currentNotificationCenter` returns an autoreleased
/// singleton owned by UIKit. This function does not retain it, so the
/// pointer must not be stored or used after the call returns.
#[cfg(target_os = "ios")]
unsafe fn notification_center() -> Option<*mut objc2::runtime::AnyObject> {
    use std::ffi::CStr;

    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};

    let class = AnyClass::get(CStr::from_bytes_with_nul(b"UNUserNotificationCenter\0").unwrap())?;
    let center: *mut AnyObject = msg_send![class, currentNotificationCenter];
    if center.is_null() {
        eprintln!("icon badge: UNUserNotificationCenter.currentNotificationCenter returned null");
        None
    } else {
        Some(center)
    }
}

/// Paint or clear the taskbar overlay.
///
/// Tauri's `set_overlay_icon` takes the picture and a null description, so
/// Narrator announces nothing for the count. `ITaskbarList3::SetOverlayIcon`
/// takes the name as well. The picture still stops at 99. The name says the
/// real count.
///
/// Each call creates its own taskbar object. The command runs on the main
/// thread, where COM is already initialized. A new object ignores an overlay
/// until `HrInit`.
#[cfg(target_os = "windows")]
fn paint_windows_badge(window: &tauri::WebviewWindow, count: Option<i64>) -> Result<(), String> {
    use windows::core::{Owned, HSTRING};
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_SERVER};
    use windows::Win32::UI::Shell::{ITaskbarList3, TaskbarList};
    use windows::Win32::UI::WindowsAndMessaging::{CreateIcon, HICON};

    let hwnd = window
        .hwnd()
        .map_err(|error| format!("icon badge: {error}"))?;
    let taskbar: ITaskbarList3 = unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_SERVER) }
        .map_err(|error| format!("icon badge: {error}"))?;
    unsafe { taskbar.HrInit() }.map_err(|error| format!("icon badge: {error}"))?;

    let Some(count) = count else {
        return unsafe { taskbar.SetOverlayIcon(hwnd, HICON::default(), None) }
            .map_err(|error| format!("icon badge: {error}"));
    };

    let rgba = icon_badge::overlay(count);
    let (bgra, mask) = icon_badge::icon_bits(&rgba, icon_badge::OVERLAY_PX, icon_badge::OVERLAY_PX)
        .ok_or_else(|| "icon badge: overlay has the wrong size".to_string())?;
    // `CreateIcon` reads `width * height * 4` xor bytes and the monochrome
    // mask from `icon_bits`. The handle is ours. The shell copies the icon
    // before `SetOverlayIcon` returns, and dropping `icon` destroys the
    // original.
    let created = unsafe {
        CreateIcon(
            None,
            icon_badge::OVERLAY_PX as i32,
            icon_badge::OVERLAY_PX as i32,
            1,
            32,
            mask.as_ptr(),
            bgra.as_ptr(),
        )
    }
    .map_err(|error| format!("icon badge: {error}"))?;
    let icon = unsafe { Owned::new(created) };
    let description = HSTRING::from(icon_badge::accessible_name(count));
    unsafe { taskbar.SetOverlayIcon(hwnd, *icon, &description) }
        .map_err(|error| format!("icon badge: {error}"))
}

#[tauri::command(async)]
fn read_dropped_file(
    dropped: tauri::State<'_, DroppedPaths>,
    path: std::path::PathBuf,
    max_bytes: u64,
) -> Result<tauri::ipc::Response, String> {
    let dropped_by_user = dropped
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&path);
    if !dropped_by_user {
        return Err(format!("{} was not dropped on this window", path.display()));
    }
    let size = std::fs::metadata(&path)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?
        .len();
    if !within_upload_limit(size, max_bytes) {
        return Err(format!(
            "{} is {size} bytes, over the {max_bytes} this build will upload",
            path.display()
        ));
    }
    std::fs::read(&path)
        .map(tauri::ipc::Response::new)
        .map_err(|error| format!("could not read {}: {error}", path.display()))
}

/// Claim the OAuth callback scheme with the OS — in development builds only.
///
/// `org.matrixaxon.axon`, per RFC 8252 § 7.1 and ADR 0102 § 4. Note this is
/// *not* `APP_SCHEME`: that one stays `axon`, is served in-webview, and is
/// never registered with the OS.
///
/// A release build must not do this. The installers already register the
/// scheme (`plugins.deep-link.desktop.schemes` is compiled into them, and the
/// generated `.deb` carries `MimeType=x-scheme-handler/org.matrixaxon.axon`),
/// and registering
/// again at runtime writes a *second*, user-level `.desktop` file alongside the
/// installed one. The user is then asked which of two identical-looking
/// handlers should open the link, and the answer decides which binary runs —
/// reported on Linux after installing the `.deb`.
///
/// `is_registered` cannot be used to avoid that: on Linux it only reports
/// whether *this* runtime-written file is the default, so on an installed
/// system it says "no" and the duplicate gets written anyway.
///
/// So development registers itself, because there is no installer in that
/// loop, and release leaves it to the package. This matches the plugin's own
/// model, where desktop deep links belong to installed applications.
///
/// Failure is never fatal. macOS returns `UnsupportedPlatform` by design — the
/// `.app` declares `CFBundleURLTypes` and the OS reads it there — and Linux
/// needs `xdg-mime`, which a minimal container may lack.
///
/// Android has nothing to claim: the plugin's Android `DeepLink` has no
/// `register_all` at all (not even one returning `UnsupportedPlatform`, as on
/// iOS), and the scheme is declared in the generated manifest's intent filter.
#[cfg(not(target_os = "android"))]
fn claim_deep_link_schemes<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if !cfg!(dev) {
        return;
    }
    use tauri_plugin_deep_link::DeepLinkExt;

    if let Err(error) = app.deep_link().register_all() {
        log_scheme_registration(&error);
    }
}

#[cfg(target_os = "android")]
fn claim_deep_link_schemes<R: tauri::Runtime>(_app: &tauri::AppHandle<R>) {}

/// Split out so the message is written once and the reason is stated.
#[cfg(not(target_os = "android"))]
fn log_scheme_registration(error: &tauri_plugin_deep_link::Error) {
    if matches!(error, tauri_plugin_deep_link::Error::UnsupportedPlatform) {
        // macOS: the bundle declares the scheme, so there is nothing to do and
        // nothing has gone wrong.
        return;
    }
    // The scheme is not named here: it comes from `tauri.conf.json`, and a
    // message that repeats a hard-coded one is a message that can disagree
    // with what was actually attempted — which is how this line read before.
    eprintln!("could not register the deep-link scheme for development ({error})");
}

/// Create the app window.
///
/// Built here rather than declared in `tauri.conf.json` because its URL has to
/// differ between dev and release, and static JSON cannot say that.
///
/// A release build loads `APP_SCHEME`, so `serve` below can fall an unknown
/// path back to the app. A dev build must load `WebviewUrl::App`, which Tauri
/// resolves to `devUrl` — the Vite server, with hot reload. Naming the custom
/// scheme in the config instead looks like it works and quietly costs the whole
/// dev loop: an absolute non-http URL is treated as external, so it overrides
/// `devUrl`, `tauri dev` stops using Vite at all, and the window silently
/// serves whatever `dist/` was last built. Worse, `cargo run` on a fresh
/// checkout — where `dist/` does not exist, because it is gitignored — then
/// renders `serve`'s "bundle is missing" error instead of the app.
fn main_window<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> tauri::Result<tauri::WebviewWindow<R>> {
    let url = if cfg!(dev) {
        tauri::WebviewUrl::App("index.html".into())
    } else {
        tauri::WebviewUrl::CustomProtocol(
            format!("{APP_SCHEME}://localhost/")
                .parse()
                .expect("app scheme URL"),
        )
    };
    // The host the dev server is actually on. `tauri ios dev` serves the app to
    // a device over the LAN and rewrites `devUrl` to that address, so in a
    // mobile dev build the app's own origin is neither of the loopback names
    // the guard below would otherwise admit.
    let dev_host = app
        .config()
        .build
        .dev_url
        .as_ref()
        .and_then(|url| url.host_str())
        .map(str::to_owned);
    let builder = tauri::WebviewWindowBuilder::new(app, "main", url)
        .title("Axon")
        // The window stays on the app's own origin, and this is the only thing
        // that says so. The CSP does not: `default-src 'self'` constrains where
        // resources are *fetched* from, not where the top-level document may
        // *navigate* — there is no CSP directive for that at all, `navigate-to`
        // having never shipped. Without this the shell would be one stray
        // `location =` away from rendering somebody else's page in a window
        // holding this app's camera grant, its capability set and its tokens,
        // with no address bar to show it had happened.
        //
        // In-app routing is untouched: the client routes with `pushState`,
        // which is not a navigation, and the one real load it performs
        // (`disconnectFromServer`'s reload to `/`) is same-origin.
        //
        // External links never arrive here — `openExternal` hands them to the
        // real browser (`app.tsx`) — so anything that does reach this point is
        // something no code path intends, which is exactly what to refuse.
        .on_navigation(move |target| {
            let allowed = navigation_allowed(
                target,
                cfg!(dev),
                dev_host.as_deref(),
                cfg!(any(windows, target_os = "android")),
            );
            if !allowed {
                // Refusing is right for a hostile URL and a disaster for the
                // app's own, and from outside the two look identical: the
                // window stays blank. Name the URL, so the next person to hit
                // this has a thread to pull instead of an empty box — but
                // only the part that identifies it, never the query or the
                // fragment. See `loggable_target`.
                eprintln!("refused navigation to {}", loggable_target(target));
            }
            allowed
        });
    // Desktop only, and not a tidiness cfg: on mobile the window *is* the
    // screen, and iOS takes these literally rather than clamping them. Applied
    // there, the webview is laid out 1100pt wide inside a 430pt screen — the
    // page centres itself in a viewport three times the display, so the app
    // renders its left edge somewhere off to the right — and 760pt tall inside
    // 852, leaving a black band below it. It looks like the CSS lost the
    // viewport, which is the wrong place to go looking.
    #[cfg(desktop)]
    let builder = builder
        .inner_size(1100.0, 760.0)
        .min_inner_size(380.0, 480.0);
    // Which process handles a file drag, and it cannot be both.
    //
    // Left enabled, Tauri swallows the drop and the page's own HTML5
    // drag-and-drop never fires. Windows *requires* it disabled for HTML5
    // drag-and-drop to work at all — the plugin's own documentation says so of
    // `dragDropEnabled`, and it claims no such requirement elsewhere — and
    // macOS works with it disabled too, so both keep the page's channel.
    //
    // Linux cannot use that channel at all. WebKitGTK advertises
    // `text/uri-list` for a file-manager drag and puts no `File` behind it, so
    // `dataTransfer.files` is empty and there is nothing for the page to stage:
    // the drop was accepted and then did nothing, which is what was reported.
    // Handling the drag here is the only way to get at the file, and
    // `read_dropped_file` is how the page then reads it.
    #[cfg(not(target_os = "linux"))]
    let builder = builder.disable_drag_drop_handler();
    // No form accessory bar (previous / next / done) above the iOS keyboard.
    // It is WebKit's default for any focused field, and this removes it for
    // *every* field in the webview: the hook is webview-wide, and scoping it to
    // one field would take private WebKit API.
    //
    // That is a deliberate trade. The composer, the field in constant use, has
    // no other field to move to, and the bar cost it ~50pt of a phone's
    // remaining height. The multi-field forms (sign-in and accounts, search
    // filters, room settings) lose previous/next field-hopping; they still
    // submit with the keyboard's Return key, and tapping outside a field
    // dismisses the keyboard, so nothing becomes unreachable. Revisit if a
    // long form is added. A browser tab or PWA cannot remove the bar at all.
    #[cfg(target_os = "ios")]
    let builder = builder.with_input_accessory_view_builder(|_webview| None);
    // Android's safe-area insets. The WebView does not report them through
    // `env()` before a recent Chrome, so the activity supplies them and this
    // applies them to every page load; see `android/MainActivity.kt`. Tauri
    // runs `initialization_script` in the main frame only (the opt-in for
    // subframes is `initialization_script_for_all_frames`), so an embedded
    // document never gets the top-level insets, although the `AxonInsets`
    // interface the script reads is visible to every frame.
    #[cfg(target_os = "android")]
    let builder = builder.initialization_script(include_str!("../android/insets.js"));
    builder.build()
}

/// Whether the window may navigate to `target`.
///
/// A pure function over `(url, is this a dev build?)` so the rule can be
/// asserted without a webview — it is a security boundary, and the alternative
/// is finding out from a packaged build.
fn navigation_allowed(
    target: &tauri::Url,
    dev: bool,
    dev_host: Option<&str>,
    scheme_folded_into_host: bool,
) -> bool {
    if target.scheme() == APP_SCHEME {
        return true;
    }
    // The same origin, spelled the way Windows and Android spell it. Wry serves
    // the custom scheme there as `http://axon.localhost` — `APP_SCHEME`'s own
    // doc comment says so — so the window's *own* URL arrives with the scheme
    // folded into the host, matching neither the arm above nor the dev arms
    // below. Refusing it refuses the initial load, and the app opens as an
    // empty window: shipped that way, and reported from Windows.
    //
    // Only where wry actually spells it that way. `.localhost` resolves to
    // loopback on many resolvers, so admitting this form on macOS, iOS and
    // Linux — where the app's own origin is `axon://` and never this — would
    // widen the boundary to whatever answers on local port 80 or 443, for no
    // origin the app ever loads. `scheme_folded_into_host` is
    // `cfg!(any(windows, target_os = "android"))` at the call site, and a
    // parameter here so both spellings stay testable on one host.
    //
    // No port, because wry's host is bare; a port would mean a real server on
    // loopback rather than wry's interception.
    if scheme_folded_into_host
        && matches!(target.scheme(), "http" | "https")
        && target.port().is_none()
        && target
            .host_str()
            .and_then(|host| host.strip_suffix(".localhost"))
            == Some(APP_SCHEME)
    {
        return true;
    }
    if !dev {
        // Release admits nothing but the app's own scheme — not http, not
        // localhost, not the configured Axon server, which is reached by
        // `fetch` and never navigated to.
        return false;
    }
    // A dev build loads `devUrl`, the Vite server, instead. Loopback covers
    // desktop; `dev_host` covers mobile, where the CLI puts the dev server on a
    // LAN address because on a phone `localhost` is the phone. Without it the
    // app's *own* origin is refused, which costs the full reloads Vite falls
    // back to when an edit cannot be hot-applied, and
    // `disconnectFromServer`'s `location = '/'`.
    match target.host_str() {
        Some("localhost" | "127.0.0.1") => true,
        Some(host) => dev_host == Some(host),
        None => false,
    }
}

/// A refused URL, reduced to what names it without carrying a secret.
///
/// AGENTS.md: "No log line, error message, or file may contain a password,
/// access token, recovery key, or bearer token." A refused target can be an
/// OAuth callback, whose query holds a `code`, or any URL whose fragment holds
/// one — both are dropped here. Scheme, host, port and path are what the
/// blank-window diagnosis actually needs, and the port in particular is the
/// difference between wry's own origin and a real server on loopback.
///
/// A scheme that cannot be a base — `data:`, `javascript:`, `mailto:` — has no
/// host, and its "path" is the entire payload, so those are named by scheme
/// alone. Everything else keeps its own spelling with the query, fragment and
/// any userinfo removed, rather than being reassembled, so the line shows the
/// URL the webview actually asked for.
fn loggable_target(target: &tauri::Url) -> String {
    if target.cannot_be_a_base() {
        return format!("{}: (opaque)", target.scheme());
    }
    let mut cleaned = target.clone();
    cleaned.set_query(None);
    cleaned.set_fragment(None);
    // `https://user:pass@host/` is a password in a log line. Both setters
    // refuse on a URL with no authority, which is the case where there is
    // nothing to clear.
    let _ = cleaned.set_username("");
    let _ = cleaned.set_password(None);
    cleaned.to_string()
}

/// The environment variable that decides whether WebKitGTK uses its DMA-BUF
/// renderer. Named once so the code and its test cannot drift apart.
#[cfg(target_os = "linux")]
const DMABUF_RENDERER_VAR: &str = "WEBKIT_DISABLE_DMABUF_RENDERER";

/// Stop WebKitGTK losing `<canvas>` content on Linux.
///
/// A PDF opened in the app showed a correctly sized, correctly paginated,
/// entirely **blank** page. pdf.js was not at fault: it fetched the document,
/// reported the right page count, and its render task resolved successfully
/// with no error. The pixels simply never arrived on screen. Confirmed against
/// the real file — decrypted out of the room and rasterized with poppler, which
/// draws it — and against the same `dist` in Chromium, which also draws it.
///
/// The cause is WebKitGTK's DMA-BUF renderer, the path it uses to hand painted
/// buffers from the web process to the UI process. Where that path misbehaves,
/// what arrives is empty rather than wrong, and nothing anywhere reports an
/// error — which is why this was invisible until someone opened a PDF.
///
/// Confirmed on a real GPU-backed desktop as well as a VNC session, so this is
/// not an artifact of software rendering and cannot be left to the display
/// setup. Windows and macOS are unaffected: their engines never take this path,
/// and both render the same file correctly today.
///
/// Deliberately the narrow flag. `WEBKIT_DISABLE_COMPOSITING_MODE` also fixes
/// it, by turning off hardware-accelerated compositing for the entire webview —
/// which would tax scrolling and animation everywhere to fix one buffer
/// handoff. This disables only the handoff that is broken.
///
/// Set rather than forced, so anyone whose system does not need it can put the
/// renderer back with `WEBKIT_DISABLE_DMABUF_RENDERER=0` in the environment.
///
/// Safe to mutate the environment here: this runs at the top of `run()`, before
/// Tauri starts anything, so the process is still single-threaded and nothing
/// else can be reading it.
#[cfg(target_os = "linux")]
fn keep_canvas_content() {
    if std::env::var_os(DMABUF_RENDERER_VAR).is_none() {
        std::env::set_var(DMABUF_RENDERER_VAR, "1");
    }
}

/// The scheme the production build is served from.
///
/// Tauri's built-in asset protocol has no SPA fallback and cannot be
/// overridden, so the shell serves the bundle itself under its own scheme.
/// On Windows and Android this surfaces as `http://axon.localhost`.
const APP_SCHEME: &str = "axon";

/// Build the response for one resolved asset.
///
/// Split out from `serve` so the headers can be asserted directly. The CSP is
/// configured in `tauri.conf.json`, and Tauri applies it by *serving* it: the
/// asset resolver computes the header — including the per-load nonces the
/// policy refers to — and expects whoever answers the request to send it.
/// Answering with only the bytes, which this did, meant the production build
/// enforced no policy at all, and every reason the policy exists (one origin,
/// no third-party script, no remote frames) held only in the config file.
///
/// The tests below covered `route`, a pure function over paths, which is why
/// nothing caught a missing header.
fn asset_response(
    mime_type: &str,
    csp: Option<&str>,
    bytes: Vec<u8>,
) -> tauri::http::Response<Vec<u8>> {
    let mut builder = tauri::http::Response::builder()
        .status(tauri::http::StatusCode::OK)
        .header(tauri::http::header::CONTENT_TYPE, mime_type);
    if let Some(csp) = csp {
        builder = builder.header(tauri::http::header::CONTENT_SECURITY_POLICY, csp);
    }
    builder.body(bytes).expect("asset response")
}

/// What to answer for one request path.
///
/// Deliberately a pure function over `(how do I resolve an asset?, path)` so
/// the rules can be asserted without a webview — see the tests below. Generic
/// in what resolution produces so that `serve` can hand it the real asset and
/// the tests a name; either way the lookup happens once, and the asset the
/// route decided on is the asset that gets served.
#[derive(Debug, PartialEq, Eq)]
enum Route<A> {
    /// Serve this asset.
    Asset(A),
    /// Serve the app; the client router reads the path.
    App,
    /// A content-hashed asset that is genuinely gone.
    NotFound,
}

/// Answer one request out of the embedded bundle.
fn serve<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    path: &str,
) -> tauri::http::Response<Vec<u8>> {
    let resolver = app.asset_resolver();
    let builder = tauri::http::Response::builder();

    // Resolved once. The resolver decodes the asset and mints a fresh CSP nonce
    // on every call (see `asset_response`), so asking whether an asset exists
    // and then asking for it again paid that twice for every script, style,
    // font and image the app loads.
    let asset = match route(path, |candidate| resolver.get(candidate.into())) {
        Route::Asset(asset) => Some(asset),
        Route::App => resolver.get("index.html".into()),
        Route::NotFound => {
            return builder
                .status(tauri::http::StatusCode::NOT_FOUND)
                // A miss under /assets/ must not be cached: a client that asked
                // one moment too early during a rollout would otherwise keep
                // not-finding it. Same reasoning as deploy/web/Caddyfile.
                .header("Cache-Control", "no-store")
                .header("Content-Type", "text/plain")
                .body(b"not found\n".to_vec())
                .expect("static 404 response");
        }
    };

    match asset {
        Some(asset) => asset_response(&asset.mime_type, asset.csp_header.as_deref(), asset.bytes),
        // The bundle is empty. `generate_context!` embeds `../dist` at compile
        // time and says nothing when it is not there -- and `dist/` is
        // gitignored, so a fresh checkout has none. Building the Rust crate
        // directly (`cargo build`/`cargo run`) therefore produces a binary that
        // compiles, launches, and renders only this. Say what to do about it.
        None => builder
            .status(tauri::http::StatusCode::INTERNAL_SERVER_ERROR)
            .header("Content-Type", "text/plain")
            .body(
                concat!(
                    "No web bundle is embedded in this binary.\n\n",
                    "`dist/` is generated and gitignored, and it is baked in at ",
                    "compile time, so building this crate on its own produces an ",
                    "empty app. Build through the Tauri CLI, which runs the ",
                    "frontend build first:\n\n",
                    "    cd clients/web && pnpm install && pnpm tauri build\n\n",
                    "or, for a dev loop with hot reload:\n\n",
                    "    cd clients/web && pnpm tauri dev\n",
                )
                .as_bytes()
                .to_vec(),
            )
            .expect("static 500 response"),
    }
}

/// Route one request, mirroring `deploy/web/Caddyfile` exactly.
///
/// Two rules, and the second is the subtle one:
///
/// - An unknown path serves `index.html`, because the deep-link URL shape
///   `/:accountId/rooms/:roomId` is a routing contract, not a file
///   (ADR 0046 open question 5, settled by ADR 0102 § 5). Caddy spells this
///   `try_files {path} /index.html`.
/// - An unknown path *under `/assets/`* is a 404 instead. Those filenames carry
///   a content hash, so a miss is never a route — it is a chunk a redeploy
///   deleted. Answering it with `index.html` and a 200 makes the browser parse
///   HTML as a module, and a client still running the previous build hangs with
///   no useful error. That is the exact failure ADR 0087 exists to fix, and the
///   Caddyfile carries the same carve-out for the same reason.
fn route<A>(path: &str, resolve: impl Fn(&str) -> Option<A>) -> Route<A> {
    let trimmed = path.trim_start_matches('/');
    let candidate = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };

    if let Some(asset) = resolve(candidate) {
        return Route::Asset(asset);
    }
    if candidate.starts_with("assets/") {
        return Route::NotFound;
    }
    Route::App
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::spell_checking_languages;
    use super::{
        asset_response, loggable_target, navigation_allowed, route, within_upload_limit, Route,
    };

    /// Switching spell checking on without naming a language underlines
    /// nothing in WebKitGTK, which is what shipped first. The names come from
    /// GLib with the encoding still attached and a trailing `C`.
    #[cfg(target_os = "linux")]
    #[test]
    fn spell_checking_languages_come_from_the_locale_names_enchant_knows() {
        assert_eq!(
            spell_checking_languages(&["en_US.UTF-8", "en_US", "en", "C"]),
            ["en_US", "en"]
        );
        assert_eq!(
            spell_checking_languages(&["de_DE@euro", "de_DE.ISO-8859-15@euro", "de"]),
            ["de_DE", "de"]
        );
        // `LANGUAGE=fr:en` lists several, in the user's order.
        assert_eq!(spell_checking_languages(&["fr", "en", "C"]), ["fr", "en"]);
        // No language at all: nothing to set, so the caller sets nothing.
        assert!(spell_checking_languages(&["C", "POSIX"]).is_empty());
        assert!(spell_checking_languages::<&str>(&[]).is_empty());
    }

    /// The bug this covers shipped: `serve` answered with the bytes and the
    /// content type and dropped the policy, so the release build enforced no
    /// CSP at all while `tauri.conf.json` said it did.
    #[test]
    fn an_asset_response_carries_the_configured_csp() {
        let response = asset_response(
            "text/html",
            Some("default-src 'self'"),
            b"<!doctype html>".to_vec(),
        );

        assert_eq!(
            response
                .headers()
                .get(tauri::http::header::CONTENT_SECURITY_POLICY)
                .map(|v| v.to_str().expect("ascii header")),
            Some("default-src 'self'"),
        );
        assert_eq!(
            response
                .headers()
                .get(tauri::http::header::CONTENT_TYPE)
                .map(|v| v.to_str().expect("ascii header")),
            Some("text/html"),
        );
    }

    /// The page accepts a single file of exactly `MAX_UPLOAD_BYTES`, so the
    /// shell has to as well: an off-by-one here would refuse a drop that the
    /// very next check would have allowed, and the user would see a file
    /// silently skipped with no cap having actually been exceeded.
    #[test]
    fn a_file_at_the_limit_is_read_and_one_byte_more_is_not() {
        assert!(within_upload_limit(0, 100));
        assert!(within_upload_limit(100, 100));
        assert!(!within_upload_limit(101, 100));
    }

    /// Not every asset has one — the resolver returns `None` for anything that
    /// is not the document — and a literal "None" header would be worse than
    /// no header.
    #[test]
    fn an_asset_without_a_policy_gets_no_header() {
        let response = asset_response("image/png", None, b"\x89PNG".to_vec());

        assert!(response
            .headers()
            .get(tauri::http::header::CONTENT_SECURITY_POLICY)
            .is_none());
    }

    /// The Linux shell's CSP (`tauri.linux.conf.json`, which Tauri merges
    /// over `tauri.conf.json` for Linux builds) is the base CSP plus the
    /// loopback media server's origin in `media-src` and `connect-src`
    /// (ADR 0139 § 7, loopback amendment), and nothing else. The other
    /// shells never listen on loopback, so their CSP does not name it. A
    /// change to the base CSP that is not copied into the Linux file fails
    /// here rather than quietly leaving the Linux shell on the old policy.
    #[test]
    fn the_linux_csp_is_the_base_csp_plus_the_loopback_server() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let csp = |file: &str| -> Vec<(String, Vec<String>)> {
            let config: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(dir.join(file)).unwrap())
                    .unwrap_or_else(|_| panic!("{file} parses"));
            config["app"]["security"]["csp"]
                .as_str()
                .unwrap_or_else(|| panic!("{file} sets app.security.csp"))
                .split(';')
                .map(str::trim)
                .filter(|directive| !directive.is_empty())
                .map(|directive| {
                    let mut words = directive.split_whitespace().map(str::to_owned);
                    let name = words.next().expect("a directive has a name");
                    (name, words.collect())
                })
                .collect()
        };
        let loopback = "http://127.0.0.1:*".to_owned();

        let mut expected = csp("tauri.conf.json");
        for (name, sources) in &mut expected {
            assert!(
                !sources.contains(&loopback),
                "the base CSP names the loopback server, which only Linux runs"
            );
            if name == "media-src" || name == "connect-src" {
                sources.push(loopback.clone());
            }
        }
        let sorted = |mut directives: Vec<(String, Vec<String>)>| {
            for (_, sources) in &mut directives {
                sources.sort();
            }
            directives
        };
        assert_eq!(
            sorted(csp("tauri.linux.conf.json")),
            sorted(expected),
            "tauri.linux.conf.json's CSP must be tauri.conf.json's plus \
             {loopback} in media-src and connect-src"
        );
    }

    /// Every file `tauri.conf.json` points at must actually be there.
    ///
    /// Nothing else checks. `generate_context!` embeds the config at compile
    /// time but does not resolve these paths, so a typo builds cleanly and
    /// fails later — for `entitlements`, that is during macOS signing, on a
    /// runner, in the one job hardest to iterate on. Worse, the *consequence*
    /// of a missing entitlements file is not a signing error but a silently
    /// camera-less app, because the hardened runtime denies what was never
    /// declared.
    #[test]
    fn the_config_does_not_name_files_that_do_not_exist() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("tauri.conf.json")).unwrap())
                .expect("tauri.conf.json parses");

        // Required, not merely well-formed if present. The first version of
        // this test skipped an absent key, and that is the more dangerous
        // half: a missing `entitlements` is silent through signing,
        // notarization and `spctl` — every check passes and the app simply
        // has no camera. Observed exactly once, on a build made from a tree
        // that predated the entitlements file.
        assert_eq!(
            config["bundle"]["macOS"]["entitlements"].as_str(),
            Some("Entitlements.plist"),
            "bundle.macOS.entitlements must name the entitlements file; without \
             it the hardened runtime denies the camera and nothing reports it"
        );

        // (what it is, where it is named)
        let referenced = [
            (
                "macOS entitlements",
                &config["bundle"]["macOS"]["entitlements"],
            ),
            (
                "the Linux desktop template",
                &config["bundle"]["linux"]["deb"]["desktopTemplate"],
            ),
        ];
        for (what, value) in referenced {
            let Some(path) = value.as_str() else {
                continue;
            };
            assert!(
                dir.join(path).is_file(),
                "{what} names {path}, which is not in {}",
                dir.display()
            );
        }
    }

    fn url(raw: &str) -> tauri::Url {
        raw.parse().expect("test url")
    }

    /// The window is the app's origin and nothing else. It holds the camera
    /// grant, the capability set and the session, and has no address bar to
    /// show that it is somewhere unexpected.
    #[test]
    fn a_release_window_navigates_only_to_the_app_scheme() {
        assert!(navigation_allowed(
            &url("axon://localhost/"),
            false,
            None,
            false
        ));
        assert!(navigation_allowed(
            &url("axon://localhost/@a:b/rooms/!c:d"),
            false,
            None,
            false
        ));

        assert!(!navigation_allowed(
            &url("https://evil.example/"),
            false,
            None,
            false
        ));
        assert!(!navigation_allowed(
            &url("http://localhost:5173/"),
            false,
            None,
            false
        ));
        // The configured Axon server is reached by fetch, never navigated to.
        assert!(!navigation_allowed(
            &url("https://axon.example/v1/rooms"),
            false,
            None,
            false
        ));
        assert!(!navigation_allowed(
            &url("file:///etc/passwd"),
            false,
            None,
            false
        ));
        assert!(!navigation_allowed(
            &url("data:text/html,<script>1</script>"),
            false,
            None,
            false
        ));
    }

    /// The mobile dev loop serves the app from a LAN address, because on a
    /// phone `localhost` is the phone. That address is the app's own origin
    /// there, so refusing it costs the full reloads Vite falls back to and
    /// `disconnectFromServer`'s `location = '/'`.
    #[test]
    fn a_mobile_dev_window_admits_the_host_the_cli_chose() {
        let host = Some("192.168.4.3");
        assert!(navigation_allowed(
            &url("http://192.168.4.3:5173/"),
            true,
            host,
            false
        ));
        // Loopback still works alongside it.
        assert!(navigation_allowed(
            &url("http://localhost:5173/"),
            true,
            host,
            false
        ));
        // Another LAN host is not the one the CLI chose.
        assert!(!navigation_allowed(
            &url("http://192.168.4.9:5173/"),
            true,
            host,
            false
        ));
        // And a dev build with no dev host configured admits only loopback.
        assert!(!navigation_allowed(
            &url("http://192.168.4.3:5173/"),
            true,
            None,
            false
        ));
        // Release ignores the dev host entirely.
        assert!(!navigation_allowed(
            &url("http://192.168.4.3:5173/"),
            false,
            host,
            false
        ));
    }

    /// Windows and Android serve the app's own scheme as
    /// `http://axon.localhost`, so the window's own URL reaches this function
    /// spelled differently from the one it was asked to load. Refusing it
    /// refuses the first load, and the app comes up blank.
    #[test]
    fn the_app_origin_is_admitted_however_the_platform_spells_it() {
        // Windows and Android respectively.
        assert!(navigation_allowed(
            &url("http://axon.localhost/"),
            false,
            None,
            true
        ));
        assert!(navigation_allowed(
            &url("https://axon.localhost/@a:b/rooms/!c:d"),
            false,
            None,
            true
        ));

        // Not a licence for `.localhost` at large: another app's scheme, bare
        // localhost, a real server on a port, and a lookalike registrable
        // domain are all still refused.
        assert!(!navigation_allowed(
            &url("http://evil.localhost/"),
            false,
            None,
            true
        ));
        assert!(!navigation_allowed(
            &url("http://localhost/"),
            false,
            None,
            true
        ));
        assert!(!navigation_allowed(
            &url("http://axon.localhost:8080/"),
            false,
            None,
            true
        ));
        assert!(!navigation_allowed(
            &url("http://axon.localhost.evil.example/"),
            false,
            None,
            true
        ));
    }

    /// The folded spelling is admitted only where wry produces it. On macOS,
    /// iOS and Linux the app's own origin is `axon://`, `.localhost` resolves
    /// to loopback on many resolvers, and admitting it there would hand the
    /// window whatever answers on local port 80 or 443 for no origin the app
    /// ever loads.
    #[test]
    fn the_folded_spelling_is_refused_where_the_platform_does_not_use_it() {
        assert!(!navigation_allowed(
            &url("http://axon.localhost/"),
            false,
            None,
            false
        ));
        assert!(!navigation_allowed(
            &url("https://axon.localhost/@a:b/rooms/!c:d"),
            false,
            None,
            false
        ));
        // Still true in dev, where the arm above is not what admits the Vite
        // server.
        assert!(!navigation_allowed(
            &url("http://axon.localhost/"),
            true,
            None,
            false
        ));
        // The app's real scheme is unaffected on every platform.
        assert!(navigation_allowed(
            &url("axon://localhost/"),
            false,
            None,
            false
        ));
    }

    /// AGENTS.md: no log line may carry a token. A refused navigation is
    /// logged so a blank window has a thread to pull, and an OAuth callback is
    /// exactly the kind of URL that gets refused.
    #[test]
    fn a_refused_url_is_logged_without_its_query_or_fragment() {
        assert_eq!(
            loggable_target(&url(
                "https://evil.example/cb?code=s3cret&state=x#access_token=t"
            )),
            "https://evil.example/cb"
        );
        // The port is kept: it is the difference between wry's own origin and
        // a real server on loopback.
        assert_eq!(
            loggable_target(&url("http://axon.localhost:8080/rooms")),
            "http://axon.localhost:8080/rooms"
        );
        assert_eq!(
            loggable_target(&url("file:///etc/passwd")),
            "file:///etc/passwd"
        );
        // An opaque scheme's "path" is its whole payload, so only the scheme
        // is named.
        assert_eq!(
            loggable_target(&url("data:text/html,<script>fetch(tok)</script>")),
            "data: (opaque)"
        );
        assert_eq!(
            loggable_target(&url("org.matrixaxon.axon:/oauth/callback?code=s3cret")),
            "org.matrixaxon.axon:/oauth/callback"
        );
        // Userinfo is a password in a log line.
        assert_eq!(
            loggable_target(&url("https://user:pa55@evil.example/x")),
            "https://evil.example/x"
        );
    }

    /// `tauri dev` serves from Vite, so the same rule would lock the dev loop
    /// out of its own window.
    #[test]
    fn a_dev_window_also_admits_the_vite_server() {
        assert!(navigation_allowed(
            &url("http://localhost:5173/"),
            true,
            None,
            false
        ));
        assert!(navigation_allowed(
            &url("http://127.0.0.1:5173/"),
            true,
            None,
            false
        ));
        // Still nothing else, even in dev.
        assert!(!navigation_allowed(
            &url("https://evil.example/"),
            true,
            None,
            false
        ));
    }

    /// One test, not two: the environment is process-wide and `cargo test`
    /// runs tests on parallel threads, so splitting these would let them race
    /// each other over the same variable.
    #[cfg(target_os = "linux")]
    #[test]
    fn dmabuf_renderer_is_disabled_unless_the_user_chose_otherwise() {
        use super::{keep_canvas_content, DMABUF_RENDERER_VAR};

        // SAFETY-adjacent: this is the only test that touches the environment,
        // so nothing else can observe it mid-change.
        std::env::remove_var(DMABUF_RENDERER_VAR);
        keep_canvas_content();
        assert_eq!(
            std::env::var(DMABUF_RENDERER_VAR).as_deref(),
            Ok("1"),
            "an unset variable must be filled in, or WebKitGTK loses canvas content"
        );

        // Someone who does not need this must be able to put the renderer back.
        std::env::set_var(DMABUF_RENDERER_VAR, "0");
        keep_canvas_content();
        assert_eq!(
            std::env::var(DMABUF_RENDERER_VAR).as_deref(),
            Ok("0"),
            "an explicit choice must survive"
        );
        std::env::remove_var(DMABUF_RENDERER_VAR);
    }

    /// Stands in for the embedded bundle, resolving a name to itself.
    fn bundle(path: &str) -> Option<String> {
        matches!(
            path,
            "index.html" | "assets/index-abc123.js" | "favicon.png" | "version.json"
        )
        .then(|| path.to_string())
    }

    #[test]
    fn serves_a_real_asset() {
        assert_eq!(
            route("/assets/index-abc123.js", bundle),
            Route::Asset("assets/index-abc123.js".into())
        );
        assert_eq!(
            route("/favicon.png", bundle),
            Route::Asset("favicon.png".into())
        );
    }

    #[test]
    fn serves_the_app_at_the_root() {
        assert_eq!(route("/", bundle), Route::Asset("index.html".into()));
        assert_eq!(route("", bundle), Route::Asset("index.html".into()));
    }

    #[test]
    fn a_deep_route_serves_the_app() {
        // The whole point. Verified against the real resolver first: it returns
        // nothing for these, so without this rule a reload at a room URL —
        // which `stores/update-check.ts` performs on its own — would 404 the
        // app out of existence.
        assert_eq!(
            route("/@alice:example.org/rooms/!abc:example.org", bundle),
            Route::App
        );
        assert_eq!(route("/settings", bundle), Route::App);
        assert_eq!(route("/oauth/callback", bundle), Route::App);
    }

    #[test]
    fn a_missing_hashed_chunk_is_an_honest_404() {
        // ADR 0087. Serving index.html here would hand a stale client HTML
        // where it expected a module, and it would hang rather than reload.
        assert_eq!(route("/assets/index-deleted.js", bundle), Route::NotFound);
        assert_eq!(route("/assets/style-gone.css", bundle), Route::NotFound);
    }
}
