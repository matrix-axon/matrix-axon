//! S1 TUI smoke scenarios.
//!
//! Each spawns the real `axon-tui` against a fresh in-process stub, asserts on
//! the rendered screen and the stub's request journal, and tears the process
//! down. Assertions read the parsed terminal screen; exit assertions also
//! require the alternate-screen leave sequence so a clean process exit cannot
//! hide a terminal-restoration regression.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context};

use crate::runner::{Ctx, ScenarioOutcome};
use crate::stub::{JournalEntry, Stub, StubState};
use axon_smoke_tui::pty::PtyDriver;

/// `launch_and_quit`: first paint renders the room, message, and input panes,
/// then `/quit` exits cleanly with the terminal restored.
pub async fn launch_and_quit(ctx: &Ctx) -> ScenarioOutcome {
    let stub = match Stub::start(&ctx.run_id).await {
        Ok(stub) => stub,
        Err(err) => return failed_before_spawn(err),
    };
    let mut driver = match ctx.spawn_tui("launch_and_quit", &stub.base_url()) {
        Ok(driver) => driver,
        Err(err) => {
            stub.stop().await;
            return failed_before_spawn(err);
        }
    };

    let result = (|| {
        wait_first_paint(&mut driver, &stub.state, ctx.timeout)?;
        if !driver.saw_alt_screen_enter() {
            bail!("TUI never entered the alternate screen");
        }
        driver.type_text("/quit")?;
        driver.press_enter()?;
        require_clean_exit(&mut driver, ctx.timeout)
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    stub.stop().await;
    outcome
}

/// `ctrl_c_exit`: the configured Ctrl-C shortcut exits cleanly.
pub async fn ctrl_c_exit(ctx: &Ctx) -> ScenarioOutcome {
    let stub = match Stub::start(&ctx.run_id).await {
        Ok(stub) => stub,
        Err(err) => return failed_before_spawn(err),
    };
    let mut driver = match ctx.spawn_tui("ctrl_c_exit", &stub.base_url()) {
        Ok(driver) => driver,
        Err(err) => {
            stub.stop().await;
            return failed_before_spawn(err);
        }
    };

    let result = (|| {
        wait_first_paint(&mut driver, &stub.state, ctx.timeout)?;
        driver.press_ctrl_c()?;
        require_clean_exit(&mut driver, ctx.timeout)
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    stub.stop().await;
    outcome
}

/// `send_round_trip`: a run-marked message is submitted via keystrokes, the
/// stub's journal records the send, and the WebSocket echo renders in the room.
pub async fn send_round_trip(ctx: &Ctx) -> ScenarioOutcome {
    let stub = match Stub::start(&ctx.run_id).await {
        Ok(stub) => stub,
        Err(err) => return failed_before_spawn(err),
    };
    let mut driver = match ctx.spawn_tui("send_round_trip", &stub.base_url()) {
        Ok(driver) => driver,
        Err(err) => {
            stub.stop().await;
            return failed_before_spawn(err);
        }
    };

    // Use the first 8 chars of the UUID (32-bit isolation). The full run_id
    // would make the marker 46 chars which wraps across rows in the message
    // pane, breaking the screen.contains() check (vt100 splits at column edges).
    let marker = format!("roundtrip-{}", &ctx.run_id[..8]);
    let result = (|| {
        wait_first_paint(&mut driver, &stub.state, ctx.timeout)?;
        // Connect-before-trigger: `/v1/ws` is a live tail with no replay, so
        // wait for the TUI's WS upgrade before sending.
        wait_for_journal(&stub.state, ctx.timeout, "GET /v1/ws", |entries| {
            entries
                .iter()
                .any(|e| e.method == "GET" && e.path == "/v1/ws")
        })?;

        driver.type_text(&marker)?;
        driver.press_enter()?;

        // The journal must record the send with our exact body.
        wait_for_journal(&stub.state, ctx.timeout, "the send request", |entries| {
            entries.iter().any(|e| is_send_of(e, &marker))
        })?;

        // The WS echo of that send must render in the open room.
        driver.wait_for_screen("the echoed message to render", ctx.timeout, |screen| {
            screen.contains(&marker)
        })?;
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    driver.terminate();
    drop(driver);
    stub.stop().await;
    outcome
}

/// Wait until the stub profile has actually painted: room list, input line,
/// **and** the seeded timeline.
///
/// The timeline assertion is the important one. Without it, first paint was
/// satisfied by the chrome alone, so a page the TUI rejected wholesale looked
/// identical to a page it rendered — which is how #190 hid: the stub's
/// `EventDto` was missing `arrival_order`, every timeline response failed to
/// deserialize, and *every* stub scenario ran against an empty message pane
/// without noticing. Only the one scenario that needed a request made on the
/// success path went red, and it reported a missing `/threads` rather than the
/// empty timeline that caused it.
///
/// Every stub scenario is seeded with the "smoke seed" message by
/// `get_timeline`, so this holds for all of them.
fn wait_first_paint(
    driver: &mut PtyDriver,
    state: &StubState,
    timeout: Duration,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    wait_for_room_and_input_until(driver, &state.room_name, deadline)?;
    driver.wait_for_screen_or_exit(
        "the seeded timeline to render",
        deadline.saturating_duration_since(Instant::now()),
        |screen| screen.contains("smoke seed"),
    )?;
    Ok(())
}

fn wait_for_room_and_input(
    driver: &mut PtyDriver,
    room_name: &str,
    timeout: Duration,
) -> anyhow::Result<()> {
    wait_for_room_and_input_until(driver, room_name, Instant::now() + timeout)
}

fn wait_for_room_and_input_until(
    driver: &mut PtyDriver,
    room_name: &str,
    deadline: Instant,
) -> anyhow::Result<()> {
    let room_name = room_name.to_owned();
    driver.wait_for_screen_or_exit(
        "the room list to render",
        deadline.saturating_duration_since(Instant::now()),
        move |screen| screen.contains("Rooms") && screen.contains(&room_name),
    )?;
    // Anchor to the bottom section of the screen where the input box lives,
    // not the entire screen — the room-list selection marker "> " renders at
    // the top and would satisfy screen.contains('>') immediately.
    driver.wait_for_screen_or_exit(
        "the input line to render",
        deadline.saturating_duration_since(Instant::now()),
        |screen| screen.lines().rev().take(5).any(|l| l.contains('>')),
    )?;
    // The room list and the input line both render while startup is still
    // fetching (`Rooms — loading read state…`). The first timeline load lands
    // at the end of startup and resets the view, so a command sent before then
    // is overwritten: a `/jump` is undone, a selection reverts to the launch
    // room. Wait for the stage label to leave the rooms title.
    driver.wait_for_screen_or_exit(
        "startup to finish",
        deadline.saturating_duration_since(Instant::now()),
        rooms_title_settled,
    )?;
    Ok(())
}

/// Require a zero-status exit within the deadline, with the alternate screen
/// left (terminal restored). A forced kill here would be a failure, not success.
fn require_clean_exit(driver: &mut PtyDriver, timeout: Duration) -> anyhow::Result<()> {
    let status = driver.wait_for_exit(timeout)?;
    if !status.success() {
        bail!("TUI exited with failure status: {status:?}");
    }
    // The leave sequence is emitted during teardown; give the reader thread up
    // to the full scenario timeout to drain the final bytes after exit.
    let deadline = Instant::now() + timeout;
    while !driver.saw_alt_screen_leave() {
        if Instant::now() >= deadline {
            bail!("TUI exited without leaving the alternate screen (terminal not restored)");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Poll the stub journal until `predicate` holds.
fn wait_for_journal<F>(
    state: &StubState,
    timeout: Duration,
    what: &str,
    predicate: F,
) -> anyhow::Result<()>
where
    F: Fn(&[JournalEntry]) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if predicate(&state.journal()) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            // Name what *did* arrive. Without it the message says only which
            // request never came, which cannot distinguish "the TUI asked and
            // the stub rejected it" from "the TUI never got far enough to ask"
            // — two failures with completely different causes.
            let seen = state.journal();
            let served = if seen.is_empty() {
                "nothing at all".to_owned()
            } else {
                seen.iter()
                    .map(|e| format!("{} {}", e.method, e.path))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(anyhow!(
                "timed out after {timeout:?} waiting for {what}; stub served: {served}"
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether `entry` is a message send carrying exactly `marker` as its body.
fn is_send_of(entry: &JournalEntry, marker: &str) -> bool {
    entry.method == "POST"
        && entry.path.ends_with("/send")
        && entry
            .body
            .as_ref()
            .and_then(|b| b.get("body"))
            .and_then(|b| b.as_str())
            == Some(marker)
}

/// `border_integrity`: seeds messages containing East-Asian Ambiguous chars
/// (`·` U+00B7, `■` U+25A0) and asserts that no text overflows into the
/// rightmost column of the terminal after first paint.
pub async fn border_integrity(ctx: &Ctx) -> ScenarioOutcome {
    let seed_body = "border · test ■ East Asian Ambiguous chars · should · not ■ overflow · the · right ■ border · column ■ in · a ■ terminal".to_owned();
    let stub = match Stub::start_with_seeds(&ctx.run_id, vec![seed_body]).await {
        Ok(stub) => stub,
        Err(err) => return failed_before_spawn(err),
    };
    let mut driver = match ctx.spawn_tui("border_integrity", &stub.base_url()) {
        Ok(driver) => driver,
        Err(err) => {
            stub.stop().await;
            return failed_before_spawn(err);
        }
    };

    let result = (|| {
        wait_first_paint(&mut driver, &stub.state, ctx.timeout)?;

        let rightmost = crate::runner::COLS - 1;
        let col = driver.col_chars(rightmost);

        const PERMITTED: &[&str] = &[
            "│", "─", "┌", "┐", "└", "┘", "║", "═", "╔", "╗", "╚", "╝", " ", "",
        ];
        let overflows: Vec<(u16, String)> = col
            .into_iter()
            .filter(|(_, ch)| !PERMITTED.contains(&ch.as_str()))
            .collect();

        if !overflows.is_empty() {
            let detail: String = overflows
                .iter()
                .map(|(row, ch)| format!("  row {row}: {:?}", ch))
                .collect::<Vec<_>>()
                .join("\n");
            bail!(
                "text overflowed into rightmost column (col {rightmost}):\n{detail}\n--- screen ---\n{}",
                driver.screen_text()
            );
        }

        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    stub.stop().await;
    outcome
}

/// `scroll_pin_on_relation_refresh`: verifies that when `apply_relation_outcome`
/// fires (triggered by the `GET .../threads` response), the viewport does not
/// advance after the initial tail position has been materialized.
///
/// Root cause of the regression this guards: after the first draw, the app
/// stores a concrete scroll offset instead of the initial `usize::MAX`
/// follow-tail sentinel. Adding a thread badge inflates `total_lines` and
/// therefore `max_scroll`; a later draw must clamp the stored offset, not snap
/// to the new bottom. Otherwise content near the old viewport boundary scrolls
/// off the top.
///
/// Assertion strategy: seed 30 extra messages so that the message area
/// overflows. The stub returns API pages newest-first (`seed`, then
/// `filler-00` ... `filler-29`), and the TUI reverses them before rendering, so
/// the 30x100 tail viewport contains `filler-11` through `filler-00` plus the
/// seed message. The thread badge on the seed message adds one line at the
/// bottom; without the pin, the viewport advances and `filler-11` scrolls off.
pub async fn scroll_pin_on_relation_refresh(ctx: &Ctx) -> ScenarioOutcome {
    let extras: Vec<String> = (0..30_u32).map(|i| format!("filler-{i:02}")).collect();
    let seed_id = format!("$seed-{}", ctx.run_id);
    let stub =
        match Stub::start_with_seeds_and_threads(&ctx.run_id, extras, vec![(seed_id, 3)]).await {
            Ok(stub) => stub,
            Err(err) => return failed_before_spawn(err),
        };
    let mut driver = match ctx.spawn_tui("scroll_pin_on_relation_refresh", &stub.base_url()) {
        Ok(driver) => driver,
        Err(err) => {
            stub.stop().await;
            return failed_before_spawn(err);
        }
    };

    let result = (|| {
        wait_first_paint(&mut driver, &stub.state, ctx.timeout)?;

        // The TUI calls spawn_relations_refresh after loading the timeline;
        // wait for that GET to land in the journal.
        wait_for_journal(&stub.state, ctx.timeout, "GET .../threads", |entries| {
            entries
                .iter()
                .any(|e| e.method == "GET" && e.path.ends_with("/threads"))
        })?;

        // Allow one render cycle for apply_relation_outcome to be processed.
        std::thread::sleep(Duration::from_millis(200));

        // The top message in the materialized tail viewport must remain
        // visible after the relation badge grows the seed message.
        driver.wait_for_screen(
            "filler-11 visible after relation refresh",
            ctx.timeout,
            |screen| screen.contains("filler-11"),
        )?;

        // The bottom of the original tail should still be visible too; this
        // keeps the assertion from passing on a jump to an unrelated viewport.
        driver.wait_for_screen(
            "filler-00 visible after relation refresh",
            ctx.timeout,
            |screen| screen.contains("filler-00"),
        )?;

        // The seed is newest in the API page and remains the tail anchor.
        driver.wait_for_screen(
            "seed message visible after relation refresh",
            ctx.timeout,
            |screen| screen.contains("smoke seed"),
        )?;

        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    stub.stop().await;
    outcome
}

/// `room_sort_filter_surface`: against the single-room stub, exercises the
/// sort/filter command + key-chord surface (ADR 0042). Asserts on the durable
/// room-panel state and on the live name-filter input, neither of which depend
/// on having multiple rooms.
pub async fn room_sort_filter_surface(ctx: &Ctx) -> ScenarioOutcome {
    let stub = match Stub::start(&ctx.run_id).await {
        Ok(stub) => stub,
        Err(err) => return failed_before_spawn(err),
    };
    let mut driver = match ctx.spawn_tui("room_sort_filter_surface", &stub.base_url()) {
        Ok(driver) => driver,
        Err(err) => {
            stub.stop().await;
            return failed_before_spawn(err);
        }
    };

    let result = (|| {
        wait_first_paint(&mut driver, &stub.state, ctx.timeout)?;
        let room = stub.state.room_name.clone();

        // The panel title is durable state. Startup work can replace a transient
        // command status before the PTY observes it.
        submit_command(&mut driver, "/sort oldest")?;
        wait_for_room_list_state(&driver, "Rooms — Oldest", &[&room], ctx.timeout)?;
        submit_command(&mut driver, "/sort recent")?;
        wait_for_room_list_state(&driver, "Rooms — Recent", &[&room], ctx.timeout)?;

        // The cycle chord (Alt-S) advances Recent -> Oldest.
        press_alt(&mut driver, 's')?;
        wait_for_room_list_state(&driver, "Rooms — Oldest", &[&room], ctx.timeout)?;

        // Filter commands likewise. The stub room is named, so it is a group and
        // remains visible under the Groups filter.
        submit_command(&mut driver, "/filter groups")?;
        wait_for_room_list_state(&driver, "Rooms — Groups · Oldest", &[&room], ctx.timeout)?;

        // The cycle chord (Alt-F) advances from the current filter.
        submit_command(&mut driver, "/filter all")?;
        wait_for_room_list_state(&driver, "Rooms — Oldest", &[&room], ctx.timeout)?;
        press_alt(&mut driver, 'f')?;
        wait_for_room_list_state(&driver, "Rooms — DMs · Oldest", &[&room], ctx.timeout)?;

        // The Alt-/ live name filter enters an input mode and narrows as typed;
        // a matching substring keeps the room visible.
        press_alt(&mut driver, '/')?;
        driver.wait_for_screen("name-filter input to open", ctx.timeout, |screen| {
            screen.contains("Filter:") || screen.contains("Room filter")
        })?;
        driver.type_text("Smoke")?;
        wait_for_text(&driver, &room, ctx.timeout)?;
        press_escape(&mut driver)?;

        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    stub.stop().await;
    outcome
}

pub async fn true_local_launch(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_launch",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let result = (|| {
        wait_for_room_and_input(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

pub async fn true_local_send_round_trip(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_send_round_trip",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let marker = format!("true-local-{}", &ctx.run_id[..8]);
    let result = (|| {
        wait_for_room_and_input(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        switch_room(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        driver.type_text(&marker)?;
        driver.press_enter()?;
        driver.wait_for_screen("the sent message to render", ctx.timeout, |screen| {
            screen.contains(&marker)
        })?;
        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

pub async fn true_local_command_surfaces(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_command_surfaces",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let result = (|| {
        wait_for_room_and_input(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        switch_room(&mut driver, &stack.rooms.general.name, ctx.timeout)?;

        submit_command(&mut driver, "/help")?;
        driver.wait_for_screen("help popup to render", ctx.timeout, |screen| {
            screen.contains("Help") && screen.contains("plain text")
        })?;
        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

pub async fn true_local_shortcuts_popup(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_shortcuts_popup",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let result = (|| {
        wait_for_room_and_input(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        submit_command(&mut driver, "/shortcuts")?;
        driver.wait_for_screen("shortcuts popup to render", ctx.timeout, |screen| {
            screen.contains("Shortcuts") && (screen.contains("jump") || screen.contains("quit"))
        })?;
        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

pub async fn true_local_status_commands(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_status_commands",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let result = (|| {
        wait_for_room_and_input(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        switch_room(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        // The room name and the account's user id are on screen before any of
        // these commands run, so each wait names text only that output has.
        submit_command(&mut driver, "/whereami")?;
        // Page through the popup because the room details and roster may
        // appear on different screens in the 30×100 viewport.
        let observer = stack
            .accounts
            .as_ref()
            .map(|accounts| accounts.observer.user_id.as_str())
            .filter(|user_id| !user_id.is_empty())
            .zip(stack.fixtures.general_observer_power_level)
            .context(
                "whereami needs the Smoke General observer fixture from a current local stack",
            )?;
        collect_whereami_details(&mut driver, ctx.timeout, observer)?;
        // The popup is modal: keys typed into it never reach the compose line.
        press_escape(&mut driver)?;
        driver.wait_for_screen("whereami popup to close", ctx.timeout, |screen| {
            !screen.contains("Room Info")
        })?;

        submit_command(&mut driver, "/whoami")?;
        driver.wait_for_screen("whoami output to render", ctx.timeout, |screen| {
            screen.contains("Matrix ID: @")
        })?;

        submit_command(&mut driver, "/status")?;
        driver.wait_for_screen("status popup to render", ctx.timeout, |screen| {
            screen.contains("Status  (Esc to close)")
        })?;
        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

pub async fn true_local_room_navigation(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_room_navigation",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let result = (|| {
        wait_for_room_and_input(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        switch_room(&mut driver, &stack.rooms.relations.name, ctx.timeout)?;
        driver.wait_for_screen("relations seed to render", ctx.timeout, |screen| {
            screen.contains("relations")
        })?;
        switch_room(&mut driver, &stack.rooms.long_timeline.name, ctx.timeout)?;
        driver.wait_for_screen("timeline fixture to render", ctx.timeout, |screen| {
            screen.contains("jump fixture")
        })?;
        submit_command(&mut driver, "/refresh")?;
        driver.wait_for_screen("rooms still render after refresh", ctx.timeout, |screen| {
            screen.contains("Rooms") && screen.contains(&stack.rooms.general.name)
        })?;
        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

pub async fn true_local_send_variants(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_send_variants",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let short = &ctx.run_id[..8];
    let literal = format!("literal-{short}");
    let slash = format!("/slash-{short}");
    let html = format!("html-{short}");
    let rainbow = format!("rainbow-{short}");
    let result = (|| {
        wait_for_room_and_input(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        switch_room(&mut driver, &stack.rooms.general.name, ctx.timeout)?;

        submit_command(&mut driver, &format!("/literal {literal}"))?;
        wait_for_text(&driver, &literal, ctx.timeout)?;

        submit_command(&mut driver, &format!("//{}", slash.trim_start_matches('/')))?;
        wait_for_text(&driver, &slash, ctx.timeout)?;

        submit_command(&mut driver, &format!("/html <strong>{html}</strong>"))?;
        wait_for_text(&driver, &html, ctx.timeout)?;

        submit_command(&mut driver, &format!("/rainbow {rainbow}"))?;
        wait_for_text(&driver, &rainbow, ctx.timeout)?;

        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

pub async fn true_local_relations_render(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_relations_render",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let fixtures = &stack.fixtures.relations;
    let result = (|| {
        wait_for_room_and_input(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        switch_room(&mut driver, &stack.rooms.relations.name, ctx.timeout)?;

        driver.wait_for_screen("edited relation root to render", ctx.timeout, |screen| {
            screen.contains("relations root edited")
        })?;
        driver.wait_for_screen("reply relation to render", ctx.timeout, |screen| {
            screen.contains("relations reply message")
        })?;
        driver.wait_for_screen("formatted message to render", ctx.timeout, |screen| {
            screen.contains("formatted") && screen.contains("link")
        })?;
        driver.wait_for_screen("reaction badge to render", ctx.timeout, |screen| {
            screen.contains('👍') || screen.contains('✅')
        })?;

        submit_command(
            &mut driver,
            &format!("/event {}", fixtures.formatted_event_id),
        )?;
        driver.wait_for_screen(
            "event popup/status to include event body",
            ctx.timeout,
            |screen| {
                screen.contains("formatted bold link")
                    || screen.contains(&fixtures.formatted_event_id)
            },
        )?;

        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

pub async fn true_local_react(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_react",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let marker = format!("react-target-{}", &ctx.run_id[..8]);
    let result = (|| {
        wait_for_room_and_input(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        switch_room(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        driver.type_text(&marker)?;
        driver.press_enter()?;
        driver.wait_for_screen("reaction target send to complete", ctx.timeout, |screen| {
            screen.contains(&marker) && screen.split_whitespace().any(|word| word == "sent")
        })?;

        submit_command(&mut driver, "/react 🚀")?;
        driver.wait_for_screen("reaction command to complete", ctx.timeout, |screen| {
            // This fresh process has not reacted before. Neither the previous
            // send's status nor the emoji while it is still in the input proves
            // that the reaction request completed.
            screen.contains("reacted")
        })?;

        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

pub async fn true_local_thread_panel(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_thread_panel",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let result = (|| {
        wait_for_room_and_input(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        switch_room(&mut driver, &stack.rooms.relations.name, ctx.timeout)?;
        driver.wait_for_screen("thread fixture to render", ctx.timeout, |screen| {
            screen.contains("relations thread root") || screen.contains("relations thread member")
        })?;
        submit_command(&mut driver, "/thread")?;
        driver.wait_for_screen("thread panel to render", ctx.timeout, |screen| {
            screen.contains("Thread") || screen.contains("relations thread member")
        })?;
        press_escape(&mut driver)?;
        driver.wait_for_screen(
            "main relations room after closing thread",
            ctx.timeout,
            |screen| screen.contains(&stack.rooms.relations.name),
        )?;
        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

pub async fn true_local_jump_to_date(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let Some(date) = stack.rooms.long_timeline.jump_dates.get(1) else {
        return failed_before_spawn(anyhow!("true-local manifest has no jump date"));
    };
    let room_name = &stack.rooms.long_timeline.name;
    let expected = format!("jump fixture {date}");
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_jump_to_date",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let result = (|| {
        wait_for_room_and_input(&mut driver, &stack.rooms.general.name, ctx.timeout)?;
        driver.type_text(&format!("/room {room_name}"))?;
        driver.press_enter()?;
        driver.wait_for_screen("the long timeline room to render", ctx.timeout, |screen| {
            screen.contains(room_name)
        })?;
        driver.type_text(&format!("/jump {date}"))?;
        driver.press_enter()?;
        driver.wait_for_screen("jump-date messages to render", ctx.timeout, |screen| {
            screen.contains(&expected)
        })?;
        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

/// `true_local_room_sort`: against the 3-room true-local stack, drives the sort
/// modes via `/sort` and the Alt-S cycle (ADR 0042). Sorting never hides rooms,
/// so all three named rooms stay visible throughout.
pub async fn true_local_room_sort(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_room_sort",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let general = &stack.rooms.general.name;
    let timeline = &stack.rooms.long_timeline.name;
    let relations = &stack.rooms.relations.name;
    let result = (|| {
        wait_for_room_and_input(&mut driver, general, ctx.timeout)?;

        submit_command(&mut driver, "/sort oldest")?;
        wait_for_room_list_state(
            &driver,
            "Rooms — Oldest",
            &[general, timeline, relations],
            ctx.timeout,
        )?;

        // Alphabetical (A–Z): assert the visible state and rooms still render.
        submit_command(&mut driver, "/sort az")?;
        wait_for_room_list_state(
            &driver,
            "Rooms — A–Z",
            &[general, timeline, relations],
            ctx.timeout,
        )?;

        submit_command(&mut driver, "/sort recent")?;
        wait_for_room_list_state(
            &driver,
            "Rooms — Recent",
            &[general, timeline, relations],
            ctx.timeout,
        )?;

        // Cycle chord advances Recent -> Oldest.
        press_alt(&mut driver, 's')?;
        wait_for_room_list_state(
            &driver,
            "Rooms — Oldest",
            &[general, timeline, relations],
            ctx.timeout,
        )?;

        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

/// `true_local_room_filter`: against the 3-room true-local stack, drives the
/// filter modes (ADR 0042). All three rooms are named groups (no DM fixtures),
/// so the Groups filter keeps them and the DMs filter hides the unselected ones.
/// Also covers favourites (after `/pin`) and the Alt-/ live name filter.
pub async fn true_local_room_filter(ctx: &Ctx) -> ScenarioOutcome {
    let stack = match ctx.local_stack.as_ref() {
        Some(stack) => stack,
        None => return failed_before_spawn(anyhow!("true-local stack manifest missing")),
    };
    let mut driver = match ctx.spawn_tui_with_token(
        "true_local_room_filter",
        &stack.axon_base_url,
        Some(&stack.axon_bearer_token),
    ) {
        Ok(driver) => driver,
        Err(err) => return failed_before_spawn(err),
    };

    let general = &stack.rooms.general.name;
    let timeline = &stack.rooms.long_timeline.name;
    let relations = &stack.rooms.relations.name;
    let result = (|| {
        wait_for_room_and_input(&mut driver, general, ctx.timeout)?;
        // Select General deterministically so the "keep the selected room
        // visible" rule applies to a known room in the negative assertions below.
        switch_room(&mut driver, general, ctx.timeout)?;

        // Groups: every named room stays visible.
        submit_command(&mut driver, "/filter groups")?;
        wait_for_room_list_state(
            &driver,
            "Rooms — Groups · Recent",
            &[general, timeline, relations],
            ctx.timeout,
        )?;

        // DMs: the unselected named rooms drop out (heuristic excludes them);
        // the selected General stays by the keep-selected rule.
        submit_command(&mut driver, "/filter dms")?;
        wait_for_room_list_state(&driver, "Rooms — DMs · Recent", &[general], ctx.timeout)?;
        driver.wait_for_screen("group rooms hidden under DMs", ctx.timeout, |screen| {
            !screen.contains(timeline) && !screen.contains(relations)
        })?;

        // All: everything returns.
        submit_command(&mut driver, "/filter all")?;
        wait_for_room_list_state(
            &driver,
            "Rooms — Recent",
            &[general, timeline, relations],
            ctx.timeout,
        )?;

        // Favourites: pin the selected General, then only pinned rooms remain.
        submit_command(&mut driver, "/pin")?;
        // `/pin` is an optimistic tag write: the TUI counts as mid-command, and
        // drops chords such as Alt-/, until the server round trip completes.
        // Its completion status is the only signal that it has.
        // Matched on the status row, with a leading space: "pinned X" is also a
        // substring of "unpinned X", and the room name may appear elsewhere.
        let pinned = format!(" pinned {general}");
        driver.wait_for_screen("pin write to complete", ctx.timeout, |screen| {
            screen
                .lines()
                .rev()
                .take(5)
                .any(|line| line.contains(&pinned))
        })?;
        submit_command(&mut driver, "/filter fav")?;
        wait_for_room_list_state(
            &driver,
            "Rooms — Favorites · Recent",
            &[general],
            ctx.timeout,
        )?;
        driver.wait_for_screen(
            "only the pinned room under favourites",
            ctx.timeout,
            |screen| {
                screen.contains(general)
                    && !screen.contains(timeline)
                    && !screen.contains(relations)
            },
        )?;

        // Live name filter (Alt-/): narrows to a typed substring.
        submit_command(&mut driver, "/filter all")?;
        wait_for_room_list_state(
            &driver,
            "Rooms — Recent",
            &[general, timeline, relations],
            ctx.timeout,
        )?;
        press_alt(&mut driver, '/')?;
        driver.wait_for_screen("name-filter input to open", ctx.timeout, |screen| {
            screen.contains("Filter:") || screen.contains("Room filter")
        })?;
        driver.type_text(timeline)?;
        driver.wait_for_screen(
            "name filter matches the timeline room",
            ctx.timeout,
            |screen| screen.contains(timeline),
        )?;
        press_escape(&mut driver)?;

        driver.terminate();
        Ok(())
    })();

    let outcome = ScenarioOutcome::capture(&driver, result);
    drop(driver);
    outcome
}

fn submit_command(driver: &mut PtyDriver, command: &str) -> anyhow::Result<()> {
    driver.type_text(command)?;
    driver.press_enter()
}

fn press_escape(driver: &mut PtyDriver) -> anyhow::Result<()> {
    driver.send_bytes(&[0x1b])
}

/// One two-second wait, then another on the same pre-key screen. A paint that
/// settles ends the wait early. Two queued page keys jump sixteen rows and can
/// skip a one-line field, so the next key is not sent until this returns.
const PAGE_SETTLE: Duration = Duration::from_secs(2);
/// Quiet time after a paint before it counts as this key's frame. The TUI
/// ticks about every 100ms, so this covers the scroll landing after an
/// unrelated status update.
const PAGE_QUIET: Duration = Duration::from_millis(250);
/// A cursor or status line that never sits still must not page until the
/// scenario deadline. Twenty-four steps is several times the popup height.
const MAX_PAGE_STEPS: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PopupPage {
    Down,
    Up,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectionEnd {
    Found,
    Clamped,
    StepCap,
    Deadline,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WhereamiObservations {
    encryption: bool,
    join_rule: bool,
    room_version: bool,
    full_roster: bool,
    member_power: bool,
}

impl WhereamiObservations {
    fn observe(&mut self, screen: &str, observer: (&str, i64)) {
        self.encryption |= encryption_absence_visible(screen);
        self.join_rule |= field_value_is(screen, "Join rule: ", "public");
        self.room_version |= room_version_visible(screen);
        self.full_roster |= screen.lines().any(|line| {
            line.split('│')
                .any(|text| text.trim_end() == "Full member list available.")
        });
        self.member_power |= whereami_member_power_visible(screen, observer);
    }

    fn complete(self) -> bool {
        self.encryption
            && self.join_rule
            && self.room_version
            && self.full_roster
            && self.member_power
    }

    fn missing(self) -> String {
        let mut missing = Vec::new();
        if !self.encryption {
            missing.push("encryption snapshot");
        }
        if !self.join_rule {
            missing.push("join rule");
        }
        if !self.room_version {
            missing.push("room version");
        }
        if !self.full_roster {
            missing.push("full member list coverage");
        }
        if !self.member_power {
            missing.push("observer row with resolved numeric power level");
        }
        missing.join(", ")
    }
}

enum PagePaint {
    Changed(String),
    Unchanged,
}

/// VT220 Page Down (`CSI 6 ~`) and Page Up (`CSI 5 ~`). The room-info popup
/// scrolls eight rows per press. The smoke PTY does not answer the keyboard
/// protocol query, so crossterm reads these classic sequences.
fn press_popup_page(driver: &mut PtyDriver, page: PopupPage) -> anyhow::Result<()> {
    let bytes: &[u8] = match page {
        PopupPage::Down => b"\x1b[6~",
        PopupPage::Up => b"\x1b[5~",
    };
    driver.send_bytes(bytes)
}

/// Wait until the screen differs from `before` and then sits still, or until
/// two settle windows pass with no difference. An unchanged screen means this
/// key painted nothing: a real scroll stop and a dropped key look the same,
/// and both turn the pass around. A second key would jump sixteen rows and
/// can skip a one-line field, so it is not sent to tell them apart. A paint
/// that changes returns after the quiet period; the four-second wait is only
/// the budget for a screen that never changes. Page keys are not sent from
/// here.
fn await_page_paint(driver: &PtyDriver, before: &str, deadline: Instant) -> PagePaint {
    let mut last = before.to_owned();
    let mut stable_since = Instant::now();
    let mut changed = false;
    let give_up = Instant::now() + PAGE_SETTLE + PAGE_SETTLE;
    loop {
        let now = Instant::now();
        let screen = driver.screen_text();
        if screen != last {
            last = screen;
            stable_since = now;
            if last != before {
                changed = true;
            }
        }
        let quiet = now.saturating_duration_since(stable_since) >= PAGE_QUIET;
        if changed && quiet {
            return PagePaint::Changed(last);
        }
        if now >= deadline || now >= give_up {
            return if changed {
                PagePaint::Changed(last)
            } else {
                PagePaint::Unchanged
            };
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn page_direction(
    driver: &mut PtyDriver,
    seen: &mut WhereamiObservations,
    observer: (&str, i64),
    deadline: Instant,
    page: PopupPage,
) -> anyhow::Result<DirectionEnd> {
    for _ in 0..MAX_PAGE_STEPS {
        seen.observe(&driver.screen_text(), observer);
        if seen.complete() {
            return Ok(DirectionEnd::Found);
        }
        if Instant::now() >= deadline {
            return Ok(DirectionEnd::Deadline);
        }
        let before = driver.screen_text();
        press_popup_page(driver, page)?;
        match await_page_paint(driver, &before, deadline) {
            PagePaint::Changed(screen) => seen.observe(&screen, observer),
            PagePaint::Unchanged => {
                return Ok(if Instant::now() >= deadline {
                    DirectionEnd::Deadline
                } else {
                    DirectionEnd::Clamped
                });
            }
        }
    }
    seen.observe(&driver.screen_text(), observer);
    if seen.complete() {
        Ok(DirectionEnd::Found)
    } else if Instant::now() >= deadline {
        Ok(DirectionEnd::Deadline)
    } else {
        Ok(DirectionEnd::StepCap)
    }
}

fn whereami_incomplete(seen: WhereamiObservations, why: &str, screen: &str) -> anyhow::Error {
    anyhow!(
        "{why} before /whereami showed every required line; missing {}\n--- screen ---\n{screen}",
        seen.missing()
    )
}

/// Page through the room-info popup and record each required line on the
/// screen where it appears. Paging starts only after the popup is up, so a
/// PageDown cannot scroll the timeline. One key, then a wait for that key's
/// paint. A pass that reaches a scroll stop turns around. A second pass runs
/// only when the first one learned a new line and still lacks another, which
/// is a metadata load that arrived after those rows had scrolled by.
fn collect_whereami_details(
    driver: &mut PtyDriver,
    timeout: Duration,
    observer: (&str, i64),
) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let screen = driver.screen_text();
        if screen.contains("Room Info") {
            break;
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out after {timeout:?} waiting for whereami popup to open\n--- screen ---\n{screen}"
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let mut seen = WhereamiObservations::default();
    seen.observe(&driver.screen_text(), observer);
    let mut down_end = DirectionEnd::Deadline;
    let mut up_end = DirectionEnd::Deadline;
    for _ in 0..2 {
        if seen.complete() || Instant::now() >= deadline {
            break;
        }
        let before = seen;
        down_end = page_direction(driver, &mut seen, observer, deadline, PopupPage::Down)?;
        if seen.complete() || matches!(down_end, DirectionEnd::Deadline) {
            break;
        }
        up_end = page_direction(driver, &mut seen, observer, deadline, PopupPage::Up)?;
        if seen.complete() || matches!(up_end, DirectionEnd::Deadline) || seen == before {
            break;
        }
    }
    if seen.complete() {
        return Ok(());
    }
    let why = if Instant::now() >= deadline
        || matches!(down_end, DirectionEnd::Deadline)
        || matches!(up_end, DirectionEnd::Deadline)
    {
        "timed out"
    } else if matches!(
        (down_end, up_end),
        (DirectionEnd::Clamped, DirectionEnd::Clamped)
    ) {
        "reached a scroll stop in both directions"
    } else {
        "stopped paging in both directions"
    };
    Err(whereami_incomplete(seen, why, &driver.screen_text()))
}

/// Room version, join rule, and the encryption snapshot on one screen.
///
/// The scenario records the three fields on whichever pages they occupy.
/// This helper is the unit-test stand-in for all three being present, and it
/// still rejects the combined loading line.
#[cfg(test)]
fn whereami_room_details_visible(screen: &str) -> bool {
    encryption_absence_visible(screen)
        && field_value_is(screen, "Join rule: ", "public")
        && room_version_visible(screen)
}

/// Smoke General has no encryption event, and Axon can confirm its absence
/// before or after the popup paints. Either message satisfies the rendering
/// check, which can pass even if confirmation never arrives.
fn encryption_absence_visible(screen: &str) -> bool {
    field_value_is(screen, "Encryption: ", "no encryption state cached")
        || field_value_is(
            screen,
            "Encryption: ",
            "not encrypted (absence confirmed by homeserver)",
        )
}

fn field_value_is(screen: &str, label: &str, value: &str) -> bool {
    screen.lines().any(|line| {
        line.split_once(label).is_some_and(|(_, rest)| {
            let rest = rest.trim_start();
            rest.starts_with(value)
                && rest[value.len()..]
                    .chars()
                    .next()
                    .is_none_or(|ch| !ch.is_ascii_alphanumeric())
        })
    })
}

/// The whole remainder of a `Room version:` line, not the first word. A
/// one-digit number is rejected: a wrapped fragment such as `2` is not a
/// version, and synapse:latest is 10 or newer. Accepting every spec integer
/// from 1 through 12 would let that fragment pass. A custom version carries
/// `.`, `-`, or `_` (`org.example.custom`).
fn room_version_visible(screen: &str) -> bool {
    screen.lines().any(|line| {
        line.split_once("Room version: ")
            .is_some_and(|(_, rest)| is_room_version_token(rest))
    })
}

fn is_room_version_token(rest: &str) -> bool {
    // A border glyph can sit on the same cell run as the version (`11│`).
    let token = rest.trim().trim_matches(|ch: char| {
        !ch.is_ascii_alphanumeric() && ch != '.' && ch != '-' && ch != '_'
    });
    if token.is_empty() || !token.chars().any(|ch| ch.is_ascii_alphanumeric()) {
        return false;
    }
    let numeric = token.len() >= 2 && token.chars().all(|ch| ch.is_ascii_digit());
    let custom = token.chars().any(|ch| matches!(ch, '.' | '-' | '_'))
        && token
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'));
    numeric || custom
}

/// Match the exact power label after the observer's Matrix ID. A roster row
/// starts with four spaces and wraps with six. The ID and its label may be
/// on separate screen rows, or the label itself may straddle the break.
fn whereami_member_power_visible(screen: &str, (user_id, power): (&str, i64)) -> bool {
    let power = power.to_string();
    let mut lines = screen.lines().peekable();
    while let Some(line) = lines.next() {
        for text in line.split('│') {
            let indent = text.len() - text.trim_start().len();
            if !matches!(indent, 4 | 6) {
                continue;
            }
            let mut suffix = text.split_whitespace();
            if !suffix.any(|word| word == user_id) {
                continue;
            }
            let expected = ["Power", "level", power.as_str()];
            if suffix.clone().eq(expected) {
                return true;
            }
            let continuation = lines.peek().and_then(|next| {
                next.split('│').find_map(|text| {
                    text.strip_prefix("      ")
                        .filter(|text| !text.starts_with(' ') && !text.contains('@'))
                })
            });
            if continuation.is_some_and(|next| suffix.chain(next.split_whitespace()).eq(expected)) {
                return true;
            }
        }
    }
    false
}

/// Send an `Alt`+<char> chord. Terminals encode this as ESC followed by the
/// character byte in one write, which crossterm parses as `KeyModifiers::ALT`.
fn press_alt(driver: &mut PtyDriver, ch: char) -> anyhow::Result<()> {
    driver.send_bytes(&[0x1b, ch as u8])
}

fn switch_room(driver: &mut PtyDriver, room_name: &str, timeout: Duration) -> anyhow::Result<()> {
    submit_command(driver, &format!("/room {room_name}"))?;
    // The room name is always in the sidebar, so waiting for it proves nothing,
    // and the `showing <room>` status can be left over from startup when the
    // room was already selected. The message pane's title names the selected
    // room and is drawn together with its timeline, so it is true both when
    // the switch has landed and when there was nothing to switch.
    let pane_title = format!("┌{room_name}");
    driver.wait_for_screen("room switch to render", timeout, |screen| {
        screen.contains(&pane_title)
    })
}

fn wait_for_text(driver: &PtyDriver, text: &str, timeout: Duration) -> anyhow::Result<()> {
    driver.wait_for_screen("text to render", timeout, |screen| screen.contains(text))
}

fn wait_for_room_list_state(
    driver: &PtyDriver,
    title: &str,
    rooms: &[&str],
    timeout: Duration,
) -> anyhow::Result<()> {
    driver.wait_for_screen("room-list state to render", timeout, |screen| {
        screen.contains(title) && rooms.iter().all(|room| screen.contains(room))
    })
}

/// True once the rooms title shows a sort label (`Rooms — Recent`,
/// `Rooms — Groups · Recent`). The startup stage labels (`Rooms — connecting…`,
/// `Rooms — loading read state…`) are lowercase and sort labels never are, so
/// this asks for the settled title rather than for the absence of a stage
/// label: a clipped or reworded title keeps the wait pending and fails loudly
/// instead of passing vacuously.
fn rooms_title_settled(screen: &str) -> bool {
    screen.match_indices("Rooms — ").any(|(at, prefix)| {
        screen[at + prefix.len()..]
            .chars()
            .next()
            .is_some_and(char::is_uppercase)
    })
}

fn failed_before_spawn(err: anyhow::Error) -> ScenarioOutcome {
    ScenarioOutcome {
        result: Err(err),
        transcript: Vec::new(),
        final_screen: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_room_version_token, whereami_member_power_visible, whereami_room_details_visible,
        WhereamiObservations,
    };

    const USER: &str = "@axon-abcd1234:localhost";
    const PEER: &str = "@peer-abcd1234:localhost";
    const POWER: i64 = 37;

    #[test]
    fn whereami_details_wait_for_cached_metadata() {
        let loading = "\
Encryption, access, and room details: loading
Room version: unknown (not cached)
Join rule: unknown (not cached)
";
        assert!(!whereami_room_details_visible(loading));

        let uncached = "\
Encryption: no encryption state cached
Join rule: unknown (not cached)
Room version: not specified
";
        assert!(!whereami_room_details_visible(uncached));

        let ready = "\
│ Encryption: no encryption state cached          │
│ Join rule: public                               │
│ Room version: 11│
";
        assert!(whereami_room_details_visible(ready));

        let custom = "\
│ Encryption: not encrypted (absence confirmed by homeserver) │
│ Join rule: public                                           │
│ Room version: org.example.custom│
";
        assert!(whereami_room_details_visible(custom));

        let stray_digit = "\
Encryption: no encryption state cached
Join rule: public
Room version: 2
";
        assert!(!whereami_room_details_visible(stray_digit));
        assert!(is_room_version_token("10"));
        assert!(is_room_version_token("11│"));
        assert!(is_room_version_token("org.example.custom"));
        assert!(!is_room_version_token("2"));
        assert!(!is_room_version_token("unknown"));
        assert!(!is_room_version_token("11abc"));
        assert!(!is_room_version_token("not specified"));
        assert!(!is_room_version_token("unknown (not cached)"));
    }

    #[test]
    fn whereami_requires_full_roster_and_resolved_observer_power() {
        let metadata =
            "Encryption: no encryption state cached\nJoin rule: public\nRoom version: 12";
        let pending = format!(
            "{metadata}\nMembers (1 of 1 members shown)\nFetching the full member list…\n    Observer  {USER}  Power level {POWER}"
        );
        let mut seen = WhereamiObservations::default();
        seen.observe(&pending, (USER, POWER));
        assert_eq!(seen.missing(), "full member list coverage");

        seen.observe(
            "Last reported coverage: Full member list available.",
            (USER, POWER),
        );
        assert!(!seen.complete());
        seen.observe("│Full member list available.    │", (USER, POWER));
        assert!(seen.complete());

        let wrong_power =
            format!("{metadata}\nFull member list available.\n    Observer  {USER}  Power level 0");
        let mut seen = WhereamiObservations::default();
        seen.observe(&wrong_power, (USER, POWER));
        assert_eq!(
            seen.missing(),
            "observer row with resolved numeric power level"
        );
    }

    #[test]
    fn whereami_member_power_belongs_to_the_seeded_row() {
        for row in [
            format!("│    Observer  {USER}  Power level {POWER}    │"),
            format!("│    Observer  {USER}    │\n│      Power level {POWER}    │"),
            format!("│      {USER}  Power    │\n│      level {POWER}    │"),
        ] {
            assert!(whereami_member_power_visible(&row, (USER, POWER)), "{row}");
        }

        for row in [
            format!("Your Matrix ID: {USER}\nCreator: {USER}"),
            format!("    {USER}  {POWER}"),
            format!("    Observer  {USER}  configured power {POWER}"),
            format!("    Observer  {USER}  Power level {POWER}0"),
            format!("    Observer  {USER}  Power level ∞"),
            format!("    Observer  {USER}  Power level unavailable"),
            format!("    Observer  {USER}\n    Peer  {PEER}  Power level {POWER}"),
            format!("    Observer  {USER}\n      {PEER}  Power level {POWER}"),
        ] {
            assert!(!whereami_member_power_visible(&row, (USER, POWER)), "{row}");
        }
    }
}
