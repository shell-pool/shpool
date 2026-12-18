#![allow(clippy::literal_string_with_formatting_args)]

use std::{thread, time};

use anyhow::Context;
use ntest::timeout;

mod support;

use crate::support::{
    daemon::DaemonArgs,
    fake_terminal::{FakeTerminal, TerminalMode},
};

// Kitty keyboard protocol (CSI u) encodes keys as `CSI code ; mods[:event] u`,
// where `mods` is `1 + bitmask` (Ctrl = 4, so Ctrl-modified = 5).
// Space = ASCII 32, 'q' = ASCII 113.
const KITTY_CTRL_SPACE_CTRL_Q: &[u8] = b"\x1b[32;5u\x1b[113;5u";

// Legacy ASCII control bytes: NUL (0x00, Ctrl-Space) and DC1 (0x11, Ctrl-q).
const LEGACY_CTRL_SPACE_CTRL_Q: &[u8] = &[0, 17];

#[test]
#[timeout(30000)]
fn default_keybinding_detach_and_flag_restore() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_screen.toml", DaemonArgs::default())
        .context("starting daemon proc")?;
    let bidi_done_w = daemon_proc.events.take().unwrap().waiter(["daemon-bidi-stream-done"]);

    {
        let mut t1 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t1.complete_handshake()?;
        assert_eq!(t1.flags(), 0);

        // `CSI > 1 u` pushes kitty flag 1 (disambiguate escape codes).
        t1.run_cmd("export MYVAR=someval; printf '\\033[>1u'; echo READY")?;
        t1.wait_until_bytes(b"READY")?;
        assert_eq!(t1.flags(), 1);

        t1.detach_with(KITTY_CTRL_SPACE_CTRL_Q)?;
    }

    daemon_proc.events = Some(bidi_done_w.wait_final_event("daemon-bidi-stream-done")?);

    {
        let mut t2 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t2.complete_handshake()?;
        assert_eq!(t2.flags(), 1);

        t2.run_cmd("echo $MYVAR")?;
        t2.wait_until_bytes(b"someval")?;
    }

    Ok(())
}

#[test]
#[timeout(30000)]
fn keybinding_input_shear() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_screen.toml", DaemonArgs::default())
        .context("starting daemon proc")?;
    let bidi_done_w = daemon_proc.events.take().unwrap().waiter(["daemon-bidi-stream-done"]);

    {
        let mut t1 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t1.complete_handshake()?;

        // `CSI > 1 u` pushes kitty flag 1 (disambiguate escape codes).
        t1.run_cmd("export MYVAR=sheared; printf '\\033[>1u'; echo READY")?;
        t1.wait_until_bytes(b"READY")?;
        assert_eq!(t1.flags(), 1);

        // Kitty Ctrl-Space (`\x1b[32;5u`) + Ctrl-q (`\x1b[113;5u`) split across
        // chunks mid-sequence.
        for chunk in [b"\x1b".as_slice(), b"[32;", b"5u", b"\x1b[11", b"3;5u"] {
            t1.send_raw(chunk)?;
            thread::sleep(time::Duration::from_millis(50));
        }
        t1.wait_clean_exit()?;
    }

    daemon_proc.events = Some(bidi_done_w.wait_final_event("daemon-bidi-stream-done")?);

    {
        let mut t2 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t2.complete_handshake()?;
        t2.run_cmd("echo $MYVAR")?;
        t2.wait_until_bytes(b"sheared")?;
    }

    Ok(())
}

#[test]
#[timeout(30000)]
fn detach_with_modifiers_and_releases() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_screen.toml", DaemonArgs::default())
        .context("starting daemon proc")?;
    let bidi_done_w = daemon_proc.events.take().unwrap().waiter(["daemon-bidi-stream-done"]);

    {
        let mut t1 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t1.complete_handshake()?;

        // `CSI > 11 u` pushes flags 11 = disambiguate (1) | report event types
        // (2) | report all keys as escape codes (8).
        t1.run_cmd("export MYVAR=mods; printf '\\033[>11u'; echo READY")?;
        t1.wait_until_bytes(b"READY")?;
        assert_eq!(t1.flags(), 11);

        // Event suffix `:1` = press, `:3` = release; mod `5` = Ctrl.
        // Keycodes: 57442 (Left Ctrl), 32 (Space), 113 ('q').
        t1.detach_with(b"\x1b[57442;5:1u\x1b[32;5:1u\x1b[32;5:3u\x1b[113;5:1u")?;
    }

    daemon_proc.events = Some(bidi_done_w.wait_final_event("daemon-bidi-stream-done")?);

    {
        let mut t2 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t2.complete_handshake()?;
        assert_eq!(t2.flags(), 11);

        // Left Ctrl press is forwarded to the PTY by KeyScanner; finish that
        // line in bash before running the follow-up command.
        t2.run_cmd("")?;
        t2.run_cmd("echo $MYVAR")?;
        t2.wait_until_bytes(b"mods")?;
    }

    Ok(())
}

