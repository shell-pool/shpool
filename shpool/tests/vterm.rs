#![allow(clippy::literal_string_with_formatting_args)]

use anyhow::Context;
use ntest::timeout;

mod support;

use crate::support::{
    daemon::DaemonArgs,
    fake_terminal::{FakeTerminal, TerminalMode},
};

const KITTY_CTRL_SPACE_CTRL_Q: &[u8] = b"\x1b[32;5u\x1b[113;5u";
const LEGACY_CTRL_SPACE_CTRL_Q: &[u8] = &[0, 17];

#[test]
#[timeout(30000)]
fn screen_restore() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_screen.toml", DaemonArgs::default())
        .context("starting daemon proc")?;
    let bidi_done_w = daemon_proc.events.take().unwrap().waiter(["daemon-bidi-stream-done"]);

    {
        let mut attach_proc =
            daemon_proc.attach("sh1", Default::default()).context("starting attach proc")?;
        let mut line_matcher = attach_proc.line_matcher()?;

        attach_proc.run_cmd("echo foo")?;
        line_matcher.scan_until_re("foo$")?;
    }

    // wait until the daemon has noticed that the connection
    // has dropped before we attempt to open the connection again
    daemon_proc.events = Some(bidi_done_w.wait_final_event("daemon-bidi-stream-done")?);

    {
        let mut attach_proc =
            daemon_proc.attach("sh1", Default::default()).context("starting attach proc")?;
        let mut line_matcher = attach_proc.line_matcher()?;

        // the re-attach should redraw the screen for us, so we should
        // get a line with "foo" as part of the re-drawn screen.
        line_matcher.scan_until_re("foo$")?;

        attach_proc.proc.kill()?;
    }

    Ok(())
}

#[test]
#[timeout(30000)]
fn lines_restore() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_lines.toml", DaemonArgs::default())
        .context("starting daemon proc")?;
    let bidi_done_w = daemon_proc.events.take().unwrap().waiter(["daemon-bidi-stream-done"]);

    {
        let mut attach_proc =
            daemon_proc.attach("sh1", Default::default()).context("starting attach proc")?;
        let mut line_matcher = attach_proc.line_matcher()?;

        attach_proc.run_cmd("echo foo")?;
        line_matcher.scan_until_re("foo$")?;
    }

    // wait until the daemon has noticed that the connection
    // has dropped before we attempt to open the connection again
    daemon_proc.events = Some(bidi_done_w.wait_final_event("daemon-bidi-stream-done")?);

    {
        let mut attach_proc =
            daemon_proc.attach("sh1", Default::default()).context("starting attach proc")?;
        let mut line_matcher = attach_proc.line_matcher()?;

        // the re-attach should redraw the last 2 lines for us, so we should
        // get a line with "foo" as part of the re-drawn screen.
        line_matcher.scan_until_re("foo$")?;
    }

    Ok(())
}

/// Regression test: detaching via keybinding while an app has enabled mouse
/// reporting, focus reporting, bracketed paste, and the kitty keyboard protocol
/// must reset those modes on the detaching terminal without clearing the
/// session's tracked state for future reattaches.
#[test]
#[timeout(30000)]
fn keybinding_detach_resets_terminal_modes() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_screen.toml", DaemonArgs::default())
        .context("starting daemon proc")?;
    let bidi_done_w = daemon_proc.events.take().unwrap().waiter(["daemon-bidi-stream-done"]);

    {
        let mut t1 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t1.complete_handshake()?;

        // Simulate an inline app turning on mouse reporting, focus reporting,
        // bracketed paste, and kitty keyboard mode.
        t1.run_cmd(
            "printf '\\033[?1000;1002;1003;1006h\\033[?1004h\\033[?2004h\\033[>1u'; echo READY",
        )?;
        t1.wait_until_bytes(b"READY")?;
        assert_eq!(t1.active_mouse_modes(), vec![1000, 1002, 1003, 1006]);
        assert!(t1.dec_private_mode(1004));
        assert!(t1.dec_private_mode(2004));
        assert_eq!(t1.flags(), 1);

        t1.detach_with(KITTY_CTRL_SPACE_CTRL_Q)?;

        // Graceful detach must restore the client terminal back to clean
        // defaults so moving the mouse or typing in the outer shell does not
        // emit escape-sequence garbage.
        assert_eq!(
            t1.active_mouse_modes(),
            Vec::<u16>::new(),
            "mouse modes left enabled on detach"
        );
        assert!(!t1.dec_private_mode(1004), "focus reporting left enabled on detach");
        assert!(!t1.dec_private_mode(2004), "bracketed paste left enabled on detach");
        assert_eq!(t1.flags(), 0, "kitty keyboard flags left enabled on detach");
    }

    daemon_proc.events = Some(bidi_done_w.wait_final_event("daemon-bidi-stream-done")?);

    // Reattaching must still restore all of the session's active modes.
    {
        let mut t2 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t2.complete_handshake()?;
        assert_eq!(t2.active_mouse_modes(), vec![1000, 1002, 1003, 1006]);
        assert!(t2.dec_private_mode(1004));
        assert!(t2.dec_private_mode(2004));
        assert_eq!(t2.flags(), 1);
    }

    Ok(())
}

