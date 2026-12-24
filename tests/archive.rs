//! The archive (`--state-dir`): board versions and cell logs on disk,
//! loaded at startup; cell ids; new-namespace notices; the state dir's
//! default, checks and lock; durability across kill -9.

mod common;

use common::*;
use rmcp::model::{CallToolRequestParams, ProtocolVersion};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{RoleClient, ServiceExt};
use scry_mcp::archive::{
    Archive, BoardRef, CellEntry, CellStatus, MEMORY_HISTORY, NewVersion, encode_name,
};
use scry_mcp::board::AppState;
use scry_mcp::exec::{WorkerConfig, WorkerExecutor};
use scry_mcp::server::{ScryServer, ServerOptions};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

type Client = RunningService<RoleClient, rmcp::model::ClientConfig>;

// --- helpers -----------------------------------------------------------------

/// [`Archive::open`] for a dir this test process closed a moment ago. The
/// lock is an `flock`, which belongs to the open file description, and
/// tests running in parallel fork (workers, servers): a child between fork
/// and exec briefly holds a copy of every descriptor, our lock included,
/// until exec closes it (they are all close-on-exec). Separate scry
/// processes don't share descriptors, so this is only a test-harness
/// effect; retry just that error, briefly.
fn reopen(dir: &Path) -> (Archive, scry_mcp::archive::Loaded) {
    let end = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match Archive::open(dir) {
            Ok(opened) => return opened,
            Err(e)
                if format!("{e:#}").contains("is using the state dir")
                    && std::time::Instant::now() < end =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("open {}: {e:#}", dir.display()),
        }
    }
}

/// Like [`reopen`], for opens expected to fail for another reason.
fn reopen_err(dir: &Path) -> String {
    let end = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match Archive::open(dir) {
            Ok(_) => panic!("open {} should fail", dir.display()),
            Err(e) => {
                let e = format!("{e:#}");
                if !e.contains("is using the state dir") || std::time::Instant::now() >= end {
                    return e;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// An in-process server archiving in `dir`, loaded from it as a restarting
/// scry would. Returns the archive too, so a test can wait until the server
/// lets go of it ([`release`]).
async fn archived_server(
    dir: &Path,
    config: WorkerConfig,
    timeout: Duration,
) -> (ScryServer, Arc<Archive>) {
    let (archive, loaded) = reopen(dir);
    let archive = Arc::new(archive);
    let server = ScryServer::new(
        AppState::new(None),
        Arc::new(WorkerExecutor::new(config)),
        ServerOptions {
            exec_timeout: timeout,
            archive: Some(archive.clone()),
            ..ServerOptions::default()
        },
    );
    server.restore(loaded).await;
    (server, archive)
}

async fn client_for(server: ScryServer) -> Client {
    client_config(ProtocolVersion::V_2025_11_25)
        .serve(spawn_server(server))
        .await
        .expect("initialize")
}

/// Hang up and wait until the in-process server has dropped its handles on
/// the archive, so its lock is free (as when a process exits).
async fn release(client: Client, archive: Arc<Archive>) {
    client.cancel().await.expect("cancel");
    assert!(
        eventually(Duration::from_secs(10), || Arc::strong_count(&archive) == 1).await,
        "the server never let go of the archive"
    );
    drop(archive);
}

async fn call(client: &Client, board: &str, code: &str) -> Value {
    let call = client.call_tool(whiteboard_call(board, code));
    to_json(
        &tokio::time::timeout(Duration::from_secs(60), call)
            .await
            .unwrap_or_else(|_| panic!("tools/call on {board} took over 60s"))
            .expect("tools/call returns a result"),
    )
}

fn svg_with(label: &str) -> String {
    format!(
        r#"svg('<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><title>{label}</title><rect width="10" height="10"/></svg>')"#
    )
}

/// Every entry of a notebook's cell log, as JSON.
fn read_log(state: &Path, notebook: &str) -> Vec<Value> {
    let path = state
        .join("notebooks")
        .join(encode_name(notebook))
        .join("cells.jsonl");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    assert!(text.ends_with('\n'), "log ends with a newline: {text:?}");
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad line {l:?}: {e}")))
        .collect()
}

fn open_config() -> WorkerConfig {
    let mut config = worker_config();
    config.sandbox = false;
    config.interrupt_grace = Duration::from_secs(1);
    config
}

fn entry(notebook: &str, cell: u64) -> CellEntry {
    let now = chrono::Utc::now();
    CellEntry {
        cell,
        id: format!("{notebook}#{cell}"),
        notebook: notebook.into(),
        code: format!("x = {cell}"),
        status: CellStatus::Ok,
        error: None,
        svg_error: None,
        archive_error: None,
        stdout: String::new(),
        stdout_truncated_bytes: 0,
        stderr: String::new(),
        stderr_truncated_bytes: 0,
        board_version: None,
        new_namespace: cell == 1,
        restart_reason: None,
        sandbox: true,
        loadout: Some("svg".into()),
        tool: Some("whiteboard_write".into()),
        outputs: Vec::new(),
        started_at: now,
        finished_at: now,
        duration_ms: 0,
    }
}

// --- the state dir: checks and lock -------------------------------------------

#[test]
fn state_dir_is_created_private_with_parents() {
    let tmp = private_dir();
    let dir = tmp.path().join("a").join("b").join("state");
    let (archive, loaded) = Archive::open(&dir).expect("open");
    assert!(loaded.boards.is_empty() && loaded.notebooks.is_empty());
    for d in [tmp.path().join("a"), tmp.path().join("a/b"), dir.clone()] {
        let mode = std::fs::metadata(&d).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o700, "{}", d.display());
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("format")).unwrap(),
        "scry-archive 1\n"
    );
    assert_eq!(archive.root(), dir);
}

#[test]
fn a_second_open_of_the_same_state_dir_is_refused_until_the_first_closes() {
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (first, _) = Archive::open(&dir).expect("open");
    let err = format!(
        "{:#}",
        Archive::open(&dir).err().expect("second open must fail")
    );
    assert!(err.contains("is using the state dir"), "{err}");
    assert!(err.contains(dir.to_str().unwrap()), "names the dir: {err}");
    drop(first);
    reopen(&dir);
}

#[test]
fn a_foreign_directory_is_not_taken_over() {
    let tmp = private_dir();
    std::fs::write(tmp.path().join("notes.txt"), "mine").unwrap();
    let err = format!("{:#}", Archive::open(tmp.path()).err().expect("not empty"));
    assert!(err.contains("not a scry archive"), "{err}");
    assert!(err.contains("notes.txt"), "{err}");
    assert!(!tmp.path().join("format").exists());
    assert!(!tmp.path().join("lock").exists());
}

/// A name that isn't UTF-8 is never one scry wrote: the directory is
/// foreign, not empty.
#[test]
fn a_directory_with_only_a_non_utf8_name_is_foreign() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = private_dir();
    let odd = std::ffi::OsStr::from_bytes(b"data-\xff");
    std::fs::write(tmp.path().join(odd), "mine").unwrap();
    let err = format!("{:#}", Archive::open(tmp.path()).err().expect("not empty"));
    assert!(err.contains("not a scry archive"), "{err}");
    assert!(err.contains("data-"), "names it: {err}");
    assert!(!tmp.path().join("format").exists());
}

/// A first start that died between writing `format`'s temporary file and
/// renaming it must not leave a directory scry then calls foreign.
#[test]
fn a_partial_first_start_does_not_brick_the_state_dir() {
    let tmp = private_dir();
    std::fs::write(tmp.path().join("lock"), "").unwrap();
    std::fs::write(tmp.path().join(".tmp.format"), "scry-arch").unwrap();
    let (_archive, _) = Archive::open(tmp.path()).expect("a partial format is ours");
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("format")).unwrap(),
        "scry-archive 1\n"
    );
    assert!(!tmp.path().join(".tmp.format").exists());
}