#[test]
#[timeout(30000)]
fn lines_restore_mode_detach_and_flag_restore() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_lines.toml", DaemonArgs::default())
        .context("starting daemon proc")?;
    let bidi_done_w = daemon_proc.events.take().unwrap().waiter(["daemon-bidi-stream-done"]);

    {
        let mut t1 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t1.complete_handshake()?;

        // `CSI > 1 u` pushes kitty flag 1 (disambiguate escape codes).
        t1.run_cmd("export MYVAR=lines; printf '\\033[>1u'; echo READY")?;
        t1.wait_until_bytes(b"READY")?;

        t1.detach_with(KITTY_CTRL_SPACE_CTRL_Q)?;
    }

    daemon_proc.events = Some(bidi_done_w.wait_final_event("daemon-bidi-stream-done")?);

    {
        let mut t2 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?
        // Stale flags: 15 = disambiguate (1) | report events (2) | report
        // alternate keys (4) | report all keys (8).
        .with_initial_flags(&[15]);
        t2.complete_handshake()?;
        assert_eq!(t2.flags(), 1);

        t2.run_cmd("echo $MYVAR")?;
        t2.wait_until_bytes(b"lines")?;
    }

    Ok(())
}

#[test]
#[timeout(30000)]
fn custom_keybinding_detach() -> anyhow::Result<()> {
    let mut daemon_proc =
        support::daemon::Proc::new("vterm_custom_detach_keybinding.toml", DaemonArgs::default())
            .context("starting daemon proc")?;
    let bidi_done_w = daemon_proc.events.take().unwrap().waiter(["daemon-bidi-stream-done"]);

    {
        let mut t1 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t1.complete_handshake()?;

        // `CSI > 1 u` pushes kitty flag 1 (disambiguate escape codes).
        t1.run_cmd("export MYVAR=custom; printf '\\033[>1u'; echo READY")?;
        t1.wait_until_bytes(b"READY")?;

        // Kitty Ctrl-v (118), Ctrl-w (119), Ctrl-g (103); mod `5` = Ctrl.
        t1.detach_with(b"\x1b[118;5u\x1b[119;5u\x1b[103;5u")?;
    }

    daemon_proc.events = Some(bidi_done_w.wait_final_event("daemon-bidi-stream-done")?);

    {
        let mut t2 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t2.complete_handshake()?;
        t2.run_cmd("echo $MYVAR")?;
        t2.wait_until_bytes(b"custom")?;
    }

    Ok(())
}

#[test]
#[timeout(30000)]
fn strip_keybinding_and_releases() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new(
        "vterm_long_noop_keybinding.toml",
        DaemonArgs { listen_events: false, ..DaemonArgs::default() },
    )
    .context("starting daemon proc")?;

    let mut t1 =
        FakeTerminal::new(daemon_proc.attach("sess", Default::default())?, TerminalMode::Kitty)?;
    t1.complete_handshake()?;

    // Disable echo, line buffering, signal keys, and XON/XOFF; push kitty flags
    // 11 (disambiguate | report events | report all keys); run `cat -v` so ESC
    // bytes reaching the PTY are echoed visibly as `^[`.
    t1.run_cmd("stty -echo -icanon -isig -ixon; printf '\\033[>11uREADY\\n'; exec cat -v")?;
    t1.wait_until_bytes(b"READY")?;
    assert_eq!(t1.flags(), 11);

    // Mod `1` = no modifiers, `:1` = press, `:3` = release.
    // Keycodes: 98 ('b'), 97 ('a'), 100 ('d').
    // Full match: 5 'a' press+release pairs should all be stripped.
    let mut full = Vec::new();
    full.extend_from_slice(b"\x1b[98;1:1u\x1b[98;1:3u"); // 'b' press + release
    for _ in 0..5 {
        full.extend_from_slice(b"\x1b[97;1:1u\x1b[97;1:3u"); // 'a' press +
                                                             // release
    }
    full.extend_from_slice(b"\x1b[100;1:1u\x1b[100;1:3uEND1\n"); // 'd' press +
                                                                 // release
    t1.send_raw(&full)?;
    // Expect only 'b' and 'd' press+release pairs (with ESC rendered as `^[`).
    t1.wait_until_bytes(b"^[[98;1:1u^[[98;1:3u^[[100;1:1u^[[100;1:3uEND1")?;

    // Partial match: 3 'a' press+release pairs must pass through unchanged.
    let mut partial = Vec::new();
    partial.extend_from_slice(b"\x1b[98;1:1u\x1b[98;1:3u"); // 'b' press +
                                                            // release
    for _ in 0..3 {
        partial.extend_from_slice(b"\x1b[97;1:1u\x1b[97;1:3u"); // 'a' press +
                                                                // release
    }
    partial.extend_from_slice(b"\x1b[100;1:1u\x1b[100;1:3uEND2\n"); // 'd' press
                                                                    // + release
    t1.send_raw(&partial)?;
    // Expect 'b', all three 'a's, and 'd' press+release pairs intact.
    t1.wait_until_bytes(
        b"^[[98;1:1u^[[98;1:3u^[[97;1:1u^[[97;1:3u^[[97;1:1u^[[97;1:3u^[[97;1:1u^[[97;1:3u^[[100;1:1u^[[100;1:3uEND2",
    )?;

    Ok(())
}

