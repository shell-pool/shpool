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
    collections::HashMap,
    env,
    ffi::OsString,
    fs, io,
    io::Write,
    net,
    ops::Add,
    os,
    os::unix::{
        fs::PermissionsExt as _,
        net::{UnixListener, UnixStream},
        process::CommandExt as _,
    },
    path::{Path, PathBuf},
    process,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    thread, time,
    time::{Duration, Instant},
};

use anyhow::{anyhow, Context};
use parking_lot::{ArcMutexGuard, Mutex, RawMutex};
use shpool_protocol::{
    AttachHeader, AttachReplyHeader, AttachStatus, Attachment, ConnectHeader, DetachReply,
    DetachRequest, KillReply, KillRequest, ListReply, LogLevel, MaybeSwitch, ModifyVarReply,
    ModifyVarRequest, RenameReply, RenameRequest, ResizeReply, Session, SessionMessageDetachReply,
    SessionMessageReply, SessionMessageRequest, SessionMessageRequestPayload, SessionStatus,
    SetLogLevelReply, SetLogLevelRequest, VersionHeader,
};
use tracing::{debug, error, info, instrument, span, warn, Level};

use crate::{
    config,
    config::MotdDisplayMode,
    consts,
    daemon::{
        etc_environment, events, exit_notify::ExitNotifier, hooks, pager, pager::PagerError, peer,
        shell, shell_inject, show_motd, ttl_reaper,
    },
    protocol, test_hooks, tty, user,
};

const DEFAULT_INITIAL_SHELL_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
const DEFAULT_OUTPUT_SPOOL_LINES: usize = 500;
const DEFAULT_PROMPT_PREFIX: &str = "shpool:$SHPOOL_SESSION_NAME ";

// Half a second should be more than enough time to handle any resize or
// or detach. If things are taking longer, we can't afford to keep waiting
// for the shell->client thread since session message calls are made with the
// global session table lock held.
const SESSION_MSG_TIMEOUT: time::Duration = time::Duration::from_millis(500);

// The largest connect header we are willing to read. We have to parse the
// connect header before we can check the peer's credentials, so the bytes
// are untrusted and we need to make sure a hostile peer can't make us buffer
// an unbounded amount of data. Real headers are only a few hundred bytes,
// but they contain user controlled strings such as the session name and
// the `--cmd` command line, so we leave lots of headroom.
const MAX_CONNECT_HEADER_SIZE: u64 = 1024 * 1024;

pub struct Server {
    config: config::Manager,
    /// A map from shell session names to session descriptors.
    /// We wrap this in Arc<Mutex<_>> so that we can get at the
    /// table from different threads such as the SIGWINCH thread
    /// that is spawned during the attach process, and so that
    /// handle_conn can delegate to worker threads and quickly allow
    /// the main thread to become available to accept new connections.
    shells: Arc<Mutex<HashMap<String, Box<shell::Session>>>>,
    runtime_dir: PathBuf,
    register_new_reapable_session: crossbeam_channel::Sender<(u64, Instant)>,
    /// The source of session ids. See `shell::Session::id`.
    next_session_id: AtomicU64,
    hooks: Box<dyn hooks::Hooks + Send + Sync>,
    events_bus: Arc<events::EventBus>,
    daily_messenger: Arc<show_motd::DailyMessenger>,
    log_level_handle: tracing_subscriber::reload::Handle<
        tracing_subscriber::filter::LevelFilter,
        tracing_subscriber::registry::Registry,
    >,
    vars: Mutex<HashMap<String, String>>,
}

impl Server {
    #[instrument(skip_all)]
    pub fn new(
        config: config::Manager,
        hooks: Box<dyn hooks::Hooks + Send + Sync>,
        runtime_dir: PathBuf,
        log_level_handle: tracing_subscriber::reload::Handle<
            tracing_subscriber::filter::LevelFilter,
            tracing_subscriber::registry::Registry,
        >,
        events_bus: Arc<events::EventBus>,
    ) -> anyhow::Result<Arc<Self>> {
        let shells = Arc::new(Mutex::new(HashMap::new()));
        // buffered so that we are unlikely to block when setting up a
        // new session
        let (new_sess_tx, new_sess_rx) = crossbeam_channel::bounded(10);
        thread::spawn({
            let shells = Arc::clone(&shells);
            let events_bus = Arc::clone(&events_bus);
            move || {
                if let Err(e) = ttl_reaper::run(new_sess_rx, shells, events_bus) {
                    warn!("ttl reaper exited with error: {:?}", e);
                }
            }
        });

        let vars = Mutex::new(
            config
                .get()
                .var_default
                .clone()
                .unwrap_or(vec![])
                .into_iter()
                .map(|v| (v.var, v.value))
                .collect(),
        );

        let daily_messenger = Arc::new(show_motd::DailyMessenger::new(config.clone())?);
        Ok(Arc::new(Server {
            config,
            shells,
            runtime_dir,
            register_new_reapable_session: new_sess_tx,
            next_session_id: AtomicU64::new(1),
            hooks,
            events_bus,
            daily_messenger,
            log_level_handle,
            vars,
        }))
    }

    #[instrument(skip_all)]
    pub fn serve(server: Arc<Self>, listener: UnixListener) -> anyhow::Result<()> {
        test_hooks::emit("daemon-about-to-listen");
        let mut conn_counter = 0;
        for stream in listener.incoming() {
            info!("socket got a new connection");
            match stream {
                Ok(stream) => {
                    conn_counter += 1;
                    let conn_id = conn_counter;
                    let server = Arc::clone(&server);
                    thread::spawn(move || {
                        if let Err(err) = server.handle_conn(stream, conn_id) {
                            error!("handling new connection: {:?}", err)
                        }
                    });
                }
                Err(err) => {
                    error!("accepting stream: {:?}", err);
                }
            }
        }

        Ok(())
    }

    #[instrument(skip_all, fields(cid = conn_id))]
    fn handle_conn(&self, mut stream: UnixStream, conn_id: usize) -> anyhow::Result<()> {
        // We want to avoid timing out while blocking the main thread.
        // On macOS, set_read_timeout returns EINVAL if the peer has already
        // closed (e.g., a daemon presence probe). This is documented in the
        // macOS setsockopt(2) man page. Treat this the same as a broken pipe.
        if let Err(e) = stream.set_read_timeout(Some(consts::SOCK_STREAM_TIMEOUT)) {
            #[cfg(target_os = "macos")]
            if e.raw_os_error() == Some(libc::EINVAL) {
                info!("EINVAL setting read timeout, peer already closed (presence probe)");
                return Ok(());
            }
            return Err(e).context("setting read timeout on inbound session");
        }

        // advertize our protocol version to the client so that it can
        // warn about mismatches
        match protocol::encode_to(
            &VersionHeader {
                // We allow fake version to be injected for ease of testing.
                // Otherwise we would have to resort to some heinous build
                // contortions.
                version: match env::var("SHPOOL_TEST__OVERRIDE_VERSION") {
                    Ok(fake_version) => fake_version,
                    Err(_) => String::from(shpool_protocol::VERSION),
                },
            },
            &mut stream,
        ) {
            Ok(_) => {}
            Err(e)
                if e.root_cause()
                    .downcast_ref::<io::Error>()
                    .map(|ioe| ioe.kind() == io::ErrorKind::BrokenPipe)
                    .unwrap_or(false) =>
            {
                info!("broken pipe while writing version, likely just a daemon presence probe");
                return Ok(());
            }
            Err(e) => return Err(e).context("while writing version"),
        }

        let header = parse_connect_header(&mut stream).context("parsing connect header")?;

        let peer_pid = match peer::check(&stream) {
            Ok(peer_pid) => peer_pid,
            Err(err) => {
                if let ConnectHeader::Attach(_) = header {
                    write_reply(
                        &mut stream,
                        AttachReplyHeader {
                            status: AttachStatus::Forbidden(format!("{err:?}")),
                            session_id: None,
                        },
                    )?;
                }
                stream.shutdown(net::Shutdown::Both).context("closing stream")?;
                return Err(err);
            }
        };

        // Unset the read timeout before we pass things off to a
        // worker thread because it is perfectly fine for there to
        // be no new data for long periods of time when the users
        // is connected to a shell session.
        stream.set_read_timeout(None).context("unsetting read timout on inbound session")?;

        match header {
            ConnectHeader::Attach(h) => self.handle_attach(stream, conn_id, h, peer_pid),
            ConnectHeader::Detach(r) => self.handle_detach(stream, r),
            ConnectHeader::Kill(r) => self.handle_kill(stream, r),
            ConnectHeader::List => self.handle_list(stream),
            ConnectHeader::SessionMessage(header) => self.handle_session_message(stream, header),
            ConnectHeader::SetLogLevel(r) => self.handle_set_log_level(stream, r),
            ConnectHeader::GetVars => self.handle_get_vars(stream),
            ConnectHeader::ModifyVar(r) => self.handle_modify_var(stream, r),
            ConnectHeader::Rename(r) => self.handle_rename(stream, r),
        }
    }

