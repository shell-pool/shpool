// Copyright 2024 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use shpool_protocol::TtySize;
use tracing::info;

use crate::config::{self, SessionRestoreEngine, SessionRestoreMode};

// To prevent data getting dropped, we set this to be large, but we don't want
// to use u16::MAX, since the vt100 crate eagerly fills in its rows, and doing
// so is very memory intensive. The right fix is to get the vt100 crate to
// lazily initialize its rows, but that is likely a bunch of work.
const VTERM_WIDTH: u16 = 1024;

/// Some session shpool specific config getters
trait ConfigExt {
    /// Effective vterm width.
    ///
    /// See also `VTERM_WIDTH`.
    fn vterm_width(&self) -> u16;
}

impl ConfigExt for config::Manager {
    fn vterm_width(&self) -> u16 {
        let config = self.get();
        config.vt100_output_spool_width.unwrap_or(VTERM_WIDTH)
    }
}

pub(crate) trait SessionSpool {
    /// Resizes the internal representation to new tty size.
    fn resize(&mut self, size: TtySize);

    /// Return an attacher for restoring the terminal contents.
    ///
    /// If None, then the caller should fall back on restore_buffer.
    fn attacher(&mut self) -> Option<shpool_vterm::Attacher> {
        None
    }

    /// Return the underlying vterm, if this spool is backed by one, for driving
    /// an [`shpool_vterm::Attacher`] returned by [`Self::attacher`].
    fn term_mut(&mut self) -> Option<&mut shpool_vterm::Term> {
        None
    }

    /// Gets a byte sequence to restore the on-screen session content.
    ///
    /// The returned sequence is expected to be able to restore the screen
    /// content regardless of any prior screen state. It thus mostly likely
    /// includes some terminal control codes to reset the screen from any
    /// state back to a known good state.
    ///
    /// Note that what exactly is restored is determined by the implementation,
    /// and thus can vary from do nothing to a few lines to a full screen,
    /// etc.
    fn restore_buffer(&self) -> Vec<u8>;

    /// Gets a byte sequence to reset the attached terminal back to clean
    /// defaults on a graceful detach, without mutating the spool's session
    /// state.
    fn detach_restore_codes(&self) -> Vec<u8> {
        vec![]
    }

    /// Process bytes from pty master.
    fn process(&mut self, bytes: &[u8]);

    /// The current window title, or None if it is unset or empty. The title is
    /// not checked to be UTF-8.
    fn window_title(&self) -> Option<&[u8]>;
}

/// A spool that doesn't do anything.
pub struct NullSpool;
impl SessionSpool for NullSpool {
    fn resize(&mut self, _: TtySize) {}

    fn restore_buffer(&self) -> Vec<u8> {
        info!("generating null restore buf");
        vec![]
    }

    fn process(&mut self, _: &[u8]) {}

    fn window_title(&self) -> Option<&[u8]> {
        None
    }
}

/// A spool that restores the last screenful of content using shpool_vt100.
pub struct Vt100Screen {
    parser: shpool_vt100::Parser,
    /// Other options will be read dynamically from config.
    config: config::Manager,
}

impl SessionSpool for Vt100Screen {
    fn resize(&mut self, size: TtySize) {
        self.parser.screen_mut().set_size(size.rows, self.config.vterm_width());
    }

    fn restore_buffer(&self) -> Vec<u8> {
        let (rows, cols) = self.parser.screen().size();
        info!("computing screen restore buf with (rows={}, cols={})", rows, cols);
        // The screen contents alone do not tell a freshly attached terminal
        // which input modes the application enabled (bracketed paste,
        // application cursor/keypad, mouse protocol). Without them a paste
        // into a reattached session arrives unbracketed: terminals flag it
        // as unsafe and every newline submits early. Replay the tracked
        // input modes after the contents.
        let mut buf = self.parser.screen().contents_formatted();
        buf.extend(self.parser.screen().input_mode_formatted());
        buf
    }

    fn process(&mut self, bytes: &[u8]) {
        self.parser.process(bytes)
    }

    fn window_title(&self) -> Option<&[u8]> {
        Some(self.parser.screen().title().as_bytes())
            .filter(|window_title| !window_title.is_empty())
    }
}

