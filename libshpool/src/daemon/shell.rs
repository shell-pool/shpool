// Copyright 2023 Google LLC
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

use std::{
    io,
    io::{Read, Write},
    net,
    ops::Add,
    os::{fd::AsFd, unix::net::UnixStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread, time,
    time::Duration,
};

use anyhow::{anyhow, Context};
use nix::{poll, poll::PollFlags, sys::signal, unistd::Pid};
use parking_lot::Mutex;
use shpool_protocol::{Attachment, Chunk, ChunkKind, MaybeSwitch, TtySize};
use tracing::{debug, error, info, instrument, span, trace, warn, Level};

use crate::{
    common, consts,
    daemon::{
        config, events, exit_notify::ExitNotifier, keybindings, pager::PagerCtl, shell_inject,
        show_motd,
    },
    protocol,
    protocol::ChunkExt as _,
    session_restore,
    session_restore::SessionSpool,
    test_hooks,
    tty::TtySizeExt as _,
};

const SHELL_KILL_TIMEOUT: time::Duration = time::Duration::from_millis(500);

const SHELL_EXIT_WAIT_DUR: time::Duration = time::Duration::from_millis(500);

const SUPERVISOR_POLL_DUR: time::Duration = time::Duration::from_millis(300);

// Chosen experimentally. This value is small enough that no human will likely
// recognize it, and it seems to be large enough that emacs consistently picks
// up the "jiggle" trick where we oversize the pty then put it back to the right
// size.
const REATTACH_RESIZE_DELAY: time::Duration = time::Duration::from_millis(50);

// The shell->client thread should poll frequently so detach/reattach control
// messages are noticed quickly without spinning the CPU.
const SHELL_TO_CLIENT_POLL_MS: u16 = 50;

// How long to wait before giving up while trying to talk to the
// shell->client thread.
const SHELL_TO_CLIENT_CTL_TIMEOUT: time::Duration = time::Duration::from_millis(300);

// How long to wait for a terminal to respond to a single round of attach
// probes before timing out the round and proceeding with the restore.
const ATTACH_PROBE_TIMEOUT: time::Duration = time::Duration::from_millis(500);

/// Lifecycle state tracking when sessions were last connected/disconnected and
/// by whom. The fields update in lockstep, so they live behind a single private
/// lock that only this type's methods take, exactly once per update or read.
#[derive(Debug, Default)]
pub struct SessionLifecycle {
    state: Mutex<SessionLifecycleState>,
}

impl SessionLifecycle {
    /// Record a client attaching to the session.
    pub fn record_attached(&self, attachment: Attachment) {
        let mut state = self.state.lock();
        state.last_connected_at = Some(time::SystemTime::now());
        state.attachment = Some(attachment);
    }

    /// Record the attached client going away.
    pub fn record_detached(&self) {
        let mut state = self.state.lock();
        state.last_disconnected_at = Some(time::SystemTime::now());
        state.attachment = None;
    }

    /// Return a copy of the current lifecycle state.
    pub fn snapshot(&self) -> SessionLifecycleState {
        self.state.lock().clone()
    }
}

/// A session's lifecycle data, handed out by value via
/// [`SessionLifecycle::snapshot`].
#[derive(Clone, Debug, Default)]
pub struct SessionLifecycleState {
    pub last_connected_at: Option<time::SystemTime>,
    pub last_disconnected_at: Option<time::SystemTime>,
    /// This session's attachment, if any. An `Option` here, but reported by
    /// `handle_list` as a list so the wire can grow to multiple attachments
    /// without a breaking change. Kept here rather than in `inner` because a
    /// client holds `inner` while attached, which would otherwise prevent
    /// `handle_list` from reading it while a client is attached.
    pub attachment: Option<Attachment>,
}

/// A clone of the currently attached client's socket, keyed by connection id.
/// Kept outside [`ShellToClientCtl`] so detach callers can shut the socket down
/// directly when `shell->client` is blocked writing to a stalled client.
#[derive(Debug, Default)]
pub struct ActiveClient {
    state: Mutex<Option<(usize, UnixStream)>>,
}

impl ActiveClient {
    pub(crate) fn set(&self, conn_id: usize, stream: UnixStream) -> ActiveClientGuard<'_> {
        *self.state.lock() = Some((conn_id, stream));
        ActiveClientGuard { active: self, conn_id }
    }

    pub(crate) fn conn_id(&self) -> Option<usize> {
        self.state.lock().as_ref().map(|(id, _)| *id)
    }

    /// Shut down the active client socket if it still matches `conn_id`.
    /// Returns `true` if a matching socket was present and shut down.
    pub(crate) fn shutdown_if(&self, conn_id: usize) -> anyhow::Result<bool> {
        let stream = {
            let mut state = self.state.lock();
            if state.as_ref().is_some_and(|(id, _)| *id == conn_id) {
                state.take().map(|(_, s)| s)
            } else {
                None
            }
        };
        match stream {
            Some(stream) => {
                shutdown_socket(&stream, net::Shutdown::Both)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

pub(crate) struct ActiveClientGuard<'a> {
    active: &'a ActiveClient,
    conn_id: usize,
}

impl Drop for ActiveClientGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.active.state.lock();
        if state.as_ref().is_some_and(|(id, _)| *id == self.conn_id) {
            *state = None;
        }
    }
}

/// Session represent a shell session
#[derive(Debug)]
pub struct Session {
    pub started_at: time::SystemTime,
    pub lifecycle: SessionLifecycle,
    pub child_pid: libc::pid_t,
    pub child_exit_notifier: Arc<ExitNotifier>,
    pub shell_to_client_ctl: Arc<Mutex<ShellToClientCtl>>,
    pub active_client: Arc<ActiveClient>,
    /// Asks the shell->client thread for the session's [`SessionMetadata`]. It
    /// is kept here rather than in [`ShellToClientCtl`] so that requesters
    /// don't wait for that lock.
    pub fetch_metadata: crossbeam_channel::Sender<MetadataRequest>,
    pub pager_ctl: Arc<Mutex<Option<PagerCtl>>>,
    /// Mutable state with the lock held by the servicing handle_attach thread
    /// while a tty is attached to the session. Probing the mutex can be used
    /// to determine if someone is currently attached to the session.
    pub inner: Arc<Mutex<SessionInner>>,
}

impl Session {
    /// Kill the session, first sending a SIGHUP and then resorting to a
    /// SIGKILL if that doesn't work (SIGTERM doesn't really work on shells).
    #[instrument(skip_all)]
    pub fn kill(&self) -> anyhow::Result<()> {
        // SIGHUP is a signal to indicate that the terminal has disconnected
        // from a process. We can't use the normal SIGTERM graceful-shutdown
        // signal since shells just forward those to their child process,
        // but for shells SIGHUP serves as the graceful shutdown signal.
        match signal::kill(Pid::from_raw(self.child_pid), Some(signal::Signal::SIGHUP)) {
            // ESRCH means "no such process", so the child is already gone and
            // there is nothing left to kill.
            Err(nix::errno::Errno::ESRCH) => return Ok(()),
            res => res.context("sending SIGHUP to child proc")?,
        }

        if self.child_exit_notifier.wait(Some(SHELL_KILL_TIMEOUT)).is_none() {
            info!("child failed to exit within kill timeout, no longer being polite");
            match signal::kill(Pid::from_raw(self.child_pid), Some(signal::Signal::SIGKILL)) {
                // ESRCH means "no such process", so the child exited on its own
                // between the SIGHUP and now.
                Err(nix::errno::Errno::ESRCH) => return Ok(()),
                res => res.context("sending SIGKILL to child proc")?,
            }
        }

        Ok(())
    }
}

/// ShellSessionInner contains values that the pipe thread needs to be
/// able to mutate and fully control.
#[derive(Debug)]
pub struct SessionInner {
    pub name: String, // to improve logging
    pub shell_to_client_ctl: Arc<Mutex<ShellToClientCtl>>,
    pub active_client: Arc<ActiveClient>,
    pub pty_master: shpool_pty::fork::Fork,
    pub client_stream: Option<UnixStream>,
    pub config: config::Manager,
    pub term_db: Arc<termini::TermInfo>,
    pub daily_messenger: Arc<show_motd::DailyMessenger>,
    pub needs_initial_motd_dump: bool,
    pub supports_sentinels: bool,

    /// The join handle for the always-on background shell->client thread.
    /// Only wrapped in an option so we can spawn the thread after
    /// constructing the SessionInner.
    pub shell_to_client_join_h: Option<thread::JoinHandle<anyhow::Result<()>>>,
}

/// A notification that a new client has connected, sent to the
/// shell->client thread.
pub(crate) struct ClientConn {
    /// All output data should be written to this sink rather than
    /// directly to the unix stream.
    sink: io::BufWriter<UnixStream>,
    /// The size of the client tty.
    size: TtySize,
    /// The raw unix socket stream. The shell->client thread should
    /// never write to this directly, just use it for control
    /// operations like shutdown and reading data during attach.
    stream: UnixStream,
    /// Signaled once the shell->client thread has finished any iterative attach
    /// handshake so the client->shell thread can start reading from the shared
    /// stream without racing for probe replies.
    attach_ready: Option<crossbeam_channel::Sender<InputScanStrategy>>,
}

pub(crate) enum InputScanStrategy {
    // A legacy input scanning strategy for the vt100 session restore
    // engine. The client->shell thread should continue to use the
    // in-tree keybinding engine to scan and strip escape codes.
    Vt100,
    // The client->shell thread should use the given scanner to
    // resolve and strip keybindings before sending input to the
    // pty.
    Vterm(shpool_vterm::KeyScanner<keybindings::Action>),
}

impl ClientConn {
    fn signal_attach_ready(&mut self, strategy: InputScanStrategy) {
        if let Some(tx) = self.attach_ready.take() {
            let _ = tx.send(strategy);
        }
    }
}

struct SessionRestoreAttacher {
    attacher: shpool_vterm::Attacher,
    /// When the current probe round should be treated as timed out.
    deadline: time::Instant,
}

#[derive(Debug)]
pub(crate) enum ClientConnStatus {
    /// The new session replaced an existing session client.
    Replaced,
    /// The new session attached to a shell with no existing client.
    New,
    /// We detached an existing client.
    Detached,
    /// An instruction to detach had no effect, since there was already
    /// no client attached.
    DetachNone,
}

struct ResizeCmd {
    /// The actual size to set to
    size: TtySize,
    /// Only perform the resize after this point in time.
    /// Allows for delays to work around emacs being a special
    /// snowflake.
    when: time::Instant,
}

fn log_if_error<T, E>(ctx: &str, res: Result<T, E>) -> Result<T, E>
where
    E: std::fmt::Debug,
{
    res.map_err(|e| {
        error!("{}: {:?}", ctx, e);
        e
    })
}

/// Shutdown a socket, ignoring ENOTCONN errors which can occur on macOS
/// when the peer has already disconnected.
fn shutdown_socket(
    stream: &std::os::unix::net::UnixStream,
    how: std::net::Shutdown,
) -> anyhow::Result<()> {
    match stream.shutdown(how) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotConnected => {
            debug!("ignoring ENOTCONN on socket shutdown");
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Messages to the shell->client thread to add or remove a client connection.
pub(crate) struct ClientConnMsg {
    pub req: ClientConnReq,
    pub reply: crossbeam_channel::Sender<ClientConnStatus>,
}

pub(crate) enum ClientConnReq {
    /// Accept a newly connected client
    New(ClientConn),
    /// Disconnect the client and exit the shell->client loop since
    /// the client shell has exited with the given exit status.
    DisconnectExit(i32),
    /// Disconnect the client, but stay around and be ready for
    /// reconnects.
    Disconnect,
}

pub(crate) struct TtySizeChangeMsg {
    pub req: TtySize,
    pub reply: crossbeam_channel::Sender<()>,
}

pub(crate) struct HeartbeatMsg {
    pub req: u64,
    pub reply: crossbeam_channel::Sender<(u64, bool)>,
}

/// What the shell->client thread returns in response to a
/// [`Session::fetch_metadata`] request.
#[derive(Debug, Clone)]
pub struct SessionMetadata {
    /// The window title. Any non-UTF-8 bytes are replaced with U+FFFD.
    pub window_title: Option<String>,
}

/// A request on [`Session::fetch_metadata`]. It is its own reply channel, so
/// each requester gets a fresh private channel.
pub type MetadataRequest = crossbeam_channel::Sender<SessionMetadata>;

pub struct ShellToClientArgs {
    pub conn_id: usize,
    pub tty_size: TtySize,
    pub scrollback_lines: usize,
    pub client_connection: crossbeam_channel::Receiver<ClientConnMsg>,
    pub tty_size_change: crossbeam_channel::Receiver<TtySizeChangeMsg>,
    // Carries the request id that the ack must echo back.
    pub heartbeat: crossbeam_channel::Receiver<HeartbeatMsg>,
    pub maybe_switch: crossbeam_channel::Receiver<MaybeSwitch>,
    pub child_exit_notifier: Arc<ExitNotifier>,
    // The only sending end is the Session's fetch_metadata field, so this
    // closes when the Session is dropped.
    pub fetch_metadata: crossbeam_channel::Receiver<MetadataRequest>,
    pub events_bus: Arc<events::EventBus>,
}

impl SessionInner {
    /// Spawn the shell-to-client thread which continually reads from the pty
    /// and sends data both to the output spool and to the client,
    /// if one is attached.
    #[instrument(skip_all, fields(s = self.name))]
    pub fn spawn_shell_to_client(
        &self,
        args: ShellToClientArgs,
    ) -> anyhow::Result<thread::JoinHandle<anyhow::Result<()>>> {
        let term_db = Arc::clone(&self.term_db);
        let mut prompt_sentinel_scanner =
            shell_inject::SentinelScanner::new(consts::PROMPT_SENTINEL);

        // We only scan for the prompt sentinel if the user has not set up a
        // custom command or blanked out the prompt_prefix config option.
        let mut has_seen_prompt_sentinel = !self.supports_sentinels;

        let daily_messenger = Arc::clone(&self.daily_messenger);
        let mut needs_initial_motd_dump = self.needs_initial_motd_dump;

        let mut pty_master = self.pty_master.is_parent()?;
        let watchable_master = pty_master.clone();
        let name = self.name.clone();
        let config = self.config.clone();
        let bindings = self.keybindings();
        let closure = move || {
            let _s = span!(Level::INFO, "shell->client", s = name, cid = args.conn_id).entered();

            let mut output_spool =
                session_restore::new(config, &args.tty_size, args.scrollback_lines, &name);
            // Swapped for `never` once the Session is dropped. A closed channel
            // is always selectable, so the wait for the initial `client_conn`
            // below would spin, and the main loop's select would waste turns on
            // it. The thread itself keeps running because its control channels
            // can outlive the Session.
            let mut fetch_metadata = args.fetch_metadata;
            // The window title as of the last session.window_title_changed
            // event, so that we can detect (and only fire a new event) when the
            // output actually changes the title.
            let mut published_window_title: Option<Vec<u8>> = None;
            let mut buf: Vec<u8> = vec![0; consts::BUF_SIZE];
            let mut session_restore_attacher: Option<SessionRestoreAttacher> = None;

            // block until we get the first connection attached so that we don't
            // drop the initial prompt on the floor
            info!("waiting for initial client connection");
            let init_client_conn: ClientConnMsg = loop {
                crossbeam_channel::select! {
                    recv(args.client_connection) -> client_conn => {
                        break client_conn.context("waiting for initial client connection")?;
                    }
                    // The session is already in `shells`, so metadata requests
                    // can arrive before its first client.
                    recv(fetch_metadata) -> request => match request {
                        Ok(request) => Self::handle_fetch_metadata(request, &*output_spool),
                        Err(crossbeam_channel::RecvError) => fetch_metadata = crossbeam_channel::never(),
                    },
                }
            };
            let mut client_conn = init_client_conn.req;
            if let Err(e) = init_client_conn.reply.send(ClientConnStatus::New) {
                warn!("sending initial client connection ack: {:?}", e);
            }
            info!("got initial client connection");
            // Prime the iterative attacher on initial attach for vterm-backed
            // spools so terminal capabilities (e.g. kitty keyboard support) are
            // probed on fresh sessions as well as reattaches. Leave non-vterm
            // spools alone so they don't emit a restore buffer on fresh attach.
            if output_spool.term_mut().is_some() {
                Self::restore_term_contents(
                    &bindings,
                    output_spool.as_mut(),
                    &mut client_conn,
                    &mut session_restore_attacher,
                    &mut pty_master,
                )?;
            } else if let ClientConnReq::New(conn) = &mut client_conn {
                conn.signal_attach_ready(Self::build_scan_strategy(
                    &bindings,
                    output_spool.as_mut(),
                )?);
            }

            let mut resize_cmd = if let ClientConnReq::New(conn) = &client_conn {
                Some(ResizeCmd { size: conn.size.clone(), when: time::Instant::now() })
            } else {
                None
            };

            loop {
                let mut needs_restore = false;
                crossbeam_channel::select! {
                    recv(args.client_connection) -> new_connection => {
                        match new_connection {
                            Ok(c) => Self::handle_client_conn(
                                c,
                                output_spool.as_mut(),
                                &mut client_conn,
                                &mut needs_restore,
                                &mut session_restore_attacher,
                                &mut pty_master,
                                &mut resize_cmd,
                            )?,
                            Err(crossbeam_channel::RecvError) => {
                                info!("client conn: bailing due to RecvError");
                                return Ok(())
                            },
                        };
                    }
                    recv(args.tty_size_change) -> size => {
                        match size {
                            Ok(s) => Self::handle_resize(s, output_spool.as_mut(), &mut resize_cmd)?,
                            Err(err) => {
                                warn!("size change: bailing due to: {:?}", err);
                                return Ok(());
                            },
                        };
                    }
                    recv(args.heartbeat) -> heartbeat => {
                        match heartbeat {
                            Ok(h) => Self::handle_heartbeat(h, &mut client_conn)?,
                            Err(err) => {
                                warn!("err recving heartbeat msg: {:?}", err);
                                return Ok(());
                            }
                        };
                    }
                    recv(args.maybe_switch) -> maybe_switch => {
                        match maybe_switch {
                            Ok(ms) => Self::handle_maybe_switch(ms, &mut client_conn)?,
                            Err(e) => {
                                error!("error recving MaybeSwitch: {:?}", e);
                            },
                        };
                    }
                    recv(fetch_metadata) -> request => match request {
                        Ok(request) => {
                            Self::handle_fetch_metadata(request, &*output_spool);
                            // Skip the poll so a burst of requests is handled
                            // without intervening polls.
                            continue;
                        }
                        Err(crossbeam_channel::RecvError) => fetch_metadata = crossbeam_channel::never(),
                    },

                    // make this select non-blocking so we spend most of our time parked
                    // in poll
                    default => {}
                }

                let mut executed_resize = false;
                if let Some(resize_cmd) = resize_cmd.as_ref() {
                    if resize_cmd.when.saturating_duration_since(time::Instant::now())
                        == time::Duration::ZERO
                    {
                        if let Err(e) = resize_cmd.size.set_fd(pty_master.raw_fd()) {
                            warn!("error resizing pty: {}", e);
                        }
                        executed_resize = true;
                        info!(
                            "resized fd (rows={}, cols={})",
                            resize_cmd.size.rows, resize_cmd.size.cols
                        );
                    }
                }
                if executed_resize {
                    resize_cmd = None;
                }

                if needs_restore {
                    Self::restore_term_contents(
                        &bindings,
                        output_spool.as_mut(),
                        &mut client_conn,
                        &mut session_restore_attacher,
                        &mut pty_master,
                    )?;
                }

                if !matches!(client_conn, ClientConnReq::New(_)) {
                    session_restore_attacher = None;
                }

                let poll_timeout_ms = match &session_restore_attacher {
                    Some(state) => {
                        let rem = state.deadline.saturating_duration_since(time::Instant::now());
                        if rem.is_zero() {
                            0
                        } else {
                            rem.as_millis().clamp(1, u128::from(SHELL_TO_CLIENT_POLL_MS)) as u16
                        }
                    }
                    None => SHELL_TO_CLIENT_POLL_MS,
                };

                // Block until the shell has some data for us (or the client
                // sends a reply during an active attach handshake) so we can be
                // sure our reads always succeed. We don't want to end up
                // blocked forever on a read while a client is trying to attach.
                let (poll_res, pty_revents, client_revents) = {
                    let master_fd = poll::PollFd::new(
                        watchable_master.borrow_fd(),
                        PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR,
                    );
                    if let (Some(_), ClientConnReq::New(conn)) =
                        (&session_restore_attacher, &client_conn)
                    {
                        let mut fds = [
                            master_fd,
                            poll::PollFd::new(
                                conn.stream.as_fd(),
                                PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR,
                            ),
                        ];
                        let res = poll::poll(&mut fds, poll_timeout_ms);
                        (
                            res,
                            fds[0].revents().unwrap_or_else(PollFlags::empty),
                            Some(fds[1].revents().unwrap_or_else(PollFlags::empty)),
                        )
                    } else {
                        let mut fds = [master_fd];
                        let res = poll::poll(&mut fds, poll_timeout_ms);
                        (res, fds[0].revents().unwrap_or_else(PollFlags::empty), None)
                    }
                };
                match poll_res {
                    Ok(_) => {}
                    Err(nix::errno::Errno::EINTR) => continue,
                    Err(e) => {
                        error!("polling pty master: {:?}", e);
                        Err(e)?;
                    }
                }

                if let Some(revents) = client_revents {
                    Self::handle_client_poll_wake(
                        revents,
                        &bindings,
                        &mut buf,
                        output_spool.as_mut(),
                        &mut client_conn,
                        &mut session_restore_attacher,
                        &mut pty_master,
                    )?;
                }

                if session_restore_attacher
                    .as_ref()
                    .is_some_and(|s| time::Instant::now() >= s.deadline)
                {
                    Self::handle_attach_timeout(
                        &bindings,
                        output_spool.as_mut(),
                        &mut client_conn,
                        &mut session_restore_attacher,
                        &mut pty_master,
                    )?;
                }

                let hangup = pty_revents.intersects(PollFlags::POLLHUP | PollFlags::POLLERR);
                if hangup {
                    info!("pty master hung up, exiting shell->client thread");

                    // If we have an attached client conn, make a best effort
                    // attempt to forward the exit status.
                    if let ClientConnReq::New(mut conn) = client_conn {
                        if let Some(exit_status) =
                            args.child_exit_notifier.wait(Some(SHELL_EXIT_WAIT_DUR))
                        {
                            Self::write_exit_chunk(&mut conn.sink, exit_status);
                        }
                    }
                    return Ok(());
                }
                if !pty_revents.contains(PollFlags::POLLIN) {
                    continue;
                }
                let len = match pty_master.read(&mut buf) {
                    Ok(l) => l,
                    Err(e) => {
                        error!("reading chunk from pty master: {:?}", e);
                        return Err(e).context("reading pty master chunk")?;
                    }
                };
                if len == 0 {
                    continue;
                }
                let mut buf = &buf[..len];
                trace!("read pty master len={} '{}'", len, String::from_utf8_lossy(buf));

                // scan for control codes we need to handle
                if !has_seen_prompt_sentinel {
                    for (i, byte) in buf.iter().enumerate() {
                        if prompt_sentinel_scanner.transition(*byte) {
                            info!("saw prompt sentinel");
                            // This will cause us to start actually sending data
                            // frames back to
                            // the client.
                            has_seen_prompt_sentinel = true;

                            // drop everything up to and including the sentinel
                            buf = &buf[i + 1..];
                        }
                    }
                }

                if has_seen_prompt_sentinel {
                    output_spool.process(buf);

                    // If the window title has changed, publish an event.
                    let window_title = output_spool.window_title();
                    if window_title != published_window_title.as_deref() {
                        published_window_title = window_title.map(<[u8]>::to_vec);
                        args.events_bus.publish(&events::Event::SessionWindowTitleChanged);
                    }
                }

                let mut reset_client_conn = false;
                if let (ClientConnReq::New(conn), true) =
                    (&mut client_conn, has_seen_prompt_sentinel)
                {
                    let chunk = Chunk { kind: ChunkKind::Data, buf };

                    // If we still need to do an initial motd dump, it means we
                    // have just finished dropping all the
                    // prompt setup stuff, we should dump the motd now before we
                    // write the first chunk.
                    if needs_initial_motd_dump {
                        needs_initial_motd_dump = false;
                        if let Err(e) = daily_messenger.dump(&mut conn.sink, &term_db) {
                            warn!("Error handling clear: {:?}", e);
                        }
                    }

                    let write_result =
                        chunk.write_to(&mut conn.sink).and_then(|_| conn.sink.flush());
                    if let Err(err) = write_result {
                        info!("client_stream write err, assuming hangup: {:?}", err);
                        reset_client_conn = true;
                    } else {
                        test_hooks::emit("daemon-wrote-s2c-chunk");
                    }
                }
                if reset_client_conn {
                    client_conn = ClientConnReq::Disconnect;
                    session_restore_attacher = None;
                }
            }
        };

        Ok(thread::Builder::new()
            .name(format!("shell->client({})", self.name))
            .spawn(move || log_if_error("error in shell->client", closure()))?)
    }

    fn build_scan_strategy(
        bindings: &[(String, keybindings::Action)],
        output_spool: &mut dyn SessionSpool,
    ) -> anyhow::Result<InputScanStrategy> {
        Ok(match output_spool.term_mut() {
            None => InputScanStrategy::Vt100,
            Some(term) => {
                let bindings = bindings
                    .iter()
                    .map(|(k, a)| Ok((shpool_vterm::Chord::parse_sequence(k)?, *a)))
                    .collect::<Result<Vec<_>, shpool_vterm::BindingError>>()
                    .context("generating keybindings for scanner")?;
                InputScanStrategy::Vterm(
                    term.key_scanner(bindings).context("building key scanner")?,
                )
            }
        })
    }

    fn handle_client_conn(
        new_conn: ClientConnMsg,
        output_spool: &mut dyn SessionSpool,
        client_conn: &mut ClientConnReq,
        needs_restore: &mut bool,
        session_restore_attacher: &mut Option<SessionRestoreAttacher>,
        pty_master: &mut shpool_pty::fork::Master,
        resize_cmd: &mut Option<ResizeCmd>,
    ) -> anyhow::Result<()> {
        match new_conn.req {
            ClientConnReq::New(conn) => {
                info!("got new connection (rows={}, cols={})", conn.size.rows, conn.size.cols);
                *needs_restore = true;
                *session_restore_attacher = None;
                let ack = if let ClientConnReq::New(old_conn) = client_conn {
                    Self::write_exit_chunk(&mut old_conn.sink, 0);
                    shutdown_socket(&old_conn.stream, net::Shutdown::Both)?;
                    ClientConnStatus::Replaced
                } else {
                    ClientConnStatus::New
                };

                // Always instantly resize the spool, since we don't
                // need to inject a delay into that.
                output_spool.resize(conn.size.clone());

                // First resize the pty to be bigger than it needs to be,
                // we do this immediately so that the extra size
                // can "bake" for a little bit, which emacs seems
                // to require in order to pick up the jiggle.
                let oversize = TtySize {
                    rows: conn.size.rows + 1,
                    cols: conn.size.cols + 1,
                    xpixel: conn.size.xpixel,
                    ypixel: conn.size.ypixel,
                };
                oversize.set_fd(pty_master.raw_fd())?;

                // Prepare a resize command for pty to execute later.
                *resize_cmd = Some(ResizeCmd {
                    size: conn.size.clone(),
                    when: time::Instant::now().add(REATTACH_RESIZE_DELAY),
                });
                *client_conn = ClientConnReq::New(conn);

                if let Err(e) = new_conn.reply.send(ack) {
                    warn!("sending client connection ack: {:?}", e);
                }
                Ok(())
            }
            ClientConnReq::Disconnect => {
                *session_restore_attacher = None;
                let ack = if let ClientConnReq::New(old_conn) = client_conn {
                    info!("disconnect, shutting down client stream");
                    Self::write_exit_chunk(&mut old_conn.sink, 0);
                    shutdown_socket(&old_conn.stream, net::Shutdown::Both)?;
                    ClientConnStatus::Detached
                } else {
                    info!("disconnect, no client stream to shut down");
                    ClientConnStatus::DetachNone
                };
                *client_conn = ClientConnReq::Disconnect;

                if let Err(e) = new_conn.reply.send(ack) {
                    warn!("sending client disconnect ack: {:?}", e);
                }
                Ok(())
            }
            ClientConnReq::DisconnectExit(exit_status) => {
                *session_restore_attacher = None;
                let ack = if let ClientConnReq::New(old_conn) = client_conn {
                    info!("disconnectexit({}), shutting down client stream", exit_status);
                    old_conn.attach_ready.take();

                    // write an exit status frame so the attach process
                    // can exit with the same exit code as the child shell
                    Self::write_exit_chunk(&mut old_conn.sink, exit_status);
                    shutdown_socket(&old_conn.stream, net::Shutdown::Both)?;

                    ClientConnStatus::Detached
                } else {
                    info!("disconnectexit({}), no client stream to shut down", exit_status);
                    ClientConnStatus::DetachNone
                };
                if let Err(e) = new_conn.reply.send(ack) {
                    warn!("sending client disconnect exit ack: {:?}", e);
                }

                Ok(())
            }
        }
    }

    fn handle_resize(
        size: TtySizeChangeMsg,
        output_spool: &mut dyn SessionSpool,
        resize_cmd: &mut Option<ResizeCmd>,
    ) -> anyhow::Result<()> {
        info!("resize size={:?}", size.req);
        output_spool.resize(size.req.clone());
        *resize_cmd = Some(ResizeCmd {
            size: size.req,
            // No delay needed for ordinary resizes, just
            // for reconnects.
            when: time::Instant::now(),
        });
        if let Err(e) = size.reply.send(()) {
            warn!("sending resize ack: {:?}", e);
        }
        Ok(())
    }

    fn handle_heartbeat(
        heartbeat: HeartbeatMsg,
        client_conn: &mut ClientConnReq,
    ) -> anyhow::Result<()> {
        let client_present = if let ClientConnReq::New(conn) = client_conn {
            let chunk = Chunk { kind: ChunkKind::Heartbeat, buf: &[] };
            let write_result = if test_hooks::maybe_fail("heartbeat-write") {
                Err(io::Error::from_raw_os_error(libc::ECONNRESET))
            } else {
                chunk.write_to(&mut conn.sink).and_then(|_| conn.sink.flush())
            };
            match write_result {
                Ok(_) => {
                    trace!("wrote heartbeat");
                    true
                }
                Err(e) => {
                    info!("heartbeat write err, assuming hangup: {:?}", e);
                    // A failed client write must not terminate the
                    // session's long-lived output worker. Shut down
                    // every clone so client->shell also wakes up.
                    if let Err(err) = shutdown_socket(&conn.stream, net::Shutdown::Both) {
                        warn!("shutting down client after heartbeat error: {:?}", err);
                    }
                    false
                }
            }
        } else {
            false
        };

        if !client_present {
            *client_conn = ClientConnReq::Disconnect;
        }

        test_hooks::emit("daemon-wrote-heartbeat");

        if let Err(e) = heartbeat.reply.send((heartbeat.req, client_present)) {
            warn!("sending heartbeat ack: {:?}", e);
        }

        Ok(())
    }

    fn handle_maybe_switch(
        maybe_switch: MaybeSwitch,
        client_conn: &mut ClientConnReq,
    ) -> anyhow::Result<()> {
        let conn = if let ClientConnReq::New(c) = client_conn {
            c
        } else {
            info!("got MaybeSwitch, but no attached client, dropping");
            return Ok(());
        };

        let mut encoded = Vec::new();
        if let Err(e) = protocol::encode_to(&maybe_switch, &mut encoded) {
            error!("error encoding MaybeSwitch: {:?}", e);
            return Ok(());
        }

        let chunk = Chunk { kind: ChunkKind::MaybeSwitch, buf: &encoded[..] };
        let write_result = if test_hooks::maybe_fail("maybe-switch-write") {
            Err(io::Error::from_raw_os_error(libc::ECONNRESET))
        } else {
            chunk.write_to(&mut conn.sink).and_then(|_| conn.sink.flush())
        };
        match write_result {
            Ok(_) => {
                trace!("wrote MaybeSwitch");
            }
            Err(e) => {
                info!("MaybeSwitch write err, assuming hangup: {:?}", e);
                if let Err(err) = shutdown_socket(&conn.stream, net::Shutdown::Both) {
                    warn!("shutting down client after MaybeSwitch error: {:?}", err);
                }
                *client_conn = ClientConnReq::Disconnect;
            }
        }

        Ok(())
    }

    /// Reply to a [`Session::fetch_metadata`] request.
    fn handle_fetch_metadata(request: MetadataRequest, spool: &dyn session_restore::SessionSpool) {
        let metadata = SessionMetadata {
            window_title: spool
                .window_title()
                .map(|window_title| String::from_utf8_lossy(window_title).into_owned()),
        };
        // Nobody needs the reply if the requester has stopped waiting.
        let _ = request.send(metadata);
    }

    fn restore_term_contents(
        bindings: &[(String, keybindings::Action)],
        output_spool: &mut dyn SessionSpool,
        client_conn: &mut ClientConnReq,
        session_restore_attacher: &mut Option<SessionRestoreAttacher>,
        pty_master: &mut shpool_pty::fork::Master,
    ) -> anyhow::Result<()> {
        info!("executing reattach protocol");
        let ClientConnReq::New(conn) = client_conn else {
            return Ok(());
        };

        if let Some(mut attacher) = output_spool.attacher() {
            info!("starting iterative attach");
            let term =
                output_spool.term_mut().expect("spool returning attacher must provide term_mut");
            let step = attacher.start(term);
            match Self::apply_attach_step(&step, conn, pty_master) {
                Ok(true) => {
                    *session_restore_attacher = Some(SessionRestoreAttacher {
                        attacher,
                        deadline: time::Instant::now() + ATTACH_PROBE_TIMEOUT,
                    });
                }
                Ok(false) => {
                    conn.signal_attach_ready(Self::build_scan_strategy(bindings, output_spool)?);
                }
                Err(err) => {
                    warn!("err writing initial attach step: {:?}", err);
                    *client_conn = ClientConnReq::Disconnect;
                    *session_restore_attacher = None;
                }
            }
            return Ok(());
        }

        let restore_buf = output_spool.restore_buffer();
        if !restore_buf.is_empty() {
            trace!("restore chunk='{}'", String::from_utf8_lossy(&restore_buf[..]));
            // send the restore buffer, broken up into chunks so
            // that we don't make the client
            // allocate too much
            for block in restore_buf.chunks(consts::BUF_SIZE) {
                let chunk = Chunk { kind: ChunkKind::Data, buf: block };

                if let Err(err) = chunk.write_to(&mut conn.sink) {
                    warn!("err writing session-restore buf: {:?}", err);
                }
            }
            if let Err(err) = conn.sink.flush() {
                warn!("err flushing session-restore: {:?}", err);
            }
        }
        conn.signal_attach_ready(Self::build_scan_strategy(bindings, output_spool)?);

        Ok(())
    }

    /// Handle readiness events on the client stream during an active iterative
    /// attach handshake.
    fn handle_client_poll_wake(
        revents: PollFlags,
        bindings: &[(String, keybindings::Action)],
        buf: &mut [u8],
        output_spool: &mut dyn SessionSpool,
        client_conn: &mut ClientConnReq,
        session_restore_attacher: &mut Option<SessionRestoreAttacher>,
        pty_master: &mut shpool_pty::fork::Master,
    ) -> anyhow::Result<()> {
        if revents.is_empty() {
            return Ok(());
        }
        let ClientConnReq::New(conn) = client_conn else {
            return Ok(());
        };

        if !revents.contains(PollFlags::POLLIN) {
            if revents.intersects(PollFlags::POLLHUP | PollFlags::POLLERR) {
                info!("client hung up during attach handshake");
                *client_conn = ClientConnReq::Disconnect;
                *session_restore_attacher = None;
            }
            return Ok(());
        }

        let n = match conn.stream.read(buf) {
            Ok(0) => {
                info!("client EOF during attach handshake");
                *client_conn = ClientConnReq::Disconnect;
                *session_restore_attacher = None;
                return Ok(());
            }
            Ok(n) => n,
            Err(e)
                if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) =>
            {
                return Ok(());
            }
            Err(e) => {
                warn!("reading from client during reattach: {:?}", e);
                *client_conn = ClientConnReq::Disconnect;
                *session_restore_attacher = None;
                return Ok(());
            }
        };

        let Some(mut state) = session_restore_attacher.take() else {
            return Ok(());
        };
        let term = output_spool.term_mut().expect("spool returning attacher must provide term_mut");
        let step = state.attacher.step(term, &buf[..n]);
        match Self::apply_attach_step(&step, conn, pty_master) {
            Ok(true) => {
                if !step.to_terminal.is_empty() {
                    state.deadline = time::Instant::now() + ATTACH_PROBE_TIMEOUT;
                }
                *session_restore_attacher = Some(state);
            }
            Ok(false) => {
                info!("iterative attach complete");
                conn.signal_attach_ready(Self::build_scan_strategy(bindings, output_spool)?);
            }
            Err(err) => {
                warn!("err writing attach step: {:?}", err);
                *client_conn = ClientConnReq::Disconnect;
            }
        }

        Ok(())
    }

    /// Advance an active iterative attach handshake after its current probe
    /// round times out.
    fn handle_attach_timeout(
        bindings: &[(String, keybindings::Action)],
        output_spool: &mut dyn SessionSpool,
        client_conn: &mut ClientConnReq,
        session_restore_attacher: &mut Option<SessionRestoreAttacher>,
        pty_master: &mut shpool_pty::fork::Master,
    ) -> anyhow::Result<()> {
        let Some(mut state) = session_restore_attacher.take() else {
            return Ok(());
        };
        let ClientConnReq::New(conn) = client_conn else {
            return Ok(());
        };

        debug!("attach handshake round timed out");
        let term = output_spool.term_mut().expect("spool returning attacher must provide term_mut");
        let step = state.attacher.timed_out(term);
        match Self::apply_attach_step(&step, conn, pty_master) {
            Ok(true) => {
                state.deadline = time::Instant::now() + ATTACH_PROBE_TIMEOUT;
                *session_restore_attacher = Some(state);
            }
            Ok(false) => {
                info!("iterative attach finished after timeout");
                conn.signal_attach_ready(Self::build_scan_strategy(bindings, output_spool)?);
            }
            Err(err) => {
                warn!("err writing attach timeout step: {:?}", err);
                *client_conn = ClientConnReq::Disconnect;
            }
        }

        Ok(())
    }

    /// Apply a single step of an iterative attach handshake. Returns whether
    /// the attacher is still waiting for a reply from the terminal.
    fn apply_attach_step(
        step: &shpool_vterm::AttachStep,
        conn: &mut ClientConn,
        pty_master: &mut shpool_pty::fork::Master,
    ) -> anyhow::Result<bool> {
        if !step.to_terminal.is_empty() {
            for block in step.to_terminal.chunks(consts::BUF_SIZE) {
                let chunk = Chunk { kind: ChunkKind::Data, buf: block };
                chunk.write_to(&mut conn.sink).context("writing attach chunk")?;
            }
            conn.sink.flush().context("flushing attach chunk")?;
        }

        if !step.to_pty.is_empty() {
            if let Err(err) = pty_master.write_all(&step.to_pty) {
                warn!("err writing attach pty chunk: {:?}", err);
            }
        }

        Ok(step.awaiting_reply)
    }

    fn write_exit_chunk<W: io::Write>(mut sink: W, status: i32) {
        let status_buf: [u8; 4] = status.to_le_bytes();
        let chunk = Chunk { kind: ChunkKind::ExitStatus, buf: status_buf.as_slice() };
        match chunk.write_to(&mut sink).and_then(|_| sink.flush()) {
            Ok(_) => {
                trace!("wrote exit status chunk");
            }
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                trace!("client hangup: {:?}", e);
            }
            Err(e) => {
                error!("writing exit status chunk: {:?}", e);
            }
        };
    }

    /// bidi_stream shuffles bytes between the subprocess and
    /// the client connection. It returns true if the subprocess
    /// has exited, and false if it is still running.
    #[instrument(skip_all, fields(s = self.name))]
    pub fn bidi_stream(
        &mut self,
        conn_id: usize,
        init_tty_size: TtySize,
        child_exit_notifier: Arc<ExitNotifier>,
    ) -> anyhow::Result<bool> {
        test_hooks::emit("daemon-bidi-stream-enter");
        #[allow(clippy::let_unit_value)]
        let _bidi_stream_test_guard = test_hooks::scoped("daemon-bidi-stream-done");

        // we take the client stream so that it gets closed when this routine
        // returns
        let client_stream = match self.client_stream.take() {
            Some(s) => s,
            None => return Err(anyhow!("no client stream to take for bidi streaming")),
        };

        let mut client_to_shell_client_stream =
            client_stream.try_clone().context("creating client->shell client stream")?;
        let shell_to_client_client_stream =
            client_stream.try_clone().context("creating shell->client client stream handle")?;
        let output_sink =
            io::BufWriter::new(client_stream.try_clone().context("wrapping stream in bufwriter")?);
        let _active_client_guard = self.active_client.set(
            conn_id,
            client_stream.try_clone().context("creating active client stream handle")?,
        );

        let (attach_ready_tx, attach_ready_rx) = crossbeam_channel::bounded(1);
        {
            let _s = span!(Level::INFO, "initial_attach_lock(shell_to_client_ctl)").entered();
            let (client_conn_reply_tx, client_conn_reply_rx) = crossbeam_channel::bounded(1);
            let shell_to_client_ctl = self.shell_to_client_ctl.lock();
            shell_to_client_ctl
                .client_connection
                .send_timeout(
                    ClientConnMsg {
                        req: ClientConnReq::New(ClientConn {
                            sink: output_sink,
                            size: init_tty_size,
                            stream: shell_to_client_client_stream,
                            attach_ready: Some(attach_ready_tx),
                        }),
                        reply: client_conn_reply_tx,
                    },
                    SHELL_TO_CLIENT_CTL_TIMEOUT,
                )
                .context("attaching new client stream to shell->client thread")?;
            let status = client_conn_reply_rx
                .recv_timeout(SHELL_TO_CLIENT_CTL_TIMEOUT)
                .context("waiting for client connection ack (1)")?;
            info!("client connection status={:?}", status);
        }

        let pty_master =
            self.pty_master.is_parent().context("internal error: executing in child fork")?;

        // A flag to indicate that outstanding threads should stop
        let stop = AtomicBool::new(false);
        // A flag to indicate if the child shell has exited
        let child_done = AtomicBool::new(false);

        thread::scope(|s| -> anyhow::Result<()> {
            // Spawn the main data transport threads
            let client_to_shell_h = self.spawn_client_to_shell(
                s,
                conn_id,
                &stop,
                &pty_master,
                &mut client_to_shell_client_stream,
                attach_ready_rx,
            )?;

            // Send a steady stream of heartbeats to the client
            // so that if the connection unexpectedly goes
            // down, we detect it immediately.
            let heartbeat_h = self.spawn_heartbeat(s, conn_id, &stop)?;

            // poll the pty master fd to see if the child
            // shell has exited.
            let supervisor_h = self.spawn_supervisor(
                s, conn_id, &stop, &child_done, &pty_master,
                Arc::clone(&child_exit_notifier))?;

            loop {
                let c_done = child_done.load(Ordering::Acquire);
                if client_to_shell_h.is_finished()
                    || heartbeat_h.is_finished() || supervisor_h.is_finished() || c_done {
                    debug!("signaling for threads to stop: client_to_shell_finished={} heartbeat_finished={} supervisor_finished={} child_done={}",
                        client_to_shell_h.is_finished(),
                        heartbeat_h.is_finished(),
                        supervisor_h.is_finished(),
                        c_done,
                    );
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
                thread::sleep(consts::JOIN_POLL_DURATION);
            }

            // disconnect the shell->client thread first since that will shutdown the
            // client stream, and the client->shell thread hangs out blocked on
            // that stream, so we need to close it in order to get all our
            // cows to come home.
            let c_done = child_done.load(Ordering::Acquire);
            {
                let _s = span!(Level::INFO, "disconnect_lock(shell_to_client_ctl)").entered();
                let (client_conn_reply_tx, client_conn_reply_rx) = crossbeam_channel::bounded(1);
                let conn_req = if c_done {
                    let exit_status = child_exit_notifier
                        .wait(Some(Duration::from_secs(0)))
                        .unwrap_or(1);
                    info!("telling shell->client to disconnect with exit status {}", exit_status);
                    ClientConnReq::DisconnectExit(exit_status)
                } else {
                    info!("telling shell->client to disconnect without reaping");
                    ClientConnReq::Disconnect
                };

                let shell_to_client_ctl = self.shell_to_client_ctl.lock();
                let send_res = shell_to_client_ctl.client_connection.send_timeout(ClientConnMsg {
                    req: conn_req,
                    reply: client_conn_reply_tx,
                }, SHELL_TO_CLIENT_CTL_TIMEOUT);

                if let Err(send_timeout_err) = send_res {
                    info!("failed to tell shell->client to disconnect: {:?}", send_timeout_err);

                    // the shell->client didn't close the client stream for us, so we'll need
                    // to handle that ourselves
                    shutdown_socket(&client_stream, net::Shutdown::Both)?;
                } else {
                    match client_conn_reply_rx.recv_timeout(SHELL_TO_CLIENT_CTL_TIMEOUT) {
                        Ok(status) => {
                            info!("detached from shell->client, status = {:?}", status);
                        }
                        Err(err) => {
                            info!("failed waiting for shell->client disconnect ack: {:?}", err);
                            shutdown_socket(&client_stream, net::Shutdown::Both)?;
                        }
                    }
                }
            }

            debug!("joining client_to_shell_h");
            match client_to_shell_h.join() {
                Ok(v) => v.context("joining client_to_shell_h")?,
                Err(panic_err) => {
                    debug!("client_to_shell panic_err = {:?}", panic_err);
                    std::panic::resume_unwind(panic_err)
                },
            }
            debug!("joining heartbeat_h");
            match heartbeat_h.join() {
                Ok(v) => v.context("joining heartbeat_h")?,
                Err(panic_err) => std::panic::resume_unwind(panic_err),
            }
            debug!("joining supervisor_h");
            match supervisor_h.join() {
                Ok(v) => v.context("joining supervisor_h")?,
                Err(panic_err) => std::panic::resume_unwind(panic_err),
            }
            debug!("joined all threads");

            Ok(())
        }).context("outer thread scope")?;

        let c_done = child_done.load(Ordering::Acquire);
        if c_done {
            shutdown_socket(&client_stream, std::net::Shutdown::Both)
                .context("shutting down client stream")?;
        }

        info!("done child_done={}", c_done);
        Ok(c_done)
    }

    #[instrument(skip_all)]
    fn spawn_client_to_shell<'scope>(
        &'scope self,
        scope: &'scope thread::Scope<'scope, '_>,
        conn_id: usize,
        stop: &'scope AtomicBool,
        pty_master: &'scope shpool_pty::fork::Master,
        shell_to_client_client_stream: &'scope mut UnixStream,
        attach_ready_rx: crossbeam_channel::Receiver<InputScanStrategy>,
    ) -> anyhow::Result<thread::ScopedJoinHandle<'scope, anyhow::Result<()>>> {
        let bindings =
            keybindings::Bindings::new(self.keybindings().iter().map(|(k, a)| (k.as_str(), *a)));

        thread::Builder::new()
            .name(format!("client->shell({})", self.name))
            .spawn_scoped(scope, move || -> anyhow::Result<()> {
                let _s =
                    span!(Level::INFO, "client->shell", s = self.name, cid = conn_id).entered();
                let mut bindings = bindings.context("compiling keybindings engine")?;

                let mut master_writer = pty_master.clone();

                let mut snip_sections = vec![]; // (<len>, <end offset>)
                let mut keep_sections = vec![]; // (<start offset>, <end
                                                // offset>)
                let mut buf: Vec<u8> = vec![0; consts::BUF_SIZE];
                let mut to_pty: Vec<u8> = vec![0; consts::BUF_SIZE];
                let mut partial_keybinding = vec![];

                // Wait for shell->client to finish any iterative attach
                // handshake before reading from the shared unix stream so we
                // don't race for probe replies.
                let mut input_scan_strategy = loop {
                    if stop.load(Ordering::Relaxed) {
                        info!("recvd stop msg while waiting for attach handshake");
                        return Ok(());
                    }
                    match attach_ready_rx.recv_timeout(consts::JOIN_POLL_DURATION) {
                        Ok(strat) => break strat,
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                            info!("attach handshake channel closed, exiting client->shell");
                            return Ok(());
                        }
                    }
                };

                loop {
                    if stop.load(Ordering::Relaxed) {
                        info!("recvd stop msg (1)");
                        return Ok(());
                    }

                    // N.B. we don't need to muck about with chunking or
                    // anything in this direction, because
                    // there is only one input stream to the
                    // shell subprocess and we don't need to worry about
                    // heartbeating to detect hangup or anything like that.
                    //
                    // Also, note that we don't access through the mutex because
                    // reads don't need to be excluded from
                    // trampling on writes.
                    let len = shell_to_client_client_stream
                        .read(&mut buf)
                        .context("reading client chunk")?;
                    if len == 0 {
                        info!("EOF");
                        return Ok(());
                    }
                    test_hooks::emit("daemon-read-c2s-chunk");
                    trace!("read client len={}: '{}'", len, String::from_utf8_lossy(&buf[..len]),);

                    // We might be able to gain some perf by doing this scanning
                    // in a background thread (though maybe
                    // not given the need to copy the data),
                    // but just doing it inline doesn't seem have have
                    // a major perf impact, and this way is simpler.
                    let actions = match &mut input_scan_strategy {
                        InputScanStrategy::Vt100 => {
                            snip_sections.clear();
                            to_pty.clear();
                            let actions = Self::scan_input_legacy(
                                &mut bindings,
                                &mut buf[..len],
                                &mut to_pty,
                                &mut snip_sections,
                                &mut keep_sections,
                                &mut partial_keybinding,
                            );
                            master_writer.write_all(&to_pty[..]).context("writing client chunk")?;

                            master_writer.flush().context("flushing input from client to shell")?;
                            actions
                        }
                        InputScanStrategy::Vterm(scanner) => {
                            let scan_results = scanner.scan(&buf[..len]);
                            master_writer
                                .write_all(&scan_results.to_pty[..])
                                .context("writing vterm scanned client chunk")?;
                            master_writer.flush().context("flushing input from client to shell")?;
                            scan_results.actions.into_iter().map(|(_, a)| a).collect()
                        }
                    };

                    for action in actions {
                        match action {
                            keybindings::Action::Detach => {
                                self.action_detach()?;
                                debug!("exiting client->shell thread after detach");
                                return Ok(());
                            }
                            keybindings::Action::NoOp => {
                                info!("NoOp action fired");
                            }
                        }
                    }
                }
            })
            .map_err(|e| anyhow!("{:?}", e))
    }

    fn scan_input_legacy<'input>(
        bindings: &mut keybindings::Bindings,
        buf: &'input mut [u8],
        to_pty: &'input mut Vec<u8>, // storage for the to_pty buffer
        snip_sections: &mut Vec<(usize, usize)>,
        keep_sections: &mut Vec<(usize, usize)>,
        partial_keybinding: &mut Vec<u8>,
    ) -> Vec<keybindings::Action> {
        let mut actions = vec![];

        // We might be able to gain some perf by doing this scanning
        // in a background thread (though maybe
        // not given the need to copy the data),
        // but just doing it inline doesn't seem have have
        // a major perf impact, and this way is simpler.
        snip_sections.clear();
        for (i, byte) in buf.iter().enumerate() {
            use keybindings::BindingResult::*;
            match bindings.transition(*byte) {
                NoMatch if !partial_keybinding.is_empty() && i < partial_keybinding.len() => {
                    // it turned out the partial keybinding match
                    // was not
                    // a real match, so flush it to the output
                    // stream
                    debug!("flushing partial keybinding_len={} i={}", partial_keybinding.len(), i);
                    to_pty.extend_from_slice(partial_keybinding);
                    if i > 0 {
                        // snip the leading part of the input chunk
                        // that
                        // was part of this keybinding
                        snip_sections.push((i, i - 1));
                    }
                    partial_keybinding.clear()
                }
                NoMatch => {
                    partial_keybinding.clear();
                }
                Partial => {
                    partial_keybinding.push(*byte);
                }
                Match(action) => {
                    info!("{:?} keybinding action fired", action);
                    let keybinding_len = partial_keybinding.len() + 1;
                    if keybinding_len < i {
                        // this keybinding is wholly contained in
                        // buf
                        debug!("snipping keybinding_len={} i={}", keybinding_len, i);
                        snip_sections.push((keybinding_len, i));
                    } else {
                        // this keybinding was split across multiple
                        // input buffers, just snip the last bit
                        debug!("snipping split keybinding i={}", i);
                        snip_sections.push((i + 1, i));
                    }
                    partial_keybinding.clear();

                    actions.push(action);
                }
            }
        }
        if !partial_keybinding.is_empty() {
            // we have a partial keybinding pending, so don't write
            // it to the output stream immediately
            let snip_chunk_len = if partial_keybinding.len() > buf.len() {
                buf.len()
            } else {
                partial_keybinding.len()
            };
            debug!(
                "end of buf w/ partial keybinding_len={} snip_chunk_len={} buf_len={}",
                partial_keybinding.len(),
                snip_chunk_len,
                buf.len()
            );
            snip_sections.push((snip_chunk_len, buf.len() - 1));
        }
        let len = snip_buf(buf, buf.len(), snip_sections, keep_sections);
        to_pty.extend_from_slice(&buf[..len]);

        actions
    }

    #[instrument(skip_all)]
    fn spawn_heartbeat<'scope>(
        &'scope self,
        scope: &'scope thread::Scope<'scope, '_>,
        conn_id: usize,
        stop: &'scope AtomicBool,
    ) -> anyhow::Result<thread::ScopedJoinHandle<'scope, anyhow::Result<()>>> {
        thread::Builder::new()
            .name(format!("heartbeat({})", self.name))
            .spawn_scoped(scope, move || -> anyhow::Result<()> {
                let _s1 = span!(Level::INFO, "heartbeat", s = self.name, cid = conn_id).entered();

                'heartbeat: loop {
                    trace!("checking stop_rx");
                    let stop_early = common::sleep_unless(
                        consts::HEARTBEAT_DURATION,
                        || stop.load(Ordering::Relaxed),
                        common::PollStrategy::Uniform { interval: consts::JOIN_POLL_DURATION },
                    );
                    if stop_early {
                        info!("recvd stop msg");
                        return Ok(());
                    }
                    {
                        let (heartbeat_reply_tx, heartbeat_reply_rx) =
                            crossbeam_channel::bounded(1);
                        let shell_to_client_ctl = self.shell_to_client_ctl.lock();

                        let request_id =
                            shell_to_client_ctl.next_heartbeat_id.fetch_add(1, Ordering::Relaxed);

                        match shell_to_client_ctl.heartbeat.send_timeout(
                            HeartbeatMsg { req: request_id, reply: heartbeat_reply_tx },
                            SHELL_TO_CLIENT_CTL_TIMEOUT,
                        ) {
                            // If the channel is disconnected, it means that the
                            // shell exited and the shell->client process exited
                            // cleanly. We should not raise a ruckus.
                            Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => {
                                return Ok(())
                            }
                            // If we get a timeout it doesn't necessarily mean
                            // that the shell->client thread is unhealthy. It
                            // might just be busy doing other stuff. In
                            // particular, this comes up when the shell->client
                            // thread is generating a particularly large session
                            // restore buffer, which can take a minute.
                            Err(crossbeam_channel::SendTimeoutError::Timeout(_)) => {
                                continue;
                            }
                            _ => {}
                        }
                        let client_present = loop {
                            match heartbeat_reply_rx.recv_timeout(SHELL_TO_CLIENT_CTL_TIMEOUT) {
                                // If the channel is disconnected, it means that
                                // the shell exited and the shell->client
                                // process exited cleanly. We should not raise a
                                // ruckus.
                                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                                    return Ok(())
                                }
                                // Like the send timeout above, a slow ack just
                                // means the shell->client thread is busy, not
                                // that the client is gone. A dead client still
                                // gets noticed when the write to it fails.
                                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                                    continue 'heartbeat
                                }
                                // An ack for a request we already gave up on.
                                Ok((ack_id, _)) if ack_id != request_id => continue,
                                Ok((_, client_present)) => break client_present,
                            }
                        };
                        if !client_present {
                            // Bail from the thread to get the rest of the
                            // client threads to clean themselves up.
                            return Ok(());
                        }
                    }
                }
            })
            .map_err(|e| anyhow!("{:?}", e))
    }

    #[instrument(skip_all)]
    fn spawn_supervisor<'scope>(
        &'scope self,
        scope: &'scope thread::Scope<'scope, '_>,
        conn_id: usize,
        stop: &'scope AtomicBool,
        child_done: &'scope AtomicBool,
        pty_master: &'scope shpool_pty::fork::Master,
        child_exit_notifier: Arc<ExitNotifier>,
    ) -> anyhow::Result<thread::ScopedJoinHandle<'scope, anyhow::Result<()>>> {
        thread::Builder::new()
            .name(format!("supervisor({})", self.name))
            .spawn_scoped(scope, move || -> anyhow::Result<()> {
                let _s1 = span!(Level::INFO, "supervisor", s = self.name, cid = conn_id).entered();

                loop {
                    trace!("checking stop_rx (pty_master={:?})", pty_master.raw_fd());
                    if stop.load(Ordering::Relaxed) {
                        info!("recvd stop msg");
                        return Ok(());
                    }

                    match child_exit_notifier.wait(Some(SUPERVISOR_POLL_DUR)) {
                        Some(exit_status) => {
                            info!("child shell exited with status {}", exit_status);
                            // mark child as exited so the attach routine will
                            // cleanup correctly.
                            child_done.store(true, Ordering::Release);

                            // we don't need to worry about the ExitStatus frame
                            // because the shell->client thread cleanup should
                            // handle that.
                            return Ok(());
                        }
                        None => {
                            // shell is still running, do nothing
                            trace!("poll timeout");
                        }
                    }
                }
            })
            .map_err(|e| anyhow!("{:?}", e))
    }

    //
    // Keybindings and action handlers
    //

    fn keybindings(&self) -> Vec<(String, keybindings::Action)> {
        let empty_bindings = vec![config::Keybinding {
            binding: String::from("Ctrl-Space Ctrl-q"),
            action: keybindings::Action::Detach,
        }];
        self.config
            .get()
            .keybinding
            .as_ref()
            .unwrap_or(&empty_bindings)
            .iter()
            .map(|binding| (String::from(&binding.binding), binding.action))
            .collect()
    }

    #[instrument(skip_all)]
    fn action_detach(&self) -> anyhow::Result<()> {
        let (client_conn_reply_tx, client_conn_reply_rx) = crossbeam_channel::bounded(1);
        let shell_to_client_ctl = self.shell_to_client_ctl.lock();
        shell_to_client_ctl
            .client_connection
            .send_timeout(
                ClientConnMsg { req: ClientConnReq::Disconnect, reply: client_conn_reply_tx },
                SHELL_TO_CLIENT_CTL_TIMEOUT,
            )
            .context("signaling client detach to shell->client thread")?;
        let status = client_conn_reply_rx
            .recv_timeout(SHELL_TO_CLIENT_CTL_TIMEOUT)
            .context("waiting for client connection ack (3)")?;

        info!("action detach, status={:?}", status);
        Ok(())
    }
}