#[test]
fn an_unknown_format_is_refused() {
    let tmp = private_dir();
    std::fs::write(tmp.path().join("format"), "scry-archive 99\n").unwrap();
    let err = format!(
        "{:#}",
        Archive::open(tmp.path()).err().expect("unknown format")
    );
    assert!(err.contains("format this scry doesn't know"), "{err}");
}

#[test]
fn state_dir_path_rules_match_the_socket_rules() {
    let tmp = private_dir();
    // A symlink on the path.
    let real = tmp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, tmp.path().join("link")).unwrap();
    let err = format!(
        "{:#}",
        Archive::open(&tmp.path().join("link").join("state"))
            .err()
            .expect("symlink")
    );
    assert!(err.contains("is a symlink"), "{err}");
    // `..`
    let err = format!(
        "{:#}",
        Archive::open(&tmp.path().join("real").join("..").join("state"))
            .err()
            .expect("dotdot")
    );
    assert!(err.contains("'..'"), "{err}");
    // A group-writable state dir.
    let shared = tmp.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o770)).unwrap();
    let err = format!(
        "{:#}",
        Archive::open(&shared).err().expect("group-writable")
    );
    assert!(err.contains("writable by group or others"), "{err}");
    assert!(err.contains("state dir"), "{err}");
}

// --- board versions -------------------------------------------------------------

#[test]
fn every_version_is_kept_on_disk_and_the_latest_reloads() {
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let total = MEMORY_HISTORY as u64 + 7;
    let created = chrono::Utc::now();
    {
        let (archive, _) = Archive::open(&dir).unwrap();
        for n in 1..=total {
            let svg = format!("<svg n='{n}'/>");
            let png = vec![n as u8; 3];
            let saved = archive
                .save_board_version(&NewVersion {
                    board: "many",
                    svg: &svg,
                    png: &png,
                    alt: &format!("alt {n}"),
                    width: 10,
                    height: 20,
                    board_created_at: created,
                    published_at: chrono::Utc::now(),
                    notebook: "many",
                    cell: n,
                })
                .unwrap();
            assert_eq!(saved.version, n);
            assert!(saved.png.exists() && saved.svg.exists() && saved.meta.exists());
        }
    }
    let board_dir = dir.join("boards").join("many");
    let metas = std::fs::read_dir(&board_dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_str()
                .unwrap()
                .ends_with(".json")
        })
        .count();
    assert_eq!(metas as u64, total, "every version is on disk");

    let (archive, loaded) = reopen(&dir);
    assert_eq!(loaded.boards.len(), 1);
    let b = &loaded.boards[0];
    assert_eq!(b.name, "many");
    assert_eq!(b.version, total);
    assert_eq!(&*b.svg, format!("<svg n='{total}'/>"));
    assert_eq!(&*b.png, &[total as u8; 3]);
    assert_eq!(b.alt, format!("alt {total}"));
    assert_eq!((b.width, b.height), (10, 20));
    assert_eq!(b.created_at, created);
    assert_eq!(b.history.len(), MEMORY_HISTORY, "memory keeps the last 50");
    assert_eq!(
        b.history.first().unwrap().version,
        total - MEMORY_HISTORY as u64
    );
    assert_eq!(b.history.last().unwrap().version, total - 1);
    // Numbering continues.
    let next = archive
        .save_board_version(&NewVersion {
            board: "many",
            svg: "<svg/>",
            png: &[1],
            alt: "",
            width: 1,
            height: 1,
            board_created_at: created,
            published_at: chrono::Utc::now(),
            notebook: "many",
            cell: total + 1,
        })
        .unwrap();
    assert_eq!(next.version, total + 1);
}

#[test]
fn names_that_used_to_collide_get_their_own_directories() {
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    // The old sanitize_filename made every one of these "a_b".
    let names = ["a b", "a_b", "a?b", "a%5Fb", "a\u{e9}b", &"界".repeat(42)];
    {
        let (archive, _) = Archive::open(&dir).unwrap();
        for name in names {
            archive
                .save_board_version(&NewVersion {
                    board: name,
                    svg: &format!("<svg id='{name}'/>"),
                    png: &[0],
                    alt: "",
                    width: 1,
                    height: 1,
                    board_created_at: chrono::Utc::now(),
                    published_at: chrono::Utc::now(),
                    notebook: name,
                    cell: 1,
                })
                .unwrap();
        }
    }
    let (_archive, loaded) = reopen(&dir);
    let mut got: Vec<_> = loaded
        .boards
        .iter()
        .map(|b| (b.name.clone(), b.svg.to_string()))
        .collect();
    got.sort();
    let mut want: Vec<_> = names
        .iter()
        .map(|n| (n.to_string(), format!("<svg id='{n}'/>")))
        .collect();
    want.sort();
    assert_eq!(got, want, "each name round-trips to its own board");
}

#[test]
fn an_interrupted_version_write_is_not_loaded_and_never_overwritten() {
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let new = |svg: &'static str, cell| NewVersion {
        board: "b",
        svg,
        png: &[1],
        alt: "",
        width: 1,
        height: 1,
        board_created_at: chrono::Utc::now(),
        published_at: chrono::Utc::now(),
        notebook: "b",
        cell,
    };
    {
        let (archive, _) = Archive::open(&dir).unwrap();
        archive.save_board_version(&new("<svg v='1'/>", 1)).unwrap();
    }
    // A crash after the data files, before the metadata; and a temp file.
    let bdir = dir.join("boards").join("b");
    std::fs::write(bdir.join("v000002.svg"), "<svg v='orphan'/>").unwrap();
    std::fs::write(bdir.join(".tmp.v000002.png"), "partial").unwrap();
    let (archive, loaded) = reopen(&dir);
    assert_eq!(loaded.boards[0].version, 1, "the orphan isn't a version");
    assert!(!bdir.join(".tmp.v000002.png").exists(), "temp file removed");
    let saved = archive.save_board_version(&new("<svg v='3'/>", 2)).unwrap();
    assert_eq!(
        saved.version, 3,
        "the orphan's number is skipped, not reused"
    );
    assert_eq!(
        std::fs::read_to_string(bdir.join("v000002.svg")).unwrap(),
        "<svg v='orphan'/>"
    );
}

#[test]
fn a_board_directory_that_disagrees_with_its_metadata_stops_startup() {
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    {
        let (archive, _) = Archive::open(&dir).unwrap();
        archive
            .save_board_version(&NewVersion {
                board: "x",
                svg: "<svg/>",
                png: &[1],
                alt: "",
                width: 1,
                height: 1,
                board_created_at: chrono::Utc::now(),
                published_at: chrono::Utc::now(),
                notebook: "x",
                cell: 1,
            })
            .unwrap();
    }
    std::fs::rename(dir.join("boards/x"), dir.join("boards/y")).unwrap();
    let err = reopen_err(&dir);
    assert!(err.contains("names board \"x\""), "{err}");
}

