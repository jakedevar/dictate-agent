//! The `dictate` binary, run for real against a stub daemon.
//!
//! The stub speaks the protocol from `dictate-proto` directly, so this test
//! covers what the unit tests cannot: that the binary connects, handshakes,
//! frames NDJSON correctly, renders a result, and exits with the right code.
//!
//! A stub rather than the real daemon because `dictate-cli` deliberately does
//! not depend on `dictated` — see `client::socket_path`. The daemon's own side
//! of this contract is covered by `dictated/tests/control_plane.rs`.

use std::path::PathBuf;
use std::process::Stdio;

use dictate_proto::{
    Capabilities, Command, CommandResult, DaemonInfo, ErrorCode, Message, ModelStatus, ProtoError,
    ServerHello, ServerInfo, State, Status,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

/// Root for per-test unix-socket directories.
///
/// `sockaddr_un` caps a socket path at 108 bytes. Sandboxed runners routinely
/// export a deep `TMPDIR` (the RSI harness uses an 83-byte one), which makes a
/// socket under `temp_dir()` fail to bind with `InvalidInput` before a test
/// even starts. Keep `temp_dir()` when it leaves room for this fixture's own
/// `/<name>-<pid>-<n>/dictated.sock` components, and fall back to `/tmp`
/// otherwise.
fn socket_root() -> PathBuf {
    let tmp = std::env::temp_dir();
    if tmp.as_os_str().len() <= 48 {
        tmp
    } else {
        PathBuf::from("/tmp")
    }
}

const NEWEST_TEXT: &str = "  two\n\nlines \x1b[31m é\n";

fn history_page() -> dictate_proto::HistoryPage {
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
    let ago = |minutes: u64| now - minutes * 60_000;
    serde_json::from_value(serde_json::json!({"total": 5, "items": [
        {"id": 5, "session_id": "s", "ts_ms": ago(0)},
        {"id": 4, "session_id": "s", "ts_ms": ago(59)},
        {"id": 3, "session_id": "s", "ts_ms": ago(1439), "text": ""},
        {"id": 2, "session_id": "s", "ts_ms": ago(2879), "text": NEWEST_TEXT},
        {"id": 1, "session_id": "s", "ts_ms": ago(2880), "text": "the oldest",
         "error": {"code": "internal", "message": "no\nsound was heard"}},
    ]}))
    .unwrap()
}

/// A daemon stub that answers the handshake and one command.
///
/// Returns the socket path and a handle that keeps it alive.
async fn stub_daemon(state: State) -> (PathBuf, tokio::task::JoinHandle<()>) {
    let (socket, server, _) = stub_daemon_with_command_count(state).await;
    (socket, server)
}

/// Like [`stub_daemon`], but exposes the number of non-handshake requests the
/// client made so a keybinding command cannot silently regress to read-then-act.
async fn stub_daemon_with_command_count(
    state: State,
) -> (
    PathBuf,
    tokio::task::JoinHandle<()>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = socket_root().join(format!("dictate-cli-it-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("dictated.sock");

    let listener = UnixListener::bind(&socket).unwrap();
    let command_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_command_count = command_count.clone();
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = state.clone();
            let command_count = server_command_count.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let msg: Message = match serde_json::from_str(&line) {
                        Ok(m) => m,
                        Err(_) => break,
                    };
                    line.clear();
                    let Message::Request(req) = msg else { break };
                    if !matches!(&req.command, Command::Handshake(_)) {
                        command_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }

                    let result = match req.command {
                        Command::Handshake(_) => {
                            Ok(CommandResult::Handshake(Box::new(ServerHello {
                                protocol_version: dictate_proto::PROTOCOL_VERSION,
                                supported_versions: vec![dictate_proto::PROTOCOL_VERSION],
                                server: ServerInfo::new("dictated", "0.2.0"),
                                capabilities: Capabilities::local_trusted(),
                            })))
                        }
                        Command::GetStatus => Ok(CommandResult::Status(Box::new(Status {
                            state: state.clone(),
                            session: None,
                            daemon: DaemonInfo {
                                name: "dictated".into(),
                                version: "0.2.0".into(),
                                protocol_version: dictate_proto::PROTOCOL_VERSION,
                                pid: Some(4242),
                                uptime_ms: Some(65_000),
                            },
                            model: Some(ModelStatus {
                                name: "large-v3-turbo".into(),
                                loaded: true,
                                backend: Some("cuda".into()),
                            }),
                            capabilities: Capabilities::local_trusted(),
                            formatter: None,
                            audio: None,
                        }))),
                        Command::Toggle => match state {
                            State::Idle | State::Done | State::Error | State::Cancelled => {
                                Ok(CommandResult::SessionStarted {
                                    session_id: dictate_proto::SessionId("stub-1".into()),
                                })
                            }
                            State::Recording => Ok(CommandResult::SessionStopped {
                                session_id: dictate_proto::SessionId("stub-1".into()),
                            }),
                            ref state => Err(ProtoError::new(
                                ErrorCode::Busy,
                                format!(
                                    "session is {}; wait for it to finish or cancel it",
                                    state.as_str()
                                ),
                            )),
                        },
                        Command::StartDictation { .. } => Ok(CommandResult::SessionStarted {
                            session_id: dictate_proto::SessionId("stub-1".into()),
                        }),
                        Command::Stop => Ok(CommandResult::SessionStopped {
                            session_id: dictate_proto::SessionId("stub-1".into()),
                        }),
                        Command::Cancel => Ok(CommandResult::SessionCancelled {
                            session_id: dictate_proto::SessionId("stub-1".into()),
                        }),
                        Command::GetContext => Ok(CommandResult::Context(Box::new(
                            dictate_proto::ResolvedProfile {
                                context: Some(dictate_proto::AppContext::new("synthetic-app")),
                                ..Default::default()
                            },
                        ))),
                        Command::QueryHistory { query } => {
                            let mut page = history_page();
                            // For number 99 it plays an older daemon, which ignores it.
                            if let Some(id) = query.id.filter(|id| *id != 99) {
                                page.items.retain(|e| e.id == id);
                            }
                            Ok(CommandResult::History(page))
                        }
                        other => Err(ProtoError::unsupported_command(other.name())),
                    };
                    let out = match result {
                        Ok(result) => Message::ok(req.id, result),
                        Err(error) => Message::err(req.id, error),
                    }
                    .to_ndjson_line()
                    .unwrap();
                    if write.write_all(out.as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    (socket, handle, command_count)
}

async fn run_dictate(socket: &PathBuf, args: &[&str]) -> (i32, String, String) {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_dictate"))
        .args(args)
        .env("DICTATE_SOCKET", socket)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .expect("running the dictate binary");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_renders_the_daemons_answer_and_exits_zero() {
    let (socket, server) = stub_daemon(State::Idle).await;
    let (code, stdout, _) = run_dictate(&socket, &["status"]).await;

    assert_eq!(code, 0);
    assert!(stdout.contains("state    idle"), "{stdout}");
    assert!(stdout.contains("dictated 0.2.0"), "{stdout}");
    assert!(stdout.contains("4242"), "the pid must be shown: {stdout}");
    assert!(
        stdout.contains("large-v3-turbo") && stdout.contains("cuda"),
        "the model and its backend are load-bearing for latency reads: {stdout}"
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_json_emits_a_parseable_protocol_result() {
    let (socket, server) = stub_daemon(State::Idle).await;
    let (code, stdout, _) = run_dictate(&socket, &["status", "--json"]).await;

    assert_eq!(code, 0);
    let parsed: CommandResult = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("--json must emit protocol JSON: {e}\n{stdout}"));
    assert!(matches!(parsed, CommandResult::Status(_)));
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn toggle_starts_when_the_daemon_is_idle() {
    let (socket, server) = stub_daemon(State::Idle).await;
    let (code, stdout, _) = run_dictate(&socket, &["toggle"]).await;

    assert_eq!(code, 0);
    assert!(stdout.contains("recording"), "{stdout}");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn toggle_is_one_atomic_protocol_request_after_handshake() {
    let (socket, server, commands) = stub_daemon_with_command_count(State::Idle).await;
    let (code, _, _) = run_dictate(&socket, &["toggle"]).await;

    assert_eq!(code, 0);
    assert_eq!(
        commands.load(std::sync::atomic::Ordering::Relaxed),
        1,
        "toggle must not regain a get_status-then-act round trip"
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn toggle_stops_when_the_daemon_is_recording() {
    let (socket, server) = stub_daemon(State::Recording).await;
    let (code, stdout, _) = run_dictate(&socket, &["toggle"]).await;

    assert_eq!(code, 0);
    assert!(stdout.contains("stopping"), "{stdout}");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn toggle_mid_pipeline_refuses_rather_than_queueing_a_second_session() {
    let (socket, server) = stub_daemon(State::Transcribing).await;
    let (code, stdout, stderr) = run_dictate(&socket, &["toggle"]).await;

    assert_eq!(code, 1, "a refused toggle must not report success");
    assert!(stdout.is_empty());
    assert!(
        stderr.contains("transcribing"),
        "the user must be told what the daemon is busy with: {stderr}"
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_reports_the_cancelled_session() {
    let (socket, server) = stub_daemon(State::Recording).await;
    let (code, stdout, _) = run_dictate(&socket, &["cancel"]).await;

    assert_eq!(code, 0);
    assert!(stdout.contains("cancelled"), "{stdout}");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_the_daemon_does_not_support_fails_with_a_readable_message() {
    let (socket, server) = stub_daemon(State::Idle).await;
    let (code, _, stderr) = run_dictate(&socket, &["dict"]).await;

    assert_eq!(code, 1);
    assert!(
        stderr.contains("not available in this build"),
        "an unimplemented feature must say so plainly: {stderr}"
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_daemon_is_reported_with_a_usable_hint() {
    let missing = socket_root().join("dictate-cli-nothing-here.sock");
    let _ = std::fs::remove_file(&missing);
    let (code, _, stderr) = run_dictate(&missing, &["status"]).await;

    assert_eq!(code, 1);
    assert!(
        stderr.contains("no daemon listening") && stderr.contains("systemctl"),
        "the error must tell the user what to do next: {stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_arguments_prints_usage_and_exits_two() {
    let (socket, server) = stub_daemon(State::Idle).await;
    let (code, _, stderr) = run_dictate(&socket, &[]).await;

    assert_eq!(code, 2, "a usage error is distinct from a runtime failure");
    assert!(stderr.contains("USAGE"));
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_subcommand_exits_two() {
    let (socket, server) = stub_daemon(State::Idle).await;
    let (code, _, stderr) = run_dictate(&socket, &["frobnicate"]).await;

    assert_eq!(code, 2);
    assert!(stderr.contains("frobnicate"), "{stderr}");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn help_and_version_work_without_a_daemon() {
    let missing = socket_root().join("dictate-cli-nothing-here-2.sock");
    let (code, stdout, _) = run_dictate(&missing, &["--help"]).await;
    assert_eq!(code, 0, "--help must not require a running daemon");
    assert!(stdout.contains("USAGE"));

    let (code, stdout, _) = run_dictate(&missing, &["--version"]).await;
    assert_eq!(code, 0);
    assert!(stdout.starts_with("dictate "), "{stdout}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_is_one_protocol_request_and_renders_the_resolved_profile() {
    let (socket, server, calls) = stub_daemon_with_command_count(State::Idle).await;
    for args in [vec!["context"], vec!["context", "--json"]] {
        let (code, stdout, stderr) = run_dictate(&socket, &args).await;
        assert_eq!(code, 0, "{stderr}");
        assert!(stdout.contains("synthetic-app"));
        if args.contains(&"--json") {
            let result: CommandResult = serde_json::from_str(stdout.trim()).unwrap();
            assert!(matches!(result, CommandResult::Context(_)));
        }
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copy_puts_exactly_the_stored_text_on_the_clipboard_or_fails() {
    use std::os::unix::fs::PermissionsExt;
    let (socket, server) = stub_daemon(State::Idle).await;
    let dir = socket.parent().unwrap();
    let clip = dir.join("clip");
    let xclip = dir.join("xclip");
    std::fs::write(&xclip, "#!/bin/sh\ncat > \"$CLIP\"\n").unwrap();
    std::fs::set_permissions(&xclip, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
    let copy = |args: &[&str]| {
        let _ = std::fs::remove_file(&clip);
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_dictate"))
            .arg("copy")
            .args(args)
            .env("DICTATE_SOCKET", &socket)
            .env("PATH", &path)
            .env("CLIP", &clip)
            .env("DISPLAY", ":9")
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
            std::fs::read_to_string(&clip).ok(),
        )
    };

    let (ok, stdout, stderr, copied) = copy(&[]);
    assert!(ok, "{stderr}");
    assert_eq!(copied.as_deref(), Some(NEWEST_TEXT));
    assert_eq!(stdout, "copied dictation 2 (4 words) with xclip\n");
    assert_eq!(copy(&["1"]).3.as_deref(), Some("the oldest"));

    // Without a text (4, 3), unknown (7), ignored by an older daemon (99), no number.
    for number in ["4", "3", "7", "99", "abc"] {
        let (ok, stdout, stderr, copied) = copy(&[number]);
        assert!(!ok && stdout.is_empty() && !stderr.is_empty(), "{number}");
        assert_eq!(copied, None, "{number}");
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_shows_whole_texts_within_the_terminal_and_the_newest_last() {
    use std::os::unix::fs::PermissionsExt;
    let (socket, server) = stub_daemon(State::Idle).await;
    // Stands in for the shell that is asked for the width.
    let dir = socket.parent().unwrap();
    let sh = dir.join("sh");
    std::fs::write(&sh, "#!/bin/sh\necho 50 24\n").unwrap();
    std::fs::set_permissions(&sh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_dictate"))
        .arg("history")
        .env("DICTATE_SOCKET", &socket)
        .env("PATH", dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    // The empty line inside a text is indented too, unlike one between entries.
    let want = "5 of 5

1  2 days ago  type
  the oldest
  ! no\\x0asound was
  heard

2  1 day ago  type
  two
\x20\x20
  lines \\x1b[31m é

3  23 h ago  type
  (silence)

4  59 min ago  type
  —

5  just now  type
  —
";
    assert_eq!(stdout, want);
    let (_, stdout, _) = run_dictate(&socket, &["history", "--json"]).await;
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["items"][0]["id"], 5, "{stdout}");
    server.abort();
}
