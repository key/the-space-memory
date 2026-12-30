use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use rusqlite::Connection;

use crate::cli;
use crate::config;
use crate::daemon_protocol::{DaemonRequest, DaemonResponse};
use crate::indexer::IngestPolicy;
use crate::log_dedup::LogDedup;

/// Cooldown for the "excluded by policy" warning below: a directory that
/// keeps producing rejected paths (a churning build-artifact tree forwarded
/// by the fs-watcher, or a bulk misconfigured stdin batch) collapses into one
/// line per window instead of one per file. Keyed by the rejected path's
/// parent directory (`policy_reject_dedup_key`) — coarse enough that a single
/// noisy tree stays one line, fine enough that unrelated directories still
/// report independently. A process-wide static (rather than threading a
/// dedup instance through `handle_client`/`handle_request`) matches this
/// codebase's existing pattern for daemon-wide shared state (see `config`'s
/// `RESOLVED` singleton); it also keeps every existing `handle_request` call
/// site and test signature unchanged.
static POLICY_REJECT_DEDUP: OnceLock<Mutex<LogDedup>> = OnceLock::new();

fn policy_reject_dedup() -> &'static Mutex<LogDedup> {
    POLICY_REJECT_DEDUP.get_or_init(|| Mutex::new(LogDedup::new(Duration::from_secs(60))))
}

/// Directory-prefix dedup key for a policy-rejected path: its parent
/// directory, or the path itself if it has none (e.g. a bare root).
fn policy_reject_dedup_key(p: &Path) -> String {
    p.parent()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string_lossy().into_owned())
}

/// Decide whether — and with what text — to warn about a policy-rejected
/// path, given the dedup gate.
///
/// Pure aside from mutating `dedup`: no locking or logging here, so all
/// three outcomes (first occurrence, an occurrence carrying a suppressed
/// count after the cooldown, and silent suppression within the cooldown)
/// are directly unit-testable with injected `Instant`s. The call site stays
/// a one-line `if let Some(msg) = ... { log::warn!("{msg}") }`.
fn policy_reject_warning(dedup: &mut LogDedup, path: &Path, now: Instant) -> Option<String> {
    let key = policy_reject_dedup_key(path);
    let suppressed = dedup.gate(&key, now)?;
    Some(if suppressed > 0 {
        format!(
            "skipping {} (excluded by policy — ignore rules or extension mismatch) [{suppressed} more under {key} suppressed in the last 60s]",
            path.display()
        )
    } else {
        format!(
            "skipping {} (excluded by policy — ignore rules or extension mismatch)",
            path.display()
        )
    })
}

/// Handle a single daemon request and return a response.
///
/// `shutdown_flag` is set to `true` when a `Shutdown` request is received.
pub fn handle_request(
    conn: &Connection,
    req: DaemonRequest,
    project_root: &Path,
    shutdown_flag: &AtomicBool,
) -> DaemonResponse {
    handle_request_with_progress(conn, req, project_root, shutdown_flag, &|_, _| {})
}