/// The gallery's read-only view of the archive: committed versions by
/// board name and number, never a path built from the name.
#[test]
fn the_reader_finds_committed_versions_by_name_only() {
    use scry_mcp::archive::VersionPart;
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (archive, _) = Archive::open(&dir).unwrap();
    for board in ["a b", "x"] {
        archive
            .save_board_version(&NewVersion {
                board,
                svg: "<svg/>",
                png: &[7],
                alt: "the alt",
                width: 3,
                height: 2,
                board_created_at: chrono::Utc::now(),
                published_at: chrono::Utc::now(),
                notebook: board,
                cell: 1,
            })
            .unwrap();
    }
    let reader = archive.reader().unwrap();
    let meta = reader.meta("a b", 1).unwrap().expect("version 1");
    assert_eq!((meta.board.as_str(), meta.version), ("a b", 1));
    assert_eq!(meta.alt, "the alt");
    let (meta, png) = reader.read("a b", 1, VersionPart::Png).unwrap().unwrap();
    assert_eq!((meta.width, meta.height, png), (3, 2, vec![7]));
    let (_, svg) = reader.read("x", 1, VersionPart::Svg).unwrap().unwrap();
    assert_eq!(svg, b"<svg/>");
    for (board, v) in [
        ("a b", 2),
        ("a b", 0),
        ("nope", 1),
        ("a%20b", 1),
        ("../x", 1),
    ] {
        assert!(reader.meta(board, v).unwrap().is_none(), "{board} v{v}");
        assert!(
            reader.read(board, v, VersionPart::Png).unwrap().is_none(),
            "{board} v{v}"
        );
    }
    // Metadata that names another board is an error, not that board.
    std::fs::rename(dir.join("boards/x"), dir.join("boards/y")).unwrap();
    let err = format!("{:#}", reader.meta("y", 1).unwrap_err());
    assert!(err.contains("names board \"x\""), "{err}");
    // The reader sees versions saved after it was made.
    archive
        .save_board_version(&NewVersion {
            board: "a b",
            svg: "<svg n='2'/>",
            png: &[8],
            alt: "",
            width: 1,
            height: 1,
            board_created_at: chrono::Utc::now(),
            published_at: chrono::Utc::now(),
            notebook: "a b",
            cell: 2,
        })
        .unwrap();
    let (_, png) = reader.read("a b", 2, VersionPart::Png).unwrap().unwrap();
    assert_eq!(png, [8]);
}

// --- cell logs ----------------------------------------------------------------------

#[test]
fn a_torn_final_line_is_set_aside_and_earlier_entries_are_kept() {
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    {
        let (archive, _) = Archive::open(&dir).unwrap();
        archive.append_cell(&entry("nb", 1)).unwrap();
        archive.append_cell(&entry("nb", 2)).unwrap();
    }
    let log = dir.join("notebooks/nb/cells.jsonl");
    let good = std::fs::read(&log).unwrap();
    let torn = br#"{"cell":3,"id":"nb#3","notebook":"nb","co"#;
    let mut bytes = good.clone();
    bytes.extend_from_slice(torn);
    std::fs::write(&log, &bytes).unwrap();

    let (archive, loaded) = reopen(&dir);
    let h = loaded.notebooks["nb"];
    assert_eq!((h.cells, h.last_cell), (2, 2));
    assert_eq!(
        std::fs::read(&log).unwrap(),
        good,
        "truncated to the good part"
    );
    let prefix = format!("cells.jsonl.torn-{}-", good.len());
    let asides: Vec<PathBuf> = std::fs::read_dir(dir.join("notebooks/nb"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(&prefix)
        })
        .collect();
    assert_eq!(asides.len(), 1, "{asides:?}");
    assert_eq!(
        std::fs::read(&asides[0]).unwrap(),
        torn,
        "torn bytes kept aside"
    );
    archive.append_cell(&entry("nb", 3)).unwrap();
    let cells: Vec<u64> = read_log(&dir, "nb")
        .iter()
        .map(|e| e["cell"].as_u64().unwrap())
        .collect();
    assert_eq!(cells, [1, 2, 3]);
}

#[test]
fn a_whole_last_entry_missing_its_newline_is_completed() {
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    {
        let (archive, _) = Archive::open(&dir).unwrap();
        archive.append_cell(&entry("nb", 1)).unwrap();
    }
    let log = dir.join("notebooks/nb/cells.jsonl");
    let mut bytes = std::fs::read(&log).unwrap();
    bytes.extend_from_slice(&serde_json::to_vec(&entry("nb", 2)).unwrap());
    std::fs::write(&log, &bytes).unwrap();
    let (_archive, loaded) = reopen(&dir);
    assert_eq!(loaded.notebooks["nb"].last_cell, 2);
    assert_eq!(read_log(&dir, "nb").len(), 2);
}

#[test]
fn an_unreadable_middle_line_or_reused_number_stops_startup() {
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    {
        let (archive, _) = Archive::open(&dir).unwrap();
        archive.append_cell(&entry("nb", 1)).unwrap();
    }
    let log = dir.join("notebooks/nb/cells.jsonl");
    let good = std::fs::read_to_string(&log).unwrap();
    std::fs::write(&log, format!("{good}not json\n{good}")).unwrap();
    let err = reopen_err(&dir);
    assert!(err.contains("line 2"), "{err}");
    assert!(err.contains("won't append to a log it can't read"), "{err}");

    std::fs::write(&log, format!("{good}{good}")).unwrap();
    let err = reopen_err(&dir);
    assert!(err.contains("cell numbers must increase"), "{err}");
}

/// Every executor outcome is logged with its status, output and timing; a
/// published version is referenced; ids are `<notebook>#<n>` in order.
#[tokio::test]
async fn the_cell_log_records_every_outcome() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (server, _archive) = archived_server(&dir, open_config(), Duration::from_secs(1)).await;
    let client = client_for(server).await;
    let cases: &[(&str, &str)] = &[
        (
            "print('hello')\nprint('oops', file=__import__('sys').stderr)",
            "ok",
        ),
        (&svg_with("drawn"), "ok"),
        (RAISING_CODE, "error"),
        ("print('spinning')\nwhile True: pass", "interrupted"),
        (
            "import signal\nsignal.signal(signal.SIGINT, signal.SIG_IGN)\nwhile True: pass\n",
            "killed",
        ),
        ("import os\nos._exit(3)", "crashed"),
        (MALFORMED_SVG_CODE, "ok"),
    ];
    for (i, (code, _)) in cases.iter().enumerate() {
        let r = call(&client, "log", code).await;
        assert_eq!(cell_id(&r), format!("log#{}", i + 1), "{r}");
    }
    client.cancel().await.expect("cancel");

    let log = read_log(&dir, "log");
    assert_eq!(log.len(), cases.len());
    for (i, (e, (code, status))) in log.iter().zip(cases).enumerate() {
        let n = i as u64 + 1;
        assert_eq!(e["cell"], n, "{e}");
        assert_eq!(e["id"], format!("log#{n}"), "{e}");
        assert_eq!(e["notebook"], "log");
        assert_eq!(e["code"], *code);
        assert_eq!(e["status"], *status, "{e}");
        assert_eq!(e["sandbox"], false);
        assert!(
            e["started_at"].is_string() && e["finished_at"].is_string(),
            "{e}"
        );
        assert!(e["duration_ms"].is_u64(), "{e}");
    }
    assert_eq!(log[0]["stdout"], "hello\n");
    assert_eq!(log[0]["stderr"], "oops\n");
    assert_eq!(log[0]["stdout_truncated_bytes"], 0);
    assert_eq!(log[0]["new_namespace"], true, "first cell of the namespace");
    assert_eq!(log[1]["new_namespace"], false);
    assert_eq!(
        serde_json::from_value::<BoardRef>(log[1]["board_version"].clone()).unwrap(),
        BoardRef {
            board: "log".into(),
            version: 1
        }
    );
    assert!(log[0]["board_version"].is_null());
    assert!(
        log[2]["error"]
            .as_str()
            .unwrap()
            .contains("kaboom from scry test"),
        "{}",
        log[2]
    );
    assert_eq!(log[3]["stdout"], "spinning\n");
    assert!(
        log[3]["error"]
            .as_str()
            .unwrap()
            .contains("KeyboardInterrupt")
    );
    assert!(log[4]["error"].as_str().unwrap().contains("SIGKILL"));
    // The crash ran in the namespace restarted after the kill.
    assert_eq!(log[5]["new_namespace"], true, "{}", log[5]);
    assert!(log[5]["restart_reason"].is_string(), "{}", log[5]);
    assert!(
        log[5]["error"]
            .as_str()
            .unwrap()
            .contains("exited unexpectedly")
    );
    // The cell ran fine; its SVG didn't.
    assert!(
        log[6]["svg_error"]
            .as_str()
            .unwrap()
            .contains("not well-formed XML"),
        "{}",
        log[6]
    );
    assert!(log[6]["board_version"].is_null());
}

