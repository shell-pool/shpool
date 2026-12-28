use std::{
    collections::BTreeSet,
    io::{self, Read},
    process::ChildStdout,
    thread, time,
};

use anyhow::{anyhow, Context};

use super::attach;

const READ_TIMEOUT: time::Duration = time::Duration::from_secs(5);
const POLL_SLEEP: time::Duration = time::Duration::from_millis(10);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TerminalMode {
    Kitty,
    Legacy,
    Silent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParseState {
    Normal,
    Esc,
    Csi,
}

/// Minimal simulated terminal wrapped around `shpool attach` stdio pipes.
///
/// Tracks the kitty keyboard protocol flag stacks for both the main and alt
/// screens and responds to `CSI ? u` (kitty flags query) and `CSI c` (primary
/// device attributes) according to [`TerminalMode`].
pub struct FakeTerminal {
    pub proc: attach::Proc,
    stdout: ChildStdout,
    mode: TerminalMode,
    state: ParseState,
    csi_buf: Vec<u8>,
    pub raw_out: Vec<u8>,
    alt_screen: bool,
    dec_private_modes: BTreeSet<u16>,
    main_stack: Vec<u16>,
    alt_stack: Vec<u16>,
    pub kitty_queries: usize,
    pub da_queries: usize,
    pub saw_kitty_control: bool,
}

impl FakeTerminal {
    pub fn new(mut proc: attach::Proc, mode: TerminalMode) -> anyhow::Result<Self> {
        let stdout = proc.proc.stdout.take().ok_or_else(|| anyhow!("missing stdout"))?;
        nix::fcntl::fcntl(&stdout, nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK))
            .context("setting stdout nonblocking")?;
        Ok(Self {
            proc,
            stdout,
            mode,
            state: ParseState::Normal,
            csi_buf: Vec::new(),
            raw_out: Vec::new(),
            alt_screen: false,
            dec_private_modes: BTreeSet::new(),
            main_stack: Vec::new(),
            alt_stack: Vec::new(),
            kitty_queries: 0,
            da_queries: 0,
            saw_kitty_control: false,
        })
    }

    pub fn with_initial_flags(mut self, flags: &[u16]) -> Self {
        self.main_stack = flags.to_vec();
        self
    }

    fn active_stack(&self) -> &[u16] {
        if self.alt_screen {
            &self.alt_stack
        } else {
            &self.main_stack
        }
    }

    fn active_stack_mut(&mut self) -> &mut Vec<u16> {
        if self.alt_screen {
            &mut self.alt_stack
        } else {
            &mut self.main_stack
        }
    }

    pub fn flags(&self) -> u16 {
        self.active_stack().last().copied().unwrap_or(0)
    }

    pub fn alt_screen(&self) -> bool {
        self.alt_screen
    }

    pub fn dec_private_mode(&self, mode: u16) -> bool {
        self.dec_private_modes.contains(&mode)
    }

    pub fn active_mouse_modes(&self) -> Vec<u16> {
        const MOUSE_MODES: [u16; 9] = [9, 1000, 1001, 1002, 1003, 1005, 1006, 1015, 1016];
        MOUSE_MODES.into_iter().filter(|m| self.dec_private_modes.contains(m)).collect()
    }

    pub fn send_raw(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.proc.run_raw(bytes.to_vec())
    }

    pub fn run_cmd(&mut self, cmd: &str) -> anyhow::Result<()> {
        self.proc.run_cmd(cmd)
    }

    /// Drive the vterm iterative attach handshake until it finishes.
    pub fn complete_handshake(&mut self) -> anyhow::Result<()> {
        match self.mode {
            TerminalMode::Kitty => {
                // First round probes kitty support + DA; second round verifies
                // the replayed kitty flags after the restore buffer.
                self.wait_until(|t| t.da_queries >= 1 && t.kitty_queries >= 2, "kitty handshake")?;
            }
            TerminalMode::Legacy => {
                self.wait_until(|t| t.da_queries >= 1, "legacy DA probe")?;
                // Wait for the restore buffer emitted after DA (`CSI H` cursor
                // home, `ESC 7` DECSC save cursor, `CSI J` erase to end of
                // display) so we can check that no kitty control sequences were
                // sent.
                self.wait_until_bytes(b"\x1b[H\x1b7\x1b[J")?;
            }
            TerminalMode::Silent => {
                self.wait_until(|t| t.da_queries >= 1, "silent DA probe")?;
                // Wait for the restore buffer (`CSI H`, `ESC 7`, `CSI J`) sent
                // once the probe times out.
                self.wait_until_bytes(b"\x1b[H\x1b7\x1b[J")?;
            }
        }
        Ok(())
    }

    /// Detach by sending `bytes` and waiting for the attach process to exit
    /// cleanly without closing stdin prematurely.
    pub fn detach_with(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.send_raw(bytes)?;
        self.wait_clean_exit()
    }

    pub fn wait_clean_exit(&mut self) -> anyhow::Result<()> {
        let status = self.drain_and_wait()?;
        assert!(status.success(), "expected clean detach, got {status:?}");
        Ok(())
    }

    pub fn drain_and_wait(&mut self) -> anyhow::Result<std::process::ExitStatus> {
        // Drain any remaining output written before the attach process exits
        // (such as detach restore escape codes) while keeping stdin open so we
        // verify the daemon disconnected us rather than reacting to stdin EOF.
        let _stdin = self.proc.proc.stdin.take();
        self.drain_until_eof()?;
        self.proc.proc.wait().context("waiting for attach proc")
    }

    fn drain_until_eof(&mut self) -> anyhow::Result<()> {
        let start = time::Instant::now();
        let mut buf = [0u8; 4096];
        loop {
            match self.stdout.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    let chunk = buf[..n].to_vec();
                    self.feed(&chunk)?;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if start.elapsed() > READ_TIMEOUT {
                        return Err(anyhow!(
                            "timed out waiting for EOF; raw_out={:?}",
                            String::from_utf8_lossy(&self.raw_out)
                        ));
                    }
                    thread::sleep(POLL_SLEEP);
                }
                Err(e) => return Err(e).context("draining attach stdout"),
            }
        }
    }

    pub fn wait_until_bytes(&mut self, needle: &[u8]) -> anyhow::Result<()> {
        let label = format!("bytes {:?}", String::from_utf8_lossy(needle));
        self.wait_until(|t| t.raw_out.windows(needle.len()).any(|w| w == needle), &label)
    }

    pub fn wait_until<F>(&mut self, mut pred: F, what: &str) -> anyhow::Result<()>
    where
        F: FnMut(&Self) -> bool,
    {
        let start = time::Instant::now();
        let mut buf = [0u8; 4096];
        loop {
            if pred(self) {
                return Ok(());
            }
            match self.stdout.read(&mut buf) {
                Ok(0) => {
                    if pred(self) {
                        return Ok(());
                    }
                    return Err(anyhow!(
                        "EOF while waiting for {what}; raw_out={:?}",
                        String::from_utf8_lossy(&self.raw_out)
                    ));
                }
                Ok(n) => {
                    let chunk = buf[..n].to_vec();
                    self.feed(&chunk)?;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if start.elapsed() > READ_TIMEOUT {
                        return Err(anyhow!(
                            "timed out waiting for {what} (kitty_queries={}, da_queries={}, flags={}); raw_out={:?}",
                            self.kitty_queries,
                            self.da_queries,
                            self.flags(),
                            String::from_utf8_lossy(&self.raw_out)
                        ));
                    }
                    thread::sleep(POLL_SLEEP);
                }
                Err(e) => return Err(e).context("reading attach stdout"),
            }
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.raw_out.extend_from_slice(bytes);
        for &b in bytes {
            match self.state {
                ParseState::Normal => {
                    if b == 0x1b {
                        // ESC
                        self.state = ParseState::Esc;
                    }
                }
                ParseState::Esc => {
                    if b == b'[' {
                        self.csi_buf.clear();
                        self.state = ParseState::Csi;
                    } else if b != 0x1b {
                        self.state = ParseState::Normal;
                    }
                }
                ParseState::Csi => {
                    // ECMA-48 CSI parameter/intermediate bytes: 0x20..=0x3f.
                    // Final byte terminating the sequence: 0x40..=0x7e.
                    if matches!(b, 0x20..=0x3f) && self.csi_buf.len() < 64 {
                        self.csi_buf.push(b);
                    } else if matches!(b, 0x40..=0x7e) {
                        let params = self.csi_buf.clone();
                        self.state = ParseState::Normal;
                        self.handle_csi(&params, b)?;
                    } else {
                        self.state = ParseState::Normal;
                    }
                }
            }
        }
        Ok(())
    }

    fn handle_csi(&mut self, params: &[u8], final_byte: u8) -> anyhow::Result<()> {
        match (params, final_byte) {
            // `CSI ? u`: kitty keyboard flags query; reply `CSI ? <flags> u`.
            (b"?", b'u') => {
                self.kitty_queries += 1;
                if self.mode == TerminalMode::Kitty {
                    let reply = format!("\x1b[?{}u", self.flags());
                    self.send_raw(reply.as_bytes())?;
                }
            }
            // `CSI c` / `CSI 0 c`: DA1 primary device attributes query.
            // Reply `CSI ? 62 ; 22 c` (VT220 with ANSI color).
            (b"", b'c') | (b"0", b'c') => {
                self.da_queries += 1;
                if self.mode != TerminalMode::Silent {
                    self.send_raw(b"\x1b[?62;22c")?;
                }
            }
            // DECSET / DECRST (`CSI ? p1 ; p2 ; ... h` / `l`), including alt
            // screen, mouse reporting, focus reporting, and bracketed paste.
            (p, b'h' | b'l') if p.starts_with(b"?") => {
                let enable = final_byte == b'h';
                if let Ok(body) = std::str::from_utf8(&p[1..]) {
                    for part in body.split(';') {
                        let Ok(mode) = part.parse::<u16>() else {
                            continue;
                        };
                        if enable {
                            self.dec_private_modes.insert(mode);
                        } else {
                            self.dec_private_modes.remove(&mode);
                        }
                        if matches!(mode, 47 | 1047 | 1049) {
                            self.alt_screen = enable;
                        }
                    }
                }
            }
            // `CSI > [flags] u`: push kitty keyboard flags (default 0).
            (p, b'u') if p.starts_with(b">") => {
                self.saw_kitty_control = true;
                if self.mode == TerminalMode::Kitty {
                    let val = parse_u16_or(&p[1..], 0);
                    self.active_stack_mut().push(val);
                }
            }
            // `CSI < [count] u`: pop `count` kitty keyboard stack entries
            // (default 1).
            (p, b'u') if p.starts_with(b"<") => {
                self.saw_kitty_control = true;
                if self.mode == TerminalMode::Kitty {
                    let count = parse_u16_or(&p[1..], 1) as usize;
                    let stack = self.active_stack_mut();
                    let new_len = stack.len().saturating_sub(count);
                    stack.truncate(new_len);
                }
            }
            // `CSI = <flags>[;<mode>] u`: set kitty keyboard flags on the
            // active screen (mode 1 = replace, 2 = OR/set, 3 = AND-NOT/clear).
            (p, b'u') if p.starts_with(b"=") => {
                self.saw_kitty_control = true;
                if self.mode == TerminalMode::Kitty {
                    let body = std::str::from_utf8(&p[1..]).unwrap_or("");
                    let mut parts = body.split(';');
                    let flags = parts.next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
                    let mode = parts.next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(1);
                    let cur = self.flags();
                    let next = match mode {
                        1 => flags,
                        2 => cur | flags,
                        3 => cur & !flags,
                        _ => cur,
                    };
                    let stack = self.active_stack_mut();
                    if let Some(top) = stack.last_mut() {
                        *top = next;
                    } else if next != 0 {
                        stack.push(next);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn parse_u16_or(bytes: &[u8], default: u16) -> u16 {
    std::str::from_utf8(bytes).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}
