//! `/keyword` against a stand-in server that records each request's method and
//! body: what is sent, what the entry line says, and what a failure restores.

use std::sync::{Arc, Mutex};

use super::support::*;
use crate::app::bootstrap::BootstrapOutcome;
use crate::app::*;
use crate::command::parse;

const ALICE: &str = "@alice:example.com";

type Requests = Arc<Mutex<Vec<(String, serde_json::Value)>>>;

/// Answer each request in turn with a status and body, on one connection each.
/// Status 0 closes the connection without an answer.
async fn serve(responses: Vec<(u16, serde_json::Value)>, requests: Requests) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for (status, body) in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let (method, sent) = loop {
                let mut buffer = [0_u8; 1024];
                let read = socket.read(&mut buffer).await.unwrap();
                assert!(read > 0, "request ended early");
                bytes.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&bytes).into_owned();
                let Some((head, sent)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                assert!(head.contains("/notification-settings "), "{head}");
                let length = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .and_then(|length| length.parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if sent.len() >= length {
                    let method = head.split(' ').next().unwrap().to_owned();
                    break (method, serde_json::from_str(sent).unwrap_or_default());
                }
            };
            requests.lock().unwrap().push((method, sent));
            if status == 0 {
                continue;
            }
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status} Test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len(),
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    format!("http://{address}")
}

fn settings(keywords: &[&str], all_disabled: bool) -> (u16, serde_json::Value) {
    (
        200,
        serde_json::json!({ "data": {
            "defaults": {}, "all_disabled": all_disabled, "keywords": keywords
        } }),
    )
}

fn refused(status: u16, message: &str) -> (u16, serde_json::Value) {
    (
        status,
        serde_json::json!({ "error": { "code": "refused", "message": message } }),
    )
}

struct Harness {
    app: App,
    outcomes: tokio::sync::mpsc::UnboundedReceiver<BootstrapOutcome>,
    requests: Requests,
}

impl Harness {
    async fn new(responses: Vec<(u16, serde_json::Value)>) -> Self {
        let requests = Requests::default();
        let base_url = serve(responses, requests.clone()).await;
        let mut app = App::new(
            AxonClient::new(base_url, None),
            None,
            TuiConfig::test_default(),
            Picker::halfblocks(),
        );
        app.show_input_help = false;
        app.set_accounts(vec![account(ALICE, AccountState::Active)]);
        let (tx, outcomes) = tokio::sync::mpsc::unbounded_channel();
        app.set_bootstrap_sender(tx);
        Self {
            app,
            outcomes,
            requests,
        }
    }

    /// Run `line` to its end and return the entry line's text.
    async fn run(&mut self, line: &str) -> String {
        self.app.handle_command(parse(line)).await;
        assert!(self.app.keyword_busy, "{}", self.app.status.text(false));
        self.finish().await;
        self.app.status.text(false)
    }

    async fn finish(&mut self) {
        let outcome = self.outcomes.recv().await.unwrap();
        self.app.handle_bootstrap_outcome(outcome).await;
        assert!(!self.app.keyword_busy);
    }

    fn sent(&self) -> Vec<serde_json::Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "PUT")
            .map(|(_, body)| body.clone())
            .collect()
    }
}

#[tokio::test]
async fn bare_keyword_lists_them() {
    let mut harness = Harness::new(vec![settings(&["axon", "a\u{1b}b"], false)]).await;
    let text = harness.run("/keyword").await;
    assert_eq!(text, format!("Keywords for {ALICE}:\n  axon\n  a\u{fffd}b"));
    // Queued for the check that moves a long response to a popup.
    assert_eq!(
        harness.app.pending_command_response.as_deref(),
        Some(text.as_str())
    );

    let mut harness = Harness::new(vec![settings(&[], false)]).await;
    assert!(harness.run("/keyword").await.contains("has no keywords"));

    let mut harness = Harness::new(vec![settings(&["axon"], true)]).await;
    assert!(harness.run("/keyword").await.contains("all off"));
}

#[tokio::test]
async fn add_sends_one_keyword_unless_it_is_there_in_any_case() {
    let mut harness = Harness::new(vec![
        settings(&["Axon"], false),
        settings(&["Axon", "release notes"], false),
        settings(&["Axon", "release notes"], false),
    ])
    .await;
    assert_eq!(
        harness.run("/keyword add release notes").await,
        format!("added keyword \"release notes\" for {ALICE}")
    );
    assert_eq!(
        harness.run("/keyword add axon").await,
        format!("\"axon\" is already a keyword for {ALICE}")
    );
    assert_eq!(
        harness.sent(),
        [serde_json::json!({ "add_keyword": "release notes" })]
    );
}