/// [`handle_request`], calling `on_progress(current, total)` per file while an
/// `Index` request runs.
pub fn handle_request_with_progress(
    conn: &Connection,
    req: DaemonRequest,
    project_root: &Path,
    shutdown_flag: &AtomicBool,
    on_progress: &dyn Fn(usize, usize),
) -> DaemonResponse {
    match req {
        DaemonRequest::Ping => DaemonResponse::success_empty(),

        // Classified read-only (see DaemonRequest::is_read_only): reaches a
        // query_only reader connection, so this arm must not write the DB.
        DaemonRequest::Shutdown => {
            shutdown_flag.store(true, Ordering::SeqCst);
            DaemonResponse::success_empty()
        }

        DaemonRequest::Search {
            query,
            top_k,
            format,
            include_content,
            after,
            before,
            recent,
            year,
            fallback,
            paths,
        } => {
            let opts = cli::SearchOptions {
                query: &query,
                top_k,
                format: &format,
                include_content,
                after: after.as_deref(),
                before: before.as_deref(),
                recent: recent.as_deref(),
                year,
                fallback: fallback.as_deref(),
                paths: paths.as_deref(),
            };
            match cli::run_search(conn, &opts) {
                Ok(output) => {
                    let json_str = crate::searcher::format_json(
                        &output.results,
                        output.total_hits,
                        include_content,
                        project_root,
                    );
                    match json_str {
                        Ok(s) => match serde_json::from_str::<serde_json::Value>(&s) {
                            Ok(v) => DaemonResponse::success(v),
                            Err(e) => DaemonResponse::error(format!("JSON parse error: {e}")),
                        },
                        Err(e) => DaemonResponse::error(format!("Format error: {e}")),
                    }
                }
                Err(e) => DaemonResponse::error(format!("{e}")),
            }
        }

        DaemonRequest::Index { files } => {
            // Single source of truth for "should this file be indexed": the
            // walker doubles as the IngestPolicy passed into the indexer.
            // No explicit filter loop here — the indexer's entry point
            // enforces the policy for both the full-walk and
            // caller-supplied-paths cases.
            let walker = crate::indexer::ContentWalker::from_env_with_project_root(project_root);
            let file_paths: Vec<PathBuf> = if files.is_empty() {
                walker.collect_files()
            } else {
                // Pre-log caller-supplied paths that will be rejected.
                // The indexer still enforces the gate (and is the authority),
                // but it logs rejections at debug level — fine for the
                // full-walk case where the walker already pre-filtered, but
                // too quiet for misconfigured hooks piping `.git/HEAD.md`
                // over stdin or through the fs-watcher. Surfacing at warn
                // here preserves the observability that the pre-refactor
                // call sites provided.
                let joined: Vec<PathBuf> = files.iter().map(|f| project_root.join(f)).collect();
                for p in &joined {
                    if !walker.accepts(p) {
                        // A poisoned lock (only possible if a prior holder
                        // panicked mid-gate) falls back to the recovered
                        // guard rather than dropping the warning: staying
                        // loud is the safe failure mode here.
                        let mut dedup = policy_reject_dedup()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if let Some(msg) = policy_reject_warning(&mut dedup, p, Instant::now()) {
                            log::warn!("{msg}");
                        }
                    }
                }
                joined
            };
            match crate::indexer::index_all_with_progress(
                conn,
                &file_paths,
                project_root,
                &walker,
                Some(&|current, total, _| on_progress(current, total)),
            ) {
                Ok(stats) => DaemonResponse::success(serde_json::json!({
                    "indexed": stats.indexed,
                    "skipped": stats.skipped,
                    "removed": stats.removed,
                })),
                Err(e) => DaemonResponse::error(format!("{e}")),
            }
        }

        DaemonRequest::IngestSession { session_file } => {
            let path = PathBuf::from(&session_file);
            match cli::run_ingest_session(conn, &path) {
                Ok(indexed) => DaemonResponse::success(serde_json::json!({
                    "indexed": indexed,
                })),
                Err(e) => DaemonResponse::error(format!("{e}")),
            }
        }

        DaemonRequest::Doctor { .. } => {
            let db_path = config::db_path();
            let report = cli::run_doctor(conn, &db_path);
            let json_str = report.to_json();
            match serde_json::from_str::<serde_json::Value>(&json_str) {
                Ok(v) => DaemonResponse::success(v),
                Err(e) => DaemonResponse::error(format!("JSON parse error: {e}")),
            }
        }

        DaemonRequest::Status => {
            let info = cli::run_status(Some(conn));
            match serde_json::to_value(&info) {
                Ok(v) => DaemonResponse::success(v),
                Err(e) => DaemonResponse::error(format!("Serialize error: {e}")),
            }
        }

        DaemonRequest::VectorFill { batch_size } => match cli::run_vector_fill(conn, batch_size) {
            Ok(summary) => DaemonResponse::success(serde_json::json!({ "summary": summary })),
            Err(e) => DaemonResponse::error(format!("{e}")),
        },

        DaemonRequest::ImportWordnet { wordnet_db } => {
            let path = PathBuf::from(&wordnet_db);
            match crate::synonyms::import_wordnet(conn, &path, None) {
                Ok(count) => DaemonResponse::success(serde_json::json!({
                    "imported": count,
                })),
                Err(e) => DaemonResponse::error(format!("{e}")),
            }
        }

        // Refused while the daemon is active, so write-free on this path —
        // classified read-only and may reach a query_only reader connection.
        DaemonRequest::DictUpdate { .. } => DaemonResponse::error(
            "dict update --apply cannot run while tsmd is active. Run `tsm stop` first.",
        ),

        DaemonRequest::Reindex { .. } => DaemonResponse::error(
            "reindex must be intercepted by daemon_mode. If you see this, it's a bug.",
        ),

        // Refused while the daemon is active, so write-free on this path —
        // classified read-only and may reach a query_only reader connection.
        DaemonRequest::Rebuild => {
            DaemonResponse::error("rebuild cannot run while tsmd is active. Run `tsm stop` first.")
        }

        // In the live daemon, tsmd::handle_client intercepts Reload first
        // (to access the watcher channel). This arm handles the same logic
        // for callers without a watcher, including unit tests.
        DaemonRequest::Reload => {
            let warnings = config::reload();
            if warnings.is_empty() {
                DaemonResponse::success_empty()
            } else {
                DaemonResponse::success(serde_json::json!({ "warnings": warnings }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::test_utils::setup_db_with_dir as setup;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn test_policy_reject_dedup_key_uses_parent_directory() {
        assert_eq!(
            policy_reject_dedup_key(Path::new("/a/b/target/debug/deps/foo.rcgu.o")),
            "/a/b/target/debug/deps"
        );
    }

    #[test]
    fn test_policy_reject_dedup_key_falls_back_to_path_when_no_parent() {
        // The root has no parent; the key degrades to the path itself rather
        // than panicking or producing an empty string.
        assert_eq!(policy_reject_dedup_key(Path::new("/")), "/");
    }

    // ── policy_reject_warning: all three dedup-gate outcomes ──────────

    #[test]
    fn test_policy_reject_warning_first_occurrence_has_no_suppressed_count() {
        let mut dedup = LogDedup::new(Duration::from_secs(60));
        let t0 = Instant::now();
        let msg = policy_reject_warning(&mut dedup, Path::new("/a/target/foo.o"), t0)
            .expect("first occurrence must log");
        assert!(msg.contains("/a/target/foo.o"));
        assert!(
            !msg.contains("suppressed"),
            "first occurrence must not claim a suppressed count: {msg}"
        );
    }

    #[test]
    fn test_policy_reject_warning_within_cooldown_is_silently_suppressed() {
        let mut dedup = LogDedup::new(Duration::from_secs(60));
        let t0 = Instant::now();
        policy_reject_warning(&mut dedup, Path::new("/a/target/foo.o"), t0);
        // A second rejection under the same directory, seconds later, is
        // within the cooldown: nothing to log.
        let second = policy_reject_warning(
            &mut dedup,
            Path::new("/a/target/bar.o"),
            t0 + Duration::from_secs(5),
        );
        assert!(second.is_none());
    }

    #[test]
    fn test_policy_reject_warning_after_cooldown_carries_suppressed_count() {
        let mut dedup = LogDedup::new(Duration::from_secs(60));
        let t0 = Instant::now();
        policy_reject_warning(&mut dedup, Path::new("/a/target/foo.o"), t0);
        // Two more under the same directory, still within the cooldown —
        // both silently counted.
        policy_reject_warning(
            &mut dedup,
            Path::new("/a/target/bar.o"),
            t0 + Duration::from_secs(10),
        );
        policy_reject_warning(
            &mut dedup,
            Path::new("/a/target/baz.o"),
            t0 + Duration::from_secs(20),
        );
        // Past the cooldown: logs again, reporting the two swallowed above.
        let msg = policy_reject_warning(
            &mut dedup,
            Path::new("/a/target/qux.o"),
            t0 + Duration::from_secs(61),
        )
        .expect("occurrence past the cooldown must log");
        assert!(msg.contains("/a/target/qux.o"));
        assert!(
            msg.contains("2 more under /a/target suppressed"),
            "must carry the suppressed count: {msg}"
        );
    }

    #[test]
    fn test_ping() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let resp = handle_request(&conn, DaemonRequest::Ping, dir.path(), &flag);
        assert!(resp.ok);
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn test_shutdown() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let resp = handle_request(&conn, DaemonRequest::Shutdown, dir.path(), &flag);
        assert!(resp.ok);
        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn test_search_empty_db() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let req = DaemonRequest::Search {
            query: "test".into(),
            top_k: 5,
            format: "json".into(),
            include_content: None,
            after: None,
            before: None,
            recent: None,
            year: None,
            fallback: Some("fts_only".into()),
            paths: None,
        };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(resp.ok);
        // Empty DB returns envelope with empty results
        let payload = resp.payload.unwrap();
        assert_eq!(payload["total_hits"], 0);
        assert_eq!(payload["results"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn test_search_with_path_filter() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);

        // Create files in two directories
        let daily_dir = dir.path().join("daily/notes");
        std::fs::create_dir_all(&daily_dir).unwrap();
        std::fs::write(
            daily_dir.join("mtg.md"),
            "---\nstatus: current\n---\n\n# MTG\n\nMTG meeting notes.\n",
        )
        .unwrap();

        let projects_dir = dir.path().join("projects/tsm");
        std::fs::create_dir_all(&projects_dir).unwrap();
        std::fs::write(
            projects_dir.join("mtg.md"),
            "---\nstatus: current\n---\n\n# MTG\n\nMTG project notes.\n",
        )
        .unwrap();

        // Index both files
        let req = DaemonRequest::Index {
            files: vec!["daily/notes/mtg.md".into(), "projects/tsm/mtg.md".into()],
        };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(resp.ok);

        // Search with path filter
        let req = DaemonRequest::Search {
            query: "MTG".into(),
            top_k: 10,
            format: "json".into(),
            include_content: None,
            after: None,
            before: None,
            recent: None,
            year: None,
            fallback: Some("fts_only".into()),
            paths: Some(vec!["daily/".into()]),
        };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(resp.ok);
        let payload = resp.payload.unwrap();
        let arr = payload["results"].as_array().unwrap();
        for item in arr {
            let path = item["source_file"].as_str().unwrap();
            assert!(
                path.starts_with("daily/"),
                "Expected daily/ prefix, got: {path}"
            );
        }
    }

    #[test]
    fn test_index_empty() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let req = DaemonRequest::Index { files: vec![] };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(resp.ok);
        let payload = resp.payload.unwrap();
        assert_eq!(payload["indexed"], 0);
        assert_eq!(payload["skipped"], 0);
    }

    #[test]
    fn test_index_specific_file() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);

        // Create a markdown file
        let notes_dir = dir.path().join("daily/notes");
        std::fs::create_dir_all(&notes_dir).unwrap();
        std::fs::write(notes_dir.join("test.md"), "# Test\n\nHello world").unwrap();

        let req = DaemonRequest::Index {
            files: vec!["daily/notes/test.md".into()],
        };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(resp.ok);
        let payload = resp.payload.unwrap();
        assert_eq!(payload["indexed"], 1);
    }

    #[test]
    fn test_index_reports_progress_per_file() {
        let (conn, dir) = setup();
        std::fs::write(dir.path().join("a.md"), "# A\n\nbody").unwrap();
        std::fs::write(dir.path().join("b.md"), "# B\n\nbody").unwrap();
        let seen = std::cell::RefCell::new(Vec::new());

        let resp = handle_request_with_progress(
            &conn,
            DaemonRequest::Index {
                files: vec!["a.md".into(), "b.md".into()],
            },
            dir.path(),
            &AtomicBool::new(false),
            &|current, total| seen.borrow_mut().push((current, total)),
        );

        assert!(resp.ok);
        assert_eq!(*seen.borrow(), vec![(1, 2), (2, 2)]);
    }

    /// Caller-supplied files that match `.tsmignore` must be dropped before
    /// reaching the indexer. This is the stdin / fs-watcher safety net.
    #[test]
    #[serial_test::serial]
    fn test_index_filters_caller_paths_by_tsmignore() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);

        // .tsmignore lives next to tsm.toml — the walker resolves it relative
        // to CWD, so we temporarily point CWD at the tempdir.
        std::fs::write(dir.path().join(".tsmignore"), "private/\n").unwrap();

        let daily = dir.path().join("daily");
        let private = dir.path().join("private");
        std::fs::create_dir_all(&daily).unwrap();
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(daily.join("ok.md"), "# OK\n\nbody").unwrap();
        std::fs::write(private.join("secret.md"), "# Secret\n\nbody").unwrap();

        let _cwd = crate::test_utils::CwdGuard::change_to(dir.path());
        let req = DaemonRequest::Index {
            files: vec!["daily/ok.md".into(), "private/secret.md".into()],
        };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(resp.ok);
        let payload = resp.payload.unwrap();
        // Only daily/ok.md survives the ignore filter; the other is a skip.
        assert_eq!(payload["indexed"], 1);
        assert_eq!(payload["skipped"], 1);
    }

    /// Non-allowlisted extensions must be dropped even when explicitly
    /// supplied via the files list (e.g. from a misconfigured hook).
    #[test]
    #[serial_test::serial]
    fn test_index_filters_caller_paths_by_extension() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);

        let notes = dir.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("a.md"), "# A\n\nbody").unwrap();
        std::fs::write(notes.join("b.csv"), "x,y\n1,2\n").unwrap();

        let _cwd = crate::test_utils::CwdGuard::change_to(dir.path());
        let req = DaemonRequest::Index {
            files: vec!["notes/a.md".into(), "notes/b.csv".into()],
        };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(resp.ok);
        let payload = resp.payload.unwrap();
        // b.csv is not in the default ["md"] allowlist.
        assert_eq!(payload["indexed"], 1);
        assert_eq!(payload["skipped"], 1);
    }

    /// `files: []` triggers a full walk via ContentWalker — verify the
    /// ignore rules apply to that path too, not just to caller-supplied lists.
    #[test]
    #[serial_test::serial]
    fn test_index_empty_full_walk_respects_tsmignore() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);

        std::fs::write(dir.path().join(".tsmignore"), "skip/\n").unwrap();
        let daily = dir.path().join("daily");
        let skip = dir.path().join("skip");
        std::fs::create_dir_all(&daily).unwrap();
        std::fs::create_dir_all(&skip).unwrap();
        std::fs::write(daily.join("keep.md"), "# Keep\n\nbody").unwrap();
        std::fs::write(skip.join("drop.md"), "# Drop\n\nbody").unwrap();

        let _cwd = crate::test_utils::CwdGuard::change_to(dir.path());
        let req = DaemonRequest::Index { files: vec![] };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(resp.ok);
        let payload = resp.payload.unwrap();
        assert_eq!(payload["indexed"], 1);
    }

    #[test]
    fn test_ingest_session_file_not_found_via_daemon() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let req = DaemonRequest::IngestSession {
            session_file: "/nonexistent/file.jsonl".into(),
        };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(!resp.ok);
        assert!(resp.error.unwrap().contains("File not found"));
    }

    #[test]
    fn test_status() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let resp = handle_request(&conn, DaemonRequest::Status, dir.path(), &flag);
        assert!(resp.ok);
        let payload = resp.payload.unwrap();
        assert!(payload.get("embedder_running").is_some());
        assert!(payload.get("documents").is_some());
    }

    #[test]
    fn test_doctor() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let req = DaemonRequest::Doctor {
            format: "json".into(),
        };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        // Doctor checks db_path which won't exist in memory mode, but should not crash
        assert!(resp.ok);
    }

    #[test]
    fn test_import_wordnet_nonexistent() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let req = DaemonRequest::ImportWordnet {
            wordnet_db: "/nonexistent/wnjpn.db".into(),
        };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(!resp.ok);
        assert!(resp.error.is_some());
    }

    #[test]
    fn test_dict_update_rejected_by_daemon() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let req = DaemonRequest::DictUpdate {
            threshold: 5,
            apply: true,
        };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(!resp.ok);
        assert!(resp.error.unwrap().contains("tsm stop"));
    }

    #[test]
    fn test_rebuild_rejected_by_daemon() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let req = DaemonRequest::Rebuild;
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(!resp.ok);
        assert!(resp.error.unwrap().contains("tsm stop"));
    }

    #[test]
    fn test_reindex_rejected_by_daemon() {
        use crate::daemon_protocol::ReindexKind;
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let req = DaemonRequest::Reindex {
            kind: ReindexKind::Fts,
        };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(!resp.ok);
        assert!(resp.error.unwrap().contains("intercepted"));
    }

    #[test]
    fn test_reload() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let resp = handle_request(&conn, DaemonRequest::Reload, dir.path(), &flag);
        assert!(resp.ok);
        // Shutdown flag should NOT be set by reload
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn test_vector_fill_empty_db() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let req = DaemonRequest::VectorFill { batch_size: 8 };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        // Empty DB has no chunks to backfill — should succeed or error gracefully
        assert!(resp.ok || resp.error.is_some());
    }

    #[test]
    fn test_vector_fill_returns_summary_payload() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let req = DaemonRequest::VectorFill { batch_size: 8 };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        assert!(resp.ok);
        // The summary must travel back over IPC so the CLI can show it to the
        // user; in daemon mode the worker's stdout goes to the daemon log, not
        // the terminal.
        let summary = resp
            .payload
            .as_ref()
            .and_then(|p| p.get("summary"))
            .and_then(|v| v.as_str())
            .expect("VectorFill response should carry a summary string");
        assert_eq!(summary, "No missing vectors.");
    }

    #[test]
    fn test_doctor_text_format() {
        let (conn, dir) = setup();
        let flag = AtomicBool::new(false);
        let req = DaemonRequest::Doctor {
            format: "text".into(),
        };
        let resp = handle_request(&conn, req, dir.path(), &flag);
        // Both "text" and "json" return JSON through daemon protocol
        assert!(resp.ok);
        assert!(resp.payload.is_some());
    }

    #[test]
    fn test_socket_roundtrip() {
        use crate::daemon_protocol::{read_request, send_request, write_response};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::TempDir::new().unwrap();
        let sock_path = dir.path().join("test-daemon.sock");
        let sock_path_clone = sock_path.clone();

        // Start a mini daemon server in a thread
        let server = std::thread::spawn(move || {
            let conn = db::get_memory_connection().unwrap();
            let flag = AtomicBool::new(false);
            let listener = UnixListener::bind(&sock_path_clone).unwrap();

            // Handle exactly 2 requests: Ping then Shutdown
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let req = read_request(&mut stream).unwrap();
                let resp = handle_request(&conn, req, dir.path(), &flag);
                write_response(&mut stream, &resp).unwrap();
            }
        });

        // Wait for server socket
        for _ in 0..50 {
            if sock_path.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // Client: send Ping
        let resp = send_request(&sock_path, &DaemonRequest::Ping).unwrap();
        assert!(resp.ok);

        // Client: send Shutdown
        let resp = send_request(&sock_path, &DaemonRequest::Shutdown).unwrap();
        assert!(resp.ok);

        server.join().unwrap();
    }

    #[test]
    fn test_socket_search_roundtrip() {
        use crate::daemon_protocol::{read_request, send_request, write_response};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::TempDir::new().unwrap();
        let sock_path = dir.path().join("test-search.sock");
        let sock_path_clone = sock_path.clone();
        let dir_path = dir.path().to_path_buf();

        let server = std::thread::spawn(move || {
            let conn = db::get_memory_connection().unwrap();
            let flag = AtomicBool::new(false);
            let listener = UnixListener::bind(&sock_path_clone).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_request(&mut stream).unwrap();
            let resp = handle_request(&conn, req, &dir_path, &flag);
            write_response(&mut stream, &resp).unwrap();
        });

        for _ in 0..50 {
            if sock_path.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let resp = send_request(
            &sock_path,
            &DaemonRequest::Search {
                query: "test".into(),
                top_k: 5,
                format: "json".into(),
                include_content: None,
                after: None,
                before: None,
                recent: None,
                year: None,
                fallback: Some("fts_only".into()),
                paths: None,
            },
        )
        .unwrap();
        assert!(resp.ok);
        let payload = resp.payload.unwrap();
        assert!(payload["results"].is_array());
        assert!(payload["total_hits"].is_number());

        server.join().unwrap();
    }
}