/// A handle for poking at the always-running shell->client thread.
/// Shared between the session struct (for calls originating with the cli)
/// and the session inner struct (for calls resulting from keybindings).
#[derive(Debug)]
pub struct ShellToClientCtl {
    /// A control channel for the shell->client thread. Whenever a new client
    /// dials in, the output stream for that client must be attached to the
    /// shell->client thread by sending it down this channel. A disconnect
    /// is signaled by sending None down this channel. Dropping the channel
    /// entirely causes the shell->client thread to exit.
    pub client_connection: crossbeam_channel::Sender<ClientConnMsg>,

    /// A control channel for the shell->client thread. Used to signal size
    /// changes so that the output spool will correctly reflect the size of
    /// the user's tty.
    pub tty_size_change: crossbeam_channel::Sender<TtySizeChangeMsg>,

    // A control channel telling the shell->client thread to issue
    // a heartbeat to check if the client is still listening. The payload
    // is a request id, which the ack echoes back.
    pub heartbeat: crossbeam_channel::Sender<HeartbeatMsg>,

    /// The id to give the next heartbeat request.
    pub next_heartbeat_id: std::sync::atomic::AtomicU64,

    /// A control channel telling the shell->client thread to
    /// broadcast the given MaybeSwitch. There is no ack channel
    /// because we just blast this out and the caller doesn't need
    /// to know about completion.
    pub maybe_switch: crossbeam_channel::Sender<MaybeSwitch>,
}