/// The server removes only the exact spelling it lists, so the command finds
/// it, along with any other spelling that would go on matching.
#[tokio::test]
async fn remove_sends_the_spellings_the_server_lists() {
    let mut harness = Harness::new(vec![
        settings(&["AXON", "Axon", "other"], false),
        settings(&["Axon", "other"], false),
        settings(&["other"], false),
        settings(&["other"], false),
    ])
    .await;
    assert_eq!(
        harness.run("/keyword remove axon").await,
        format!("removed keyword \"axon\" for {ALICE}")
    );
    assert_eq!(
        harness.sent(),
        [
            serde_json::json!({ "remove_keyword": "AXON" }),
            serde_json::json!({ "remove_keyword": "Axon" }),
        ]
    );
    assert_eq!(
        harness.run("/keyword remove axon").await,
        format!("\"axon\" is not a keyword for {ALICE}")
    );
    assert_eq!(harness.sent().len(), 2);
}

#[tokio::test]
async fn an_older_server_is_named_and_sent_no_change() {
    let old = (
        200,
        serde_json::json!({ "data": { "defaults": {}, "all_disabled": false } }),
    );
    let mut harness = Harness::new(vec![old]).await;
    let text = harness.run("/keyword add axon").await;
    assert!(text.contains("does not support them yet"), "{text}");
    assert!(text.contains(ALICE), "{text}");
    assert!(harness.sent().is_empty());
}

#[tokio::test]
async fn a_failed_change_goes_back_to_an_empty_composer_only() {
    let mut harness = Harness::new(vec![
        settings(&[], false),
        refused(400, "a keyword cannot start with a period"),
        settings(&[], false),
        refused(504, "timed out"),
    ])
    .await;
    let text = harness.run("/keyword add .net").await;
    assert!(text.contains("cannot start with a period"), "{text}");
    assert!(!text.contains("may still take effect"), "{text}");
    assert_eq!(harness.app.input.buffer, "/keyword add .net");

    harness.app.input.buffer.clear();
    harness.app.handle_command(parse("/keyword add axon")).await;
    harness.app.input.buffer = "a draft".to_owned();
    harness.finish().await;
    let text = harness.app.status.text(false);
    assert!(text.contains("may still take effect"), "{text}");
    assert!(text.contains("\"axon\""), "{text}");
    assert_eq!(harness.app.input.buffer, "a draft");
}

#[tokio::test]
async fn a_result_waits_for_a_prompt_to_end() {
    let mut harness = Harness::new(vec![settings(&["axon"], false)]).await;
    harness.app.handle_command(parse("/keyword")).await;
    harness.app.mode = Mode::LoginUsername;
    harness.app.status = Status::from("Matrix ID:");
    harness.finish().await;
    harness.app.release_held_keyword_outcome();
    assert_eq!(harness.app.status.text(false), "Matrix ID:");

    harness.app.mode = Mode::Compose;
    harness.app.release_held_keyword_outcome();
    assert!(harness.app.status.text(false).starts_with("Keywords for "));
}

/// Another command in flight neither holds a result nor lets a held one
/// replace what that command says when it ends.
#[tokio::test]
async fn a_result_is_shown_during_another_command() {
    let mut harness = Harness::new(vec![
        settings(&[], false),
        refused(400, "a keyword cannot start with a period"),
    ])
    .await;
    harness.app.media_send_busy = true;
    let text = harness.run("/keyword add .net").await;
    assert!(text.contains("cannot start with a period"), "{text}");
    assert_eq!(harness.app.input.buffer, "/keyword add .net");
    assert_eq!(harness.app.pending_command_response, Some(text));

    harness.app.media_send_busy = false;
    harness.app.status = Status::from("send failed: too large");
    harness.app.release_held_keyword_outcome();
    assert_eq!(harness.app.status.text(false), "send failed: too large");
}

#[tokio::test]
async fn a_request_in_flight_does_not_hold_up_other_commands() {
    let mut harness = Harness::new(vec![settings(&[], false)]).await;
    harness.app.handle_command(parse("/keyword")).await;
    assert!(harness.app.keyword_busy);
    assert!(!harness.app.is_mid_command());
    assert_eq!(harness.app.pending_command_response, None);
}