/// rmcp cancels the request's token (it doesn't drop the handler), so a
/// cancelled cell is logged, as `cancelled`, before the next call on the
/// board runs.
#[tokio::test]
async fn a_cancelled_cell_is_logged_as_cancelled() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (server, _archive) = archived_server(&dir, open_config(), Duration::from_secs(600)).await;
    let client = client_for(server).await;
    assert!(!is_error(&call(&client, "cx", "x = 3").await));
    let running = Marker::new("archive-cancel");
    let spin = format!("{}\nwhile True: pass", running.touch_py());
    {
        let call = client.call_tool(whiteboard_call("cx", &spin));
        tokio::pin!(call);
        tokio::select! {
            r = &mut call => panic!("the spin cell finished on its own: {r:?}"),
            _ = running.wait(Duration::from_secs(30)) => {}
        }
        // Dropped here: rmcp sends notifications/cancelled.
    }
    let r = call(&client, "cx", "print('x =', x)").await;
    assert_eq!(cell_id(&r), "cx#3");
    client.cancel().await.expect("cancel");
    let log = read_log(&dir, "cx");
    let statuses: Vec<_> = log.iter().map(|e| e["status"].clone()).collect();
    assert_eq!(statuses, ["ok", "cancelled", "ok"]);
    assert_eq!(log[1]["code"], spin);
    assert!(
        log[1]["error"]
            .as_str()
            .unwrap()
            .contains("output was not captured"),
        "{}",
        log[1]
    );
}

// --- restarts: fresh namespaces, pointers to the archive, continuing ids ---------------

#[tokio::test]
async fn after_a_restart_the_namespace_is_new_and_the_result_points_at_the_archive() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    {
        let (server, archive) =
            archived_server(&dir, worker_config(), Duration::from_secs(10)).await;
        let client = client_for(server).await;
        assert_eq!(cell_id(&call(&client, "nb", "x = 41").await), "nb#1");
        let r = call(&client, "nb", &svg_with("before")).await;
        assert_eq!(cell_id(&r), "nb#2");
        assert!(
            !result_text(&r).contains("NOTE"),
            "no notice mid-namespace: {r}"
        );
        release(client, archive).await;
    }
    let (server, archive) = archived_server(&dir, worker_config(), Duration::from_secs(10)).await;
    let client = client_for(server).await;

    // The board is back before any call, as the gallery would see it.
    let list = to_json(
        &client
            .call_tool(CallToolRequestParams::new("whiteboard_list"))
            .await
            .unwrap(),
    );
    let text = result_text(&list);
    assert!(text.contains("nb | v1 |"), "{text}");
    let view = tool(&client, "whiteboard_view", json!({"name": "nb"})).await;
    assert!(
        view["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["type"] == "image"),
        "{view}"
    );

    let r = call(&client, "nb", "print(x)").await;
    assert_eq!(cell_id(&r), "nb#3", "numbering continues from the archive");
    let text = result_text(&r);
    let rest = after_cell_line(&text, "nb");
    assert!(
        rest.starts_with("NOTE: board 'nb' has a new, empty Python namespace"),
        "{text}"
    );
    assert!(rest.contains("Its 2 earlier cell(s)"), "{text}");
    let log_path = dir.join("notebooks/nb/cells.jsonl");
    assert!(rest.contains(log_path.to_str().unwrap()), "{text}");
    assert!(
        text.contains("NameError"),
        "nothing was restored into the namespace: {text}"
    );
    // Said once.
    let r = call(&client, "nb", "y = 1").await;
    assert_eq!(cell_id(&r), "nb#4");
    assert!(!result_text(&r).contains("NOTE"), "{r}");
    release(client, archive).await;

    let log = read_log(&dir, "nb");
    let flags: Vec<_> = log.iter().map(|e| e["new_namespace"].clone()).collect();
    assert_eq!(flags, [true, false, true, false]);
}

#[tokio::test]
async fn after_a_worker_dies_the_notice_names_the_archive_and_the_count() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (server, _archive) = archived_server(&dir, open_config(), Duration::from_secs(10)).await;
    let client = client_for(server).await;
    assert!(!is_error(&call(&client, "ph", "x = 1").await));
    assert!(is_error(
        &call(&client, "ph", "import os\nos._exit(3)").await
    ));
    let r = call(&client, "ph", "print('x' in globals())").await;
    assert_eq!(cell_id(&r), "ph#3");
    let text = result_text(&r);
    let rest = after_cell_line(&text, "ph");
    assert!(rest.starts_with("NOTE: board 'ph' was restarted"), "{text}");
    assert!(rest.contains("Its 2 earlier cell(s)"), "{text}");
    assert!(
        rest.contains(dir.join("notebooks/ph/cells.jsonl").to_str().unwrap()),
        "{text}"
    );
    assert!(
        text.contains("--- stdout ---\nFalse"),
        "fresh namespace: {text}"
    );
    client.cancel().await.expect("cancel");
}

/// Start a cell on `board` that sets `y = 1`, then spins until cancelled;
/// cancel it once it is running (rmcp sends notifications/cancelled).
async fn start_then_cancel(client: &Client, board: &str, tag: &str) {
    let running = Marker::new(tag);
    let spin = format!("y = 1\n{}\nwhile True: pass", running.touch_py());
    let call = client.call_tool(whiteboard_call(board, &spin));
    tokio::pin!(call);
    tokio::select! {
        r = &mut call => panic!("the spin cell finished on its own: {r:?}"),
        _ = running.wait(Duration::from_secs(30)) => {}
    }
}

/// After a scry restart, the first cell runs in a new namespace and is
/// cancelled while running. SIGINT leaves that interpreter alive, with
/// what the cell did, so the next cell is not "new, empty"; but the model
/// never saw the cancelled cell's result, so the next result still says
/// the state from before the restart is gone, and since which cell.
#[tokio::test]
async fn a_cancelled_first_cell_after_a_restart_keeps_its_namespace() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    {
        let (server, archive) =
            archived_server(&dir, open_config(), Duration::from_secs(600)).await;
        let client = client_for(server).await;
        assert_eq!(cell_id(&call(&client, "rs", "x = 41").await), "rs#1");
        release(client, archive).await;
    }
    let (server, archive) = archived_server(&dir, open_config(), Duration::from_secs(600)).await;
    let client = client_for(server).await;
    start_then_cancel(&client, "rs", "restart-cancel").await;

    let r = call(&client, "rs", "print('y =', y)").await;
    assert_eq!(cell_id(&r), "rs#3");
    let text = result_text(&r);
    assert!(
        text.contains("--- stdout ---\ny = 1"),
        "the interrupted cell's namespace survived: {text}"
    );
    assert!(!text.contains("new, empty"), "{text}");
    let rest = after_cell_line(&text, "rs");
    assert!(
        rest.starts_with("NOTE: board 'rs' has had a new Python namespace since cell rs#2"),
        "{text}"
    );
    assert!(rest.contains("scry was restarted"), "{text}");
    // Said once.
    let r = call(&client, "rs", "z = 1").await;
    assert!(!result_text(&r).contains("NOTE"), "{r}");
    release(client, archive).await;

    let log = read_log(&dir, "rs");
    let statuses: Vec<_> = log.iter().map(|e| e["status"].clone()).collect();
    assert_eq!(statuses, ["ok", "cancelled", "ok", "ok"]);
    let flags: Vec<_> = log.iter().map(|e| e["new_namespace"].clone()).collect();
    assert_eq!(flags, [true, true, false, false], "{log:#?}");
}

