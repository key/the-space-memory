use std::os::unix::net::UnixListener;
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};

use the_space_memory::config;
use the_space_memory::daemon;
use the_space_memory::daemon_lock;
use the_space_memory::daemon_protocol::{
    read_request, with_heartbeat, write_response, DaemonRequest, DaemonResponse, HEARTBEAT_INTERVAL,
};
use the_space_memory::db;
use the_space_memory::ipc::accept_blocking;
use the_space_memory::status;

use crate::{backfill_logic, backfill_proc, child_proc, daemon_logic, Args, SHUTDOWN};

pub fn run(args: Args) -> Result<()> {
    config::ensure_model_cache_env();

    let db_path = args.db.unwrap_or_else(config::db_path);

    // Fail fast on an uninitialized DB BEFORE the logger's `create_dir_all` or
    // the lock/socket operations touch the state directory. `init` is an
    // explicit, separate step; the daemon must never auto-create its
    // schema, nor leave a stray `.tsm` when started in an unconfigured
    // directory. The probe never creates the DB file; a genuine open failure
    // (permissions, corruption) propagates here instead of being misreported.
    if !db::probe_initialized(&db_path)? {
        return Err(db::uninitialized_error(&db_path));
    }

    the_space_memory::logging::init_logger(the_space_memory::logging::LogMode::Daemon {
        name: "tsmd",
    })?;

    let socket_path = args.socket.unwrap_or_else(config::daemon_socket_path);
    let project_root = config::project_root();

    // Acquire the per-project startup lock FIRST — before opening the DB or
    // touching the socket — and hold it for the daemon's whole lifetime. The
    // lock (not the PID file) is the sole ownership oracle: acquiring it proves
    // no other live daemon owns this project, so a leftover socket is stale and
    // safe to reclaim; failing to acquire means a live (possibly hung) daemon
    // owns it and we must not steal its socket. Taking it before the DB open
    // makes ownership the first semantic gate, so a losing concurrent
    // `tsm start` sees a clear message rather than a spurious DB error. This
    // serializes concurrent starts on one atomic gate and closes the silent
    // socket clobber.
    let lock_path = config::state_dir().join("tsmd.lock");
    let _startup_lock = match daemon_lock::try_acquire(&lock_path)
        .context(format!("Failed to open lock file {}", lock_path.display()))?
    {
        daemon_lock::LockOutcome::Acquired(guard) => guard,
        daemon_lock::LockOutcome::Held => {
            // current_dir() is the project root tsmd chdir'd to, so it
            // matches what `ps`/`pgrep` show for the owning daemon — unlike
            // config::project_root(), which can diverge under $TSM_CONFIG.
            let here = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            anyhow::bail!(
                "another tsmd already owns this project ({}). Run `tsm stop` first.",
                here.display()
            );
        }
    };

    // Open DB connection. The probe at the top of `run` confirmed the schema was
    // present; `get_connection` opens read-write but never creates the schema
    // (that is `tsm init`'s job).
    let conn = db::get_connection(&db_path)
        .context(format!("Failed to open DB at {}", db_path.display()))?;

    // Re-check under the startup lock: closes the narrow window where the DB is
    // deleted or replaced between the pre-flight probe and this open (the open
    // has create-on-miss semantics, so a vanished DB would otherwise be served
    // schemaless).
    if !db::is_initialized(&conn) {
        return Err(db::uninitialized_error(&db_path));
    }

    // Reject an index that predates absolute-path storage (a relative
    // file_path row would silently mis-match every --path). Same fail-fast path
    // as the guards above — surfaced to the user via `tsm start`.
    db::check_path_schema(&conn)?;

    // Reject a config that still carries the removed `index_root`
    // key.  `anyhow::bail!` here keeps the accept loop clean — no socket is
    // bound, no children are spawned, and `tsm start` surfaces the stderr via
    // `wait_for_daemon_ready` (same path as the uninitialized-DB guard above).
    if let Some(path) = config::legacy_index_root() {
        anyhow::bail!(
            "`index_root = \"{}\"` in tsm.toml is no longer supported. \
             Replace it with `[[index.content_dirs]]` entries with paths relative to \
             the project root.",
            path.display()
        );
    }

    let conn = Arc::new(Mutex::new(conn));

    // Read-only connection pool: serves Status/Doctor/Search/Ping concurrently
    // with the writer (WAL snapshots).
    let read_pool = Arc::new(
        the_space_memory::read_pool::ReadPool::new(&db_path, config::reader_pool_size())
            .context("Failed to open reader pool")?,
    );

    // We hold the lock, so no live daemon exists: a leftover socket is stale.
    if socket_path.exists() {
        std::fs::remove_file(&socket_path)
            .with_context(|| format!("Failed to remove stale socket {}", socket_path.display()))?;
    }

    // Bind listener
    let listener = UnixListener::bind(&socket_path)
        .context(format!("Failed to bind socket {}", socket_path.display()))?;
    listener.set_nonblocking(true)?;

    // Write PID file
    let pid = std::process::id();
    let pid_path = config::daemon_pid_path();
    std::fs::write(&pid_path, pid.to_string()).context("Failed to write PID file")?;

    // Update status
    let state_dir = config::state_dir();
    let socket_str = socket_path.to_string_lossy().to_string();
    status::update(&state_dir, |s| {
        s.daemon = Some(status::DaemonStatus {
            started_at: chrono::Utc::now().to_rfc3339(),
            pid,
            socket: socket_str.clone(),
        });
        // Clear stale backfill/reindex progress left by a previous daemon's
        // interrupted run — a fresh process means neither pass is still live.
        let cleared = daemon_logic::clear_stale_progress(s);
        if cleared.backfill {
            log::info!("clearing stale backfill status from previous run");
        }
        if cleared.reindex {
            log::info!("clearing stale reindex status from previous run");
        }
    });

    log::info!("listening on {} (PID {pid})", socket_path.display());

    // Install signal handlers BEFORE spawning children
    unsafe {
        libc::signal(
            libc::SIGTERM,
            crate::signal_handler as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            crate::signal_handler as *const () as libc::sighandler_t,
        );
    }

    // Load + validate Lua hooks before serving. Fail-fast on a broken hook —
    // refuse to start in a broken state.
    the_space_memory::lua_hooks::init_hooks()
        .map_err(|e| anyhow::anyhow!("hook load failed: {e}"))?;

    // ─── Start embedder child process ────────────────────────────────
    let embedder_pid_path = state_dir.join("embedder.pid");

    let mut embedder_child: Option<Child> = if !args.no_embedder {
        if daemon_logic::is_process_alive(&embedder_pid_path) {
            if let Some(pid) = daemon_logic::read_pid_from_file(&embedder_pid_path) {
                log::info!("embedder already running (PID {pid})");
            } else {
                log::info!(
                    "embedder already running (PID file: {})",
                    embedder_pid_path.display()
                );
            }
            None
        } else {
            let _ = std::fs::remove_file(&embedder_pid_path);
            child_proc::remove_stale_socket(&config::embedder_socket_path());
            let model_dir = config::models_dir_complete();
            if model_dir.is_none() {
                log::warn!(
                    "Local model files not found in {}; embedder will use HF Hub cache",
                    config::models_dir().display()
                );
            }
            let args = daemon_logic::embedder_child_args(model_dir.as_deref());
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let spawned = child_proc::spawn_child("embedder", &arg_refs, &embedder_pid_path);
            if let Some(ref c) = spawned {
                status::update(&state_dir, |s| {
                    s.embedder = Some(status::EmbedderStatus {
                        started_at: chrono::Utc::now().to_rfc3339(),
                        pid: c.id(),
                    });
                });
            }
            spawned
        }
    } else {
        log::info!("embedder disabled (--no-embedder)");
        None
    };

    // ─── Start watcher child process ─────────────────────────────────
    let watcher_pid_path = state_dir.join("watcher.pid");
    let watcher_pid = Arc::new(AtomicU32::new(0));

    let mut watcher_child: Option<Child> = if !args.no_watcher {
        if daemon_logic::is_process_alive(&watcher_pid_path) {
            if let Some(existing_pid) = daemon_logic::read_pid_from_file(&watcher_pid_path) {
                watcher_pid.store(existing_pid, Ordering::Release);
                log::info!("watcher already running (PID {existing_pid})");
            } else {
                log::warn!("watcher PID file unreadable; reload will not reach watcher");
            }
            None
        } else {
            let _ = std::fs::remove_file(&watcher_pid_path);
            let spawned = child_proc::spawn_child("watcher", &["--fs-watcher"], &watcher_pid_path);
            if let Some(ref c) = spawned {
                watcher_pid.store(c.id(), Ordering::Release);
                status::update(&state_dir, |s| {
                    s.watcher = Some(status::WatcherStatus {
                        started_at: chrono::Utc::now().to_rfc3339(),
                        pid: c.id(),
                    });
                });
            }
            spawned
        }
    } else {
        log::info!("watcher disabled (--no-watcher)");
        None
    };

    // Writes-pending counter: backfill yields when write requests are in-flight.
    let writes_pending = Arc::new(AtomicUsize::new(0));
    // Reindex-active flag: at most one reindex runs at a time.
    let reindex_active = Arc::new(AtomicBool::new(false));

    // Startup synonym cleanup — one pass through the writer,
    // independent of the embedder.
    {
        let conn = Arc::clone(&conn);
        let writes_pending = Arc::clone(&writes_pending);
        std::thread::spawn(move || {
            backfill_logic::cleanup_stale_synonyms(&conn, &writes_pending);
        });
    }

    // Startup backfill — waits for embedder socket then runs one pass.
    if !args.no_embedder {
        let conn = Arc::clone(&conn);
        let writes_pending = Arc::clone(&writes_pending);
        let state_dir = state_dir.clone();
        let reindex_active = Arc::clone(&reindex_active);
        std::thread::spawn(move || {
            let sock = config::embedder_socket_path();
            for _ in 0..120 {
                if SHUTDOWN.load(Ordering::SeqCst) || sock.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            if !sock.exists() || SHUTDOWN.load(Ordering::SeqCst) {
                log::warn!("embedder socket not ready; skipping startup backfill");
                return;
            }
            // A client could already have started `tsm reindex` (any kind) in
            // the window between the accept loop opening and this wait
            // finishing (up to ~60s while polling for the embedder socket); a
            // `Vectors`/`All` reindex tracks its own backfill phase under
            // `s.reindex`, so skip here rather than race it — checking the
            // flag for every kind (not just Vectors) is simpler than special-
            // casing which kinds actually touch `s.backfill`, and the
            // periodic backfill thread picks up any remaining work afterward.
            if reindex_active.load(Ordering::Acquire) {
                log::info!("reindex in progress; skipping startup backfill");
                return;
            }
            log::info!("starting startup backfill...");
            let outcome =
                backfill_proc::run_backfill_pass(&conn, &writes_pending, Some(&state_dir));
            if outcome.completed {
                log::info!(
                    "startup backfill complete ({} filled, {} errors)",
                    outcome.filled,
                    outcome.errors
                );
            } else {
                log::warn!(
                    "startup backfill did not complete cleanly ({} filled, {} errors)",
                    outcome.filled,
                    outcome.errors
                );
            }
        });
    }

    // Periodic backfill thread
    let backfill_interval_secs = config::embedder_backfill_interval_secs();
    if backfill_interval_secs > 0 && !args.no_embedder {
        let conn = Arc::clone(&conn);
        let writes_pending = Arc::clone(&writes_pending);
        let state_dir = state_dir.clone();
        let reindex_active = Arc::clone(&reindex_active);
        std::thread::spawn(move || {
            backfill_proc::periodic_backfill(
                &conn,
                &writes_pending,
                backfill_interval_secs,
                &state_dir,
                &reindex_active,
            );
        });
    }

    // Periodic tsmd-stderr.log size-cap thread. Runs unconditionally (unlike
    // the backfill/embedder threads above) since it caps a file every daemon
    // instance writes to, regardless of --no-embedder/--no-watcher.
    let stderr_cap_bytes = config::stderr_cap_bytes();
    std::thread::spawn(move || {
        cap_stderr_log(STDERR_CAP_CHECK_INTERVAL_SECS, stderr_cap_bytes);
    });

    // ─── Accept loop — children are NOT restarted on crash ───────────
    while !SHUTDOWN.load(Ordering::SeqCst) {
        match accept_blocking(&listener) {
            Ok((mut stream, _)) => {
                let conn = Arc::clone(&conn);
                let read_pool = Arc::clone(&read_pool);
                let project_root = project_root.clone();
                let writes_pending = Arc::clone(&writes_pending);
                let watcher_pid = Arc::clone(&watcher_pid);
                let reindex_active = Arc::clone(&reindex_active);
                let state_dir = state_dir.clone();

                std::thread::spawn(move || {
                    if let Err(e) = handle_client(
                        &mut stream,
                        &conn,
                        &read_pool,
                        &project_root,
                        &writes_pending,
                        &watcher_pid,
                        &reindex_active,
                        &state_dir,
                    ) {
                        log::warn!("client error: {e}");
                    }
                });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if child_proc::reap_child("embedder", &mut embedder_child, &embedder_pid_path) {
                    status::update(&state_dir, |s| s.embedder = None);
                }
                if child_proc::reap_child("watcher", &mut watcher_child, &watcher_pid_path) {
                    watcher_pid.store(0, Ordering::Release);
                    status::update(&state_dir, |s| s.watcher = None);
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => {
                log::error!("fatal accept error: {e}");
                break;
            }
        }
    }

    // ─── Cleanup ─────────────────────────────────────────────────────
    log::info!("shutting down");
    child_proc::stop_child("embedder", embedder_child, &embedder_pid_path);
    child_proc::stop_child("watcher", watcher_child, &watcher_pid_path);

    let _ = std::fs::remove_file(&socket_path);
    let _ = std::fs::remove_file(&pid_path);
    status::update(&state_dir, |s| {
        s.daemon = None;
        s.embedder = None;
        s.watcher = None;
    });

    Ok(())
}

// ─── stderr log cap ─────────────────────────────────────────────────

/// How often the size-cap check runs. `tsmd-stderr.log` is also truncated at
/// every `tsm start`, so this only bounds growth within a single long-lived
/// session; a check every 30s keeps the worst-case overshoot past the cap
/// small without adding meaningful daemon overhead.
const STDERR_CAP_CHECK_INTERVAL_SECS: u64 = 30;

/// Periodically caps `tsmd-stderr.log`'s size by truncating the daemon's own
/// fd 2 in place.
///
/// `embedder`/`watcher` are spawned with `Stdio::inherit()` for stderr
/// (`child_proc.rs`), so all three processes share one open-file-description
/// with `tsmd`'s own fd 2 for `tsmd-stderr.log` — not just the same path.
/// Acting on fd 2 directly (rather than reopening the path, which would
/// create a *different* open-file-description with its own offset) resets
/// that shared offset for every writer at once: their next `write()` lands
/// at the fresh offset instead of re-extending the file with a zero-filled
/// hole up to their old, now-invalid position.
fn cap_stderr_log(check_interval_secs: u64, cap_bytes: u64) {
    // A foreground `tsmd` inherits a tty (or is piped) on fd 2, not the
    // captured `tsmd-stderr.log` file `cmd_start` sets up for a detached
    // run. `lseek`/`ftruncate` are meaningless there (`lseek` on a tty fails
    // with ESPIPE), and a *stale*, over-cap log file left over from a
    // previous detached run would otherwise make every check interval log a
    // "lseek failed" warning for the lifetime of the foreground session.
    // Checked once at thread start, not per-iteration, since fd 2's identity
    // cannot change during the daemon's lifetime.
    if !stderr_is_regular_file() {
        log::debug!("stderr cap: fd 2 is not a regular file (foreground run?); skipping");
        return;
    }
    let interval = std::time::Duration::from_secs(check_interval_secs);
    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            return;
        }
        let path = config::tsmd_stderr_log_path();
        if let Ok(meta) = std::fs::metadata(&path) {
            if daemon_logic::stderr_log_over_cap(meta.len(), cap_bytes) {
                truncate_own_stderr_fd();
                log::info!(
                    "truncated tsmd-stderr.log ({} bytes exceeded the {cap_bytes}-byte cap)",
                    meta.len()
                );
            }
        }
        backfill_proc::sleep_interruptible(interval);
    }
}

/// True when fd 2 (this process's stderr) is a regular file, i.e. `cmd_start`
/// redirected it to `tsmd-stderr.log` (the detached-daemon case). False for a
/// tty or pipe (a foreground `tsmd`), where the cap has nothing meaningful to
/// act on.
fn stderr_is_regular_file() -> bool {
    // SAFETY: `stat` is a plain-old-data out-parameter; `fstat` only writes
    // to it and reads STDERR_FILENO's metadata, neither of which can
    // invalidate any Rust reference.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(libc::STDERR_FILENO, &mut stat) };
    rc == 0 && (stat.st_mode & libc::S_IFMT) == libc::S_IFREG
}

/// Reset fd 2 (this process's stderr) to empty, in place.
///
/// Order matters: `lseek` to 0 FIRST, then `ftruncate`. Doing it in the
/// other order leaves a window where a concurrent writer (embedder/watcher,
/// sharing this open-file-description) can write at the still-large
/// pre-truncate offset between the two calls — the kernel then extends the
/// file back up to that offset with a zero-filled hole before appending,
/// undoing the cap. Seeking first bounds that race to, at worst, losing one
/// interleaved log line, never re-inflating the file.
fn truncate_own_stderr_fd() {
    // SAFETY: STDERR_FILENO is a valid, open fd for the lifetime of this
    // process (it is the process's own stderr); both calls only affect that
    // one fd's offset/length and cannot invalidate any Rust reference.
    let seek = unsafe { libc::lseek(libc::STDERR_FILENO, 0, libc::SEEK_SET) };
    if seek < 0 {
        log::warn!(
            "stderr cap: lseek failed: {}",
            std::io::Error::last_os_error()
        );
        return;
    }
    let truncated = unsafe { libc::ftruncate(libc::STDERR_FILENO, 0) };
    if truncated < 0 {
        log::warn!(
            "stderr cap: ftruncate failed: {}",
            std::io::Error::last_os_error()
        );
    }
}

// ─── Client handling ──────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn handle_client(
    stream: &mut std::os::unix::net::UnixStream,
    conn: &Arc<Mutex<rusqlite::Connection>>,
    read_pool: &Arc<the_space_memory::read_pool::ReadPool>,
    project_root: &std::path::Path,
    writes_pending: &Arc<AtomicUsize>,
    watcher_pid: &Arc<AtomicU32>,
    reindex_active: &Arc<AtomicBool>,
    state_dir: &std::path::Path,
) -> Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(std::time::Duration::from_secs(30)))?;
    let req = read_request(stream)?;

    // Handle Reindex: spawn background thread and respond immediately
    if let DaemonRequest::Reindex { kind } = req {
        use daemon_logic::ReindexStep;

        // Claim the reindex flag on this (client) thread so the synchronous
        // "already in progress" response is written before any thread spawns.
        // The guard is then moved into the worker thread; its drop clears the
        // flag, even on panic.
        let Some(guard) = daemon_logic::ReindexGuard::try_acquire(reindex_active) else {
            write_response(
                stream,
                &DaemonResponse::error("reindex already in progress"),
            )?;
            return Ok(());
        };

        let conn = Arc::clone(conn);
        let writes_pending = Arc::clone(writes_pending);
        let state_dir = state_dir.to_path_buf();
        std::thread::spawn(move || {
            let _guard = guard;

            // `All` expands to Fts then Vectors; honor a mid-sequence shutdown
            // before each step after the first (single-step kinds never wait).
            for (i, step) in daemon_logic::reindex_steps(kind).iter().enumerate() {
                if i > 0 && SHUTDOWN.load(Ordering::SeqCst) {
                    break;
                }
                match step {
                    ReindexStep::Fts => {
                        backfill_proc::run_reindex_fts_pass(&conn, &writes_pending, &state_dir);
                    }
                    ReindexStep::Vectors => {
                        backfill_proc::run_reindex_vectors_pass(&conn, &writes_pending, &state_dir);
                    }
                }
            }
        });

        write_response(stream, &DaemonResponse::success_empty())?;
        return Ok(());
    }

    // Handle Reload: notify watcher child via SIGHUP
    if matches!(req, DaemonRequest::Reload) {
        let warnings = config::reload();
        let pid = watcher_pid.load(Ordering::Acquire);
        let watcher_pid_present = pid > 0;
        // SIGHUP is only sent when a watcher PID is known; pass `true` otherwise
        // so the response builder takes the "watcher absent" branch.
        let sighup_ok = if watcher_pid_present {
            unsafe { libc::kill(pid as i32, libc::SIGHUP) == 0 }
        } else {
            true
        };
        let resp = daemon_logic::reload_response(warnings, watcher_pid_present, sighup_ok);
        write_response(stream, &resp)?;
        return Ok(());
    }

    // A search harvests its query terms as dictionary candidates. Capture the
    // harvest query before `req` is consumed; the write itself runs after the
    // response.
    let harvest_query = backfill_logic::harvest_query_for(&req);

    let resp = if req.is_read_only() {
        let conn = read_pool.checkout();
        daemon::handle_request(&conn, req, project_root, &SHUTDOWN)
    } else {
        // Writes can outlast the client's read timeout, both while waiting for
        // the writer and while running, so heartbeats cover the two. The lock is
        // released inside the closure: a stalled client never holds the writer.
        with_heartbeat(stream, HEARTBEAT_INTERVAL, |on_progress| {
            // Mark a write pending BEFORE locking so reindex/backfill yields the
            // writer to us within one batch (mirror of the retired search yield).
            let _pending = backfill_logic::PendingWriteGuard::new(writes_pending);
            let conn = conn
                .lock()
                .map_err(|e| anyhow::anyhow!("DB lock poisoned: {e}"))?;
            anyhow::Ok(daemon::handle_request_with_progress(
                &conn,
                req,
                project_root,
                &SHUTDOWN,
                on_progress,
            ))
        })??
    };
    write_response(stream, &resp)?;

    // Best-effort dict-candidate harvest, routed through the shared writer and
    // fairness counter rather than a private connection. Runs after
    // the response so it adds nothing to search latency; `lock()` blocks under
    // contention so the write is never lost.
    if let Some(query) = harvest_query {
        backfill_logic::harvest_query_candidates(conn, writes_pending, &query);
    }
    Ok(())
}