/// Running `/keyword` again must not drop a result nobody has read.
#[tokio::test]
async fn a_held_result_is_not_dropped_by_the_next_command() {
    let mut harness = Harness::new(vec![
        settings(&[], false),
        refused(400, "a keyword cannot start with a period"),
    ])
    .await;
    harness.app.handle_command(parse("/keyword add .net")).await;
    harness.app.mode = Mode::LoginUsername;
    harness.finish().await;
    harness.app.mode = Mode::Compose;
    harness.app.handle_command(parse("/keyword")).await;
    assert!(!harness.app.keyword_busy);

    harness.app.release_held_keyword_outcome();
    let text = harness.app.status.text(false);
    assert!(text.contains("cannot start with a period"), "{text}");
    assert_eq!(harness.app.input.buffer, "/keyword add .net");
}

/// A list opens as a popup, which only the composer can show.
#[tokio::test]
async fn a_list_waits_for_the_composer() {
    let mut harness = Harness::new(vec![settings(&["axon"], false)]).await;
    harness.app.handle_command(parse("/keyword")).await;
    harness.app.mode = Mode::RoomList;
    harness.finish().await;
    assert_eq!(harness.app.status.text(false), "reading keywords…");

    harness.app.mode = Mode::Compose;
    harness.app.release_held_keyword_outcome();
    let text = harness.app.status.text(false);
    assert!(text.starts_with("Keywords for "), "{text}");
    assert_eq!(harness.app.pending_command_response, Some(text));
}

/// A popup takes the keys, so nothing opens one while a draft is being typed.
#[tokio::test]
async fn a_result_opens_no_popup_over_a_draft() {
    let mut harness = Harness::new(vec![
        settings(&["axon"], false),
        settings(&[], false),
        refused(400, "no"),
    ])
    .await;
    harness.app.handle_command(parse("/keyword")).await;
    harness.app.input.buffer = "a draft".to_owned();
    harness.finish().await;
    assert_eq!(harness.app.status.text(false), "reading keywords…");
    assert_eq!(harness.app.pending_command_response, None);

    // The next command shows the list that nobody has read, and is kept.
    harness.app.input.buffer.clear();
    harness.app.handle_command(parse("/keyword add axon")).await;
    let text = harness.app.status.text(false);
    assert!(text.starts_with("Keywords for "), "{text}");
    assert_eq!(harness.app.pending_command_response, Some(text));
    assert_eq!(harness.app.input.buffer, "/keyword add axon");
    assert!(!harness.app.keyword_busy);

    harness.app.input.buffer.clear();
    harness.app.handle_command(parse("/keyword add axon")).await;
    harness.app.input.buffer = "a draft".to_owned();
    harness.finish().await;
    let text = harness.app.status.text(false);
    assert!(text.contains("failed"), "{text}");
    assert_eq!(harness.app.pending_command_response, None);
    assert_eq!(harness.app.input.buffer, "a draft");
}

/// A failure is reported at once, and the command goes back when the composer
/// is in use again.
#[tokio::test]
async fn a_failure_outside_the_composer_is_shown_and_then_restored() {
    let mut harness = Harness::new(vec![settings(&[], false), refused(400, "no")]).await;
    harness.app.handle_command(parse("/keyword add axon")).await;
    harness.app.mode = Mode::RoomList;
    harness.finish().await;
    let text = harness.app.status.text(false);
    assert!(text.contains("failed"), "{text}");
    assert_eq!(harness.app.input.buffer, "");

    harness.app.mode = Mode::Compose;
    harness.app.release_held_keyword_outcome();
    assert_eq!(harness.app.input.buffer, "/keyword add axon");
}

/// Enter must not repeat a change on whichever account is selected by then.
#[tokio::test]
async fn a_failed_change_is_not_offered_for_another_account() {
    let alice = account(ALICE, AccountState::Active);
    let bob = account_with_id(Uuid::from_u128(2), "@bob:example.com", AccountState::Active);
    let mut harness = Harness::new(vec![
        settings(&[], false),
        refused(400, "no"),
        settings(&[], false),
        refused(400, "no"),
    ])
    .await;
    harness.app.set_accounts(vec![alice, bob]);
    for (selected_later, restored) in [(1, ""), (0, "/keyword add axon")] {
        harness.app.accounts.selected = AccountSelection::Account(0);
        harness.app.handle_command(parse("/keyword add axon")).await;
        assert!(
            harness.app.keyword_busy,
            "{}",
            harness.app.status.text(false)
        );
        harness.app.accounts.selected = AccountSelection::Account(selected_later);
        harness.finish().await;
        let text = harness.app.status.text(false);
        assert!(text.contains(ALICE), "{text}");
        assert_eq!(harness.app.input.buffer, restored);
    }
}