    #[instrument(skip_all)]
    fn handle_attach(
        &self,
        mut stream: UnixStream,
        conn_id: usize,
        header: AttachHeader,
        peer_pid: libc::pid_t,
    ) -> anyhow::Result<()> {
        if let Err(msg) = validate_session_name(&header.name) {
            write_reply(
                &mut stream,
                AttachReplyHeader { status: AttachStatus::UnexpectedError(msg), session_id: None },
            )?;
            return Ok(());
        }

        // The id a new session would get. If we end up reattaching instead,
        // it just goes unused.
        let new_session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);

        let user_info = user::info().context("resolving user info")?;
        let shell_env = self
            .build_shell_env(&user_info, &header, new_session_id)
            .context("building shell env")?;

        test_hooks::emit("handle-attach-before-select-shell");
        let (shell_results, status) = match self.select_shell_desc(
            stream,
            conn_id,
            &header,
            &user_info,
            &shell_env,
            peer_pid,
            new_session_id,
        ) {
            Ok(t) => t,
            Err(err)
                if err
                    .downcast_ref::<ShellSelectionError>()
                    .map(|e| e == &ShellSelectionError::BusyShellSession)
                    .unwrap_or(false) =>
            {
                return Ok(());
            }
            Err(err) => return Err(err)?,
        };

        if let Some((_, _, _, session_id, forward_env)) = &shell_results {
            self.link_ssh_auth_sock(&header, *session_id).context("linking SSH_AUTH_SOCK")?;
            self.populate_session_env_file(&header, *session_id, forward_env)
                .context("populating session env file")?;
        }

        test_hooks::emit("handle-attach-before-inner-session-lock");

        if let Some((child_exit_notifier, mut inner, pager_ctl_slot, session_id, _)) = shell_results
        {
            let mut child_done = false;
            let client_stream = match inner.client_stream.as_mut() {
                Some(s) => s,
                None => {
                    return Err(anyhow!("no client stream, should be impossible"));
                }
            };

            let reply_status = write_reply(
                client_stream,
                AttachReplyHeader { status: status.clone(), session_id: Some(session_id) },
            );
            if let Err(e) = reply_status {
                error!("error writing reply status: {:?}", e);
            }

            // If in pager motd mode, launch the pager and block until it is
            // done, picking up any tty size change that happened while the
            // user was examining the motd.
            let motd_mode = self.config.get().motd.clone().unwrap_or_default();
            let init_tty_size = if matches!(motd_mode, MotdDisplayMode::Pager { .. }) {
                match self.daily_messenger.display_in_pager(
                    client_stream,
                    pager_ctl_slot,
                    header.local_tty_size.clone(),
                    &shell_env,
                ) {
                    Ok(Some(new_size)) => {
                        info!("motd pager finished, reporting new tty size: {:?}", new_size);
                        new_size
                    }
                    Ok(None) => {
                        info!("not time to show the motd in the pager yet");
                        header.local_tty_size.clone()
                    }
                    Err(e) => match e.downcast::<PagerError>() {
                        Ok(PagerError::ClientHangup) => {
                            info!("client hung up while talking to pager, bailing");
                            return Ok(());
                        }
                        Err(e) => {
                            return Err(e).context("showing motd in pager")?;
                        }
                    },
                }
            } else {
                header.local_tty_size.clone()
            };

            info!("starting bidi stream loop");
            match inner.bidi_stream(conn_id, init_tty_size, child_exit_notifier) {
                Ok(done) => {
                    child_done = done;
                }
                Err(e) => {
                    error!("error shuffling bytes: {:?}", e);
                }
            }
            info!("bidi stream loop finished child_done={}", child_done);

            // The session may have been renamed while we were streaming, so
            // find it by id rather than by the name we attached with.
            let session_name = {
                let _s = span!(Level::INFO, "name_lock(shells)").entered();
                let shells = self.shells.lock();
                name_of_session_id(&shells, session_id)
            };

            if child_done {
                let hook_name = session_name.as_deref().unwrap_or(&header.name);
                info!("'{}' exited, removing from session table", hook_name);
                if let Err(err) = self.hooks.on_shell_disconnect(hook_name) {
                    warn!("shell_disconnect hook: {:?}", err);
                }

                {
                    let _s = span!(Level::INFO, "2_lock(shells)").entered();
                    let mut shells = self.shells.lock();
                    // The publish below is gated on finding the entry because
                    // a concurrent kill or reaper may have already removed
                    // it (and published) while we were waiting for the lock.
                    // We look it up again since it may have been renamed
                    // since we last looked.
                    if let Some(name) = name_of_session_id(&shells, session_id) {
                        shells.remove(&name);
                        self.events_bus.publish(&events::Event::SessionRemoved);
                    }
                }

                // The child shell has exited, so the shell->client thread
                // should attempt to read from its stdout and
                // get an error, causing it to exit. That means
                // we should be safe to join. We use a separate
                // if statement to avoid holding the shells lock
                // while we join the old thread.
                if let Some(h) = inner.shell_to_client_join_h.take() {
                    h.join()
                        .map_err(|e| anyhow!("joining shell->client after child exit: {:?}", e))?
                        .context("within shell->client thread after child exit")?;
                }
            } else {
                // Client disconnected but shell is still running - set
                // last_disconnected_at
                {
                    let _s = span!(Level::INFO, "disconnect_lock(shells)").entered();
                    let shells = self.shells.lock();
                    if let Some(session) = shells.values().find(|s| s.id == session_id) {
                        session.lifecycle.record_detached();
                        self.events_bus.publish(&events::Event::SessionDetached);
                    }
                }
                let hook_name = session_name.as_deref().unwrap_or(&header.name);
                if let Err(err) = self.hooks.on_client_disconnect(hook_name) {
                    warn!("client_disconnect hook: {:?}", err);
                }
            }

            info!("finished attach streaming section");
        } else {
            error!("internal error: failed to fetch just inserted session");
        }