/// A worker that dies while idle is replaced by the next call, and that
/// call is cancelled while its cell runs in the replacement. The restart
/// must still reach the model: the next result says the namespace was
/// reset, and why.
#[tokio::test]
async fn a_restart_seen_only_by_a_cancelled_cell_is_reported_next() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (server, _archive) = archived_server(&dir, open_config(), Duration::from_secs(600)).await;
    let client = client_for(server).await;
    let r = call(
        &client,
        "rc",
        "import os, threading\nprint(os.getpid())\nthreading.Timer(0.2, lambda: os._exit(7)).start()",
    )
    .await;
    assert!(!is_error(&r), "{r}");
    let pid: u32 = result_text(&r)
        .split("--- stdout ---\n")
        .nth(1)
        .and_then(|s| s.lines().next())
        .and_then(|l| l.trim().parse().ok())
        .unwrap_or_else(|| panic!("no pid in {r}"));
    assert!(
        eventually(Duration::from_secs(10), || pid_not_running(pid)).await,
        "the worker exited while idle"
    );
    start_then_cancel(&client, "rc", "replacement-cancel").await;

    let r = call(&client, "rc", "print('y =', y)").await;
    assert_eq!(cell_id(&r), "rc#3");
    let text = result_text(&r);
    assert!(text.contains("--- stdout ---\ny = 1"), "{text}");
    let rest = after_cell_line(&text, "rc");
    assert!(
        rest.starts_with("NOTE: board 'rc' has had a new Python namespace since cell rc#2"),
        "{text}"
    );
    assert!(rest.contains("exited while idle"), "the reason: {text}");
    client.cancel().await.expect("cancel");

    let log = read_log(&dir, "rc");
    assert_eq!(log[1]["status"], "cancelled", "{}", log[1]);
    assert_eq!(log[1]["new_namespace"], true, "{}", log[1]);
    assert!(
        log[1]["restart_reason"]
            .as_str()
            .is_some_and(|r| r.contains("exited while idle")),
        "{}",
        log[1]
    );
    assert_eq!(log[2]["new_namespace"], false, "{}", log[2]);
    assert!(log[2]["restart_reason"].is_null(), "{}", log[2]);
}

/// The first run after an idle worker death fails in the replacement
/// worker (it breaks the protocol). That cell still ran in a new namespace,
/// and both its log entry and its result say so, with the reason.
#[tokio::test]
async fn a_worker_failure_right_after_a_restart_keeps_the_restart() {
    let _wd = Watchdog::new(WATCHDOG);
    let first = unique_temp_path("first-incarnation");
    let pid_file = unique_temp_path("first-pid");
    let fake = FakeWorker::new(
        "fail-after-restart",
        &format!(
            "ready()\n\
             if not os.path.exists('{first}'):\n\
             \x20   open('{first}', 'w').close()\n\
             \x20   open('{pid}', 'w').write(str(os.getpid()))\n\
             \x20   m = recv()\n\
             \x20   send({{'type': 'done', 'id': m['id'], 'result': {{'svg': None, 'error': None}}}})\n\
             \x20   time.sleep(0.2)\n\
             \x20   os._exit(0)\n\
             m = recv()\n\
             send({{'type': 'done', 'id': m['id'] + 41, 'result': {{'svg': None, 'error': None}}}})\n\
             time.sleep(1000)",
            first = first.display(),
            pid = pid_file.display(),
        ),
    );
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (server, _archive) = archived_server(&dir, fake.config(), Duration::from_secs(30)).await;
    let client = client_for(server).await;
    assert!(!is_error(&call(&client, "wf", "pass").await));
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        eventually(Duration::from_secs(10), || pid_not_running(pid)).await,
        "the first worker exited while idle"
    );
    let r = call(&client, "wf", "pass").await;
    assert!(is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(text.contains("unexpected message"), "{text}");
    let rest = after_cell_line(&text, "wf");
    assert!(
        rest.starts_with("NOTE: board 'wf' was restarted with a fresh Python interpreter"),
        "{text}"
    );
    assert!(rest.contains("exited while idle"), "{text}");
    client.cancel().await.expect("cancel");
    let _ = std::fs::remove_file(&first);
    let _ = std::fs::remove_file(&pid_file);

    let log = read_log(&dir, "wf");
    assert_eq!(log[1]["status"], "worker_failed", "{}", log[1]);
    assert_eq!(log[1]["new_namespace"], true, "{}", log[1]);
    assert!(
        log[1]["restart_reason"]
            .as_str()
            .is_some_and(|r| r.contains("exited while idle")),
        "{}",
        log[1]
    );
}

#[tokio::test]
async fn without_an_archive_ids_still_appear_and_notices_say_nothing_is_kept() {
    let _wd = Watchdog::new(WATCHDOG);
    let client = client_for(scry_server_with(
        open_config(),
        ServerOptions {
            exec_timeout: Duration::from_secs(10),
            ..ServerOptions::default()
        },
    ))
    .await;
    assert_eq!(cell_id(&call(&client, "m", "x = 1").await), "m#1");
    let crash = call(&client, "m", "import os\nos._exit(3)").await;
    assert_eq!(cell_id(&crash), "m#2");
    let r = call(&client, "m", "x = 2").await;
    assert_eq!(cell_id(&r), "m#3");
    assert!(result_text(&r).contains("no archive"), "{r}");
    let wb = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.name == "whiteboard_write")
        .unwrap();
    assert!(!wb.description.unwrap().contains("Archive"));
    let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
    assert!(instructions.contains("Archive: OFF"), "{instructions}");
    client.cancel().await.expect("cancel");
}

// --- posture -------------------------------------------------------------------------

#[tokio::test]
async fn instructions_say_the_instance_archives_and_where() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (server, _archive) = archived_server(&dir, worker_config(), Duration::from_secs(10)).await;
    let client = client_for(server).await;
    let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
    assert!(
        instructions.contains(&format!("Archive: ON, in {}", dir.display())),
        "{instructions}"
    );
    assert!(
        instructions.contains("anything a cell prints is retained"),
        "{instructions}"
    );
    assert!(instructions.contains("never restored"), "{instructions}");
    client.cancel().await.expect("cancel");
}

// --- archive failures are loud -------------------------------------------------------

#[tokio::test]
async fn a_failed_version_write_fails_the_call_and_leaves_the_board_alone() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (server, _archive) = archived_server(&dir, worker_config(), Duration::from_secs(10)).await;
    let client = client_for(server).await;
    assert!(!is_error(&call(&client, "ro", &svg_with("first")).await));
    let bdir = dir.join("boards/ro");
    std::fs::set_permissions(&bdir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let r = call(&client, "ro", &svg_with("second")).await;
    std::fs::set_permissions(&bdir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(text.contains("ARCHIVE ERROR"), "{text}");
    assert!(text.contains("NOT updated"), "{text}");
    let list = result_text(&to_json(
        &client
            .call_tool(CallToolRequestParams::new("whiteboard_list"))
            .await
            .unwrap(),
    ));
    assert!(list.contains("| v1 |"), "the board kept version 1: {list}");
    let log = read_log(&dir, "ro");
    assert!(log[1]["archive_error"].is_string(), "{}", log[1]);
    assert!(log[1]["board_version"].is_null());
    client.cancel().await.expect("cancel");
}

#[tokio::test]
async fn a_failed_cell_log_append_fails_the_call() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (server, _archive) = archived_server(&dir, worker_config(), Duration::from_secs(10)).await;
    let client = client_for(server).await;
    let nb = dir.join("notebooks");
    std::fs::set_permissions(&nb, std::fs::Permissions::from_mode(0o500)).unwrap();
    let r = call(&client, "nolog", "print('ran')").await;
    std::fs::set_permissions(&nb, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        text.contains("--- stdout ---\nran"),
        "what ran is reported: {text}"
    );
    assert!(
        text.contains("ARCHIVE ERROR: cell nolog#1 ran as reported above, but its cell log entry was NOT saved"),
        "{text}"
    );
    client.cancel().await.expect("cancel");
}

