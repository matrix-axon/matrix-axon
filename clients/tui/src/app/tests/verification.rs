//! Interactive-verification flow state: SAS frames, stage transitions, and
//! binding a server frame to a pending outgoing request.

use std::time::{Duration, Instant};

use super::support::*;
use crate::api::{AxonClient, DeviceListDto, DeviceListEntryDto, HTTP_REQUEST_TIMEOUT};
use crate::app::lifecycle::VerifyAcceptError;
use crate::app::*;
use crate::ui::device_picker_lines;
use crossterm::event::{KeyEventKind, KeyEventState};
use unicode_width::UnicodeWidthChar;

fn outgoing_flow() -> VerificationFlow {
    VerificationFlow {
        account_id: Uuid::nil(),
        user_id: "@self:example.com".to_owned(),
        device_id: "DEV".to_owned(),
        flow_id: Some("txn1".to_owned()),
        direction: VerificationDirection::Outgoing,
        stage: VerificationStage::Waiting,
        accepted: false,
        tried_accept: false,
        emoji: None,
        decimals: None,
    }
}

fn sas_frame() -> VerificationFrameDto {
    VerificationFrameDto {
        flow_id: "txn1".to_owned(),
        user_id: "@self:example.com".to_owned(),
        device_id: Some("DEV".to_owned()),
        emoji: Some(vec![EmojiDto {
            symbol: "🐶".to_owned(),
            description: "Dog".to_owned(),
        }]),
        decimals: Some([1, 2, 3]),
        reason: None,
        needs_accept: None,
    }
}

fn flow_dto(flow_id: &str, user_id: &str, device_id: Option<&str>) -> FlowDto {
    FlowDto {
        flow_id: flow_id.to_owned(),
        user_id: user_id.to_owned(),
        device_id: device_id.map(str::to_owned),
        stage: FlowStage::Requested,
        emoji: None,
        decimals: None,
        cancel_reason: None,
        needs_accept: None,
    }
}

#[test]
fn verification_sas_frame_moves_to_compare() {
    let mut flow = outgoing_flow();
    flow.apply_frame(VerificationFrameKind::Sas, &sas_frame());
    assert_eq!(flow.stage, VerificationStage::Compare);
    assert_eq!(flow.decimals, Some([1, 2, 3]));
    assert_eq!(flow.emoji.as_ref().unwrap()[0].symbol, "🐶");
}

#[test]
fn verification_done_and_cancel_are_terminal() {
    let mut flow = outgoing_flow();
    flow.apply_frame(VerificationFrameKind::Done, &sas_frame());
    assert_eq!(flow.stage, VerificationStage::Done);
    assert!(flow.stage.is_terminal());

    let mut flow = outgoing_flow();
    let cancel = VerificationFrameDto {
        reason: Some("user".to_owned()),
        ..sas_frame()
    };
    flow.apply_frame(VerificationFrameKind::Cancelled, &cancel);
    assert!(matches!(flow.stage, VerificationStage::Ended(_)));
}

#[test]
fn verification_confirming_not_regressed_by_late_sas() {
    // After the user confirms, a trailing SAS frame must not pull the modal
    // back to the compare prompt.
    let mut flow = outgoing_flow();
    flow.stage = VerificationStage::Confirming;
    flow.apply_frame(VerificationFrameKind::Sas, &sas_frame());
    assert_eq!(flow.stage, VerificationStage::Confirming);
}

#[test]
fn pending_outgoing_requested_frame_is_not_treated_as_unsolicited() {
    let mut app = app_with_rooms(Vec::new());
    app.display.accept_incoming_verification = false;
    app.accounts.accounts = vec![account_with_id(
        Uuid::nil(),
        "@alice:example.com",
        AccountState::Active,
    )];
    app.verification = Some(VerificationFlow {
        account_id: Uuid::nil(),
        user_id: "@bob:example.com".to_owned(),
        device_id: String::new(),
        flow_id: None,
        direction: VerificationDirection::Outgoing,
        stage: VerificationStage::Starting,
        accepted: false,
        tried_accept: false,
        emoji: None,
        decimals: None,
    });

    let action = app.handle_live_frame(LiveFrame::Verification(VerificationFrame {
        account_id: Uuid::nil(),
        kind: VerificationFrameKind::Requested,
        payload: VerificationFrameDto {
            flow_id: "server-flow".to_owned(),
            user_id: "@bob:example.com".to_owned(),
            device_id: None,
            emoji: None,
            decimals: None,
            reason: None,
            needs_accept: None,
        },
    }));

    assert_eq!(action, LiveFrameAction::None);
    let flow = app.verification.as_ref().unwrap();
    assert_eq!(flow.direction, VerificationDirection::Outgoing);
    assert_eq!(flow.flow_id, None);
    assert_eq!(flow.stage, VerificationStage::Starting);
}

#[test]
fn same_user_frame_does_not_bind_pending_outgoing_without_device_match() {
    let mut app = app_with_rooms(Vec::new());
    app.verification = Some(VerificationFlow {
        account_id: Uuid::nil(),
        user_id: "@bob:example.com".to_owned(),
        device_id: String::new(),
        flow_id: None,
        direction: VerificationDirection::Outgoing,
        stage: VerificationStage::Starting,
        accepted: false,
        tried_accept: false,
        emoji: None,
        decimals: None,
    });

    let action = app.handle_live_frame(LiveFrame::Verification(VerificationFrame {
        account_id: Uuid::nil(),
        kind: VerificationFrameKind::Sas,
        payload: VerificationFrameDto {
            flow_id: "other-flow".to_owned(),
            user_id: "@bob:example.com".to_owned(),
            device_id: None,
            emoji: Some(vec![EmojiDto {
                symbol: "🐶".to_owned(),
                description: "Dog".to_owned(),
            }]),
            decimals: Some([1, 2, 3]),
            reason: None,
            needs_accept: None,
        },
    }));

    assert_eq!(action, LiveFrameAction::None);
    let flow = app.verification.as_ref().unwrap();
    assert_eq!(flow.flow_id, None);
    assert_eq!(flow.emoji, None);
    assert_eq!(flow.decimals, None);
}