/// Regression test: detaching via `shpool detach` while an app is on the alt
/// screen with mouse reporting and kitty keyboard flags enabled must leave the
/// alt screen and reset modes on the detaching client, while keeping them for
/// the next reattach.
#[test]
#[timeout(30000)]
fn cli_detach_resets_alt_screen_and_modes() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_screen.toml", DaemonArgs::default())
        .context("starting daemon proc")?;
    let bidi_done_w = daemon_proc.events.take().unwrap().waiter(["daemon-bidi-stream-done"]);

    {
        let mut t1 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t1.complete_handshake()?;

        t1.run_cmd("printf '\\033[?1049h\\033[?1000;1006h\\033[>1u'; echo READY")?;
        t1.wait_until_bytes(b"READY")?;
        assert!(t1.alt_screen());
        assert_eq!(t1.active_mouse_modes(), vec![1000, 1006]);
        assert_eq!(t1.flags(), 1);

        let out = daemon_proc.detach(vec![String::from("sess")])?;
        assert!(out.status.success(), "shpool detach failed");

        t1.wait_clean_exit()?;

        assert!(!t1.alt_screen(), "alt screen left active on detach");
        assert_eq!(
            t1.active_mouse_modes(),
            Vec::<u16>::new(),
            "mouse modes left enabled on detach"
        );
        assert_eq!(t1.flags(), 0, "kitty keyboard flags left enabled on detach");
    }

    daemon_proc.events = Some(bidi_done_w.wait_final_event("daemon-bidi-stream-done")?);

    {
        let mut t2 = FakeTerminal::new(
            daemon_proc.attach("sess", Default::default())?,
            TerminalMode::Kitty,
        )?;
        t2.complete_handshake()?;
        assert!(t2.alt_screen());
        assert_eq!(t2.active_mouse_modes(), vec![1000, 1006]);
        assert_eq!(t2.flags(), 1);
    }

    Ok(())
}

/// Regression test: a legacy terminal (without kitty keyboard support) must
/// still have mouse modes reset on detach without receiving kitty keyboard
/// control sequences.
#[test]
#[timeout(30000)]
fn legacy_terminal_detach_resets_mouse_without_kitty_codes() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_screen.toml", DaemonArgs::default())
        .context("starting daemon proc")?;

    let mut t1 =
        FakeTerminal::new(daemon_proc.attach("sess", Default::default())?, TerminalMode::Legacy)?;
    t1.complete_handshake()?;
    assert!(!t1.saw_kitty_control);

    t1.run_cmd("printf '\\033[?1000;1006h'; echo READY")?;
    t1.wait_until_bytes(b"READY")?;
    assert_eq!(t1.active_mouse_modes(), vec![1000, 1006]);

    t1.detach_with(LEGACY_CTRL_SPACE_CTRL_Q)?;

    assert_eq!(t1.active_mouse_modes(), Vec::<u16>::new(), "mouse modes left enabled on detach");
    assert!(!t1.saw_kitty_control, "legacy terminal should not receive kitty keyboard codes");

    Ok(())
}

/// Regression test: killing an attached session while an app has enabled alt
/// screen, mouse reporting, and kitty keyboard mode must still reset the
/// client terminal before exiting.
#[test]
#[timeout(30000)]
fn kill_resets_terminal_modes() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("vterm_screen.toml", DaemonArgs::default())
        .context("starting daemon proc")?;

    let mut t1 =
        FakeTerminal::new(daemon_proc.attach("sess", Default::default())?, TerminalMode::Kitty)?;
    t1.complete_handshake()?;

    t1.run_cmd("printf '\\033[?1049h\\033[?1000;1006h\\033[>1u'; echo READY")?;
    t1.wait_until_bytes(b"READY")?;
    assert!(t1.alt_screen());
    assert_eq!(t1.active_mouse_modes(), vec![1000, 1006]);
    assert_eq!(t1.flags(), 1);

    let out = daemon_proc.kill(vec![String::from("sess")])?;
    assert!(out.status.success(), "shpool kill failed");

    let _status = t1.drain_and_wait()?;

    assert!(!t1.alt_screen(), "alt screen left active on kill");
    assert_eq!(t1.active_mouse_modes(), Vec::<u16>::new(), "mouse modes left enabled on kill");
    assert_eq!(t1.flags(), 0, "kitty keyboard flags left enabled on kill");

    Ok(())
}