        Ok(())
    }

    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn select_shell_desc(
        &self,
        mut stream: UnixStream,
        conn_id: usize,
        header: &AttachHeader,
        user_info: &user::Info,
        shell_env: &[(OsString, OsString)],
        peer_pid: libc::pid_t,
        new_session_id: u64,
    ) -> anyhow::Result<(
        Option<(
            Arc<ExitNotifier>,
            ArcMutexGuard<RawMutex, shell::SessionInner>,
            Arc<Mutex<Option<pager::PagerCtl>>>,
            u64,
            Arc<Mutex<shell::ForwardEnv>>,
        )>,
        AttachStatus,
    )> {
        let warnings = vec![];

        // Critical section for the global shells lock. We only hold it
        // while grubbing about for an existing session, then release it
        // so that we do not hold it during shell startup, which might
        // fail.
        {
            // we unwrap to propagate the poison as an unwind
            let _s = span!(Level::INFO, "select_shell_lock_1(shells)").entered();
            let shells = self.shells.lock();

            if let Some(session) = shells.get(&header.name) {
                info!("found entry for '{}'", header.name);
                if let Some(mut inner) = session.inner.try_lock_arc() {
                    let _s = span!(Level::INFO, "aquired_lock(session.inner)", s = header.name)
                        .entered();
                    // We have an existing session in our table, but the
                    // subshell proc might have exited in
                    // the meantime, for example if the user
                    // typed `exit` right before the connection dropped there
                    // could be a zombie entry in our session table. We need to
                    // re-check whether the subshell has exited before taking
                    // this over.
                    //
                    // N.B. this is still technically a race, but in practice it
                    // does not ever cause problems, and
                    // there is no real way to avoid some
                    // sort of race without just always creating a new session
                    // when a shell exits, which would break
                    // `exit` typed at the shell prompt.
                    match session.child_exit_notifier.wait(Some(time::Duration::from_millis(0))) {
                        None => {
                            // the channel is still open so the subshell is
                            // still running
                            info!("taking over existing session inner");
                            inner.client_stream = Some(stream.try_clone()?);
                            session.lifecycle.record_attached(Attachment {
                                session_name_template: header.name_template.clone(),
                                pid: peer_pid,
                            });

                            if inner
                                .shell_to_client_join_h
                                .as_ref()
                                .map(|h| h.is_finished())
                                .unwrap_or(false)
                            {
                                warn!(
                                    "child_exited chan unclosed, but shell->client thread has exited, clobbering with new subshell"
                                );
                            } else {
                                // Reattach confirmed; the create path won't run
                                // and clobber the entry, so it's safe to
                                // publish.
                                self.events_bus.publish(&events::Event::SessionAttached);
                                if let Err(err) = self.hooks.on_reattach(&header.name) {
                                    warn!("reattach hook: {:?}", err);
                                }
                                // Immediately return so that we never give
                                // up the inner lock for a session we are
                                // reattaching to. We only want to give it
                                // up when creating a new session.
                                return Ok((
                                    Some((
                                        Arc::clone(&session.child_exit_notifier),
                                        inner,
                                        Arc::clone(&session.pager_ctl),
                                        session.id,
                                        Arc::clone(&session.forward_env),
                                    )),
                                    AttachStatus::Attached { warnings },
                                ));
                            }
                        }
                        Some(exit_status) => {
                            // the channel is closed so we know the subshell
                            // exited
                            info!(
                                "stale inner, (child exited with status {}) clobbering with new subshell",
                                exit_status
                            );
                        }
                    }

                    if inner
                        .shell_to_client_join_h
                        .as_ref()
                        .map(|h| h.is_finished())
                        .unwrap_or(false)
                    {
                        info!("shell->client thread finished, joining");
                        if let Some(h) = inner.shell_to_client_join_h.take() {
                            h.join()
                                .map_err(|e| anyhow!("joining shell->client on reattach: {:?}", e))?
                                .context("within shell->client thread on reattach")?;
                        }
                    }

                    // fallthrough to bidi streaming
                } else {
                    info!("busy shell session, doing nothing");
                    // The stream is busy, so we just inform the client and
                    // close the stream.
                    write_reply(
                        &mut stream,
                        AttachReplyHeader { status: AttachStatus::Busy, session_id: None },
                    )?;
                    stream.shutdown(net::Shutdown::Both).context("closing stream")?;
                    if let Err(err) = self.hooks.on_busy(&header.name) {
                        warn!("busy hook: {:?}", err);
                    }
                    Err(ShellSelectionError::BusyShellSession)?;
                }
            } else {
                info!("no existing '{}' session, creating new one", &header.name);
            }
        };

        info!("creating new subshell");
        if let Err(err) = self.hooks.on_new_session(&header.name) {
            warn!("new_session hook: {:?}", err);
        }
        let motd = self.config.get().motd.clone().unwrap_or_default();
        let session = self.spawn_subshell(
            conn_id,
            stream,
            header,
            user_info,
            shell_env,
            matches!(motd, MotdDisplayMode::Dump),
            new_session_id,
        )?;

        session.lifecycle.record_attached(Attachment {
            session_name_template: header.name_template.clone(),
            pid: peer_pid,
        });
        {
            let _s = span!(Level::INFO, "select_shell_lock_2(shells)").entered();
            let mut shells = self.shells.lock();
            // If we're replacing a stale entry whose shell process is
            // gone, surface that to subscribers before announcing the
            // replacement.
            if shells.insert(header.name.clone(), Box::new(session)).is_some() {
                self.events_bus.publish(&events::Event::SessionRemoved);
            }
            self.events_bus.publish(&events::Event::SessionCreated);
            self.events_bus.publish(&events::Event::SessionAttached);
        }

        // we unwrap to propagate the poison as an unwind
        let _s = span!(Level::INFO, "select_shell_lock_3(shells)").entered();
        let shells = self.shells.lock();

        // return a reference to the inner session so that
        // we can work with it without the global session
        // table lock held
        if let Some(session) = shells.get(&header.name) {
            Ok((
                Some((
                    Arc::clone(&session.child_exit_notifier),
                    session.inner.lock_arc(),
                    Arc::clone(&session.pager_ctl),
                    session.id,
                    Arc::clone(&session.forward_env),
                )),
                AttachStatus::Created { warnings },
            ))
        } else {
            Ok((None, AttachStatus::UnexpectedError(String::from("selecting session"))))
        }
    }

    #[instrument(skip_all)]
    fn link_ssh_auth_sock(&self, header: &AttachHeader, session_id: u64) -> anyhow::Result<()> {
        if self.config.get().nosymlink_ssh_auth_sock.unwrap_or(false) {
            return Ok(());
        }

        if let Some(ssh_auth_sock) = header.local_env_get("SSH_AUTH_SOCK") {
            let symlink = self.ssh_auth_sock_symlink(session_id);
            fs::create_dir_all(symlink.parent().ok_or(anyhow!("no symlink parent dir"))?)
                .context("could not create directory for SSH_AUTH_SOCK symlink")?;

            let sessions_dir =
                symlink.parent().and_then(|d| d.parent()).ok_or(anyhow!("no sessions dir"))?;
            let sessions_meta = fs::metadata(sessions_dir).context("stating sessions dir")?;

            // set RWX bits for user and no one else
            let mut sessions_perm = sessions_meta.permissions();
            if sessions_perm.mode() != 0o700 {
                sessions_perm.set_mode(0o700);
                fs::set_permissions(sessions_dir, sessions_perm)
                    .context("locking down permissions for sessions dir")?;
            }

            let _ = fs::remove_file(&symlink); // clean up the link if it exists
                                               // already
            os::unix::fs::symlink(ssh_auth_sock, &symlink).context(format!(
                "could not symlink '{symlink:?}' to point to '{ssh_auth_sock:?}'"
            ))?;
        } else {
            info!("no SSH_AUTH_SOCK in client env, leaving it unlinked");
        }

        Ok(())
    }

    #[instrument(skip_all)]
    fn populate_session_env_file(
        &self,
        header: &AttachHeader,
        session_id: u64,
        forward_env: &Mutex<shell::ForwardEnv>,
    ) -> anyhow::Result<()> {
        let mut forward_env = forward_env.lock();
        forward_env.local_env = header.local_env.clone();
        self.write_session_env_file(session_id, &forward_env)
    }

    /// Write out a session's forward.env file. Callers must hold the
    /// session's `forward_env` lock so that concurrent writes can't land
    /// out of order.
    fn write_session_env_file(
        &self,
        session_id: u64,
        forward_env: &shell::ForwardEnv,
    ) -> anyhow::Result<()> {
        let session_dir = self.session_dir(session_id);
        fs::create_dir_all(&session_dir).context("creating session dir")?;

        let session_env_file = self.session_env_file(session_id);
        info!("populating {:?}", session_env_file);
        let mut tmp_env_file = tempfile::Builder::new()
            .prefix("shpool_session_env")
            .tempfile_in(&session_dir)
            .context("creating tmp env file")?;
        // When SSH_AUTH_SOCK symlinking is active (the default), the shell's
        // SSH_AUTH_SOCK points at the stable per-session symlink updated on
        // each attach; exporting the client's raw socket path into forward.env
        // would overwrite that symlink on the next prompt and leave a stale
        // path after a subsequent reattach.
        let skip_ssh_auth_sock = !self.config.get().nosymlink_ssh_auth_sock.unwrap_or(false);
        let mut content = format_forward_env(&forward_env.local_env, skip_ssh_auth_sock);
        // Always (re)export the session name, so that a shell picks up a
        // rename at its next prompt.
        content.push_str(&format_forward_env(
            &[(String::from("SHPOOL_SESSION_NAME"), forward_env.session_name.clone())],
            false,
        ));
        tmp_env_file.write_all(content.as_bytes()).context("writing tmp env file")?;
        tmp_env_file.persist(&session_env_file).context("persisting env file")?;

        // Remove the stamp file if present so shells with 1-second timestamp
        // resolution (e.g. bash 3.2 on macOS) reload unconditionally on
        // reattach without needing a full second to elapse.
        let stamp_file = format!("{}.stamp", session_env_file.display());
        let _ = fs::remove_file(stamp_file);

        Ok(())
    }

    #[instrument(skip_all)]
    fn handle_detach(&self, mut stream: UnixStream, request: DetachRequest) -> anyhow::Result<()> {
        let mut not_found_sessions = vec![];
        let mut not_attached_sessions = vec![];

        // Resolve the requested names to control handles while the shells lock
        // is held, then drop it. The ctl handshake below MUST NOT run under
        // that lock: client_connection and client_connection_ack are both
        // rendezvous channels (bounded(0)), so each half only completes when
        // the shell->client thread is sitting in its select loop. A client
        // whose socket has stopped draining (a stalled ssh window, a suspended
        // laptop) leaves that thread blocked in write() instead, and an
        // unbounded exchange here then parks the global shells lock forever --
        // every list, attach, detach and kill in the daemon wedges behind a
        // single unresponsive session. Holding only an Arc keeps the ctl alive
        // if the session is removed while we talk to it.
        let mut targets = Vec::with_capacity(request.sessions.len());
        {
            let _s = span!(Level::INFO, "lock(shells)").entered();
            let shells = self.shells.lock();
            for session in request.sessions.into_iter() {
                if let Some(s) = shells.get(&session) {
                    targets.push((session, Arc::clone(&s.shell_to_client_ctl)));
                } else {
                    not_found_sessions.push(session);
                }
            }
        }

        // Both halves are bounded, matching the session-message detach path.
        // A session that cannot complete the handshake in time is reported as
        // not attached rather than being allowed to stall the daemon.
        let mut detached_sessions = Vec::with_capacity(targets.len());
        for (session, shell_to_client_ctl) in targets.into_iter() {
            let _s = span!(Level::INFO, "lock(shell_to_client_ctl)", s = session).entered();
            let shell_to_client_ctl = shell_to_client_ctl.lock();
            let (client_conn_reply_tx, client_conn_reply_rx) = crossbeam_channel::bounded(1);
            if let Err(err) = shell_to_client_ctl.client_connection.send_timeout(
                shell::ClientConnMsg {
                    req: shell::ClientConnReq::Disconnect,
                    reply: client_conn_reply_tx,
                },
                SESSION_MSG_TIMEOUT,
            ) {
                error!("sending client detach to shell->client for {}: {:?}", session, err);
                not_attached_sessions.push(session);
                continue;
            }
            let status = match client_conn_reply_rx.recv_timeout(SESSION_MSG_TIMEOUT) {
                Ok(status) => status,
                Err(err) => {
                    error!("getting client conn ack for {}: {:?}", session, err);
                    not_attached_sessions.push(session);
                    continue;
                }
            };
            info!("detached session({}), status = {:?}", session, status);
            if let shell::ClientConnectionStatus::DetachNone = status {
                not_attached_sessions.push(session);
            } else {
                detached_sessions.push(session);
            }
        }

        // The bidi-loop unwind in handle_attach owns the SessionDetached
        // publish; we just update the lifecycle state eagerly so a concurrent
        // list() reflects the detach immediately.
        if !detached_sessions.is_empty() {
            let _s = span!(Level::INFO, "hook_lock(shells)").entered();
            let shells = self.shells.lock();
            for session in detached_sessions.iter() {
                if let Some(s) = shells.get(session) {
                    s.lifecycle.record_detached();
                }
            }
        }

        write_reply(&mut stream, DetachReply { not_found_sessions, not_attached_sessions })
            .context("writing detach reply")?;

        Ok(())
    }

    #[instrument(skip_all)]
    fn handle_set_log_level(
        &self,
        mut stream: UnixStream,
        request: SetLogLevelRequest,
    ) -> anyhow::Result<()> {
        let level_filter = match request.level {
            LogLevel::Off => tracing_subscriber::filter::LevelFilter::OFF,
            LogLevel::Error => tracing_subscriber::filter::LevelFilter::ERROR,
            LogLevel::Warn => tracing_subscriber::filter::LevelFilter::WARN,
            LogLevel::Info => tracing_subscriber::filter::LevelFilter::INFO,
            LogLevel::Debug => tracing_subscriber::filter::LevelFilter::DEBUG,
            LogLevel::Trace => tracing_subscriber::filter::LevelFilter::TRACE,
        };
        if let Err(e) = self.log_level_handle.modify(|filter| *filter = level_filter) {
            error!("modifying log level: {}", e);
        }

        write_reply(&mut stream, SetLogLevelReply {}).context("writing set log level reply")?;
        Ok(())
    }

    #[instrument(skip_all)]
    fn handle_get_vars(&self, mut stream: UnixStream) -> anyhow::Result<()> {
        let maybe_switch = {
            let var_map = self.vars.lock();
            let vars: Vec<(String, String)> =
                var_map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            shpool_protocol::MaybeSwitch { switch_to: None, vars }
        };

        write_reply(&mut stream, maybe_switch).context("writing maybe_switch reply")?;
        Ok(())
    }

    #[instrument(skip_all)]
    fn handle_modify_var(
        &self,
        mut stream: UnixStream,
        request: ModifyVarRequest,
    ) -> anyhow::Result<()> {
        let maybe_switch = {
            let mut vars = self.vars.lock();
            if let Some(val) = request.val {
                vars.insert(request.var, val);
            } else {
                vars.remove(&request.var);
            }

            MaybeSwitch {
                switch_to: None,
                vars: vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            }
        };

        let mut ctls = Vec::new();
        {
            let shells = self.shells.lock();
            for session in shells.values() {
                ctls.push(Arc::clone(&session.shell_to_client_ctl));
            }
        }
        for ctl in ctls.into_iter() {
            let ctl = ctl.lock();
            ctl.maybe_switch
                .send_timeout(maybe_switch.clone(), SESSION_MSG_TIMEOUT)
                .context("broadcasting maybe_switch")?;
        }

        write_reply(&mut stream, ModifyVarReply {}).context("writing modify var reply")?;
        Ok(())
    }

    #[instrument(skip_all)]
    fn handle_kill(&self, mut stream: UnixStream, request: KillRequest) -> anyhow::Result<()> {
        let mut not_found_sessions = vec![];
        {
            let _s = span!(Level::INFO, "lock(shells)").entered();
            let mut shells = self.shells.lock();

            let mut to_remove = Vec::with_capacity(request.sessions.len());
            for session in request.sessions.into_iter() {
                if let Some(s) = shells.get(&session) {
                    s.kill().context("killing shell proc")?;

                    // we don't need to wait since the dedicated reaping thread
                    // is active even when a tty is not
                    // attached
                    to_remove.push(session);
                } else {
                    not_found_sessions.push(session);
                }
            }

            for session in to_remove.iter() {
                shells.remove(session);
                self.events_bus.publish(&events::Event::SessionRemoved);
            }
            if !to_remove.is_empty() {
                test_hooks::emit("daemon-handle-kill-removed-shells");
            }
        }

        write_reply(&mut stream, KillReply { not_found_sessions }).context("writing kill reply")?;

        Ok(())
    }

    #[instrument(skip_all)]
    fn handle_rename(&self, mut stream: UnixStream, request: RenameRequest) -> anyhow::Result<()> {
        let renamed = if let Err(msg) = validate_session_name(&request.new_name) {
            Err(RenameReply::InvalidName(msg))
        } else {
            let _s = span!(Level::INFO, "lock(shells)").entered();
            let mut shells = self.shells.lock();
            if !shells.contains_key(&request.old_name) {
                Err(RenameReply::NotFound)
            } else if request.old_name == request.new_name {
                Ok(None)
            } else if shells.contains_key(&request.new_name) {
                Err(RenameReply::AlreadyExists)
            } else {
                let session =
                    shells.remove(&request.old_name).expect("just checked that the session exists");
                let id = session.id;
                let forward_env = Arc::clone(&session.forward_env);
                // Update the name under the shells lock, so a reattach that
                // writes forward.env after this point uses the new name.
                forward_env.lock().session_name = request.new_name.clone();
                shells.insert(request.new_name.clone(), session);
                self.events_bus.publish(&events::Event::SessionRenamed);
                Ok(Some((id, forward_env)))
            }
        };

        let reply = match renamed {
            Ok(Some((id, forward_env))) => {
                info!("renamed session {} '{}' to '{}'", id, request.old_name, request.new_name);
                // Let the shell pick up its new name at the next prompt.
                // This is best effort, the rename has already happened.
                let forward_env = forward_env.lock();
                if let Err(err) = self.write_session_env_file(id, &forward_env) {
                    warn!("writing env file after rename: {:?}", err);
                }
                RenameReply::Ok
            }
            Ok(None) => RenameReply::Ok,
            Err(reply) => reply,
        };

        write_reply(&mut stream, reply).context("writing rename reply")?;

        Ok(())
    }

    #[instrument(skip_all)]
    fn handle_list(&self, mut stream: UnixStream) -> anyhow::Result<()> {
        // None if the session's shell->client thread has exited.
        type Reply = Option<crossbeam_channel::Receiver<shell::SessionMetadata>>;

        // Ask every session for its metadata up front, so the shell->client
        // threads work on their answers in parallel. Asking never blocks, so it
        // is safe under the shells lock.
        let sessions: anyhow::Result<Vec<(Session, Reply)>> = {
            let _s = span!(Level::INFO, "lock(shells)").entered();
            let shells = self.shells.lock();
            shells
                .iter()
                .map(|(session_name, session)| {
                    let status = match session.inner.try_lock() {
                        Some(_) => SessionStatus::Disconnected,
                        None => SessionStatus::Attached,
                    };

                    let lifecycle_state = session.lifecycle.snapshot();
                    let last_connected_at_unix_ms = lifecycle_state
                        .last_connected_at
                        .map(|t| t.duration_since(time::UNIX_EPOCH).map(|d| d.as_millis() as i64))
                        .transpose()?;
                    let last_disconnected_at_unix_ms = lifecycle_state
                        .last_disconnected_at
                        .map(|t| t.duration_since(time::UNIX_EPOCH).map(|d| d.as_millis() as i64))
                        .transpose()?;

                    let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
                    let reply = session.fetch_metadata.send(reply_tx).ok().map(|()| reply_rx);

                    Ok((
                        Session {
                            name: session_name.to_string(),
                            id: session.id,
                            started_at_unix_ms: session
                                .started_at
                                .duration_since(time::UNIX_EPOCH)?
                                .as_millis() as i64,
                            last_connected_at_unix_ms,
                            last_disconnected_at_unix_ms,
                            status,
                            shell_pid: session.child_pid,
                            attachments: lifecycle_state.attachment.into_iter().collect(),
                            window_title: None,
                        },
                        reply,
                    ))
                })
                .collect()
        };
        let sessions = sessions.context("collecting running session metadata")?;

        // The lock is released by now, so we can wait. A busy shell->client
        // thread (e.g. one building a large restore buffer for a reattach) may
        // miss the deadline, in which case its session is listed without its
        // metadata.
        let deadline = Instant::now() + SESSION_MSG_TIMEOUT;
        let sessions = sessions
            .into_iter()
            .map(|(mut session, reply)| {
                match reply.map(|reply| reply.recv_deadline(deadline)) {
                    Some(Ok(shell::SessionMetadata { window_title })) => {
                        session.window_title = window_title
                    }
                    Some(Err(crossbeam_channel::RecvTimeoutError::Timeout)) => {
                        info!(
                            "listing {} without metadata, which it did not report in time",
                            session.name
                        )
                    }
                    None | Some(Err(crossbeam_channel::RecvTimeoutError::Disconnected)) => info!(
                        "listing {} without metadata, since its shell->client thread has exited",
                        session.name
                    ),
                }
                session
            })
            .collect();

        write_reply(&mut stream, ListReply { sessions })?;
        Ok(())
    }

    #[instrument(skip_all, fields(s = &header.session_name))]
    fn handle_session_message(
        &self,
        mut stream: UnixStream,
        header: SessionMessageRequest,
    ) -> anyhow::Result<()> {
        let reply = self.dispath_session_message(header)?;

        write_reply(&mut stream, reply).context("handle_session_message: writing reply")?;

        Ok(())
    }

    fn dispath_session_message(
        &self,
        header: SessionMessageRequest,
    ) -> anyhow::Result<SessionMessageReply> {
        let SessionMessageRequest { session_name, session_id, payload } = header;
        match payload {
            SessionMessageRequestPayload::Resize(resize_request) => {
                let pager_ctl = {
                    let _s = span!(Level::INFO, "resize_lock_1(shells)").entered();
                    let shells = self.shells.lock();
                    if let Some(session) = lookup_session(&shells, &session_name, session_id) {
                        Arc::clone(&session.pager_ctl)
                    } else {
                        return Ok(SessionMessageReply::NotFound);
                    }
                };
                let _s = span!(Level::INFO, "lock(pager_ctl)").entered();
                let (size_change_reply_tx, size_change_reply_rx) = crossbeam_channel::bounded(1);
                let pager_ctl = pager_ctl.lock();

                if let Some(pager_ctl) = pager_ctl.as_ref() {
                    info!("resizing pager");
                    pager_ctl
                        .tty_size_change
                        .send_timeout(
                            shell::TtySizeChangeMsg {
                                req: resize_request.tty_size.clone(),
                                reply: size_change_reply_tx,
                            },
                            SESSION_MSG_TIMEOUT,
                        )
                        .context("sending tty size change to pager")?;
                    size_change_reply_rx
                        .recv_timeout(SESSION_MSG_TIMEOUT)
                        .context("recving tty size change ack from pager")?;
                } else {
                    let shell_to_client_ctl = {
                        let _s = span!(Level::INFO, "resize_lock_2(shells)").entered();
                        let shells = self.shells.lock();
                        if let Some(session) = lookup_session(&shells, &session_name, session_id) {
                            Arc::clone(&session.shell_to_client_ctl)
                        } else {
                            return Ok(SessionMessageReply::NotFound);
                        }
                    };
                    let _s = span!(Level::INFO, "lock(shell_to_client_ctl)").entered();
                    let shell_to_client_ctl = shell_to_client_ctl.lock();

                    shell_to_client_ctl
                        .tty_size_change
                        .send_timeout(
                            shell::TtySizeChangeMsg {
                                req: resize_request.tty_size,
                                reply: size_change_reply_tx,
                            },
                            SESSION_MSG_TIMEOUT,
                        )
                        .context("sending tty size change to shell->client")?;
                    size_change_reply_rx
                        .recv_timeout(SESSION_MSG_TIMEOUT)
                        .context("recving tty size ack")?;
                }

                Ok(SessionMessageReply::Resize(ResizeReply::Ok))
            }
            SessionMessageRequestPayload::Detach => {
                let shell_to_client_ctl = {
                    let _s = span!(Level::INFO, "detach_lock(shells)").entered();
                    let shells = self.shells.lock();
                    if let Some(session) = lookup_session(&shells, &session_name, session_id) {
                        Arc::clone(&session.shell_to_client_ctl)
                    } else {
                        return Ok(SessionMessageReply::NotFound);
                    }
                };
                let _s = span!(Level::INFO, "lock(shell_to_client_ctl)").entered();
                let (client_conn_reply_tx, client_conn_reply_rx) = crossbeam_channel::bounded(1);
                let shell_to_client_ctl = shell_to_client_ctl.lock();

                shell_to_client_ctl
                    .client_connection
                    .send_timeout(
                        shell::ClientConnMsg {
                            req: shell::ClientConnReq::Disconnect,
                            reply: client_conn_reply_tx,
                        },
                        SESSION_MSG_TIMEOUT,
                    )
                    .context("sending client detach to shell->client")?;
                let status = client_conn_reply_rx
                    .recv_timeout(SESSION_MSG_TIMEOUT)
                    .context("getting client conn ack")?;
                info!("detached session({}), status = {:?}", session_name, status);
                Ok(SessionMessageReply::Detach(SessionMessageDetachReply::Ok))
            }
        }
    }

    /// Spawn a subshell and return the session descriptor for it. The
    /// session is wrapped in an Arc so the inner session can hold a Weak
    /// back-reference to the session.
    #[instrument(skip_all)]
    #[allow(clippy::too_many_arguments)]
    fn spawn_subshell(
        &self,
        conn_id: usize,
        client_stream: UnixStream,
        header: &AttachHeader,
        user_info: &user::Info,
        shell_env: &[(OsString, OsString)],
        dump_motd_on_new_session: bool,
        session_id: u64,
    ) -> anyhow::Result<shell::Session> {
        let shell = if let Some(s) = &self.config.get().shell {
            s.clone()
        } else {
            user_info.default_shell.clone()
        };
        info!("user_info={:?}", user_info);

        // Build up the command we will exec while allocation is still chill.
        // We will exec this command after a fork, so we want to just inherit
        // stdout/stderr/stdin. The pty crate automatically `dup2`s the file
        // descriptors for us.
        let mut cmd = if let Some(cmd_str) = &header.cmd {
            let cmd_parts = shell_words::split(cmd_str).context("parsing cmd")?;
            info!("running cmd: {:?}", cmd_parts);
            if cmd_parts.is_empty() {
                return Err(anyhow!("no command to run"));
            }
            let mut cmd = process::Command::new(&cmd_parts[0]);
            cmd.args(&cmd_parts[1..]);
            cmd
        } else {
            let mut cmd = process::Command::new(&shell);
            if self.config.get().norc.unwrap_or(false) {
                if shell.ends_with("bash") {
                    cmd.arg("--norc").arg("--noprofile");
                } else if shell.ends_with("zsh") {
                    cmd.arg("--no-rcs");
                } else if shell.ends_with("fish") {
                    cmd.arg("--no-config");
                }
            }
            cmd
        };

        let start_dir = match header.dir.as_deref() {
            None => user_info.home_dir.clone(),
            Some(path) => String::from(path),
        };
        info!("spawning shell in '{}'", start_dir);
        cmd.current_dir(start_dir)
            .stdin(process::Stdio::inherit())
            .stdout(process::Stdio::inherit())
            .stderr(process::Stdio::inherit())
            // The env should mostly be set up by the shell sourcing
            // rc files and whatnot, so we will start things off with
            // an environment that is blank except for a few vars we inject
            // to avoid breakage and vars the user has asked us to inject.
            .env_clear();

        let term = shell_env.iter().filter(|(k, _)| k == "TERM").map(|(_, v)| v).next();
        cmd.envs(shell_env.to_vec());
        let fallback_terminfo = || match termini::TermInfo::from_name("xterm") {
            Ok(db) => Ok(db),
            Err(err) => {
                warn!("could not get xterm terminfo: {:?}", err);
                let empty_db = io::Cursor::new(vec![]);
                termini::TermInfo::parse(empty_db).context("getting terminfo db")
            }
        };
        let term_db = Arc::new(if let Some(term) = &term {
            match termini::TermInfo::from_name(term.to_string_lossy().as_ref())
                .context("resolving terminfo")
            {
                Ok(ti) => ti,
                Err(err) => {
                    warn!("could not get terminfo for '{:?}': {:?}", term, err);
                    fallback_terminfo()?
                }
            }
        } else {
            warn!("no $TERM, using default terminfo");
            match termini::TermInfo::from_env() {
                Ok(db) => db,
                Err(err) => {
                    warn!("could not get terminfo from env: {:?}", err);
                    fallback_terminfo()?
                }
            }
        });

        if header.cmd.is_none() {
            // spawn the shell as a login shell by setting
            // arg0 to be the basename of the shell path
            // proceeded with a "-". You can see sshd doing the
            // same thing if you look in the session.c file of
            // openssh.
            let shell_basename = Path::new(&shell)
                .file_name()
                .ok_or(anyhow!("error building login shell indicator"))?
                .to_str()
                .ok_or(anyhow!("error parsing shell name as utf8"))?;
            cmd.arg0(format!("-{shell_basename}"));
        };

        let noecho = self.config.get().noecho.unwrap_or(false);
        info!("about to fork subshell noecho={}", noecho);
        let mut fork = shpool_pty::fork::Fork::from_ptmx().context("forking pty")?;
        if let Ok(slave) = fork.is_child() {
            if noecho {
                tty::disable_echo(slave.borrow_fd()).context("disabling echo on pty")?;
            }
            for fd in consts::STDERR_FD + 1..(nix::unistd::SysconfVar::OPEN_MAX as i32) {
                let _ = nix::unistd::close(fd);
            }
            let err = cmd.exec();
            eprintln!("shell exec err: {err:?}");
            std::process::exit(1);
        }

        // spawn a background thread to reap the shell when it exits
        // and notify about the exit by closing a channel.
        let child_exit_notifier = Arc::new(ExitNotifier::new());

        // The `fork` object logically has two parts, the child pid that serves
        // as a handle to the child process, and the pty fd which allows us to
        // do IO on it. The child watcher thread only needs the child pid.
        //
        // Just cloning the fork and directly calling wait_for_exit() on it
        // would be simpler, but it would be wrong because then the
        // destructor for the cloned fork object would close the pty fd
        // earlier than we want as the child watcher thread exits. This
        // can cause the shell->client thread to read the wrong file
        // (for example, the config file contents if the config watcher
        // reloads).
        let waitable_child_pid = fork.child_pid().ok_or(anyhow!("missing child pid"))?;
        let session_name = header.name.clone();
        let notifiable_child_exit_notifier = Arc::clone(&child_exit_notifier);
        let shell_to_client_child_exit_notifier = Arc::clone(&child_exit_notifier);
        thread::spawn(move || {
            let _s = span!(Level::INFO, "child_watcher", s = session_name, cid = conn_id).entered();

            let mut err = None;
            let mut status = 0;
            let mut unpacked_status = None;
            loop {
                // Safety: all basic ffi, the pid is valid before this returns.
                unsafe {
                    match libc::waitpid(waitable_child_pid, &mut status, 0) {
                        0 => continue,
                        -1 => {
                            err = Some("waitpid failed");
                            break;
                        }
                        _ => {
                            if libc::WIFEXITED(status) {
                                unpacked_status = Some(libc::WEXITSTATUS(status));
                            }
                            break;
                        }
                    }
                }
            }
            if let Some(status) = unpacked_status {
                info!("child exited with status {}", status);
                notifiable_child_exit_notifier.notify_exit(status);
            } else {
                if let Some(e) = err {
                    info!("child exited without status, using 1: {:?}", e);
                } else {
                    info!("child exited without status, using 1");
                }
                notifiable_child_exit_notifier.notify_exit(1);
            }
        });

        let prompt_prefix_is_blank =
            self.config.get().prompt_prefix.as_ref().map(|p| p.is_empty()).unwrap_or(false);
        let supports_sentinels = header.cmd.is_none()
            && (header.start_cmd.as_ref().map(|c| !c.is_empty()).unwrap_or(false)
                || !prompt_prefix_is_blank)
            && !does_not_support_sentinels(&shell);
        info!("supports_sentianls={}", supports_sentinels);

        // Inject the prompt prefix, if any. For custom commands, avoid doing
        // this since we have no idea what the command is so the shell
        // code probably won't work.
        if supports_sentinels {
            info!("injecting prompt prefix");
            let prompt_prefix = self
                .config
                .get()
                .prompt_prefix
                .clone()
                .unwrap_or(String::from(DEFAULT_PROMPT_PREFIX));
            let session_dir = self.session_dir(session_id);
            if let Err(err) = shell_inject::maybe_setup(
                &mut fork,
                &prompt_prefix,
                header.start_cmd.as_ref().map(|c| c.as_ref()).unwrap_or(""),
                &session_dir,
            ) {
                warn!("issue injecting prefix: {:?}", err);
            }
        }

        // It would be safe to buffer these channels because reply chans are
        // stapled to requests, but there is no point, because we always
        // do syncronous RPC style calls so it would not actually
        // increase parallelism.
        let (client_connection_tx, client_connection_rx) = crossbeam_channel::bounded(0);
        let (tty_size_change_tx, tty_size_change_rx) = crossbeam_channel::bounded(0);
        let (heartbeat_tx, heartbeat_rx) = crossbeam_channel::bounded(0);

        // We make this buffered to avoid blocking during a broadcast. There is
        // no ack chan so we can afford to buffer a bit.
        let (maybe_switch_tx, maybe_switch_rx) = crossbeam_channel::bounded(10);

        // Unbounded so that sending a metadata request never blocks.
        let (fetch_metadata_tx, fetch_metadata_rx) = crossbeam_channel::unbounded();

        let shell_to_client_ctl = Arc::new(Mutex::new(shell::ShellToClientCtl {
            next_heartbeat_id: std::sync::atomic::AtomicU64::new(0),
            client_connection: client_connection_tx,
            tty_size_change: tty_size_change_tx,
            heartbeat: heartbeat_tx,
            maybe_switch: maybe_switch_tx,
        }));

        let mut session_inner = shell::SessionInner {
            name: header.name.clone(),
            shell_to_client_ctl: Arc::clone(&shell_to_client_ctl),
            pty_master: fork,
            client_stream: Some(client_stream),
            config: self.config.clone(),
            shell_to_client_join_h: None,
            term_db,
            daily_messenger: Arc::clone(&self.daily_messenger),
            needs_initial_motd_dump: dump_motd_on_new_session,
            supports_sentinels,
        };
        let child_pid = session_inner.pty_master.child_pid().ok_or(anyhow!("no child pid"))?;
        session_inner.shell_to_client_join_h =
            Some(session_inner.spawn_shell_to_client(shell::ShellToClientArgs {
                conn_id,
                tty_size: header.local_tty_size.clone(),
                scrollback_lines: match (
                    self.config.get().output_spool_lines,
                    &self.config.get().session_restore_mode,
                ) {
                    (Some(l), _) => l,
                    (None, Some(config::SessionRestoreMode::Lines(l))) => *l as usize,
                    (None, _) => DEFAULT_OUTPUT_SPOOL_LINES,
                },
                client_connection: client_connection_rx,
                tty_size_change: tty_size_change_rx,
                heartbeat: heartbeat_rx,
                maybe_switch: maybe_switch_rx,
                child_exit_notifier: shell_to_client_child_exit_notifier,
                fetch_metadata: fetch_metadata_rx,
                events_bus: Arc::clone(&self.events_bus),
            })?);

        if let Some(ttl_secs) = header.ttl_secs {
            info!("registering session with ttl with the reaper");
            self.register_new_reapable_session
                .send((session_id, Instant::now().add(Duration::from_secs(ttl_secs))))
                .context("sending reapable session registration msg")?;
        }

        Ok(shell::Session {
            id: session_id,
            forward_env: Arc::new(Mutex::new(shell::ForwardEnv {
                session_name: header.name.clone(),
                local_env: vec![],
            })),
            shell_to_client_ctl,
            pager_ctl: Arc::new(Mutex::new(None)),
            child_pid,
            child_exit_notifier,
            started_at: time::SystemTime::now(),
            lifecycle: shell::SessionLifecycle::default(),
            fetch_metadata: fetch_metadata_tx,
            inner: Arc::new(Mutex::new(session_inner)),
        })
    }

    /// Set up the environment for the shell, returning the right TERM value.
    #[instrument(skip_all)]
    fn build_shell_env(
        &self,
        user_info: &user::Info,
        header: &AttachHeader,
        session_id: u64,
    ) -> anyhow::Result<Vec<(OsString, OsString)>> {
        let s = OsString::from;
        let config = self.config.get();
        let auth_sock = self.ssh_auth_sock_symlink(session_id);
        let mut env = vec![
            (s("HOME"), s(&user_info.home_dir)),
            (
                s("PATH"),
                s(config
                    .initial_path
                    .as_ref()
                    .map(|x| x.as_ref())
                    .unwrap_or(DEFAULT_INITIAL_SHELL_PATH)),
            ),
            (s("SHPOOL_SESSION_NAME"), s(&header.name)),
            (s("SHPOOL_SESSION_ID"), OsString::from(session_id.to_string())),
            (s("SHPOOL_SESSION_DIR"), self.session_dir(session_id).into_os_string()),
            (s("SHELL"), s(&user_info.default_shell)),
            (s("USER"), s(&user_info.user)),
            (
                s("SSH_AUTH_SOCK"),
                s(auth_sock.to_str().ok_or(anyhow!("failed to convert auth sock symlink"))?),
            ),
        ];

        if let Some(xdg_runtime_dir) = env::var_os("XDG_RUNTIME_DIR") {
            env.push((s("XDG_RUNTIME_DIR"), xdg_runtime_dir));
        }

        // Most of the time, use the TERM that the user sent along in
        // the attach header. If they have an explicit TERM value set
        // in their config file, use that instead. If they have a blank
        // term in their config, don't set TERM in the spawned shell at
        // all.
        let mut term = None;
        if let Some(t) = header.local_env_get("TERM") {
            term = Some(String::from(t));
        }
        let filtered_env_pin;
        if let Some(extra_env) = config.env.as_ref() {
            term = match extra_env.get("TERM") {
                None => term,
                Some(t) if t.is_empty() => None,
                Some(t) => Some(String::from(t)),
            };

            // If the user has configured a term of "", we want
            // to make sure not to set it at all in the environment.
            // An unset TERM variable can produce a shell that generates
            // output which is easier to parse and interact with for
            // another machine. This is particularly useful for testing
            // shpool itself.
            let extra_env = if term.is_none() {
                let mut e = extra_env.clone();
                e.remove("TERM");
                filtered_env_pin = Some(e);
                filtered_env_pin.as_ref().unwrap()
            } else {
                extra_env
            };

            if !env.is_empty() {
                env.extend(extra_env.iter().map(|(k, v)| (s(k), s(v))));
            }
        }
        info!("injecting TERM into shell {:?}", term);
        if let Some(t) = &term {
            env.push((s("TERM"), s(t)));
        }

        // inject all other local variables
        for (var, val) in &header.local_env {
            if var == "TERM" || var == "SSH_AUTH_SOCK" {
                continue;
            }
            env.push((s(var), s(val)));
        }

        // parse and load /etc/environment unless we've been asked not to
        if !self.config.get().noread_etc_environment.unwrap_or(false) {
            match fs::File::open("/etc/environment") {
                Ok(f) => {
                    let pairs = etc_environment::parse_compat(io::BufReader::new(f))?;
                    for (var, val) in pairs.into_iter() {
                        env.push((var.into(), val.into()));
                    }
                }
                Err(e) => {
                    warn!("could not open /etc/environment to load env vars: {:?}", e);
                }
            }
        }
        debug!("ENV: {env:?}");

        Ok(env)
    }

    // Generate the path to the env file that is populated on every
    // attach.
    fn session_env_file(&self, session_id: u64) -> PathBuf {
        self.session_dir(session_id).join("forward.env")
    }

    fn ssh_auth_sock_symlink(&self, session_id: u64) -> PathBuf {
        self.session_dir(session_id).join("ssh-auth-sock.socket")
    }

    // Keyed by id rather than name, since the shell holds onto paths in
    // here (SHPOOL_SESSION_DIR, SSH_AUTH_SOCK) which must keep working
    // after a rename, and must not be shared with a new session that
    // takes over the old name.
    fn session_dir(&self, session_id: u64) -> PathBuf {
        self.runtime_dir.join("sessions").join(session_id.to_string())
    }
}