#[tokio::test]
async fn discovered_cross_user_request_honors_incoming_suppression() {
    let mut app = app_with_rooms(Vec::new());
    app.display.accept_incoming_verification = false;
    app.accounts.accounts = vec![account_with_id(
        Uuid::nil(),
        "@alice:example.com",
        AccountState::Active,
    )];

    app.handle_lifecycle_outcome(LifecycleOutcome::VerifyDiscovered {
        account_id: Uuid::nil(),
        result: Ok(vec![flow_dto("flow1", "@bob:example.com", None)]),
    })
    .await;

    assert!(app.verification.is_none());
    assert_ne!(app.mode, Mode::Verification);
}

#[test]
fn verification_apply_flow_maps_server_stage() {
    let mut flow = outgoing_flow();
    flow.apply_flow(&FlowDto {
        flow_id: "txn1".to_owned(),
        user_id: "@self:example.com".to_owned(),
        device_id: Some("DEV".to_owned()),
        stage: FlowStage::KeysExchanged,
        emoji: Some(vec![EmojiDto {
            symbol: "🐱".to_owned(),
            description: "Cat".to_owned(),
        }]),
        decimals: Some([4, 5, 6]),
        cancel_reason: None,
        needs_accept: None,
    });
    assert_eq!(flow.stage, VerificationStage::Compare);
    assert!(flow.matches(Uuid::nil(), "txn1"));
    assert!(!flow.matches(Uuid::nil(), "other"));
}

const PICKER_ACCOUNT: u128 = 7;

fn enable_verification_send(app: &mut App) {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    app.set_lifecycle_sender(tx);
}

/// The picker refuses to open with no lifecycle sender, because that GET
/// cannot report back. Point the client at a closed port so the spawned list
/// fails immediately and its outcome is dropped with the receiver.
fn allow_picker_fetch(app: &mut App) {
    app.client = AxonClient::new("http://127.0.0.1:1".to_owned(), None);
    enable_verification_send(app);
}

fn signed_in_app(device_id: Option<&str>) -> App {
    let mut app = app_with_rooms(Vec::new());
    let mut account = account_with_id(
        Uuid::from_u128(PICKER_ACCOUNT),
        "@me:example.com",
        AccountState::Active,
    );
    account.device_id = device_id.map(str::to_owned);
    app.set_accounts(vec![account]);
    app
}

fn device(id: &str, name: Option<&str>, verified: bool) -> DeviceListEntryDto {
    DeviceListEntryDto {
        device_id: id.to_owned(),
        display_name: name.map(str::to_owned),
        is_verified: verified,
    }
}

fn device_list(devices: Vec<DeviceListEntryDto>) -> DeviceListDto {
    DeviceListDto {
        user_id: "@me:example.com".to_owned(),
        devices,
    }
}

fn sample_devices() -> Vec<DeviceListEntryDto> {
    vec![
        device("SELF", Some("this session"), true),
        device("BBB", Some("phone"), false),
        device("AAA", Some("Laptop"), true),
        device("DDD", None, false),
        device("CCC", Some("  "), false),
        device("EEE", Some("Phone"), false),
    ]
}

async fn apply_devices(app: &mut App, generation: u64, devices: Vec<DeviceListEntryDto>) {
    app.handle_lifecycle_outcome(LifecycleOutcome::DevicesListed {
        account_id: Uuid::from_u128(PICKER_ACCOUNT),
        generation,
        result: Ok(device_list(devices)),
    })
    .await;
}

fn picker_generation(app: &App) -> u64 {
    app.device_picker
        .as_ref()
        .expect("device picker open")
        .generation
}

fn row_ids(app: &App) -> Vec<&str> {
    app.device_picker
        .as_ref()
        .expect("device picker open")
        .rows
        .iter()
        .map(|row| row.device_id.as_str())
        .collect()
}

fn line_columns(text: &str) -> usize {
    text.chars().map(|ch| ch.width_cjk().unwrap_or(1)).sum()
}

fn line_text(line: &ratatui::text::Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

#[test]
fn device_picker_rows_drop_own_device_and_sort() {
    let rows = device_picker_rows(&sample_devices(), "SELF");
    assert_eq!(
        rows.iter()
            .map(|row| row.device_id.as_str())
            .collect::<Vec<_>>(),
        vec!["AAA", "BBB", "EEE", "CCC", "DDD"]
    );
    assert_eq!(rows[0].label, "Laptop");
    assert!(rows[0].is_verified);
    assert_eq!(rows[1].label, "phone");
    assert_eq!(rows[2].label, "Phone");
    assert_eq!(rows[3].label, "Unnamed device");
    assert_eq!(rows[4].label, "Unnamed device");

    let dirty = device_picker_rows(
        &[
            device("ZZZ", Some("\n\u{1b}[31m\u{202e}phone\t"), false),
            device("YYY", Some(" \n\u{202e}\t"), false),
        ],
        "SELF",
    );
    assert_eq!(dirty[0].label, "[31mphone");
    assert_eq!(dirty[1].label, "Unnamed device");
    assert!(!dirty[0].label.chars().any(char::is_control));
    assert!(!dirty[0].label.contains('\u{202e}'));
}

#[tokio::test]
async fn bare_verify_opens_the_device_picker() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;

    assert_eq!(app.mode, Mode::Popup(PopupKind::DevicePicker));
    assert!(app.prompt_owns_entry_line());
    assert_eq!(app.status.text(false), DEVICE_PICKER_LOADING);
    let picker = app.device_picker.as_ref().expect("picker");
    assert_eq!(picker.account_id, Uuid::from_u128(PICKER_ACCOUNT));
    assert_eq!(picker.generation, 1);
    assert_eq!(picker.phase, DevicePickerPhase::Loading);
    assert!(picker.rows.is_empty());
}

#[tokio::test]
async fn bare_verify_refuses_without_one_account() {
    let mut app = app_with_rooms(Vec::new());
    app.handle_command(Command::Verify(None)).await;
    assert_eq!(app.mode, Mode::Compose);
    assert!(app.device_picker.is_none());
    assert!(app.status.text(false).contains("no active account"));

    let mut app = app_with_rooms(Vec::new());
    app.set_accounts(vec![
        account_with_id(Uuid::from_u128(1), "@a:example.com", AccountState::Active),
        account_with_id(Uuid::from_u128(2), "@b:example.com", AccountState::Active),
    ]);
    app.handle_command(Command::Verify(None)).await;
    assert_eq!(app.mode, Mode::Compose);
    assert!(app.device_picker.is_none());
    assert!(app.status.text(false).contains("select an account"));
}