#[test]
#[timeout(30000)]
fn strip_keybinding_split() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new(
        "vterm_long_noop_keybinding.toml",
        DaemonArgs { listen_events: false, ..DaemonArgs::default() },
    )
    .context("starting daemon proc")?;

    let mut t1 =
        FakeTerminal::new(daemon_proc.attach("sess", Default::default())?, TerminalMode::Kitty)?;
    t1.complete_handshake()?;

    // Push kitty flags 11 (disambiguate | report events | report all keys) and
    // echo PTY input visibly with `cat -v` (ESC -> `^[`).
    t1.run_cmd("stty -echo -icanon -isig -ixon; printf '\\033[>11uREADY\\n'; exec cat -v")?;
    t1.wait_until_bytes(b"READY")?;
    assert_eq!(t1.flags(), 11);

    // Unmodified CSI-u presses: 'b' (98), five 'a's (97), 'd' (100), split
    // across chunks mid-sequence.
    for chunk in [
        b"\x1b[98u\x1b[97u\x1b[9".as_slice(),
        b"7u\x1b[97u",
        b"\x1b",
        b"[97u\x1b[97u\x1b[100uEND1\n",
    ] {
        t1.send_raw(chunk)?;
        thread::sleep(time::Duration::from_millis(50));
    }
    // Expect all five 'a's stripped, leaving 'b' (98) and 'd' (100).
    t1.wait_until_bytes(b"^[[98u^[[100uEND1")?;

    // Partial match split mid-sequence: 'b' (98), three 'a's (97), 'd' (100).
    for chunk in [b"\x1b[98u\x1b[9".as_slice(), b"7u\x1b[97u", b"\x1b[97u\x1b[100uEND2\n"] {
        t1.send_raw(chunk)?;
        thread::sleep(time::Duration::from_millis(50));
    }
    // Expect 'b', all three 'a's, and 'd' intact.
    t1.wait_until_bytes(b"^[[98u^[[97u^[[97u^[[97u^[[100uEND2")?;

    Ok(())
}

#[test]
#[timeout(30000)]
fn legacy_terminal_ignores_kitty_keys_and_restore() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_screen.toml", DaemonArgs::default())
        .context("starting daemon proc")?;
    let bidi_done_w = daemon_proc.events.take().unwrap().waiter(["daemon-bidi-stream-done"]);

    {
        let mut t1 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Legacy,
        )?;
        t1.complete_handshake()?;
        assert_eq!(t1.kitty_queries, 1);
        assert!(!t1.saw_kitty_control);

        // `CSI > 1 u` pushes kitty flag 1 (disambiguate escape codes); `cat -v`
        // echoes ESC bytes visibly as `^[`.
        t1.run_cmd("stty -echo -icanon -isig -ixon; printf '\\033[>1uREADY\\n'; exec cat -v")?;
        t1.wait_until_bytes(b"READY")?;

        // Kitty-encoded Ctrl-Space (32;5) + Ctrl-q (113;5) must pass straight
        // through verbatim on a legacy terminal.
        t1.send_raw(b"\x1b[32;5u\x1b[113;5uEND\n")?;
        t1.wait_until_bytes(b"^[[32;5u^[[113;5uEND")?;

        t1.detach_with(LEGACY_CTRL_SPACE_CTRL_Q)?;
    }

    daemon_proc.events = Some(bidi_done_w.wait_final_event("daemon-bidi-stream-done")?);

    {
        let mut t2 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Legacy,
        )?;
        t2.complete_handshake()?;
        assert_eq!(t2.kitty_queries, 1);
        assert!(!t2.saw_kitty_control);
    }

    Ok(())
}

