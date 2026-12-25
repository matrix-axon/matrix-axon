//! `/keyword`: an account's notification keywords (ADR 0145 § 1).
//!
//! Nothing here is cached. Every command reads the account's settings first,
//! so what it shows or changes is current, and there is no copy that a
//! `notification_settings.changed` frame or a reconnect would have to refresh.

use uuid::Uuid;

use crate::api::{ApiError, AxonClient, KeywordChangeRequest, NotificationSettingsDto};
use crate::command::KeywordCommand;

use super::bootstrap::BootstrapOutcome;
use super::{is_bidi_control, App, Mode, Status};

/// A finished `/keyword` request.
#[derive(Debug)]
pub(crate) struct KeywordOutcome {
    account_id: Uuid,
    command: KeywordCommand,
    result: Result<KeywordReply, KeywordFailure>,
}

#[derive(Debug)]
struct KeywordFailure {
    error: ApiError,
    /// A change was sent, so it may have landed all the same.
    sent: bool,
    /// Some spellings of the keyword were removed before this.
    partly_removed: bool,
}

impl KeywordFailure {
    /// The settings could not be read, so nothing was sent.
    fn before_change(error: ApiError) -> Self {
        Self {
            error,
            sent: false,
            partly_removed: false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum KeywordReply {
    Listed {
        keywords: Vec<String>,
        all_disabled: bool,
    },
    Added {
        all_disabled: bool,
    },
    AlreadyPresent,
    Removed,
    NotPresent,
    /// The server predates keywords.
    Unsupported,
}

impl App {
    pub(crate) fn start_keyword_command(&mut self, command: KeywordCommand) {
        // A held result has not been read yet, so it counts as in progress.
        if self.keyword_busy || self.held_keyword_outcome.is_some() {
            self.status = Status::from("a /keyword request is already in progress");
            self.restore_keyword_line(&command);
            return;
        }
        let account_id = match self.single_account_id("/keyword") {
            Ok(account_id) => account_id,
            Err(message) => {
                self.status = Status::from(message);
                self.restore_keyword_line(&command);
                return;
            }
        };
        self.keyword_retry = None;
        self.status = Status::from(match &command {
            KeywordCommand::List => "reading keywords…".to_owned(),
            KeywordCommand::Add(keyword) => format!("adding keyword \"{}\"…", shown(keyword)),
            KeywordCommand::Remove(keyword) => {
                format!("removing keyword \"{}\"…", shown(keyword))
            }
        });
        if self.bootstrap_tx.is_none() {
            return;
        }
        self.keyword_busy = true;
        let client = self.client.clone();
        self.spawn_bootstrap(async move {
            let request = command.clone();
            // Deliver an outcome even if the request task exits unexpectedly.
            let result = tokio::spawn(async move { run(&client, account_id, &request).await })
                .await
                .unwrap_or_else(|_| {
                    Err(KeywordFailure {
                        error: ApiError::Request("keyword request task stopped".to_owned()),
                        sent: true,
                        partly_removed: false,
                    })
                });
            BootstrapOutcome::Keyword(KeywordOutcome {
                account_id,
                command,
                result,
            })
        });
    }

    /// Show a finished request, or hold it until the entry line can.
    pub(super) fn apply_keyword_outcome(&mut self, outcome: KeywordOutcome) {
        self.keyword_busy = false;
        self.held_keyword_outcome = Some(outcome);
        self.release_held_keyword_outcome();
    }

    /// Show a held result once no prompt owns the entry line. A list also
    /// waits for the composer, because only there can it open as a popup. Other
    /// commands in flight hold nothing: whichever finishes last is shown last.
    /// Called from the main-loop tick.
    pub(crate) fn release_held_keyword_outcome(&mut self) {
        self.restore_failed_keyword_line();
        if self.prompt_owns_entry_line() {
            return;
        }
        let composing = self.mode == Mode::Compose;
        let Some(outcome) = self.held_keyword_outcome.take_if(|outcome| {
            composing || !matches!(outcome.result, Ok(KeywordReply::Listed { .. }))
        }) else {
            return;
        };
        let account = self
            .accounts
            .accounts
            .iter()
            .find(|account| account.account_id == outcome.account_id)
            .map_or("this account", |account| account.user_id.as_str());
        let text = message(&outcome, account);
        self.status = Status::from(text.clone());
        if composing {
            self.pending_command_response = Some(text);
        }
        if outcome.result.is_err() {
            self.keyword_retry = Some((outcome.account_id, outcome.command));
            self.restore_failed_keyword_line();
        }
    }

    /// Put a failed command back once the composer is there to take it, unless
    /// Enter would now run it for a different account.
    fn restore_failed_keyword_line(&mut self) {
        if self.mode != Mode::Compose {
            return;
        }
        if let Some((account_id, command)) = self.keyword_retry.take() {
            if self.single_account_id("/keyword") == Ok(account_id) {
                self.restore_keyword_line(&command);
            }
        }
    }

    /// Put the command back so Enter retries it. Text typed since stays.
    fn restore_keyword_line(&mut self, command: &KeywordCommand) {
        if self.mode != Mode::Compose || !self.input.buffer.is_empty() {
            return;
        }
        self.input.buffer = match command {
            KeywordCommand::List => return,
            KeywordCommand::Add(keyword) => format!("/keyword add {keyword}"),
            KeywordCommand::Remove(keyword) => format!("/keyword remove {keyword}"),
        };
        self.move_cursor_to_end();
    }
}

async fn run(
    client: &AxonClient,
    account_id: Uuid,
    command: &KeywordCommand,
) -> Result<KeywordReply, KeywordFailure> {
    let NotificationSettingsDto {
        keywords,
        all_disabled,
    } = client
        .notification_settings(account_id)
        .await
        .map_err(KeywordFailure::before_change)?;
    let Some(keywords) = keywords else {
        return Ok(KeywordReply::Unsupported);
    };
    match command {
        KeywordCommand::List => Ok(KeywordReply::Listed {
            keywords,
            all_disabled,
        }),
        KeywordCommand::Add(keyword) => {
            if listed(&keywords, keyword).next().is_some() {
                return Ok(KeywordReply::AlreadyPresent);
            }
            let change = KeywordChangeRequest::AddKeyword(keyword.clone());
            let settings = client
                .change_keyword(account_id, &change)
                .await
                .map_err(|error| KeywordFailure {
                    error,
                    sent: true,
                    partly_removed: false,
                })?;
            Ok(KeywordReply::Added {
                all_disabled: settings.all_disabled,
            })
        }
        KeywordCommand::Remove(keyword) => {
            // Another client can add spellings that differ only in case. They
            // match the same messages, so removing one alone would change
            // nothing.
            let spellings: Vec<String> = listed(&keywords, keyword).cloned().collect();
            if spellings.is_empty() {
                return Ok(KeywordReply::NotPresent);
            }
            for (removed, spelling) in spellings.into_iter().enumerate() {
                let change = KeywordChangeRequest::RemoveKeyword(spelling);
                client
                    .change_keyword(account_id, &change)
                    .await
                    .map_err(|error| KeywordFailure {
                        error,
                        sent: true,
                        partly_removed: removed > 0,
                    })?;
            }
            Ok(KeywordReply::Removed)
        }
    }
}

/// The listed keywords that match what `keyword` matches. Push rules ignore
/// case, and the command line cannot hold surrounding whitespace.
fn listed<'a>(keywords: &'a [String], keyword: &str) -> impl Iterator<Item = &'a String> {
    let wanted = keyword.trim().to_lowercase();
    keywords
        .iter()
        .filter(move |listed| listed.trim().to_lowercase() == wanted)
}

fn message(outcome: &KeywordOutcome, account: &str) -> String {
    const ALL_OFF: &str = "Notifications are all off for this account, so none notify now.";
    let keyword = match &outcome.command {
        KeywordCommand::List => String::new(),
        KeywordCommand::Add(keyword) | KeywordCommand::Remove(keyword) => shown(keyword),
    };
    match &outcome.result {
        Ok(KeywordReply::Listed { keywords, .. }) if keywords.is_empty() => {
            format!("{account} has no keywords; /keyword add <keyword> adds one")
        }
        Ok(KeywordReply::Listed {
            keywords,
            all_disabled,
        }) => {
            let mut text = format!("Keywords for {account}:");
            for keyword in keywords {
                text.push_str("\n  ");
                text.push_str(&shown(keyword));
            }
            if *all_disabled {
                text.push('\n');
                text.push_str(ALL_OFF);
            }
            text
        }
        Ok(KeywordReply::Added { all_disabled }) => {
            let mut text = format!("added keyword \"{keyword}\" for {account}");
            if *all_disabled {
                text.push_str(". ");
                text.push_str(ALL_OFF);
            }
            text
        }
        Ok(KeywordReply::AlreadyPresent) => {
            format!("\"{keyword}\" is already a keyword for {account}")
        }
        Ok(KeywordReply::Removed) => format!("removed keyword \"{keyword}\" for {account}"),
        Ok(KeywordReply::NotPresent) => format!("\"{keyword}\" is not a keyword for {account}"),
        Ok(KeywordReply::Unsupported) => {
            "this Axon server does not support keywords yet; update it to use /keyword".to_owned()
        }
        Err(KeywordFailure {
            error,
            sent,
            partly_removed,
        }) => {
            let what = match outcome.command {
                KeywordCommand::List => format!("keyword list failed for {account}"),
                KeywordCommand::Add(_) => {
                    format!("adding keyword \"{keyword}\" failed for {account}")
                }
                KeywordCommand::Remove(_) => {
                    format!("removing keyword \"{keyword}\" failed for {account}")
                }
            };
            let mut notes = Vec::new();
            if *partly_removed {
                notes.push("some of its spellings were removed");
            }
            if *sent && error.is_gateway_timeout() {
                notes.push("it may still take effect");
            }
            if !notes.is_empty() {
                notes.push("/keyword shows the current list");
            }
            let notes: String = notes.iter().map(|note| format!("; {note}")).collect();
            format!("{what}: {error}{notes}")
        }
    }
}

/// Another client chose the text, so keep it from moving the cursor or
/// reordering the line it is drawn on.
fn shown(keyword: &str) -> String {
    keyword
        .chars()
        .map(|ch| {
            if ch.is_control() || is_bidi_control(ch) {
                char::REPLACEMENT_CHARACTER
            } else {
                ch
            }
        })
        .collect()
}