#[tokio::test]
async fn explicit_verify_targets_skip_the_picker() {
    let mut app = signed_in_app(Some("SELF"));
    enable_verification_send(&mut app);
    app.handle_command(Command::Verify(Some("ABCDEF".to_owned())))
        .await;
    assert_eq!(app.mode, Mode::Verification);
    assert!(app.device_picker.is_none());
    let flow = app.verification.as_ref().expect("flow");
    assert_eq!(flow.device_id, "ABCDEF");
    assert_eq!(flow.direction, VerificationDirection::Outgoing);
    assert_eq!(flow.stage, VerificationStage::Starting);

    let mut app = signed_in_app(Some("SELF"));
    enable_verification_send(&mut app);
    app.handle_command(Command::Verify(Some("@bob:example.org".to_owned())))
        .await;
    assert_eq!(app.mode, Mode::Verification);
    assert!(app.device_picker.is_none());
    let flow = app.verification.as_ref().expect("flow");
    assert_eq!(flow.user_id, "@bob:example.org");
    assert!(flow.device_id.is_empty());
}

#[tokio::test]
async fn device_list_fills_the_open_picker_and_ignores_stale_results() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    let generation = picker_generation(&app);

    app.handle_lifecycle_outcome(LifecycleOutcome::DevicesListed {
        account_id: Uuid::from_u128(PICKER_ACCOUNT),
        generation: generation.wrapping_sub(1),
        result: Ok(device_list(sample_devices())),
    })
    .await;
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Loading
    );

    app.handle_lifecycle_outcome(LifecycleOutcome::DevicesListed {
        account_id: Uuid::nil(),
        generation,
        result: Ok(device_list(sample_devices())),
    })
    .await;
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Loading
    );

    apply_devices(&mut app, generation, sample_devices()).await;
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Ready
    );
    assert_eq!(row_ids(&app), vec!["AAA", "BBB", "EEE", "CCC", "DDD"]);
    assert_eq!(app.status.text(false), "Select a device to verify");

    app.mode = Mode::Compose;
    apply_devices(
        &mut app,
        generation,
        vec![device("ZZZ", Some("late"), false)],
    )
    .await;
    assert!(app.device_picker.is_none());

    app.close_device_picker();
    assert_eq!(app.mode, Mode::Compose);
    assert!(app.device_picker.is_none());
    apply_devices(&mut app, generation, sample_devices()).await;
    assert!(app.device_picker.is_none());
    assert_eq!(app.mode, Mode::Compose);

    app.handle_command(Command::Verify(None)).await;
    assert_eq!(picker_generation(&app), generation + 1);
    apply_devices(&mut app, generation, sample_devices()).await;
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Loading
    );
}

#[tokio::test]
async fn failed_device_list_stays_open_until_retry() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    let generation = picker_generation(&app);
    app.handle_lifecycle_outcome(LifecycleOutcome::DevicesListed {
        account_id: Uuid::from_u128(PICKER_ACCOUNT),
        generation,
        result: Err("HTTP 500: devices unavailable".to_owned()),
    })
    .await;
    assert_eq!(app.mode, Mode::Popup(PopupKind::DevicePicker));
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Failed("HTTP 500: devices unavailable".to_owned())
    );
    assert_eq!(app.status.text(false), DEVICE_PICKER_FAILED);

    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()))
        .await;
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Loading
    );
    assert_ne!(picker_generation(&app), generation);
    apply_devices(&mut app, generation, sample_devices()).await;
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Loading
    );
    let current = picker_generation(&app);
    apply_devices(&mut app, current, sample_devices()).await;
    assert_eq!(row_ids(&app), vec!["AAA", "BBB", "EEE", "CCC", "DDD"]);
}

#[tokio::test]
async fn enter_verifies_the_selected_device_and_p_returns_to_paste() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()))
        .await;
    assert_eq!(app.mode, Mode::Popup(PopupKind::DevicePicker));

    let generation = picker_generation(&app);
    apply_devices(&mut app, generation, sample_devices()).await;
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::empty()))
        .await;
    assert_eq!(app.device_picker.as_ref().unwrap().selection, 1);
    enable_verification_send(&mut app);
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()))
        .await;
    assert_eq!(app.mode, Mode::Verification);
    assert!(app.device_picker.is_none());
    assert_eq!(app.verification.as_ref().unwrap().device_id, "BBB");

    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::empty()))
        .await;
    assert_eq!(app.mode, Mode::Compose);
    assert!(app.device_picker.is_none());
    assert_eq!(app.input.buffer, "/verify ");
    assert_eq!(app.input.cursor, "/verify ".len());
    assert!(!app.prompt_owns_entry_line());
}

#[tokio::test]
async fn esc_closes_the_picker_and_an_incoming_request_replaces_it() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    let generation = picker_generation(&app);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()))
        .await;
    assert_eq!(app.mode, Mode::Compose);
    assert!(app.status.text(false).is_empty());
    apply_devices(&mut app, generation, sample_devices()).await;
    assert_ne!(app.mode, Mode::Popup(PopupKind::DevicePicker));

    app.handle_command(Command::Verify(None)).await;
    let generation = picker_generation(&app);
    app.open_incoming_verification(
        Uuid::from_u128(PICKER_ACCOUNT),
        "flow-in".to_owned(),
        "@me:example.com".to_owned(),
        "OTHER".to_owned(),
        true,
    );
    assert_eq!(app.mode, Mode::Verification);
    assert!(app.device_picker.is_none());
    apply_devices(&mut app, generation, sample_devices()).await;
    assert_eq!(app.mode, Mode::Verification);
    assert_eq!(
        app.verification.as_ref().unwrap().flow_id.as_deref(),
        Some("flow-in")
    );
    assert!(app.device_picker.is_none());
}