// --- serve and stdio ------------------------------------------------------------------

fn mcp_transport(
    socket: &Path,
) -> StreamableHttpClientTransport<rmcp::transport::UnixSocketHttpClient> {
    StreamableHttpClientTransport::from_unix_socket(
        socket.to_str().unwrap(),
        "http://localhost/mcp",
    )
}

async fn uds_client(socket: &Path) -> Client {
    tokio::time::timeout(
        SERVE_DEADLINE,
        client_config(ProtocolVersion::V_2025_11_25).serve(mcp_transport(socket)),
    )
    .await
    .expect("initialize timed out")
    .expect("initialize over the unix socket")
}

#[tokio::test]
async fn serve_archives_under_xdg_state_home_keyed_by_socket_path() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let state_home = tmp.path().join("xdg-state");
    let (a_dir, b_dir) = (tmp.path().join("a"), tmp.path().join("b"));
    let mut serves = Vec::new();
    let mut expected = Vec::new();
    for d in [&a_dir, &b_dir] {
        let socket = d.join("mcp.sock");
        let mut cmd = scry_command();
        cmd.arg("serve")
            .arg("--socket")
            .arg(&socket)
            .env("XDG_STATE_HOME", &state_home);
        // Both run at once: same socket name, different archives.
        serves.push(ServeProcess::start_cmd(cmd, &socket).await);
        let canonical = std::fs::canonicalize(&socket).unwrap();
        let want =
            scry_mcp::archive::default_state_dir(Some(state_home.as_os_str()), None, &canonical)
                .unwrap();
        assert!(
            want.starts_with(state_home.join("scry")),
            "{}",
            want.display()
        );
        let client = uds_client(&socket).await;
        let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
        assert!(
            instructions.contains(&format!("Archive: ON, in {}", want.display())),
            "{instructions}"
        );
        assert!(!is_error(&call(&client, "k", VALID_SVG_CODE).await));
        client.cancel().await.expect("cancel");
        assert!(want.join("format").exists());
        assert!(want.join("boards/k/v000001.png").exists());
        expected.push(want);
    }
    assert_ne!(expected[0], expected[1]);
    let names: Vec<_> = expected
        .iter()
        .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
        .collect();
    assert!(
        names.iter().all(|n| n.starts_with("mcp-") && n.len() == 12),
        "{names:?}"
    );
}

#[tokio::test]
async fn stdio_has_no_archive_unless_asked() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let state_home = tmp.path().join("xdg-state");
    std::fs::create_dir(&state_home).unwrap();
    for with_dir in [false, true] {
        let state = tmp.path().join("stdio-state");
        let mut cmd = scry_command();
        cmd.arg("stdio")
            .env("XDG_STATE_HOME", &state_home)
            .env("RUST_LOG", "warn");
        if with_dir {
            cmd.arg("--state-dir").arg(&state);
        }
        let (transport, _stderr) = rmcp::transport::TokioChildProcess::builder(cmd)
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .expect("spawn scry-mcp stdio");
        let client = client_config(ProtocolVersion::V_2025_11_25)
            .serve(transport)
            .await
            .expect("initialize");
        let instructions = client.peer_info().unwrap().instructions.clone().unwrap();
        let r = call(&client, "s", VALID_SVG_CODE).await;
        assert_eq!(cell_id(&r), "s#1");
        client.cancel().await.expect("cancel");
        if with_dir {
            assert!(
                instructions.contains(&format!("Archive: ON, in {}", state.display())),
                "{instructions}"
            );
            let text = result_text(&r);
            let png = state.join("boards/s/v000001.png");
            assert!(text.contains(&format!("PNG: {}", png.display())), "{text}");
            assert!(png.exists());
        } else {
            assert!(instructions.contains("Archive: OFF"), "{instructions}");
            assert!(!result_text(&r).contains("PNG:"), "{r}");
        }
        assert_eq!(
            std::fs::read_dir(&state_home).unwrap().count(),
            0,
            "stdio never archives by default"
        );
    }
}

#[tokio::test]
async fn a_second_process_on_the_same_state_dir_is_refused_until_the_first_exits() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let state = tmp.path().join("state");
    let s1 = tmp.path().join("one.sock");
    let s2 = tmp.path().join("two.sock");
    let state_arg = state.to_str().unwrap();
    let mut first = ServeProcess::start(&s1, &["--state-dir", state_arg]).await;

    let mut cmd = scry_command();
    cmd.arg("serve")
        .arg("--socket")
        .arg(&s2)
        .arg("--state-dir")
        .arg(&state);
    let (status, stderr) = serve_expecting_failure(cmd).await;
    assert!(!status.success());
    assert!(
        stderr.contains(&format!("is using the state dir {}", state.display())),
        "{stderr}"
    );
    assert!(!s2.exists(), "the refused server removed its socket");

    // stdio is refused the same way.
    let out = tokio::time::timeout(
        SERVE_DEADLINE,
        scry_command()
            .arg("stdio")
            .arg("--state-dir")
            .arg(&state)
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is using the state dir"));

    first.signal_and_wait(libc::SIGTERM).await;
    let _second = ServeProcess::start(&s2, &["--state-dir", state_arg]).await;
}

/// The archive outlives the process: a restarted serve shows archived boards
/// in the gallery and `whiteboard_list` before any call, and numbering
/// continues.
#[tokio::test]
async fn a_restarted_server_shows_archived_boards_in_the_gallery() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let socket = tmp.path().join("mcp.sock");
    let gsock = tmp.path().join("gallery.sock");
    let state = state_dir_beside(&socket);
    let gspec = format!("unix:{}", gsock.display());
    let args = ["--state-dir", state.to_str().unwrap(), "--gallery", &gspec];
    {
        let mut serve = ServeProcess::start(&socket, &args).await;
        let client = uds_client(&socket).await;
        assert!(!is_error(
            &call(&client, "kept board", &svg_with("v1")).await
        ));
        assert!(!is_error(
            &call(&client, "kept board", &svg_with("v2")).await
        ));
        client.cancel().await.expect("cancel");
        serve.signal_and_wait(libc::SIGTERM).await;
    }
    let _serve = ServeProcess::start(&socket, &args).await;
    let page = http_unix(
        &gsock,
        "GET",
        "/gallery/board/kept%20board/svg",
        &[("Host", "localhost")],
        b"",
    )
    .await;
    assert_eq!(page.status, 200);
    assert!(page.text().contains("v2"), "{}", page.text());
    let index = http_unix(&gsock, "GET", "/gallery/", &[("Host", "localhost")], b"").await;
    assert!(index.text().contains("kept board"), "{}", index.text());

    let client = uds_client(&socket).await;
    let list = result_text(&to_json(
        &client
            .call_tool(CallToolRequestParams::new("whiteboard_list"))
            .await
            .unwrap(),
    ));
    assert!(list.contains("kept board | v2 |"), "{list}");
    let r = call(&client, "kept board", &svg_with("v3")).await;
    assert_eq!(cell_id(&r), "kept board#3");
    assert!(result_text(&r).contains("Version: 3"), "{r}");
    client.cancel().await.expect("cancel");
}