/// Check that a session name is something we are willing to use. Names
/// can't have whitespace or slashes, and can't be special directory
/// names.
fn validate_session_name(name: &str) -> Result<(), String> {
    if name.chars().any(|c| '/' == c || c.is_whitespace())
        || name == "."
        || name == ".."
        || name.is_empty()
    {
        return Err(format!("invalid session name '{name}'"));
    }
    Ok(())
}

/// Find the current name of the session with the given id.
fn name_of_session_id(
    shells: &HashMap<String, Box<shell::Session>>,
    session_id: u64,
) -> Option<String> {
    shells.iter().find(|(_, s)| s.id == session_id).map(|(name, _)| name.clone())
}

/// Find the session a session message is addressed to, by id if the
/// sender knows it and by name otherwise.
fn lookup_session<'a>(
    shells: &'a HashMap<String, Box<shell::Session>>,
    session_name: &str,
    session_id: Option<u64>,
) -> Option<&'a shell::Session> {
    match session_id {
        Some(id) => shells.values().find(|s| s.id == id).map(|s| s.as_ref()),
        None => shells.get(session_name).map(|s| s.as_ref()),
    }
}

fn format_forward_env<'a, I>(env_vars: I, skip_ssh_auth_sock: bool) -> String
where
    I: IntoIterator<Item = &'a (String, String)>,
{
    let mut content = String::new();
    for (k, v) in env_vars {
        if skip_ssh_auth_sock && k == "SSH_AUTH_SOCK" {
            continue;
        }
        if is_valid_env_key(k) {
            content.push_str(&format!("export {k}='{}'\n", v.replace('\'', "'\\''")));
        } else {
            warn!("skipping invalid environment variable key: {k}");
        }
    }
    content
}

fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    }
}

// HACK: this is not a good way to detect shells that don't support our
// sentinel injection approach, but it is better than just hanging when a
// user tries to start one.
fn does_not_support_sentinels(shell: &str) -> bool {
    shell.ends_with("nu")
}

#[instrument(skip_all)]
fn parse_connect_header(stream: &mut UnixStream) -> anyhow::Result<ConnectHeader> {
    // Deliberately parse through a `Take` adapter so a malicious peer that
    // just streams bytes at us hits an early EOF rather than making us
    // allocate without bound.
    let mut limited = io::Read::take(&mut *stream, MAX_CONNECT_HEADER_SIZE);
    match protocol::decode_from(&mut limited) {
        Ok(header) => Ok(header),
        // We can only run out of budget if the peer sent us a header that
        // is too big, so give a more actionable error than the EOF that
        // the deserializer reports.
        Err(err) if limited.limit() == 0 => Err(err)
            .context(format!("connect header exceeded {MAX_CONNECT_HEADER_SIZE} byte limit")),
        Err(err) => Err(err).context("parsing header"),
    }
}

#[instrument(skip_all)]
fn write_reply<H>(stream: &mut UnixStream, header: H) -> anyhow::Result<()>
where
    H: serde::Serialize,
{
    stream
        .set_write_timeout(Some(consts::SOCK_STREAM_TIMEOUT))
        .context("setting write timout on inbound session")?;

    let serializeable_stream = stream.try_clone().context("cloning stream handle")?;
    protocol::encode_to(&header, serializeable_stream).context("writing reply")?;

    stream.set_write_timeout(None).context("unsetting write timout on inbound session")?;

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellSelectionError {
    BusyShellSession,
}

impl std::fmt::Display for ShellSelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        write!(f, "{self:?}")?;
        Ok(())
    }
}