#[test]
fn device_picker_lines_mark_the_selection_and_fit_the_width() {
    let mut app = signed_in_app(Some("SELF"));
    app.device_picker = Some(DevicePicker {
        account_id: Uuid::from_u128(PICKER_ACCOUNT),
        generation: 1,
        loading_since: Instant::now(),
        refreshing: false,
        phase: DevicePickerPhase::Ready,
        selection: 1,
        rows: vec![
            DevicePickerRow {
                device_id: "ABCDEFGHIJKLMNOP".to_owned(),
                label: "電話電話電話".to_owned(),
                is_verified: true,
            },
            DevicePickerRow {
                device_id: "SHORT".to_owned(),
                label: "phone".to_owned(),
                is_verified: false,
            },
        ],
    });
    // 16 columns cannot hold a device id plus the trust word.
    // The trust word stays; the id is what gets cut.
    let narrow = 16;
    let narrow_lines = device_picker_lines(&app, narrow);
    assert!(narrow_lines.len() >= 2);
    let narrow_texts: Vec<String> = narrow_lines.iter().map(line_text).collect();
    for text in &narrow_texts {
        assert!(
            line_columns(text) <= narrow,
            "{text} is {} columns",
            line_columns(text)
        );
    }
    assert!(narrow_texts[1].starts_with('>'));
    assert!(narrow_texts[0].starts_with(' '));
    assert!(narrow_texts.iter().all(|text| text.contains("verified")));

    // Wide enough for a truncated CJK label, the device id, and the trust word.
    let wide = 40;
    let wide_lines = device_picker_lines(&app, wide);
    let wide_texts: Vec<String> = wide_lines.iter().map(line_text).collect();
    for text in &wide_texts {
        assert!(
            line_columns(text) <= wide,
            "{text} is {} columns",
            line_columns(text)
        );
    }
    assert!(wide_texts[0].contains("verified"));
    assert!(wide_texts[0].contains("..."));
    assert!(!wide_texts[0].contains("電話電話電話"));
    assert!(wide_texts[1].contains("not verified"));
    assert!(wide_texts[1].starts_with('>'));

    // A few columns cannot hold the trust word. The marker stays at the head.
    let tiny = 3;
    let tiny_lines = device_picker_lines(&app, tiny);
    let tiny_texts: Vec<String> = tiny_lines.iter().map(line_text).collect();
    for text in &tiny_texts {
        assert!(
            line_columns(text) <= tiny,
            "{text} is {} columns",
            line_columns(text)
        );
    }
    assert!(tiny_texts[1].starts_with('>'));
    assert!(tiny_texts[0].starts_with(' '));

    app.device_picker.as_mut().unwrap().phase = DevicePickerPhase::Ready;
    app.device_picker.as_mut().unwrap().rows.clear();
    let empty = device_picker_lines(&app, narrow);
    let empty_text = empty.iter().map(line_text).collect::<Vec<_>>().join(" ");
    assert!(empty_text.contains("No other devices"));
    for line in &empty {
        assert!(line_columns(&line_text(line)) <= narrow);
    }
}

#[tokio::test]
async fn device_picker_hides_the_list_until_this_session_is_known() {
    for unknown in [None, Some("")] {
        let mut app = signed_in_app(unknown);
        allow_picker_fetch(&mut app);
        app.handle_command(Command::Verify(None)).await;
        assert_eq!(app.mode, Mode::Popup(PopupKind::DevicePicker));
        assert_eq!(
            app.device_picker.as_ref().unwrap().phase,
            DevicePickerPhase::UnknownSelf
        );
        assert!(app.device_picker.as_ref().unwrap().rows.is_empty());
        assert_eq!(app.status.text(false), DEVICE_PICKER_UNKNOWN_SELF);
        let lines = device_picker_lines(&app, 24);
        let text = lines.iter().map(line_text).collect::<Vec<_>>().join(" ");
        assert!(text.contains("not known yet"));
        for line in &lines {
            assert!(line_columns(&line_text(line)) <= 24);
        }

        let generation = picker_generation(&app);
        apply_devices(&mut app, generation, sample_devices()).await;
        assert_eq!(
            app.device_picker.as_ref().unwrap().phase,
            DevicePickerPhase::UnknownSelf
        );
        assert!(app.device_picker.as_ref().unwrap().rows.is_empty());

        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()))
            .await;
        assert_eq!(
            app.device_picker.as_ref().unwrap().phase,
            DevicePickerPhase::UnknownSelf
        );
    }

    let mut app = signed_in_app(None);
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    let before = picker_generation(&app);
    let mut account = app.accounts.client_visible[0].clone();
    account.device_id = Some("SELF".to_owned());
    app.set_accounts(vec![account]);
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()))
        .await;
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Loading
    );
    assert_ne!(picker_generation(&app), before);
    let generation = picker_generation(&app);
    apply_devices(&mut app, generation, sample_devices()).await;
    assert_eq!(row_ids(&app), vec!["AAA", "BBB", "EEE", "CCC", "DDD"]);
}

#[tokio::test]
async fn retry_during_loading_does_not_start_another_list() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    let generation = picker_generation(&app);
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()))
        .await;
    app.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT))
        .await;
    assert_eq!(picker_generation(&app), generation);
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Loading
    );
}

#[tokio::test]
async fn enter_without_a_sender_keeps_the_device_list() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    let generation = picker_generation(&app);
    apply_devices(&mut app, generation, sample_devices()).await;
    app.lifecycle_tx = None;
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()))
        .await;
    assert_eq!(app.mode, Mode::Popup(PopupKind::DevicePicker));
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Ready
    );
    assert_eq!(row_ids(&app), vec!["AAA", "BBB", "EEE", "CCC", "DDD"]);
    assert_eq!(app.status.text(false), "Select a device to verify");
}

#[tokio::test]
async fn enter_verifies_the_account_the_list_was_opened_for() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    let generation = picker_generation(&app);
    apply_devices(&mut app, generation, sample_devices()).await;
    app.set_accounts(vec![
        account_with_id(
            Uuid::from_u128(PICKER_ACCOUNT),
            "@me:example.com",
            AccountState::Active,
        ),
        account_with_id(
            Uuid::from_u128(8),
            "@other:example.com",
            AccountState::Active,
        ),
    ]);
    app.accounts.selected = AccountSelection::Account(1);
    assert_eq!(app.active_account_filter(), Some(Uuid::from_u128(8)));
    enable_verification_send(&mut app);
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()))
        .await;
    assert_eq!(app.mode, Mode::Verification);
    assert!(app.device_picker.is_none());
    let flow = app.verification.as_ref().expect("flow");
    assert_eq!(flow.account_id, Uuid::from_u128(PICKER_ACCOUNT));
    assert_eq!(flow.device_id, "AAA");
}