/// A spool that restores the last n lines of content using shpool_vt100.
pub struct Vt100Lines {
    parser: shpool_vt100::Parser,
    /// How many lines to restore
    nlines: u16,
    /// Other options will be read dynamically from config.
    config: config::Manager,
}

impl SessionSpool for Vt100Lines {
    fn resize(&mut self, size: TtySize) {
        self.parser.screen_mut().set_size(size.rows, self.config.vterm_width());
    }

    fn restore_buffer(&self) -> Vec<u8> {
        let (rows, cols) = self.parser.screen().size();
        info!("computing lines({}) restore buf with (rows={}, cols={})", self.nlines, rows, cols);
        // See Vt100Screen::restore_buffer: input modes must ride along with
        // the restored contents or the attached terminal loses bracketed
        // paste (and friends) across a reattach.
        let mut buf = self.parser.screen().last_n_rows_contents_formatted(self.nlines);
        buf.extend(self.parser.screen().input_mode_formatted());
        buf
    }

    fn process(&mut self, bytes: &[u8]) {
        self.parser.process(bytes)
    }

    fn window_title(&self) -> Option<&[u8]> {
        Some(self.parser.screen().title().as_bytes())
            .filter(|window_title| !window_title.is_empty())
    }
}

/// A spool that restores the last screenful of content using shpool-vterm.
pub struct Vterm {
    term: shpool_vterm::Term,
    mode: SessionRestoreMode,
}

impl SessionSpool for Vterm {
    fn resize(&mut self, size: TtySize) {
        self.term
            .resize(shpool_vterm::Size { height: size.rows as usize, width: size.cols as usize });
    }

    fn attacher(&mut self) -> Option<shpool_vterm::Attacher> {
        match self.mode {
            SessionRestoreMode::Simple => None,
            SessionRestoreMode::Screen => {
                Some(self.term.attacher(shpool_vterm::ContentRegion::Screen))
            }
            SessionRestoreMode::Lines(nlines) => {
                Some(self.term.attacher(shpool_vterm::ContentRegion::BottomLines(nlines as usize)))
            }
        }
    }

    fn term_mut(&mut self) -> Option<&mut shpool_vterm::Term> {
        Some(&mut self.term)
    }

    fn restore_buffer(&self) -> Vec<u8> {
        match self.mode {
            SessionRestoreMode::Simple => vec![],
            SessionRestoreMode::Screen => self.term.contents(shpool_vterm::ContentRegion::Screen),
            SessionRestoreMode::Lines(nlines) => {
                self.term.contents(shpool_vterm::ContentRegion::BottomLines(nlines as usize))
            }
        }
    }

    fn detach_restore_codes(&self) -> Vec<u8> {
        self.term.detach_restore_codes()
    }

    fn process(&mut self, bytes: &[u8]) {
        self.term.process(bytes);
    }

    fn window_title(&self) -> Option<&[u8]> {
        self.term.title()
    }
}

/// Creates a spool given a `mode`.
pub fn new(
    config: config::Manager,
    size: &TtySize,
    scrollback_lines: usize,
    session_name: &str,
) -> Box<dyn SessionSpool + 'static> {
    let restore_engine = config.get().session_restore_engine.clone().unwrap_or_default();
    let mode = config.get().session_restore_mode.clone().unwrap_or_default();
    let vterm_width = config.vterm_width();
    match (mode, restore_engine) {
        (SessionRestoreMode::Simple, _) => Box::new(NullSpool),
        (SessionRestoreMode::Screen, SessionRestoreEngine::Vt100) => Box::new(Vt100Screen {
            parser: shpool_vt100::Parser::new(size.rows, vterm_width, scrollback_lines),
            config,
        }),
        (SessionRestoreMode::Lines(nlines), SessionRestoreEngine::Vt100) => Box::new(Vt100Lines {
            parser: shpool_vt100::Parser::new(size.rows, vterm_width, scrollback_lines),
            nlines,
            config,
        }),
        (mode, SessionRestoreEngine::Vterm) => {
            let mut term = shpool_vterm::Term::new(
                scrollback_lines,
                shpool_vterm::Size { width: size.cols as usize, height: size.rows as usize },
            );
            term.tag(String::from(session_name));
            Box::new(Vterm { term, mode })
        }
    }
}