#[test]
#[timeout(30000)]
fn switch_between_kitty_and_legacy_clients() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_screen.toml", DaemonArgs::default())
        .context("starting daemon proc")?;
    let mut waiter = daemon_proc.events.take().unwrap().waiter([
        "daemon-bidi-stream-done",
        "daemon-bidi-stream-done",
        "daemon-bidi-stream-done",
    ]);

    {
        let mut t1 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t1.complete_handshake()?;
        // `CSI > 3 u` pushes flags 3 = disambiguate (1) | report events (2).
        t1.run_cmd("printf '\\033[>3u'; echo READY1")?;
        t1.wait_until_bytes(b"READY1")?;
        assert_eq!(t1.flags(), 3);

        t1.detach_with(KITTY_CTRL_SPACE_CTRL_Q)?;
    }
    waiter.wait_event("daemon-bidi-stream-done")?;

    {
        let mut t2 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Legacy,
        )?;
        t2.complete_handshake()?;
        assert!(!t2.saw_kitty_control);
        t2.run_cmd("echo READY2")?;
        t2.wait_until_bytes(b"READY2")?;
        t2.detach_with(LEGACY_CTRL_SPACE_CTRL_Q)?;
    }
    waiter.wait_event("daemon-bidi-stream-done")?;

    {
        let mut t3 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?
        .with_initial_flags(&[7]);
        t3.complete_handshake()?;
        assert_eq!(t3.flags(), 3);
        t3.run_cmd("echo READY3")?;
        t3.wait_until_bytes(b"READY3")?;

        t3.detach_with(KITTY_CTRL_SPACE_CTRL_Q)?;
    }
    daemon_proc.events = Some(waiter.wait_final_event("daemon-bidi-stream-done")?);

    Ok(())
}

#[test]
#[timeout(30000)]
fn reattach_resets_stale_flags_and_restores_stack() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_screen.toml", DaemonArgs::default())
        .context("starting daemon proc")?;
    let mut waiter = daemon_proc
        .events
        .take()
        .unwrap()
        .waiter(["daemon-bidi-stream-done", "daemon-bidi-stream-done"]);

    {
        let mut t1 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t1.complete_handshake()?;
        // Push 1 (`CSI > 1 u`), push 2 (`CSI > 2 u`), pop 1 (`CSI < 1 u`) ->
        // top is 1.
        t1.run_cmd("printf '\\033[>1u\\033[>2u\\033[<1u'; echo READY1")?;
        t1.wait_until_bytes(b"READY1")?;
        assert_eq!(t1.flags(), 1);
        t1.detach_with(LEGACY_CTRL_SPACE_CTRL_Q)?;
    }
    waiter.wait_event("daemon-bidi-stream-done")?;

    {
        let mut t2 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?
        .with_initial_flags(&[7]);
        t2.complete_handshake()?;
        assert_eq!(t2.flags(), 1);

        // `CSI < 1 u` pops the remaining entry so flags return to 0.
        t2.run_cmd("printf '\\033[<1u'; echo READY2")?;
        t2.wait_until_bytes(b"READY2")?;
        assert_eq!(t2.flags(), 0);
        t2.detach_with(LEGACY_CTRL_SPACE_CTRL_Q)?;
    }
    daemon_proc.events = Some(waiter.wait_final_event("daemon-bidi-stream-done")?);

    {
        let mut t3 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?
        .with_initial_flags(&[7]);
        t3.complete_handshake()?;
        assert_eq!(t3.flags(), 0);
    }

    Ok(())
}

#[test]
#[timeout(30000)]
fn handshake_timeout_falls_back_to_legacy() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_screen.toml", DaemonArgs::default())
        .context("starting daemon proc")?;

    let mut t1 =
        FakeTerminal::new(daemon_proc.attach("sess", Default::default())?, TerminalMode::Silent)?;
    t1.complete_handshake()?;

    // `CSI > 1 u` pushes kitty flag 1 (disambiguate escape codes); `cat -v`
    // echoes ESC bytes visibly as `^[`.
    t1.run_cmd("stty -echo -icanon -isig -ixon; printf '\\033[>1uREADY\\n'; exec cat -v")?;
    t1.wait_until_bytes(b"READY")?;

    // Kitty-encoded Ctrl-Space (32;5) + Ctrl-q (113;5) should pass through
    // verbatim after a timed-out handshake falls back to legacy mode.
    t1.send_raw(b"\x1b[32;5u\x1b[113;5uEND\n")?;
    t1.wait_until_bytes(b"^[[32;5u^[[113;5uEND")?;

    t1.detach_with(LEGACY_CTRL_SPACE_CTRL_Q)?;

    Ok(())
}