#[tokio::test]
async fn explicit_verify_still_uses_the_current_account_filter() {
    let mut app = signed_in_app(Some("SELF"));
    app.set_accounts(vec![
        account_with_id(
            Uuid::from_u128(PICKER_ACCOUNT),
            "@me:example.com",
            AccountState::Active,
        ),
        account_with_id(
            Uuid::from_u128(8),
            "@other:example.com",
            AccountState::Active,
        ),
    ]);
    app.accounts.selected = AccountSelection::All;
    enable_verification_send(&mut app);
    app.handle_command(Command::Verify(Some("ABCDEF".to_owned())))
        .await;
    assert_ne!(app.mode, Mode::Verification);
    assert!(app.device_picker.is_none());
    assert!(app.status.text(false).contains("select an account"));
}

#[tokio::test]
async fn retry_after_the_http_timeout_starts_another_list() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    let generation = picker_generation(&app);
    let bound = HTTP_REQUEST_TIMEOUT + Duration::from_secs(1);
    app.device_picker.as_mut().unwrap().loading_since =
        Instant::now().checked_sub(bound).expect("bound fits");
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()))
        .await;
    assert_ne!(picker_generation(&app), generation);
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Loading
    );
}

#[tokio::test]
async fn device_picker_letters_ignore_shift_and_honor_lock_state() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    let generation = picker_generation(&app);
    apply_devices(&mut app, generation, sample_devices()).await;
    for key in [
        KeyEvent::new(KeyCode::Char('P'), KeyModifiers::empty()),
        KeyEvent::new(KeyCode::Char('p'), KeyModifiers::SHIFT),
        KeyEvent::new(KeyCode::Char('R'), KeyModifiers::empty()),
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::SHIFT),
    ] {
        app.handle_key(key).await;
    }
    assert_eq!(app.mode, Mode::Popup(PopupKind::DevicePicker));
    assert_eq!(picker_generation(&app), generation);
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Ready
    );
    assert_eq!(row_ids(&app), vec!["AAA", "BBB", "EEE", "CCC", "DDD"]);

    app.handle_key(KeyEvent::new_with_kind_and_state(
        KeyCode::Char('r'),
        KeyModifiers::empty(),
        KeyEventKind::Press,
        KeyEventState::CAPS_LOCK | KeyEventState::NUM_LOCK,
    ))
    .await;
    assert_ne!(picker_generation(&app), generation);
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Ready
    );
    assert!(app.device_picker.as_ref().unwrap().refreshing);
    assert_eq!(row_ids(&app), vec!["AAA", "BBB", "EEE", "CCC", "DDD"]);

    app.handle_key(KeyEvent::new_with_kind_and_state(
        KeyCode::Char('p'),
        KeyModifiers::empty(),
        KeyEventKind::Press,
        KeyEventState::NUM_LOCK,
    ))
    .await;
    assert_eq!(app.mode, Mode::Compose);
    assert_eq!(app.input.buffer, "/verify ");
}

#[tokio::test]
async fn leaving_the_picker_by_message_navigation_drops_it() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    assert!(app.device_picker.is_some());
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL))
        .await;
    assert_eq!(app.mode, Mode::MessageList);
    assert!(app.device_picker.is_none());
}

#[tokio::test]
async fn bare_verify_without_a_sender_stays_closed() {
    let mut app = signed_in_app(Some("SELF"));
    app.handle_command(Command::Verify(None)).await;
    assert_eq!(app.mode, Mode::Compose);
    assert!(app.device_picker.is_none());
    assert_eq!(app.status.text(false), VERIFICATION_NOT_RUNNING);
}

#[tokio::test]
async fn verify_does_not_replace_a_verification_in_progress() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    let mut flow = outgoing_flow();
    flow.account_id = Uuid::from_u128(PICKER_ACCOUNT);
    flow.stage = VerificationStage::Compare;
    app.verification = Some(flow);
    app.handle_command(Command::Verify(None)).await;
    assert!(app.device_picker.is_none());
    assert_eq!(app.status.text(false), VERIFICATION_IN_PROGRESS);
    assert_eq!(
        app.verification.as_ref().unwrap().stage,
        VerificationStage::Compare
    );

    app.handle_command(Command::Verify(Some("ABCDEF".to_owned())))
        .await;
    assert_eq!(app.verification.as_ref().unwrap().device_id, "DEV");
    assert_eq!(
        app.verification.as_ref().unwrap().stage,
        VerificationStage::Compare
    );

    app.verification.as_mut().unwrap().stage = VerificationStage::Done;
    app.handle_command(Command::Verify(Some("ABCDEF".to_owned())))
        .await;
    assert_eq!(app.mode, Mode::Verification);
    assert_eq!(app.verification.as_ref().unwrap().device_id, "ABCDEF");
}

#[tokio::test]
async fn enter_does_not_replace_a_verification_in_progress() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    let generation = picker_generation(&app);
    apply_devices(&mut app, generation, sample_devices()).await;
    app.verification = Some(outgoing_flow());
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()))
        .await;
    assert_eq!(app.mode, Mode::Popup(PopupKind::DevicePicker));
    assert!(app.device_picker.is_some());
    assert_eq!(app.verification.as_ref().unwrap().device_id, "DEV");
    assert_eq!(app.status.text(false), VERIFICATION_IN_PROGRESS);
}

#[tokio::test]
async fn failed_refresh_keeps_the_ready_list() {
    let mut app = signed_in_app(Some("SELF"));
    allow_picker_fetch(&mut app);
    app.handle_command(Command::Verify(None)).await;
    let generation = picker_generation(&app);
    apply_devices(&mut app, generation, sample_devices()).await;
    app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::empty()))
        .await;
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()))
        .await;
    let generation = picker_generation(&app);
    let picker = app.device_picker.as_ref().unwrap();
    assert_eq!(picker.phase, DevicePickerPhase::Ready);
    assert!(picker.refreshing);
    assert_eq!(picker.selection, 1);
    assert_eq!(row_ids(&app), vec!["AAA", "BBB", "EEE", "CCC", "DDD"]);
    assert_eq!(app.status.text(false), DEVICE_PICKER_REFRESHING);
    let text = device_picker_lines(&app, 40)
        .iter()
        .map(line_text)
        .collect::<Vec<_>>()
        .join(" ");
    assert!(text.contains("Refreshing"));

    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()))
        .await;
    assert_eq!(picker_generation(&app), generation);

    app.handle_lifecycle_outcome(LifecycleOutcome::DevicesListed {
        account_id: Uuid::from_u128(PICKER_ACCOUNT),
        generation,
        result: Err("HTTP 500: devices unavailable".to_owned()),
    })
    .await;
    let picker = app.device_picker.as_ref().unwrap();
    assert_eq!(picker.phase, DevicePickerPhase::Ready);
    assert!(!picker.refreshing);
    assert_eq!(picker.selection, 1);
    assert_eq!(row_ids(&app), vec!["AAA", "BBB", "EEE", "CCC", "DDD"]);
    assert!(app
        .status
        .text(false)
        .contains("Could not refresh the device list"));

    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()))
        .await;
    let generation = picker_generation(&app);
    apply_devices(
        &mut app,
        generation,
        vec![device("AAA", Some("Laptop"), true)],
    )
    .await;
    assert_eq!(row_ids(&app), vec!["AAA"]);
    assert_eq!(app.device_picker.as_ref().unwrap().selection, 0);
    assert!(!app.device_picker.as_ref().unwrap().refreshing);
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Ready
    );
}