/// kill -9 mid-cell: everything before is intact and consistent after a
/// restart; the cell that was running is simply not in the log.
#[tokio::test]
async fn kill_9_mid_run_leaves_a_consistent_archive() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let socket = tmp.path().join("mcp.sock");
    let state = state_dir_beside(&socket);
    let args = ["--no-sandbox", "--state-dir", state.to_str().unwrap()];
    let mut serve = ServeProcess::start(&socket, &args).await;
    let client = Arc::new(uds_client(&socket).await);
    for i in 1..=3 {
        let r = call(&client, "dur", &svg_with(&format!("v{i}"))).await;
        assert_eq!(cell_id(&r), format!("dur#{i}"));
    }
    let running = Marker::new("kill9-running");
    let spinner = {
        let client = client.clone();
        let code = format!(
            "{}\nimport time\nwhile True: time.sleep(0.05)",
            running.touch_py()
        );
        tokio::spawn(async move { client.call_tool(whiteboard_call("dur", &code)).await })
    };
    running.wait(SERVE_DEADLINE).await;
    unsafe { libc::kill(serve.pid() as libc::pid_t, libc::SIGKILL) };
    tokio::time::timeout(SERVE_DEADLINE, serve.child.wait())
        .await
        .unwrap()
        .unwrap();
    let _ = spinner.await;
    drop(client);

    // The archive as left on disk.
    let log = read_log(&state, "dur");
    let cells: Vec<_> = log.iter().map(|e| e["cell"].as_u64().unwrap()).collect();
    assert_eq!(cells, [1, 2, 3], "earlier entries intact, nothing torn");
    // The stale socket is replaced; the lock died with the process.
    let _serve = ServeProcess::start(&socket, &args).await;
    let client = uds_client(&socket).await;
    let list = result_text(&to_json(
        &client
            .call_tool(CallToolRequestParams::new("whiteboard_list"))
            .await
            .unwrap(),
    ));
    assert!(list.contains("dur | v3 |"), "{list}");
    let r = call(&client, "dur", "print('after')").await;
    assert_eq!(cell_id(&r), "dur#4");
    assert!(result_text(&r).contains("Its 3 earlier cell(s)"), "{r}");
    client.cancel().await.expect("cancel");
    let leftovers: Vec<PathBuf> = std::fs::read_dir(state.join("boards/dur"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(".tmp.")
        })
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// Logs from when `scry_cell` was called `python` still load.
#[test]
fn cell_logs_naming_the_old_tool_still_load() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    drop(Archive::open(&dir).unwrap());
    let nb = dir.join("notebooks").join(encode_name("old"));
    std::fs::create_dir_all(&nb).unwrap();
    let mut old = serde_json::to_value(entry("old", 1)).unwrap();
    old["tool"] = "python".into();
    std::fs::write(nb.join("cells.jsonl"), format!("{old}\n")).unwrap();
    let (_archive, loaded) = reopen(&dir);
    let h = loaded.notebooks["old"];
    assert_eq!((h.cells, h.last_cell), (1, 1));
}

/// Cell logs written before loadouts (phase 2b: no `loadout`, `tool` or
/// `outputs`) still load, and new entries carry them.
#[test]
fn cell_logs_from_before_loadouts_still_load() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    drop(Archive::open(&dir).unwrap());
    let nb = dir.join("notebooks").join(encode_name("old"));
    std::fs::create_dir_all(&nb).unwrap();
    let mut old = serde_json::to_value(entry("old", 1)).unwrap();
    for key in ["loadout", "tool", "outputs"] {
        old.as_object_mut().unwrap().remove(key);
    }
    std::fs::write(nb.join("cells.jsonl"), format!("{old}\n")).unwrap();
    let (archive, loaded) = reopen(&dir);
    let h = loaded.notebooks["old"];
    assert_eq!((h.cells, h.last_cell), (1, 1));
    archive.append_cell(&entry("old", 2)).unwrap();
    let log = read_log(&dir, "old");
    assert!(log[0].get("loadout").is_none());
    assert_eq!(log[1]["loadout"], "svg");
    assert_eq!(log[1]["tool"], "whiteboard_write");
    assert!(
        log[1].get("outputs").is_none(),
        "empty outputs aren't written"
    );
}

/// Display outputs are written atomically under `outputs/`, and a name that
/// would escape it is refused.
#[test]
fn display_outputs_are_saved_under_the_notebook() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (archive, _) = Archive::open(&dir).unwrap();
    let paths = archive
        .save_outputs(
            "n/b",
            &[
                ("3-1.png".into(), b"png".as_slice()),
                ("3-2.txt".into(), b"hi".as_slice()),
            ],
        )
        .unwrap();
    let out = dir
        .join("notebooks")
        .join(encode_name("n/b"))
        .join("outputs");
    assert_eq!(paths, [out.join("3-1.png"), out.join("3-2.txt")]);
    assert_eq!(std::fs::read(&paths[1]).unwrap(), b"hi");
    assert_eq!(archive.outputs_dir_path("n/b"), out);
    for bad in ["../x.png", ".hidden", "a/b.png", ""] {
        let err = archive
            .save_outputs("n/b", &[(bad.into(), b"x".as_slice())])
            .expect_err(bad);
        assert!(
            format!("{err:#}").contains("refusing to save an output named"),
            "{bad}: {err:#}"
        );
    }
    // Archived bytes are never replaced.
    let err = archive
        .save_outputs("n/b", &[("3-1.png".into(), b"other".as_slice())])
        .expect_err("an existing output is not replaced");
    assert!(
        format!("{err:#}").contains("refusing to replace archived output"),
        "{err:#}"
    );
    assert_eq!(std::fs::read(&paths[0]).unwrap(), b"png");
    // A partial write left by a crash is cleaned up on the next start.
    std::fs::write(out.join(".tmp.3-9.png.123"), b"partial").unwrap();
    drop(archive);
    let _ = reopen(&dir);
    assert!(!out.join(".tmp.3-9.png.123").exists());
    assert!(out.join("3-1.png").exists());
}

// --- a board's size is its image's ---------------------------------------------------

const SMALL_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100"><rect width="200" height="100"/></svg>"#;

#[tokio::test]
async fn the_archived_size_is_the_published_images() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (server, archive) = archived_server(&dir, worker_config(), Duration::from_secs(10)).await;
    let client = client_for(server).await;
    let r = call(&client, "small", &format!("svg('{SMALL_SVG}')")).await;
    assert!(!is_error(&r), "{r}");
    let meta = archive
        .reader()
        .unwrap()
        .meta("small", 1)
        .unwrap()
        .expect("version 1");
    assert_eq!((meta.width, meta.height), (200, 100));
    release(client, archive).await;
}

/// Older versions of scry recorded `whiteboard`'s canvas as the size. Such
/// an archive still loads, reports the image's size, and isn't rewritten.
#[test]
fn a_version_that_recorded_the_canvas_loads_with_the_images_size() {
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (archive, _) = Archive::open(&dir).unwrap();
    let png = scry_mcp::render::rasterize(SMALL_SVG).unwrap().png;
    let saved = archive
        .save_board_version(&NewVersion {
            board: "old",
            svg: SMALL_SVG,
            png: &png,
            alt: "",
            width: 800,
            height: 600,
            board_created_at: chrono::Utc::now(),
            published_at: chrono::Utc::now(),
            notebook: "old",
            cell: 1,
        })
        .unwrap();
    let on_disk = std::fs::read(&saved.meta).unwrap();
    drop(archive);
    let (_archive, loaded) = reopen(&dir);
    let b = &loaded.boards[0];
    assert_eq!((b.width, b.height), (200, 100));
    assert_eq!(std::fs::read(&saved.meta).unwrap(), on_disk);
}

// --- whiteboard_view and whiteboard_delete ----------------------------------

async fn tool(client: &Client, name: &'static str, args: Value) -> Value {
    let call = client.call_tool(tool_call(name, args));
    to_json(
        &tokio::time::timeout(Duration::from_secs(60), call)
            .await
            .unwrap_or_else(|_| panic!("{name} took over 60s"))
            .expect("tools/call returns a result"),
    )
}