/// Given a buffer, a length after which the data is not valid, a list of
/// sections to remove, and some scratch space, compact the given buffer and
/// return a new len.
///
/// The snip sections must all be within buf[..len], and must be
/// non-overlapping.
fn snip_buf(
    buf: &mut [u8],
    len: usize,
    snip_sections: &[(usize, usize)],        // (<len>, <end offset>)
    keep_sections: &mut Vec<(usize, usize)>, // re-usable scratch
) -> usize {
    if snip_sections.is_empty() {
        return len;
    }

    // build up the sections to keep in a more normal format
    keep_sections.clear();
    let mut cur_start = 0;
    for (len, end_offset) in snip_sections.iter() {
        let end_open = *end_offset + 1;
        let snip_start = end_open - len;
        if snip_start > cur_start {
            keep_sections.push((cur_start, snip_start));
        }
        cur_start = end_open;
    }
    keep_sections.push((cur_start, len));

    let mut last_end = 0;
    for (start, end) in keep_sections.iter() {
        if *start == *end {
            continue;
        }
        if *start == last_end {
            last_end = *end;
            continue;
        }
        let section_len = *end - *start;
        // Safety: we are copying sections of buf into itself, just overwriting
        //         little sections of the buffer. This should be fine because it
        //         is all happening within the same section of memory and
        //         std::ptr::copy (memmove in c) allows overlapping buffers.
        //         Also, these assertions should make it safer.
        assert!(last_end + section_len < buf.len());
        assert!(*start + section_len - 1 < buf.len());
        unsafe {
            std::ptr::copy(&buf[*start] as *const u8, &mut buf[last_end] as *mut u8, section_len);
        }
        last_end += section_len;
    }

    last_end
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_snip_buf() {
        let cases = vec![
            (vec![1, 1], 2, vec![(2, 1)], vec![]),
            (vec![1, 1, 3], 3, vec![(2, 1)], vec![3]),
            (vec![1, 1, 3, 4, 5], 5, vec![(2, 1), (1, 3)], vec![3, 5]),
            (vec![1, 1, 3, 4, 5, 8, 9, 1, 3], 5, vec![(2, 1), (1, 3)], vec![3, 5]),
            (vec![1, 1, 3, 4, 5, 8, 9, 1, 3], 9, vec![(5, 7)], vec![1, 1, 3, 3]),
        ];

        let mut keep_sections = vec![];
        for (mut buf, len, snips, want_buf) in cases.into_iter() {
            let got_len = snip_buf(&mut buf, len, &snips[..], &mut keep_sections);
            dbg!(got_len);
            assert_eq!(&buf[..got_len], &want_buf[..]);
        }
    }
}