#[tokio::test]
async fn unknown_self_r_rereads_the_account_list() {
    let mut app = signed_in_app(None);
    app.client = AxonClient::new("http://127.0.0.1:1".to_owned(), None);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.set_lifecycle_sender(tx);
    app.handle_command(Command::Verify(None)).await;
    let before = picker_generation(&app);
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()))
        .await;
    let generation = picker_generation(&app);
    assert_ne!(generation, before);
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::UnknownSelf
    );
    assert!(app.device_picker.as_ref().unwrap().refreshing);
    assert_eq!(app.status.text(false), DEVICE_PICKER_CHECKING_SELF);
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty()))
        .await;
    assert_eq!(picker_generation(&app), generation);

    let outcome = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("account refresh timed out")
        .expect("account refresh outcome");
    app.handle_lifecycle_outcome(outcome).await;
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::UnknownSelf
    );
    assert!(!app.device_picker.as_ref().unwrap().refreshing);
    assert!(app
        .status
        .text(false)
        .contains("Could not refresh accounts"));

    let mut account = app.accounts.client_visible[0].clone();
    account.device_id = Some("SELF".to_owned());
    app.handle_lifecycle_outcome(LifecycleOutcome::DevicePickerAccounts {
        account_id: Uuid::from_u128(PICKER_ACCOUNT),
        generation: picker_generation(&app),
        result: Ok(vec![account]),
    })
    .await;
    assert_eq!(
        app.device_picker.as_ref().unwrap().phase,
        DevicePickerPhase::Loading
    );
    assert_eq!(
        app.accounts.client_visible[0].device_id.as_deref(),
        Some("SELF")
    );
}

const CROSS_USER: &str = "@bob:example.com";

fn app_for_incoming(show_other_users: bool) -> App {
    let mut app = app_with_rooms(Vec::new());
    // A closed port: an accept or a cancel gets no answer.
    app.client = AxonClient::new("http://127.0.0.1:1".to_owned(), None);
    app.display.accept_incoming_verification = show_other_users;
    app.accounts.accounts = vec![account_with_id(
        Uuid::nil(),
        "@alice:example.com",
        AccountState::Active,
    )];
    app
}

fn request_frame(app: &mut App, needs_accept: Option<bool>) {
    app.handle_live_frame(LiveFrame::Verification(VerificationFrame {
        account_id: Uuid::nil(),
        kind: VerificationFrameKind::Requested,
        payload: VerificationFrameDto {
            user_id: CROSS_USER.to_owned(),
            emoji: None,
            decimals: None,
            needs_accept,
            ..sas_frame()
        },
    }));
}

fn stage(app: &App) -> &VerificationStage {
    &app.verification.as_ref().expect("open flow").stage
}

/// Let the question be on screen for longer than the key guard.
fn pass_key_guard(app: &mut App) {
    let since = Instant::now()
        .checked_sub(VERIFICATION_KEY_GUARD)
        .expect("the clock is past the guard");
    app.verification.as_mut().unwrap().stage = VerificationStage::Requested { since };
}

async fn press(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
        .await;
}

#[tokio::test]
async fn an_incoming_request_waits_for_y() {
    let mut app = app_for_incoming(true);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.set_lifecycle_sender(tx);
    request_frame(&mut app, Some(true));
    assert!(matches!(stage(&app), VerificationStage::Requested { .. }));

    // The modal can open under the user's fingers while they type.
    press(&mut app, KeyCode::Char('y')).await;
    press(&mut app, KeyCode::Char('n')).await;
    press(&mut app, KeyCode::Esc).await;
    assert!(matches!(stage(&app), VerificationStage::Requested { .. }));
    assert!(rx.try_recv().is_err());

    pass_key_guard(&mut app);
    press(&mut app, KeyCode::Char('y')).await;
    assert_eq!(stage(&app), &VerificationStage::Waiting);

    // Nothing answered at the closed port, so the question comes back.
    let outcome = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("the accept reports back")
        .unwrap();
    assert!(matches!(
        outcome,
        LifecycleOutcome::VerifyAccepted {
            result: Err(VerifyAcceptError::Unsettled { flow: None, .. }),
            ..
        }
    ));
    app.handle_lifecycle_outcome(outcome).await;
    assert!(matches!(stage(&app), VerificationStage::Requested { .. }));
}

#[tokio::test]
async fn a_refused_accept_ends_the_flow() {
    let mut app = app_for_incoming(true);
    request_frame(&mut app, Some(true));
    app.handle_lifecycle_outcome(LifecycleOutcome::VerifyAccepted {
        account_id: Uuid::nil(),
        flow_id: "txn1".to_owned(),
        result: Err(VerifyAcceptError::Refused("accepted elsewhere".to_owned())),
    })
    .await;
    assert_eq!(
        stage(&app),
        &VerificationStage::Ended("verification failed: accepted elsewhere".to_owned())
    );
}

#[tokio::test]
async fn esc_leaves_a_request_to_other_devices_and_n_declines_it() {
    for (key, declines) in [(KeyCode::Esc, false), (KeyCode::Char('n'), true)] {
        let mut app = app_for_incoming(true);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_lifecycle_sender(tx);
        request_frame(&mut app, Some(true));
        pass_key_guard(&mut app);
        press(&mut app, key).await;

        if declines {
            assert!(matches!(stage(&app), VerificationStage::Ended(_)));
            let outcome = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await;
            assert!(matches!(
                outcome,
                Ok(Some(LifecycleOutcome::VerifyCancelled { .. }))
            ));
        } else {
            assert!(app.verification.is_none());
            assert_eq!(app.mode, Mode::Compose);
            // It only looks for another request, which this one kept away.
            let outcome = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await;
            assert!(matches!(
                outcome,
                Ok(Some(LifecycleOutcome::VerifyDiscovered { .. }))
            ));
            let quiet = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await;
            assert!(quiet.is_err(), "Esc must not answer the request");
        }
    }
}