async fn restart(dir: &Path) -> (Client, Arc<Archive>) {
    let (server, archive) = archived_server(dir, worker_config(), Duration::from_secs(10)).await;
    (client_for(server).await, archive)
}

#[tokio::test]
async fn view_source_comes_back_after_a_restart() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (client, archive) = restart(&dir).await;
    call(&client, "a", &svg_with("one")).await;
    call(&client, "a", &svg_with("two")).await;
    release(client, archive).await;

    let (client, archive) = restart(&dir).await;
    for (args, label, cell) in [
        (json!({"name": "a", "source": true}), "two", 2),
        (json!({"name": "a", "version": 1, "source": true}), "one", 1),
    ] {
        let r = tool(&client, "whiteboard_view", args).await;
        assert!(!is_error(&r), "{r}");
        let text = result_text(&r);
        assert!(
            text.contains(&format!(
                "--- source (cell a#{cell}) ---\n{}",
                svg_with(label)
            )),
            "{text}"
        );
    }
    release(client, archive).await;

    // Without the log there is no source, and the result says why.
    std::fs::remove_file(dir.join("notebooks/a/cells.jsonl")).unwrap();
    let (client, archive) = restart(&dir).await;
    let r = tool(
        &client,
        "whiteboard_view",
        json!({"name": "a", "source": true}),
    )
    .await;
    assert!(!is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        text.contains("Source not available:") && text.contains("cell log"),
        "{text}"
    );
    release(client, archive).await;
}

/// Versions older than what memory holds are read from disk.
#[tokio::test]
async fn view_reads_old_versions_from_disk_with_the_images_size() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let png = {
        let (client, archive) = restart(&dir).await;
        call(&client, "src", &svg_with("x")).await;
        release(client, archive).await;
        std::fs::read(dir.join("boards/src/v000001.png")).unwrap()
    };
    {
        let (archive, _) = reopen(&dir);
        let now = chrono::Utc::now();
        for _ in 0..MEMORY_HISTORY + 2 {
            archive
                .save_board_version(&NewVersion {
                    board: "many",
                    svg: "<svg/>",
                    png: &png,
                    alt: "",
                    // What older scry recorded: the canvas, not the image.
                    width: 800,
                    height: 600,
                    board_created_at: now,
                    published_at: now,
                    notebook: "many",
                    cell: 1,
                })
                .unwrap();
        }
    }
    let (client, archive) = restart(&dir).await;
    let r = tool(
        &client,
        "whiteboard_view",
        json!({"name": "many", "version": 1}),
    )
    .await;
    assert!(!is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        text.contains("Version: 1") && text.contains("Size: 10x10"),
        "{text}"
    );
    release(client, archive).await;
}

#[tokio::test]
async fn a_deleted_board_stays_deleted_after_a_restart_and_keeps_its_archive() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (client, archive) = restart(&dir).await;
    call(&client, "gone", &svg_with("one")).await;
    call(&client, "gone", &svg_with("two")).await;
    let r = tool(&client, "whiteboard_delete", json!({"name": "gone"})).await;
    assert!(!is_error(&r), "{r}");
    assert!(result_text(&r).contains("archive is kept"), "{r}");
    release(client, archive).await;

    let (client, archive) = restart(&dir).await;
    let list = result_text(&tool(&client, "whiteboard_list", json!({})).await);
    assert!(list.contains("No boards yet"), "{list}");
    let r = tool(&client, "whiteboard_view", json!({"name": "gone"})).await;
    assert!(
        is_error(&r) && result_text(&r).contains("was deleted"),
        "{r}"
    );
    let r = tool(
        &client,
        "whiteboard_view",
        json!({"name": "gone", "version": 2, "source": true}),
    )
    .await;
    assert!(!is_error(&r), "{r}");
    assert!(result_text(&r).contains(&svg_with("two")), "{r}");
    for f in ["v000001.svg", "v000001.json", "v000002.png", "v000002.json"] {
        assert!(dir.join("boards/gone").join(f).exists(), "{f}");
    }
    assert!(dir.join("boards/gone/deleted").exists());
    assert_eq!(read_log(&dir, "gone").len(), 2);
    release(client, archive).await;
}

#[tokio::test]
async fn a_rewritten_board_is_back_after_a_restart_with_versions_continuing() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (client, archive) = restart(&dir).await;
    call(&client, "back", &svg_with("one")).await;
    tool(&client, "whiteboard_delete", json!({"name": "back"})).await;
    release(client, archive).await;

    let (client, archive) = restart(&dir).await;
    // A call that draws nothing leaves it deleted.
    call(&client, "back", "x = 1").await;
    let list = result_text(&tool(&client, "whiteboard_list", json!({})).await);
    assert!(list.contains("No boards yet"), "{list}");
    let r = call(&client, "back", &svg_with("two")).await;
    assert!(result_text(&r).contains("Version: 2"), "{r}");
    release(client, archive).await;

    let (client, archive) = restart(&dir).await;
    let list = result_text(&tool(&client, "whiteboard_list", json!({})).await);
    assert!(list.contains("back | v2 |"), "{list}");
    // Deleting again hides the new versions too.
    tool(&client, "whiteboard_delete", json!({"name": "back"})).await;
    release(client, archive).await;
    let (_, loaded) = reopen(&dir);
    assert!(loaded.boards.is_empty());
}

/// The marker covers every number reserved when it was written, including a
/// version whose write failed: after a restart the board is still deleted.
/// A newer committed version is a rewrite, however the process ended.
#[test]
fn the_deletion_marker_hides_only_versions_up_to_it() {
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let now = chrono::Utc::now();
    let version = |archive: &Archive| {
        archive
            .save_board_version(&NewVersion {
                board: "b",
                svg: "<svg/>",
                png: b"png",
                alt: "",
                width: 1,
                height: 1,
                board_created_at: now,
                published_at: now,
                notebook: "b",
                cell: 1,
            })
            .unwrap()
            .version
    };
    {
        let (archive, _) = reopen(&dir);
        version(&archive);
        archive.delete_board("b").unwrap();
    }
    {
        let (archive, loaded) = reopen(&dir);
        assert!(loaded.boards.is_empty());
        assert_eq!(loaded.deleted.get("b"), Some(&1));
        // A crash right after the commit: nothing else was done.
        assert_eq!(version(&archive), 2);
    }
    let (_archive, loaded) = reopen(&dir);
    assert_eq!(loaded.boards.len(), 1);
    assert!(loaded.deleted.is_empty());
}

#[test]
fn a_marker_keeps_numbers_from_being_reused_after_pruning() {
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    {
        let (archive, _) = reopen(&dir);
        archive.delete_board("never-saved").unwrap();
    }
    std::fs::write(
        dir.join("boards/never-saved/deleted"),
        r#"{"board":"never-saved","version":5,"deleted_at":"2026-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    let (archive, loaded) = reopen(&dir);
    assert_eq!(loaded.deleted.get("never-saved"), Some(&5));
    drop(archive);
    std::fs::write(dir.join("boards/never-saved/deleted"), "junk").unwrap();
    let err = reopen_err(&dir);
    assert!(err.contains("boards/never-saved/deleted"), "{err}");
}

#[tokio::test]
async fn a_delete_that_cannot_be_recorded_leaves_the_board() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let dir = tmp.path().join("state");
    let (client, archive) = restart(&dir).await;
    call(&client, "ro", &svg_with("first")).await;
    let bdir = dir.join("boards/ro");
    std::fs::set_permissions(&bdir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let r = tool(&client, "whiteboard_delete", json!({"name": "ro"})).await;
    std::fs::set_permissions(&bdir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(is_error(&r), "{r}");
    assert!(result_text(&r).contains("NOT deleted"), "{r}");
    let list = result_text(&tool(&client, "whiteboard_list", json!({})).await);
    assert!(list.contains("ro | v1 |"), "{list}");
    release(client, archive).await;
}