#[tokio::test]
async fn a_timeout_before_the_change_does_not_say_it_may_land() {
    let mut harness = Harness::new(vec![refused(504, "timed out")]).await;
    let text = harness.run("/keyword add axon").await;
    assert!(text.contains("timed out"), "{text}");
    assert!(!text.contains("may still take effect"), "{text}");
    assert!(harness.sent().is_empty());
}

/// The stand-in server takes the change and then closes the connection.
#[tokio::test]
async fn a_change_that_gets_no_answer_may_have_landed() {
    let mut harness = Harness::new(vec![settings(&[], false), (0, serde_json::json!({}))]).await;
    let text = harness.run("/keyword add axon").await;
    assert!(text.contains("may still take effect"), "{text}");
    assert_eq!(harness.sent().len(), 1);

    let mut harness = Harness::new(vec![(0, serde_json::json!({}))]).await;
    let text = harness.run("/keyword").await;
    assert!(text.contains("keyword list failed"), "{text}");
    assert!(!text.contains("may still take effect"), "{text}");
}

/// The padded pattern does not match what the plain one does, but `remove`
/// cannot be given the padding, so it takes both.
#[tokio::test]
async fn padding_counts_for_add_and_not_for_remove() {
    let mut harness = Harness::new(vec![
        settings(&[" axon "], false),
        settings(&[" axon ", "axon"], false),
        settings(&[" axon "], false),
        settings(&[], false),
    ])
    .await;
    let text = harness.run("/keyword add axon").await;
    assert!(text.starts_with("added keyword"), "{text}");
    let text = harness.run("/keyword remove axon").await;
    assert!(text.starts_with("removed keyword"), "{text}");
    assert_eq!(
        harness.sent(),
        [
            serde_json::json!({ "add_keyword": "axon" }),
            serde_json::json!({ "remove_keyword": " axon " }),
        ]
    );
}

#[tokio::test]
async fn a_removal_that_stops_partway_says_so() {
    let mut harness = Harness::new(vec![
        settings(&["AXON", "Axon"], false),
        settings(&["Axon"], false),
        refused(502, "no"),
    ])
    .await;
    let text = harness.run("/keyword remove axon").await;
    assert!(
        text.contains("some of its spellings were removed"),
        "{text}"
    );

    let mut harness =
        Harness::new(vec![settings(&["AXON", "Axon"], false), refused(502, "no")]).await;
    let text = harness.run("/keyword remove axon").await;
    assert!(!text.contains("spellings"), "{text}");
}

#[tokio::test]
async fn a_second_request_waits_and_keeps_its_text() {
    let mut harness = Harness::new(vec![settings(&[], false)]).await;
    harness.app.handle_command(parse("/keyword")).await;
    harness.app.handle_command(parse("/keyword add axon")).await;
    let text = harness.app.status.text(false);
    assert!(text.contains("already in progress"), "{text}");
    assert_eq!(harness.app.pending_command_response, Some(text));
    assert_eq!(harness.app.input.buffer, "/keyword add axon");
}

#[tokio::test]
async fn several_accounts_need_a_choice() {
    let mut harness = Harness::new(Vec::new()).await;
    harness.app.set_accounts(vec![
        account(ALICE, AccountState::Active),
        account_with_id(Uuid::from_u128(2), "@bob:example.com", AccountState::Active),
    ]);
    harness.app.handle_command(parse("/keyword add axon")).await;
    let text = harness.app.status.text(false);
    assert_eq!(
        text,
        "choose an account with /account before using /keyword"
    );
    // Too long for a narrow entry line, so it can open as a popup.
    assert_eq!(harness.app.pending_command_response, Some(text));
    assert_eq!(harness.app.input.buffer, "/keyword add axon");
    assert!(!harness.app.keyword_busy);
}

#[test]
fn tab_completes_the_verbs_and_leaves_a_keyword_alone() {
    let mut app = app_with_rooms(Vec::new());
    for (typed, completed) in [
        ("/keyword", "/keyword add "),
        ("/keyword add ", "/keyword remove "),
        ("/keyword remove ", "/keyword add "),
        ("/keyword re", "/keyword remove "),
        // Typed in full, a verb only gets its space.
        ("/keyword add", "/keyword add "),
        ("/keyword remove", "/keyword remove "),
        ("/keyword add axon", "/keyword add axon"),
    ] {
        app.input.buffer = typed.to_owned();
        app.complete_input();
        assert_eq!(app.input.buffer, completed, "{typed}");
    }
    app.input.buffer = "/keyword".to_owned();
    app.complete_input_reverse();
    assert_eq!(app.input.buffer, "/keyword remove ");
}