fn resynced(stage: FlowStage, needs_accept: bool) -> LifecycleOutcome {
    LifecycleOutcome::VerifyResynced {
        account_id: Uuid::nil(),
        flow_id: "txn1".to_owned(),
        result: Ok(FlowDto {
            stage,
            needs_accept: Some(needs_accept),
            ..flow_dto("txn1", CROSS_USER, None)
        }),
    }
}

#[tokio::test]
async fn a_request_answered_in_another_client_does_not_open() {
    let mut app = app_for_incoming(true);
    request_frame(&mut app, Some(false));
    assert!(app.verification.is_none());

    // Nor does one that was answered while the WebSocket was down, and it does
    // not stand in the way of a later one that still waits.
    app.handle_lifecycle_outcome(LifecycleOutcome::VerifyDiscovered {
        account_id: Uuid::nil(),
        result: Ok(vec![
            FlowDto {
                stage: FlowStage::Ready,
                needs_accept: Some(false),
                ..flow_dto("answered", CROSS_USER, None)
            },
            FlowDto {
                needs_accept: Some(true),
                ..flow_dto("waiting", CROSS_USER, None)
            },
        ]),
    })
    .await;
    let flow = app.verification.as_ref().expect("open flow");
    assert_eq!(flow.flow_id.as_deref(), Some("waiting"));
}

/// `Esc` on a flow that goes on would cancel it in the client that has it.
#[tokio::test]
async fn a_question_closes_when_another_client_accepts() {
    for update in ["requested frame", "sas frame", "resync"] {
        let mut app = app_for_incoming(true);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_lifecycle_sender(tx);
        request_frame(&mut app, Some(true));
        match update {
            "requested frame" => request_frame(&mut app, Some(false)),
            "sas frame" => {
                app.handle_live_frame(LiveFrame::Verification(VerificationFrame {
                    account_id: Uuid::nil(),
                    kind: VerificationFrameKind::Sas,
                    payload: sas_frame(),
                }));
            }
            _ => {
                app.handle_lifecycle_outcome(resynced(FlowStage::Ready, false))
                    .await;
            }
        }
        assert!(app.verification.is_none(), "{update}");
        assert_eq!(app.mode, Mode::Compose, "{update}");
        assert!(app.status.text(false).contains("another Axon client"));

        press(&mut app, KeyCode::Esc).await;
        while let Ok(Some(outcome)) =
            tokio::time::timeout(Duration::from_millis(300), rx.recv()).await
        {
            assert!(
                matches!(outcome, LifecycleOutcome::VerifyDiscovered { .. }),
                "{update}: nothing may be sent for this request"
            );
        }
    }
}

/// The accept can arrive while its answer gets lost. The flow is then ours.
#[tokio::test]
async fn an_accept_whose_answer_got_lost_goes_on_here() {
    for asks in [false, true] {
        let mut app = app_for_incoming(true);
        request_frame(&mut app, Some(true));
        let flow = app.verification.as_mut().unwrap();
        flow.stage = VerificationStage::Waiting;
        flow.accepted = true;
        flow.tried_accept = true;
        app.handle_lifecycle_outcome(LifecycleOutcome::VerifyAccepted {
            account_id: Uuid::nil(),
            flow_id: "txn1".to_owned(),
            result: Err(VerifyAcceptError::Unsettled {
                error: "HTTP 504: timeout".to_owned(),
                flow: Some(Box::new(FlowDto {
                    needs_accept: Some(asks),
                    ..flow_dto("txn1", CROSS_USER, None)
                })),
            }),
        })
        .await;
        assert_eq!(
            matches!(stage(&app), VerificationStage::Requested { .. }),
            asks
        );
        assert_eq!(app.status.text(false).contains("could not accept"), asks);

        // The user did try, so a late confirmation is about this client.
        app.handle_lifecycle_outcome(resynced(FlowStage::Ready, false))
            .await;
        assert_eq!(stage(&app), &VerificationStage::Waiting);
    }
}

/// Answers every request with `status`.
async fn failing_server(status: u16) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = [0; 4096];
            let _ = stream.read(&mut request).await;
            let body = r#"{"error":{"code":"error","message":"no"}}"#;
            let head = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all((head + body).as_bytes()).await;
        }
    });
    url
}

/// Only the statuses that say so mean that the request is gone.
#[tokio::test]
async fn an_accept_can_be_repeated_after_a_server_error() {
    for (status, ends) in [(404, true), (409, true), (500, false), (503, false)] {
        let mut app = app_for_incoming(true);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_lifecycle_sender(tx);
        app.client = AxonClient::new(failing_server(status).await, None);
        request_frame(&mut app, Some(true));
        pass_key_guard(&mut app);
        press(&mut app, KeyCode::Char('y')).await;
        let outcome = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the accept reports back")
            .unwrap();
        app.handle_lifecycle_outcome(outcome).await;
        let ended = matches!(stage(&app), VerificationStage::Ended(_));
        assert_eq!(ended, ends, "HTTP {status}: {:?}", stage(&app));
        let asks = matches!(stage(&app), VerificationStage::Requested { .. });
        assert_eq!(asks, !ends, "HTTP {status}");
    }
}

#[test]
fn an_older_server_accepts_by_itself() {
    let mut app = app_for_incoming(true);
    request_frame(&mut app, None);
    assert_eq!(stage(&app), &VerificationStage::Waiting);
}

/// Counts the requests that reach a local port.
async fn counting_server() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = count.clone();
    tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    (url, count)
}

#[tokio::test]
async fn hiding_a_request_cancels_it_only_on_an_older_server() {
    for (needs_accept, cancels) in [(Some(true), false), (Some(false), false), (None, true)] {
        let (url, count) = counting_server().await;
        let mut app = app_for_incoming(false);
        app.client = AxonClient::new(url, None);
        app.handle_lifecycle_outcome(LifecycleOutcome::VerifyDiscovered {
            account_id: Uuid::nil(),
            result: Ok(vec![FlowDto {
                needs_accept,
                ..flow_dto("flow1", CROSS_USER, None)
            }]),
        })
        .await;
        assert!(app.verification.is_none());
        tokio::time::sleep(Duration::from_millis(300)).await;
        let sent = count.load(std::sync::atomic::Ordering::SeqCst) > 0;
        assert_eq!(sent, cancels, "needs_accept: {needs_accept:?}");
    }
}

