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
        if self.keyword_busy {
            self.refuse_keyword_command("a /keyword request is already in progress", &command);
            return;
        }
        // A held result has not been read yet, so show it instead.
        if let Some(outcome) = self.held_keyword_outcome.take() {
            self.restore_keyword_line(&command);
            self.show_keyword_outcome(outcome);
            self.queue_completed_command_response();
            return;
        }
        let account_id = match self.single_account_id("/keyword") {
            Ok(account_id) => account_id,
            Err(message) => {
                self.refuse_keyword_command(message, &command);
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
            let sent = command != KeywordCommand::List;
            // Deliver an outcome even if the request task exits unexpectedly.
            let result = tokio::spawn(async move { run(&client, account_id, &request).await })
                .await
                .unwrap_or_else(|_| {
                    Err(KeywordFailure {
                        error: ApiError::Request("keyword request task stopped".to_owned()),
                        sent,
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

    /// Answer a command that sent nothing, and put it back.
    fn refuse_keyword_command(&mut self, message: impl Into<String>, command: &KeywordCommand) {
        self.status = Status::from(message.into());
        self.restore_keyword_line(command);
        self.queue_completed_command_response();
    }

    /// Show a finished request, or hold it until the entry line can.
    pub(super) fn apply_keyword_outcome(&mut self, outcome: KeywordOutcome) {
        self.keyword_busy = false;
        self.held_keyword_outcome = Some(outcome);
        self.release_held_keyword_outcome();
    }

    /// Show a held result once no prompt owns the entry line. A list also
    /// waits for an empty composer: only there can it open as a popup, and a
    /// popup would swallow what is being typed. Other commands in flight hold
    /// nothing: whichever finishes last is shown last. Called from the
    /// main-loop tick.
    pub(crate) fn release_held_keyword_outcome(&mut self) {
        self.restore_failed_keyword_line();
        if self.prompt_owns_entry_line() {
            return;
        }
        let idle = self.mode == Mode::Compose && self.input.buffer.is_empty();
        let Some(outcome) = self
            .held_keyword_outcome
            .take_if(|outcome| idle || !matches!(outcome.result, Ok(KeywordReply::Listed { .. })))
        else {
            return;
        };
        self.show_keyword_outcome(outcome);
        if idle {
            self.pending_command_response = Some(self.status.text(self.display.debug));
        }
    }

    /// Say what came of a request, and give a failed command back.
    fn show_keyword_outcome(&mut self, outcome: KeywordOutcome) {
        let account = self
            .accounts
            .accounts
            .iter()
            .find(|account| account.account_id == outcome.account_id)
            .map_or("this account", |account| account.user_id.as_str());
        self.status = Status::from(message(&outcome, account));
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
            // Compared as the server does. Padding counts: a keyword listed as
            // " axon " does not match the messages that "axon" does.
            let wanted = keyword.to_lowercase();
            if keywords
                .iter()
                .any(|listed| listed.to_lowercase() == wanted)
            {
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
            // nothing. It can also add one with spaces around it, which the
            // command line cannot hold.
            let wanted = keyword.trim().to_lowercase();
            let spellings: Vec<String> = keywords
                .into_iter()
                .filter(|listed| listed.trim().to_lowercase() == wanted)
                .collect();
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
            format!("no keywords for {account}: this Axon server does not support them yet; update it to use /keyword")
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
            // No answer, from the homeserver or from Axon itself, does not mean
            // the change was refused.
            let unanswered = error.is_gateway_timeout() || matches!(error, ApiError::Request(_));
            if *sent && unanswered {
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
pub(super) fn shown(keyword: &str) -> String {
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