impl std::error::Error for ShellSelectionError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_forward_env_basic() {
        let vars = vec![
            (String::from("FOO"), String::from("bar")),
            (String::from("SPACES"), String::from("hello world")),
            (String::from("QUOTES"), String::from("don't stop")),
            (String::from("SPECIAL"), String::from("$(evil) `evil` $VAR")),
            (String::from("MULTILINE"), String::from("line1\nline2")),
        ];
        let res = format_forward_env(&vars, true);
        assert_eq!(
            res,
            "export FOO='bar'\n\
             export SPACES='hello world'\n\
             export QUOTES='don'\\''t stop'\n\
             export SPECIAL='$(evil) `evil` $VAR'\n\
             export MULTILINE='line1\nline2'\n"
        );
    }

    #[test]
    fn test_format_forward_env_invalid_keys() {
        let vars = vec![
            (String::from("GOOD_KEY_1"), String::from("val")),
            (String::from("_ALSO_GOOD"), String::from("val")),
            (String::from("1BAD_KEY"), String::from("val")),
            (String::from("BAD-DASH"), String::from("val")),
            (String::from("BAD KEY"), String::from("val")),
            (String::from(""), String::from("val")),
        ];
        let res = format_forward_env(&vars, true);
        assert_eq!(
            res,
            "export GOOD_KEY_1='val'\n\
             export _ALSO_GOOD='val'\n"
        );
    }

    #[test]
    fn test_format_forward_env_ssh_auth_sock() {
        let vars = vec![
            (String::from("FOO"), String::from("bar")),
            (String::from("SSH_AUTH_SOCK"), String::from("/tmp/agent.sock")),
        ];
        assert_eq!(format_forward_env(&vars, true), "export FOO='bar'\n");
        assert_eq!(
            format_forward_env(&vars, false),
            "export FOO='bar'\nexport SSH_AUTH_SOCK='/tmp/agent.sock'\n"
        );
    }

    #[test]
    fn test_parse_connect_header_ok() -> anyhow::Result<()> {
        let (mut client, mut server) = UnixStream::pair()?;

        protocol::encode_to(
            &ConnectHeader::Attach(AttachHeader {
                name: String::from("sh1"),
                ..Default::default()
            }),
            &mut client,
        )?;
        // Write a second message to make sure that bounding the header parse
        // does not make us over-read and eat into the rest of the stream.
        protocol::encode_to(&ConnectHeader::List, &mut client)?;

        assert!(matches!(
            parse_connect_header(&mut server)?,
            ConnectHeader::Attach(h) if h.name == "sh1"
        ));
        assert!(matches!(parse_connect_header(&mut server)?, ConnectHeader::List));

        Ok(())
    }

    #[test]
    fn test_parse_connect_header_too_big() -> anyhow::Result<()> {
        let (mut client, mut server) = UnixStream::pair()?;

        let writer = thread::spawn(move || {
            // Claim a str of the largest length msgpack allows, then start
            // streaming the body at the daemon. Without a cap the daemon
            // would happily buffer all of it.
            client.write_all(&[0xdb, 0xff, 0xff, 0xff, 0xff])?;

            // Push a good deal more than the cap, but stop well short of the
            // length we claimed so that the test can't spin forever if the
            // cap ever regresses. Writes start failing as soon as the header
            // parse bails out and drops its end of the socket.
            let chunk = vec![b'A'; consts::BUF_SIZE];
            let mut written = 0u64;
            while written < MAX_CONNECT_HEADER_SIZE * 4 {
                if client.write_all(&chunk).is_err() {
                    return Ok::<_, io::Error>(written);
                }
                written += chunk.len() as u64;
            }
            Ok(written)
        });

        let err = parse_connect_header(&mut server).unwrap_err();
        assert!(format!("{err:#}").contains("exceeded"), "expected a size limit error: {err:#}");
        drop(server);

        let written = writer.join().unwrap()?;
        assert!(
            written < MAX_CONNECT_HEADER_SIZE * 4,
            "the daemon should have hung up on us, but it swallowed {written} bytes"
        );

        Ok(())
    }
}