#[tokio::test]
async fn a_discovered_request_asks_too() {
    let mut app = app_for_incoming(true);
    app.handle_lifecycle_outcome(LifecycleOutcome::VerifyDiscovered {
        account_id: Uuid::nil(),
        result: Ok(vec![FlowDto {
            needs_accept: Some(true),
            ..flow_dto("flow1", CROSS_USER, None)
        }]),
    })
    .await;
    assert!(matches!(stage(&app), VerificationStage::Requested { .. }));
}

/// The server answers `needs_accept` until the accept has gone out, and a resync
/// or a frame can arrive before that.
#[tokio::test]
async fn an_accepted_request_does_not_ask_again() {
    let mut app = app_for_incoming(true);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.set_lifecycle_sender(tx);
    request_frame(&mut app, Some(true));
    pass_key_guard(&mut app);
    press(&mut app, KeyCode::Char('y')).await;

    app.handle_lifecycle_outcome(LifecycleOutcome::VerifyResynced {
        account_id: Uuid::nil(),
        flow_id: "txn1".to_owned(),
        result: Ok(FlowDto {
            needs_accept: Some(true),
            ..flow_dto("txn1", CROSS_USER, None)
        }),
    })
    .await;
    assert_eq!(stage(&app), &VerificationStage::Waiting);
    request_frame(&mut app, Some(true));
    assert_eq!(stage(&app), &VerificationStage::Waiting);

    // The accept did not get through after all, so the question is due again.
    let outcome = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("the accept reports back")
        .unwrap();
    app.handle_lifecycle_outcome(outcome).await;
    assert!(matches!(stage(&app), VerificationStage::Requested { .. }));
}

#[tokio::test]
async fn a_request_left_with_esc_does_not_open_again() {
    let mut app = app_for_incoming(true);
    request_frame(&mut app, Some(true));
    pass_key_guard(&mut app);
    press(&mut app, KeyCode::Esc).await;

    // The server delivered it again, or the WebSocket reconnected.
    request_frame(&mut app, Some(true));
    assert!(app.verification.is_none());
    let discovered = |flow_id| LifecycleOutcome::VerifyDiscovered {
        account_id: Uuid::nil(),
        result: Ok(vec![FlowDto {
            needs_accept: Some(true),
            ..flow_dto(flow_id, CROSS_USER, None)
        }]),
    };
    app.handle_lifecycle_outcome(discovered("txn1")).await;
    assert!(app.verification.is_none());

    app.handle_lifecycle_outcome(discovered("next")).await;
    assert!(matches!(stage(&app), VerificationStage::Requested { .. }));
}

/// After a failed accept, a flow that goes on can be another client's.
#[tokio::test]
async fn esc_does_not_cancel_a_flow_that_another_client_may_have_accepted() {
    for (key, cancels) in [(KeyCode::Esc, false), (KeyCode::Char('n'), true)] {
        let mut app = app_for_incoming(true);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_lifecycle_sender(tx);
        request_frame(&mut app, Some(true));
        pass_key_guard(&mut app);
        press(&mut app, KeyCode::Char('y')).await;
        let outcome = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the accept reports back")
            .unwrap();
        app.handle_lifecycle_outcome(outcome).await;
        assert!(matches!(stage(&app), VerificationStage::Requested { .. }));

        request_frame(&mut app, Some(false));
        assert_eq!(stage(&app), &VerificationStage::Waiting);
        press(&mut app, key).await;
        let outcome = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("something follows")
            .unwrap();
        assert_eq!(
            matches!(outcome, LifecycleOutcome::VerifyCancelled { .. }),
            cancels
        );
        assert_eq!(app.verification.is_none(), !cancels);
    }
}

/// The server cancels the flow when it could not send the accept.
#[tokio::test]
async fn a_failed_accept_that_ended_the_flow_says_so() {
    for frame_first in [false, true] {
        let mut app = app_for_incoming(true);
        request_frame(&mut app, Some(true));
        pass_key_guard(&mut app);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        app.set_lifecycle_sender(tx);
        press(&mut app, KeyCode::Char('y')).await;
        if frame_first {
            app.handle_lifecycle_outcome(resynced(FlowStage::Cancelled, false))
                .await;
        }
        app.handle_lifecycle_outcome(LifecycleOutcome::VerifyAccepted {
            account_id: Uuid::nil(),
            flow_id: "txn1".to_owned(),
            result: Err(VerifyAcceptError::Unsettled {
                error: "HTTP 502: upstream".to_owned(),
                flow: Some(Box::new(FlowDto {
                    stage: FlowStage::Cancelled,
                    needs_accept: Some(false),
                    ..flow_dto("txn1", CROSS_USER, None)
                })),
            }),
        })
        .await;
        assert!(matches!(stage(&app), VerificationStage::Ended(_)));
        assert!(app.status.text(false).contains("could not accept"));
    }
}

#[tokio::test]
async fn closing_an_ended_window_looks_for_another_request() {
    let mut app = app_for_incoming(true);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    app.set_lifecycle_sender(tx);
    request_frame(&mut app, Some(true));
    pass_key_guard(&mut app);
    press(&mut app, KeyCode::Char('n')).await;
    press(&mut app, KeyCode::Esc).await;
    assert!(app.verification.is_none());
    let mut looked = false;
    let mut failed_cancel = None;
    while !looked || failed_cancel.is_none() {
        match tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("both requests report back")
            .unwrap()
        {
            LifecycleOutcome::VerifyDiscovered { .. } => looked = true,
            outcome => failed_cancel = Some(outcome),
        }
    }

    // The server can still list the request while the cancel is on its way.
    let discovered = || LifecycleOutcome::VerifyDiscovered {
        account_id: Uuid::nil(),
        result: Ok(vec![FlowDto {
            needs_accept: Some(true),
            ..flow_dto("txn1", CROSS_USER, None)
        }]),
    };
    app.handle_lifecycle_outcome(discovered()).await;
    assert!(app.verification.is_none());

    // The cancel did not get through, so the request may ask again.
    app.handle_lifecycle_outcome(failed_cancel.unwrap()).await;
    app.handle_lifecycle_outcome(discovered()).await;
    assert!(matches!(stage(&app), VerificationStage::Requested { .. }));
}
