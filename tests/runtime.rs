//! Phase 3, the runtime: loadouts, the `scry_cell` notebook tool with its
//! display protocol and structured output, `notebook_close`, and
//! `whiteboard` as a cell on a loadout.
//!
//! Every `scry_cell` result's `structuredContent` is checked against the
//! `outputSchema` the tool declares ([`Rig::py`]).
//!
//! Tests that need matplotlib, scipy, ... first check that their loadout
//! starts on this machine; if it doesn't they print a loud SKIPPED line
//! with the reason and return. They never pass silently.

mod common;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use common::*;
use rmcp::model::ProtocolVersion;
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use scry_mcp::archive::{Archive, encode_name};
use scry_mcp::board::AppState;
use scry_mcp::exec::{ExecError, Executor, NotebookSpec, WorkerConfig, WorkerExecutor};
use scry_mcp::loadout::{LoadoutSet, Status};
use scry_mcp::server::{ScryServer, ServerOptions};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

type Client = RunningService<RoleClient, rmcp::model::ClientConfig>;

struct Rig {
    client: Client,
    schema: jsonschema::Validator,
    tools: Vec<rmcp::model::Tool>,
    instructions: String,
}

impl Rig {
    async fn new(config: WorkerConfig, options: ServerOptions) -> Self {
        let server = ScryServer::new(
            AppState::new(None),
            Arc::new(WorkerExecutor::new(config)),
            options,
        );
        Self::serve(server).await
    }

    async fn serve(server: ScryServer) -> Self {
        let client = client_config(ProtocolVersion::V_2025_11_25)
            .serve(spawn_server(server))
            .await
            .expect("initialize");
        let tools = client.list_all_tools().await.expect("tools/list");
        let python = tools
            .iter()
            .find(|t| t.name == "scry_cell")
            .expect("scry_cell tool");
        let schema = Value::Object(
            python
                .output_schema
                .as_deref()
                .expect("python declares an outputSchema")
                .clone(),
        );
        let schema = jsonschema::validator_for(&schema).expect("the outputSchema is a schema");
        let instructions = client
            .peer_info()
            .unwrap()
            .instructions
            .clone()
            .unwrap_or_default();
        Self {
            client,
            schema,
            tools,
            instructions,
        }
    }

    /// Call `scry_cell` and check its structuredContent against the schema.
    async fn py(&self, args: Value) -> Value {
        let call = self.client.call_tool(scry_cell_call(args.clone()));
        let result = to_json(
            &tokio::time::timeout(Duration::from_secs(90), call)
                .await
                .unwrap_or_else(|_| panic!("scry_cell {args} took over 90s"))
                .expect("tools/call returns a result"),
        );
        if let Some(sc) = result.get("structuredContent") {
            let errors: Vec<String> = self
                .schema
                .iter_errors(sc)
                .map(|e| format!("{} at {}", e, e.instance_path()))
                .collect();
            assert!(
                errors.is_empty(),
                "structuredContent violates the outputSchema: {errors:?}\n{sc:#}"
            );
        }
        result
    }

    async fn run(&self, notebook: &str, code: &str) -> Value {
        self.py(json!({ "notebook": notebook, "code": code })).await
    }

    async fn close(&self, notebook: &str) -> Value {
        to_json(
            &self
                .client
                .call_tool(close_call(notebook))
                .await
                .expect("tools/call"),
        )
    }

    fn tool(&self, name: &str) -> &rmcp::model::Tool {
        self.tools.iter().find(|t| t.name == name).unwrap()
    }

    async fn done(self) {
        self.client.cancel().await.expect("cancel");
    }
}

fn sc(result: &Value) -> &Value {
    result
        .get("structuredContent")
        .unwrap_or_else(|| panic!("no structuredContent: {result}"))
}

fn images(result: &Value) -> Vec<(String, Vec<u8>)> {
    result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["type"] == "image")
        .map(|c| {
            (
                c["mimeType"].as_str().unwrap().to_string(),
                B64.decode(c["data"].as_str().unwrap()).unwrap(),
            )
        })
        .collect()
}

fn options() -> ServerOptions {
    ServerOptions {
        exec_timeout: Duration::from_secs(20),
        ..ServerOptions::default()
    }
}

fn open_config() -> WorkerConfig {
    let mut config = worker_config();
    config.sandbox = false;
    config.interrupt_grace = Duration::from_secs(1);
    config
}

/// Whether the built-in `loadout` starts here; if not, print a loud skip.
async fn loadout_works(loadout: &str, test: &str) -> bool {
    loadout_works_in(&LoadoutSet::builtin(), loadout, test).await
}

/// Whether `loadout` of `set` starts here. If it doesn't only because a
/// package it preloads isn't installed (an optional dependency), print a
/// loud skip; any other startup failure (a broken prelude, a bad preload)
/// is a bug in the loadout, and fails the test.
async fn loadout_works_in(set: &LoadoutSet, loadout: &str, test: &str) -> bool {
    let l = set.get(loadout).unwrap();
    let spec = Arc::new(l.spec());
    let why = match WorkerExecutor::new(open_config()).probe(spec).await {
        Ok(_) => return true,
        Err(why) => why,
    };
    // Exactly what importing a missing preloaded package raises, during
    // the preload step (not from the prelude or a later import).
    let missing = l.preload.iter().find(|p| {
        why.contains("preloading the loadout's modules")
            && why.contains(&format!(
                "ModuleNotFoundError: No module named '{}'",
                p.top_level()
            ))
    });
    match missing {
        Some(p) => {
            eprintln!(
                "\n*** SKIPPED {test}: the loadout '{loadout}' needs '{}', which isn't \
                 installed on this machine: {why}\n",
                p.top_level()
            );
            false
        }
        None => panic!(
            "{test}: the loadout '{loadout}' failed to start, and not for a missing \
             dependency: {why}"
        ),
    }
}

/// A loadout that can't start only because one of its preloaded packages
/// isn't installed is skipped; one that fails any other way (a broken
/// prelude, a bad preload binding) fails the test.
#[tokio::test]
async fn loadout_works_skips_only_a_missing_dependency() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = user_loadouts();
    let set = LoadoutSet::discover(None, None, &[dir.path().to_path_buf()]).unwrap();
    assert!(
        !loadout_works_in(&set, "broken", "this test").await,
        "a missing preloaded package is a skip"
    );
    let failed =
        tokio::spawn(async move { loadout_works_in(&set, "badprelude", "this test").await }).await;
    assert!(
        failed.as_ref().is_err_and(|e| e.is_panic()),
        "a broken prelude fails, not skips: {failed:?}"
    );
}

/// A user loadout dir with: `mini` (json preloaded as `j`, nothing else
/// allowed), `broken` (preloads a module that doesn't exist), `badprelude`
/// (its prelude raises).
fn user_loadouts() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let write = |name: &str, toml: &str, prelude: Option<&str>| {
        let dir = tmp.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Test loadout {name}. Second sentence.\n---\n"),
        )
        .unwrap();
        std::fs::write(dir.join("loadout.toml"), toml).unwrap();
        if let Some(p) = prelude {
            std::fs::write(dir.join("prelude.py"), p).unwrap();
        }
    };
    write("mini", "preload = [\"json as j\"]\n", None);
    write("broken", "preload = [\"scry_no_such_module_xyz\"]\n", None);
    write(
        "badprelude",
        "prelude = \"prelude.py\"\n",
        Some("def setup():\n    raise RuntimeError('prelude exploded')\nsetup()\n"),
    );
    tmp
}

async fn probed(dir: &Path, config: &WorkerConfig) -> LoadoutSet {
    let mut set = LoadoutSet::discover(None, None, &[dir.to_path_buf()]).unwrap();
    set.probe(Arc::new(WorkerExecutor::new(config.clone())))
        .await;
    set
}

// --- the scry_cell tool ----------------------------------------------------------

#[tokio::test]
async fn python_displays_the_last_expression_like_jupyter() {
    let _wd = Watchdog::new(WATCHDOG);
    let rig = Rig::new(worker_config(), options()).await;
    let r = rig.run("nb", "print('hi')\nx = 21\nx * 2").await;
    assert!(!is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        text.starts_with("Cell: nb#1\n\nLoadout: svg (new notebook; preloaded: math"),
        "{text}"
    );
    assert!(text.contains("--- stdout ---\nhi"), "{text}");
    assert!(
        text.contains("--- output 1 (result, text/plain) ---\n42"),
        "{text}"
    );
    let s = sc(&r);
    assert_eq!(
        s["cell"],
        json!({"id": "nb#1", "notebook": "nb", "n": 1, "status": "ok", "loadout": "svg"})
    );
    assert_eq!(s["result"], "42");
    assert_eq!(s["stdout"], "hi\n");
    assert_eq!(s["new_namespace"], true);
    assert_eq!(s["outputs"][0]["kind"], "result");
    assert_eq!(cell_id(&r), "nb#1");

    // `_` holds the last result; state persists; `;` hides the value.
    let r = rig.run("nb", "_ + x").await;
    assert_eq!(sc(&r)["result"], "63", "{r}");
    assert_eq!(sc(&r)["new_namespace"], false);
    assert!(result_text(&r).contains("Loadout: svg\n") || result_text(&r).contains("Loadout: svg"));
    let r = rig.run("nb", "x * 3;").await;
    assert!(sc(&r).get("result").is_none(), "{r}");
    assert_eq!(sc(&r)["outputs"], json!([]));
    // None is not displayed; a statement isn't either.
    let r = rig.run("nb", "None").await;
    assert_eq!(sc(&r)["outputs"], json!([]));
    let r = rig.run("nb", "y = 1").await;
    assert_eq!(sc(&r)["outputs"], json!([]));
    rig.done().await;
}

#[tokio::test]
async fn python_errors_keep_earlier_displays_and_show_the_source_line() {
    let _wd = Watchdog::new(WATCHDOG);
    let rig = Rig::new(worker_config(), options()).await;
    let r = rig
        .run("err", "display('before')\ndef f():\n    return 1 / 0\nf()")
        .await;
    assert!(is_error(&r), "{r}");
    let s = sc(&r);
    assert_eq!(s["cell"]["status"], "error");
    let tb = s["error"].as_str().unwrap();
    assert!(tb.contains("Traceback (most recent call last)"), "{tb}");
    assert!(tb.contains("File \"<cell err#1>\", line 3, in f"), "{tb}");
    assert!(
        tb.contains("return 1 / 0"),
        "the source line is shown: {tb}"
    );
    assert!(tb.contains("ZeroDivisionError"), "{tb}");
    assert!(
        !tb.contains("scry_support"),
        "scry's own frames are hidden: {tb}"
    );
    assert_eq!(s["outputs"][0]["text"], "'before'");
    let text = result_text(&r);
    assert!(text.contains("'before'"), "{text}");
    assert!(
        text.trim_end()
            .ends_with("ZeroDivisionError: division by zero"),
        "{text}"
    );

    // A syntax error points at the cell, not at scry.
    let r = rig.run("err", "x = (").await;
    let tb = sc(&r)["error"].as_str().unwrap().to_string();
    assert!(
        tb.contains("<cell err#2>") && tb.contains("SyntaxError"),
        "{tb}"
    );
    rig.done().await;
}

/// Small PNG and JPEG images, base64-encoded, made here (no PIL needed).
fn test_images() -> (String, String) {
    let img = image::RgbImage::from_fn(12, 8, |x, y| image::Rgb([x as u8 * 20, y as u8 * 30, 99]));
    let mut png = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let mut jpg = std::io::Cursor::new(Vec::new());
    img.write_to(&mut jpg, image::ImageFormat::Jpeg).unwrap();
    (B64.encode(png.into_inner()), B64.encode(jpg.into_inner()))
}

#[tokio::test]
async fn display_uses_every_repr_type() {
    let _wd = Watchdog::new(WATCHDOG);
    let (png, jpg) = test_images();
    let rig = Rig::new(worker_config(), options()).await;
    let code = format!(
        r#"
class Svg:
    def _repr_svg_(self):
        return '<svg xmlns="http://www.w3.org/2000/svg" width="30" height="20"><rect width="30" height="20" fill="blue"/></svg>'
class Png:
    def _repr_png_(self):
        return "{png}"
class Jpeg:
    def _repr_jpeg_(self):
        return "{jpg}"
class Md:
    def _repr_markdown_(self):
        return "**bold** md"
class Tex:
    def _repr_latex_(self):
        return r"$\alpha^2$"
class Js:
    def _repr_json_(self):
        return {{"k": [1, 2]}}
class Html:
    def _repr_html_(self):
        return "<b>html-only</b>"
    def __repr__(self):
        return "Html()"
class Plain:
    def __repr__(self):
        return "Plain-repr"
class Broken:
    def _repr_png_(self):
        raise ValueError("no png today")
    def __repr__(self):
        return "Broken()"
display(Svg(), Png(), Jpeg(), Md(), Tex(), Js(), Html(), Plain(), Broken())
"#
    );
    let r = rig.run("reprs", &code).await;
    assert!(!is_error(&r), "{r}");
    let outs = sc(&r)["outputs"].as_array().unwrap().clone();
    let shown: Vec<(u64, String)> = outs
        .iter()
        .filter(|o| o["inline"] == true)
        .map(|o| {
            (
                o["index"].as_u64().unwrap(),
                o["mime"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (1, "image/png".to_string()),
            (2, "image/png".to_string()),
            (3, "image/jpeg".to_string()),
            (4, "text/markdown".to_string()),
            (5, "text/latex".to_string()),
            (6, "application/json".to_string()),
            (7, "text/plain".to_string()),
            (8, "text/plain".to_string()),
            (9, "text/plain".to_string()),
        ],
        "{outs:#?}"
    );
    let svg_render = outs
        .iter()
        .find(|o| o["index"] == 1 && o["mime"] == "image/png")
        .unwrap();
    assert_eq!(svg_render["rendered"], true);
    assert_eq!(
        (svg_render["width"].as_u64(), svg_render["height"].as_u64()),
        (Some(30), Some(20))
    );
    let png_out = outs
        .iter()
        .find(|o| o["index"] == 2 && o["mime"] == "image/png")
        .unwrap();
    assert_eq!(
        (png_out["width"].as_u64(), png_out["height"].as_u64()),
        (Some(12), Some(8))
    );
    let html = outs.iter().find(|o| o["mime"] == "text/html").unwrap();
    assert_eq!(html["inline"], false);
    assert_eq!(html["text"], "<b>html-only</b>");
    assert!(html["note"].as_str().unwrap().contains("HTML is archived"));
    assert_eq!(
        outs.iter()
            .find(|o| o["mime"] == "application/json")
            .unwrap()["text"],
        r#"{"k": [1, 2]}"#
    );

    let imgs = images(&r);
    let mimes: Vec<&str> = imgs.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(mimes, ["image/png", "image/png", "image/jpeg"]);
    assert_eq!(B64.encode(&imgs[1].1), png, "PNG passes through untouched");
    assert_eq!(B64.encode(&imgs[2].1), jpg, "JPEG passes through untouched");

    let text = result_text(&r);
    assert!(text.contains("**bold** md"), "{text}");
    assert!(text.contains("$\\alpha^2$"), "{text}");
    assert!(text.contains("Plain-repr"), "{text}");
    assert!(
        !text.contains("<b>html-only</b>"),
        "HTML is never shown: {text}"
    );
    let notices = sc(&r)["notices"].as_array().unwrap();
    assert!(
        notices.iter().any(|n| n
            .as_str()
            .unwrap()
            .contains("Broken._repr_png_() raised ValueError: no png today")),
        "{notices:?}"
    );
    assert!(text.contains("no png today"), "{text}");
    rig.done().await;
}

/// A cell that floods notices (many, and big ones) gets a bounded result
/// with a summary, and its worker survives.
#[tokio::test]
async fn a_flood_of_notices_is_bounded_and_the_notebook_lives() {
    let _wd = Watchdog::new(WATCHDOG);
    let rig = Rig::new(worker_config(), options()).await;
    let r = rig
        .run(
            "flood",
            "for i in range(5000):\n    scry.notice(f'n{i}')\nx = 1",
        )
        .await;
    assert!(!is_error(&r), "{r}");
    let notices = sc(&r)["notices"].as_array().unwrap();
    assert!(notices.len() <= 101, "{}", notices.len());
    assert_eq!(notices[0], "n0");
    let last = notices.last().unwrap().as_str().unwrap();
    assert!(last.contains("4900 more notice(s) were dropped"), "{last}");
    // Over the frame limit in total, each under the per-notice cap.
    let r = rig
        .run(
            "flood",
            "for i in range(1100):\n    scry.notice('y' * 65000)\nx += 1",
        )
        .await;
    assert!(!is_error(&r), "{r}");
    assert!(
        sc(&r)["notices"].to_string().contains("were dropped"),
        "{}",
        sc(&r)["notices"]
    );
    let r = rig.run("flood", "x").await;
    assert_eq!(sc(&r)["result"], "2", "the same namespace: {r}");
    rig.done().await;
}

#[tokio::test]
async fn svg_in_python_publishes_the_notebooks_board() {
    let _wd = Watchdog::new(WATCHDOG);
    let rig = Rig::new(worker_config(), options()).await;
    let r = rig.run("drawing", VALID_SVG_CODE).await;
    assert!(!is_error(&r), "{r}");
    let board = &sc(&r)["board"];
    assert_eq!(board["name"], "drawing");
    assert_eq!(board["version"], 1);
    assert_eq!(
        (board["width"].as_u64(), board["height"].as_u64()),
        (Some(40), Some(30))
    );
    assert_eq!(board["inline"], true);
    assert_eq!(images(&r).len(), 1);
    assert!(result_text(&r).contains("--- board ---\nBoard: drawing\nVersion: 1"));
    let list = to_json(
        &rig.client
            .call_tool(rmcp::model::CallToolRequestParams::new("whiteboard_list"))
            .await
            .unwrap(),
    );
    assert!(result_text(&list).contains("drawing | v1 |"), "{list}");
    // A malformed SVG is the cell's error, with the parser's reason.
    let r = rig.run("drawing", MALFORMED_SVG_CODE).await;
    assert!(is_error(&r), "{r}");
    assert!(
        sc(&r)["error"]
            .as_str()
            .unwrap()
            .contains("not well-formed XML"),
        "{r}"
    );
    rig.done().await;
}

#[tokio::test]
async fn timeout_s_bounds_one_cell() {
    let _wd = Watchdog::new(WATCHDOG);
    let rig = Rig::new(worker_config(), options()).await;
    let r = rig
        .py(json!({"notebook": "slow", "code": "n = 0\nwhile True:\n    n += 1", "timeout_s": 1}))
        .await;
    assert!(is_error(&r), "{r}");
    assert_eq!(sc(&r)["cell"]["status"], "interrupted");
    assert!(
        sc(&r)["error"].as_str().unwrap().contains("1s deadline"),
        "{r}"
    );
    for bad in [0, 3601] {
        let r = rig
            .py(json!({"notebook": "slow", "code": "1", "timeout_s": bad}))
            .await;
        assert!(
            result_text(&r).contains("timeout_s must be between 1 and 3600"),
            "{r}"
        );
    }
    rig.done().await;
}

// --- loadouts -----------------------------------------------------------------

#[tokio::test]
async fn a_notebook_keeps_the_loadout_it_was_created_with() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = user_loadouts();
    let config = worker_config();
    let rig = Rig::new(
        config.clone(),
        ServerOptions {
            loadouts: Arc::new(probed(dir.path(), &config).await),
            ..options()
        },
    )
    .await;
    let r = rig.run("bound", "x = 1\nx").await;
    assert_eq!(sc(&r)["cell"]["loadout"], "svg");
    // Naming the same loadout is fine; another is an error, and nothing runs.
    let r = rig
        .py(json!({"notebook": "bound", "code": "x", "loadout": "svg"}))
        .await;
    assert!(!is_error(&r), "{r}");
    let r = rig
        .py(json!({"notebook": "bound", "code": "x = 99", "loadout": "mini"}))
        .await;
    assert!(is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        text.contains("bound to loadout 'svg'") && text.contains("restart: true"),
        "{text}"
    );
    assert!(r.get("structuredContent").is_none(), "no cell ran: {r}");
    let r = rig.run("bound", "x").await;
    assert_eq!(sc(&r)["result"], "1", "the mismatched call didn't run: {r}");
    assert_eq!(sc(&r)["cell"]["n"], 3, "and took no cell number");

    // restart: true with another loadout rebinds, explicitly.
    let r = rig
        .py(json!({"notebook": "bound", "code": "j.dumps([1]), 'x' in dir()", "loadout": "mini", "restart": true}))
        .await;
    assert!(!is_error(&r), "{r}");
    assert_eq!(sc(&r)["cell"]["loadout"], "mini");
    assert_eq!(sc(&r)["result"], "('[1]', False)");
    assert_eq!(sc(&r)["new_namespace"], true);
    let text = result_text(&r);
    assert!(
        text.contains(
            "Restarted as requested: a fresh namespace on loadout 'mini' (it was on 'svg')"
        ),
        "{text}"
    );
    assert!(
        text.contains("restart: true"),
        "the namespace notice says why: {text}"
    );

    // An unknown loadout is a clear error.
    let r = rig
        .py(json!({"notebook": "other", "code": "1", "loadout": "nope"}))
        .await;
    assert!(result_text(&r).contains("unknown loadout 'nope'"), "{r}");
    rig.done().await;
}

#[tokio::test]
async fn restart_true_gives_a_fresh_namespace_and_keeps_the_archive() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let (archive, _) = Archive::open(&tmp.path().join("state")).unwrap();
    let rig = Rig::new(
        worker_config(),
        ServerOptions {
            archive: Some(Arc::new(archive)),
            ..options()
        },
    )
    .await;
    rig.run("r", "x = 1").await;
    let r = rig
        .py(json!({"notebook": "r", "code": "'x' in dir()", "restart": true}))
        .await;
    assert!(!is_error(&r), "{r}");
    assert_eq!(sc(&r)["result"], "False");
    assert_eq!(sc(&r)["cell"]["id"], "r#2", "numbering continues");
    let text = result_text(&r);
    assert!(
        text.contains("Restarted as requested: a fresh namespace on loadout 'svg'."),
        "{text}"
    );
    assert!(
        text.contains("cells.jsonl"),
        "points at the archived cells: {text}"
    );
    let log = std::fs::read_to_string(
        tmp.path()
            .join("state/notebooks")
            .join(encode_name("r"))
            .join("cells.jsonl"),
    )
    .unwrap();
    assert_eq!(log.lines().count(), 2, "{log}");
    rig.done().await;
}

#[tokio::test]
async fn unavailable_loadouts_are_listed_with_the_reason_and_refused() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = user_loadouts();
    let config = worker_config();
    let set = probed(dir.path(), &config).await;
    match set.status("broken", true).unwrap() {
        Status::Unavailable(why) => {
            assert!(
                why.contains("No module named 'scry_no_such_module_xyz'"),
                "{why}"
            )
        }
        s => panic!("broken should be unavailable: {s:?}"),
    }
    match set.status("badprelude", true).unwrap() {
        Status::Unavailable(why) => {
            assert!(
                why.contains("prelude") && why.contains("prelude exploded"),
                "{why}"
            );
            assert!(
                why.contains("line 2, in setup"),
                "with its traceback: {why}"
            );
        }
        s => panic!("badprelude should be unavailable: {s:?}"),
    }
    assert_eq!(set.status("mini", true), Some(Status::Available));
    assert_eq!(set.status("svg", true), Some(Status::Available));

    let rig = Rig::new(
        config,
        ServerOptions {
            loadouts: Arc::new(set),
            ..options()
        },
    )
    .await;
    let i = &rig.instructions;
    assert!(
        i.contains("broken: Test loadout broken. UNAVAILABLE:"),
        "{i}"
    );
    assert!(i.contains("scry_no_such_module_xyz"), "{i}");
    // No guide for what can't be used.
    let guides = rig.client.list_all_resources().await.unwrap();
    let has = |name: &str| {
        guides
            .iter()
            .any(|r| r.uri == scry_mcp::skills::guide_uri(name))
    };
    assert!(has("mini") && !has("broken"), "{guides:?}");
    let enum_ = &rig.tool("scry_cell").input_schema["properties"]["loadout"]["enum"];
    assert!(
        !enum_.as_array().unwrap().iter().any(|v| v == "broken"),
        "{enum_}"
    );
    let r = rig
        .py(json!({"notebook": "b", "code": "1", "loadout": "broken"}))
        .await;
    assert!(is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        text.contains("loadout 'broken' is unavailable")
            && text.contains("scry_no_such_module_xyz"),
        "{text}"
    );
    rig.done().await;
}

/// `scry.guide()` reaches the guides from any client, with or without skills.
#[tokio::test]
async fn a_cell_can_read_the_guides() {
    let _wd = Watchdog::new(WATCHDOG);
    let rig = Rig::new(worker_config(), options()).await;
    let r = rig
        .py(json!({"notebook": "g", "code": "scry.guide()"}))
        .await;
    assert!(!is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(text.contains("# svg:"), "the notebook's loadout: {text}");
    assert!(!text.contains("description: "), "no frontmatter: {text}");
    // What to read next, by the call that shows it.
    for next in [
        r#"scry.guide("svg/examples/labelled_boxes.py")"#,
        r#"scry.guide("science")"#,
    ] {
        assert!(text.contains(next), "{next}: {text}");
    }
    assert!(
        !text.contains(r#"scry.guide("open")"#),
        "the sandbox refuses open: {text}"
    );
    assert_eq!(sc(&r)["result"], "<scry guide svg>", "not sent twice");

    // Every guide and example the footer names can be read.
    let r = rig
        .py(json!({"notebook": "g", "code":
            "import re\nnames = re.findall(r'scry\\.guide\\(\"(.+?)\"\\)', scry.guide())\n\
             all(len(scry.guide(n)) > 50 for n in names), len(names) >= 4"}))
        .await;
    assert_eq!(sc(&r)["result"], "(True, True)", "{r}");

    // A fresh worker has them too.
    let r = rig
        .py(json!({"notebook": "g", "code": "scry.guide()", "restart": true}))
        .await;
    assert!(result_text(&r).contains("# svg:"), "{r}");

    // The quick start and the pattern draw as written.
    let guide = LoadoutSet::builtin().get("svg").unwrap().body().to_string();
    let blocks: Vec<&str> = guide
        .split("```python\n")
        .skip(1)
        .map(|b| b.split("```").next().unwrap())
        .collect();
    for block in [blocks[0], blocks[blocks.len() - 1]] {
        let code: String = block
            .lines()
            .map(|l| {
                format!(
                    "{}\n",
                    l.strip_prefix("   ")
                        .filter(|_| block == blocks[0])
                        .unwrap_or(l)
                )
            })
            .collect();
        let r = rig
            .py(json!({"notebook": "q", "restart": true,
                "code": format!("WIDTH, HEIGHT = 80, 60\n{code}")}))
            .await;
        assert!(!is_error(&r) && !sc(&r)["board"].is_null(), "{code}: {r}");
    }

    let r = rig
        .py(json!({"notebook": "g", "code": "scry.guide('nope')"}))
        .await;
    assert!(is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        text.contains("no guide 'nope'") && text.contains("svg"),
        "{text}"
    );
    rig.done().await;
}

/// Clients that show only tool descriptions still learn what scry is, find
/// it by name and by task, and get to the guide.
#[tokio::test]
async fn tool_descriptions_alone_lead_to_the_guide() {
    let _wd = Watchdog::new(WATCHDOG);
    let rig = Rig::new(worker_config(), options()).await;
    for t in &rig.tools {
        let d = t.description.as_deref().unwrap().to_lowercase();
        assert!(d.contains("scry"), "{}: {d}", t.name);
    }
    let draw = rig.tool("whiteboard_write").description.clone().unwrap();
    for word in ["diagram", "chart", "scry.guide()", "scry_cell"] {
        assert!(draw.contains(word), "{word}: {draw}");
    }
    assert!(rig.instructions.contains("scry.guide()"));
    rig.done().await;
}

#[tokio::test]
async fn open_imports_are_refused_under_the_sandbox() {
    let _wd = Watchdog::new(WATCHDOG);
    let rig = Rig::new(worker_config(), options()).await;
    let r = rig
        .py(json!({"notebook": "o", "code": "1", "loadout": "open"}))
        .await;
    assert!(is_error(&r), "{r}");
    assert!(
        result_text(&r).contains("start scry with --no-sandbox"),
        "{r}"
    );
    assert!(
        rig.instructions.contains("open: Unrestricted Python"),
        "{}",
        rig.instructions
    );
    assert!(
        rig.instructions.contains("--no-sandbox"),
        "{}",
        rig.instructions
    );
    rig.done().await;

    // The executor refuses too: choosing a loadout never turns the sandbox off.
    let ex = WorkerExecutor::new(worker_config());
    let spec = Arc::new(LoadoutSet::builtin().get("open").unwrap().spec());
    match ex.create_with("o", spec.clone()).await {
        Err(ExecError::Request(msg)) => assert!(msg.contains("--no-sandbox"), "{msg}"),
        other => panic!("expected a refusal: {other:?}"),
    }
    assert!(ex.probe(spec).await.unwrap_err().contains("--no-sandbox"));

    // A spec that rebinds __builtins__ would replace the sandboxed
    // builtins: refused by the executor, however the spec was built.
    let spec = Arc::new(NotebookSpec {
        preload: vec![("builtins".into(), Some("__builtins__".into()))],
        ..NotebookSpec::stdlib()
    });
    match ex.create_with("b", spec.clone()).await {
        Err(ExecError::Request(msg)) => assert!(msg.contains("__builtins__"), "{msg}"),
        other => panic!("expected a refusal: {other:?}"),
    }
    assert!(ex.probe(spec).await.unwrap_err().contains("__builtins__"));

    // Without the sandbox it is just Python.
    let rig = Rig::new(open_config(), options()).await;
    let r = rig
        .py(json!({"notebook": "o", "code": "import ctypes\nos.getpid() > 0", "loadout": "open"}))
        .await;
    assert!(!is_error(&r), "{r}");
    assert_eq!(sc(&r)["result"], "True");
    rig.done().await;
}

/// A loadout's prelude that rebinds `__builtins__` would turn the sandbox
/// off for every cell: the worker refuses to start it.
#[tokio::test]
async fn a_prelude_cannot_replace_the_sandboxed_builtins() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("rebind");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: rebind\ndescription: Rebinds builtins.\n---\n",
    )
    .unwrap();
    std::fs::write(dir.join("loadout.toml"), "prelude = \"prelude.py\"\n").unwrap();
    // A copy: the same names, but no longer the sandbox's own object.
    std::fs::write(
        dir.join("prelude.py"),
        "__builtins__ = dict(__builtins__) if isinstance(__builtins__, dict) else \
         vars(__builtins__)\n",
    )
    .unwrap();
    let set = probed(tmp.path(), &worker_config()).await;
    match set.status("rebind", true) {
        Some(Status::Unavailable(why)) => assert!(why.contains("__builtins__"), "{why}"),
        other => panic!("expected the loadout to be unavailable: {other:?}"),
    }
    // Without the sandbox there is nothing to protect.
    let set = probed(tmp.path(), &open_config()).await;
    assert!(
        matches!(set.status("rebind", false), Some(Status::Available)),
        "{:?}",
        set.status("rebind", false)
    );
}

#[tokio::test]
async fn each_loadout_enforces_its_own_allowlist() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = user_loadouts();
    let config = worker_config();
    let rig = Rig::new(
        config.clone(),
        ServerOptions {
            loadouts: Arc::new(probed(dir.path(), &config).await),
            ..options()
        },
    )
    .await;
    let r = rig
        .py(json!({"notebook": "m", "code": "import json\njson.dumps(2)", "loadout": "mini"}))
        .await;
    assert!(
        !is_error(&r),
        "a preloaded package may be imported again: {r}"
    );
    let r = rig.run("m", "import math").await;
    let err = sc(&r)["error"].as_str().unwrap().to_string();
    assert!(
        err.contains("import of 'math' is blocked") && err.contains("Allowed modules: json."),
        "{err}"
    );
    let r = rig.run("s", "import numpy").await;
    assert!(
        sc(&r)["error"]
            .as_str()
            .unwrap()
            .contains("import of 'numpy' is blocked"),
        "{r}"
    );
    let r = rig.run("s", "open('/etc/hostname')").await;
    assert!(
        sc(&r)["error"]
            .as_str()
            .unwrap()
            .contains("open() is disabled"),
        "{r}"
    );
    rig.done().await;

    if loadout_works(
        "plot",
        "each_loadout_enforces_its_own_allowlist (plot part)",
    )
    .await
    {
        let rig = Rig::new(worker_config(), options()).await;
        let r = rig
            .py(json!({"notebook": "p", "code": "import numpy, io\nnumpy.arange(3).sum()", "loadout": "plot"}))
            .await;
        assert!(!is_error(&r), "{r}");
        let r = rig.run("p", "import os").await;
        let err = sc(&r)["error"].as_str().unwrap().to_string();
        assert!(
            err.contains("import of 'os' is blocked") && err.contains("matplotlib"),
            "{err}"
        );
        rig.done().await;
    }
}

#[tokio::test]
async fn whiteboard_binds_new_boards_to_the_default_loadout() {
    let _wd = Watchdog::new(WATCHDOG);
    let dir = user_loadouts();
    let config = worker_config();
    let rig = Rig::new(
        config.clone(),
        ServerOptions {
            loadouts: Arc::new(probed(dir.path(), &config).await),
            default_loadout: "mini".into(),
            ..options()
        },
    )
    .await;
    // The schema describes the default loadout's preloads, not the
    // classic stdlib list.
    let wb = rig.tool("whiteboard_write");
    let code_doc = wb.input_schema["properties"]["code"]["description"]
        .as_str()
        .unwrap();
    assert!(
        code_doc.contains("preimported (mini loadout): j"),
        "{code_doc}"
    );
    assert!(!code_doc.contains("colorsys"), "{code_doc}");
    let code = format!("label = j.dumps('ok')\n{VALID_SVG_CODE}");
    let r = to_json(
        &rig.client
            .call_tool(whiteboard_call("wb", &code))
            .await
            .unwrap(),
    );
    assert!(!is_error(&r), "{r}");
    assert_eq!(r["_meta"]["scry/cell"]["loadout"], "mini");
    let r = rig
        .py(json!({"notebook": "wb", "code": "label", "loadout": "svg"}))
        .await;
    assert!(result_text(&r).contains("bound to loadout 'mini'"), "{r}");
    // whiteboard runs on whatever loadout a notebook already has.
    rig.py(json!({"notebook": "made-by-python", "code": "z = 5", "loadout": "svg"}))
        .await;
    let r = to_json(
        &rig.client
            .call_tool(whiteboard_call(
                "made-by-python",
                &format!("math.floor(z)\n{VALID_SVG_CODE}"),
            ))
            .await
            .unwrap(),
    );
    assert!(!is_error(&r), "{r}");
    assert_eq!(r["_meta"]["scry/cell"]["loadout"], "svg");
    rig.done().await;
}

// --- notebook_close -----------------------------------------------------------

#[tokio::test]
async fn notebook_close_frees_a_slot_and_keeps_the_archive() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let state = tmp.path().join("state");
    let (archive, _) = Archive::open(&state).unwrap();
    let mut config = worker_config();
    config.max_workers = 1;
    let rig = Rig::new(
        config,
        ServerOptions {
            archive: Some(Arc::new(archive)),
            ..options()
        },
    )
    .await;
    assert!(!is_error(&rig.run("a", "x = 1").await));
    let r = rig.run("b", "1").await;
    assert!(result_text(&r).contains("worker limit is reached"), "{r}");

    let r = rig.close("a").await;
    assert!(!is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        text.contains("Closed notebook 'a' (loadout svg)") && text.contains("slot"),
        "{text}"
    );
    let log = state
        .join("notebooks")
        .join(encode_name("a"))
        .join("cells.jsonl");
    assert!(text.contains(&log.display().to_string()), "{text}");
    assert!(log.exists());

    let r = rig.run("b", "2").await;
    assert!(!is_error(&r), "the freed slot is usable: {r}");
    assert!(rig.close("b").await["isError"] != true);

    // Closing what isn't live is an error that says so.
    let r = rig.close("zzz").await;
    assert!(
        is_error(&r) && result_text(&r).contains("no live notebook named 'zzz'"),
        "{r}"
    );
    let r = rig.close("a").await;
    assert!(
        is_error(&r) && result_text(&r).contains("1 earlier cell(s)"),
        "{r}"
    );

    // The next call starts fresh, and says why.
    let r = rig.run("a", "'x' in dir()").await;
    assert_eq!(sc(&r)["result"], "False");
    assert!(result_text(&r).contains("closed (notebook_close)"), "{r}");
    assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
    rig.done().await;
}

// --- display outputs: archive and inline budget --------------------------------

#[tokio::test]
async fn display_outputs_are_archived_and_logged() {
    let _wd = Watchdog::new(WATCHDOG);
    let (png, _) = test_images();
    let tmp = private_dir();
    let state = tmp.path().join("state");
    let (archive, _) = Archive::open(&state).unwrap();
    let rig = Rig::new(
        worker_config(),
        ServerOptions {
            archive: Some(Arc::new(archive)),
            ..options()
        },
    )
    .await;
    let code = format!(
        "class P:\n    def _repr_png_(self):\n        return \"{png}\"\n    def __repr__(self):\n        return 'P()'\ndisplay(P())\n'done'"
    );
    let r = rig.run("arch", &code).await;
    assert!(!is_error(&r), "{r}");
    let nb = state.join("notebooks").join(encode_name("arch"));
    let outs = sc(&r)["outputs"].as_array().unwrap().clone();
    let files: Vec<(&str, &str)> = outs
        .iter()
        .map(|o| {
            (
                o["mime"].as_str().unwrap(),
                o["archive_path"].as_str().unwrap(),
            )
        })
        .collect();
    let expect = |f: &str| nb.join("outputs").join(f).display().to_string();
    assert_eq!(
        files,
        [
            ("image/png", expect("1-1.png").as_str()),
            ("text/plain", expect("1-1.txt").as_str()),
            ("text/plain", expect("1-2.txt").as_str()),
        ]
    );
    assert_eq!(B64.encode(std::fs::read(expect("1-1.png")).unwrap()), png);
    assert_eq!(
        std::fs::read_to_string(expect("1-2.txt")).unwrap(),
        "'done'"
    );
    let entry: Value = serde_json::from_str(
        std::fs::read_to_string(nb.join("cells.jsonl"))
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(entry["loadout"], "svg");
    assert_eq!(entry["tool"], "scry_cell");
    assert_eq!(entry["outputs"][0]["file"], "outputs/1-1.png");
    assert_eq!(entry["outputs"][0]["width"], 12);
    assert_eq!(entry["outputs"][2]["kind"], "result");
    assert_eq!(entry["outputs"][2]["text"], "'done'");
    rig.done().await;
}

#[tokio::test]
async fn oversized_and_excess_images_are_downscaled_or_omitted_with_a_note() {
    let _wd = Watchdog::new(WATCHDOG);
    let tmp = private_dir();
    let state = tmp.path().join("state");
    let (archive, _) = Archive::open(&state).unwrap();
    let rig = Rig::new(
        open_config(),
        ServerOptions {
            archive: Some(Arc::new(archive)),
            ..options()
        },
    )
    .await;
    // A noisy 1400x1400 PNG: about 5.6 MiB, over the 5 MiB inline limit.
    let make_png = r#"
import os, struct, zlib
def png(w, h, data):
    raw = b"".join(b"\x00" + data[y * w * 3:(y + 1) * w * 3] for y in range(h))
    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw, 1)) + chunk(b"IEND", b""))
class Img:
    def __init__(self, w, h, noisy):
        self.w, self.h, self.noisy = w, h, noisy
    def _repr_png_(self):
        data = os.urandom(self.w * self.h * 3) if self.noisy else bytes(self.w * self.h * 3)
        return png(self.w, self.h, data)
"#;
    let r = rig
        .run(
            "big",
            &format!("{make_png}\ndisplay(Img(1400, 1400, True))"),
        )
        .await;
    assert!(!is_error(&r), "{r}");
    let out = &sc(&r)["outputs"][0];
    assert!(out["bytes"].as_u64().unwrap() > 5 << 20, "{out}");
    assert_eq!(out["inline"], true);
    let note = out["note"].as_str().unwrap();
    assert!(
        note.contains("Downscaled") && note.contains("1400x1400"),
        "{note}"
    );
    assert!(
        note.contains(&state.display().to_string()),
        "names the archived original: {note}"
    );
    let imgs = images(&r);
    assert_eq!(imgs.len(), 1);
    assert!(imgs[0].1.len() <= 5 << 20, "{}", imgs[0].1.len());
    let archived = out["archive_path"].as_str().unwrap();
    assert_eq!(
        std::fs::metadata(archived).unwrap().len(),
        out["bytes"].as_u64().unwrap()
    );
    assert!(
        result_text(&r).contains("Downscaled"),
        "the text says so too"
    );

    // More images than a result carries: the rest are left out, with a note.
    let r = rig
        .run("big", "display(*[Img(4, 4, False) for _ in range(10)])")
        .await;
    assert_eq!(images(&r).len(), 8, "{r}");
    let outs = sc(&r)["outputs"].as_array().unwrap();
    let omitted: Vec<_> = outs
        .iter()
        .filter(|o| o["mime"] == "image/png" && o["inline"] == false)
        .collect();
    assert_eq!(omitted.len(), 2);
    assert!(
        omitted[0]["note"]
            .as_str()
            .unwrap()
            .contains("at most 8 images"),
        "{:?}",
        omitted[0]
    );
    rig.done().await;
}

#[tokio::test]
async fn svg_with_a_doctype_is_published_with_its_alt_text() {
    let _wd = Watchdog::new(WATCHDOG);
    let rig = Rig::new(worker_config(), options()).await;
    let code = r#"svg("""<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN"
  "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"/>""")"#;
    let mut call = whiteboard_call("dtd", code);
    call.arguments
        .as_mut()
        .unwrap()
        .insert("alt".into(), json!("a box"));
    let r = to_json(&rig.client.call_tool(call).await.expect("tools/call"));
    assert!(!is_error(&r), "{r}");
    assert_eq!(images(&r).len(), 1, "{r}");
}

// --- matplotlib -----------------------------------------------------------------

#[tokio::test]
async fn plot_loadout_shows_figures_like_the_inline_backend() {
    let _wd = Watchdog::new(WATCHDOG);
    if !loadout_works("plot", "plot_loadout_shows_figures_like_the_inline_backend").await {
        return;
    }
    let tmp = private_dir();
    let state = tmp.path().join("state");
    let (archive, _) = Archive::open(&state).unwrap();
    let rig = Rig::new(
        worker_config(),
        ServerOptions {
            archive: Some(Arc::new(archive)),
            ..options()
        },
    )
    .await;
    let r = rig
        .py(json!({
            "notebook": "fig",
            "loadout": "plot",
            "code": "fig, ax = plt.subplots(figsize=(3, 2))\nax.plot([1, 3, 2]);"
        }))
        .await;
    assert!(!is_error(&r), "{r}");
    let outs = sc(&r)["outputs"].as_array().unwrap();
    let mimes: Vec<&str> = outs.iter().map(|o| o["mime"].as_str().unwrap()).collect();
    assert_eq!(
        mimes,
        ["image/svg+xml", "image/png", "text/plain"],
        "{outs:#?}"
    );
    // The source is archived, not repeated in the result, and matplotlib's
    // DOCTYPE is no error.
    assert!(outs[0].get("text").is_none(), "{:#?}", outs[0]);
    assert!(outs[0].get("note").is_none(), "{:#?}", outs[0]);
    assert!(!r.to_string().contains("SVG parse error"), "{r}");
    assert_eq!(outs[2]["mime"], "text/plain");
    assert!(outs[2]["text"].is_string());
    assert_eq!(outs[1]["inline"], true);
    let imgs = images(&r);
    assert_eq!(imgs.len(), 1);
    assert_eq!(imgs[0].0, "image/png");
    let dir = state
        .join("notebooks")
        .join(encode_name("fig"))
        .join("outputs");
    for f in ["1-1.svg", "1-1.png"] {
        assert!(dir.join(f).metadata().unwrap().len() > 100, "{f} archived");
    }
    // Figures are closed after the cell; display() mid-cell isn't repeated.
    let r = rig
        .run(
            "fig",
            "print(plt.get_fignums())\nf2 = plt.figure()\ndisplay(f2)\nplt.plot([1]);",
        )
        .await;
    assert!(result_text(&r).contains("--- stdout ---\n[]"), "{r}");
    let pngs = sc(&r)["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["mime"] == "image/png")
        .count();
    assert_eq!(pngs, 1, "{r}");
    // plt.show() displays at once.
    let r = rig
        .run("fig", "plt.plot([2, 1])\nplt.show()\nprint('after')")
        .await;
    assert_eq!(images(&r).len(), 1, "{r}");
    assert!(
        !result_text(&r).contains("non-interactive"),
        "no Agg warning: {r}"
    );
    rig.done().await;
}

// --- built-in examples ----------------------------------------------------------

#[tokio::test]
async fn every_builtin_example_runs_clean() {
    let _wd = Watchdog::new(Duration::from_secs(240));
    let set = LoadoutSet::builtin();
    let mut ran = 0;
    for loadout in set.iter() {
        if !loadout_works(
            &loadout.name,
            &format!("every_builtin_example_runs_clean ({})", loadout.name),
        )
        .await
        {
            continue;
        }
        let sandboxed = loadout.name != "open";
        let config = if sandboxed {
            worker_config()
        } else {
            open_config()
        };
        let rig = Rig::new(config, options()).await;
        for example in &loadout.examples {
            let nb = format!(
                "ex-{}-{}",
                loadout.name,
                example.path.replace(['/', '.'], "-")
            );
            let r = rig
                .py(json!({"notebook": nb, "code": example.code, "loadout": loadout.name}))
                .await;
            assert!(!is_error(&r), "{} {}: {r}", loadout.name, example.path);
            let s = sc(&r);
            assert_eq!(
                s["notices"],
                json!([]),
                "{} {}: {r}",
                loadout.name,
                example.path
            );
            assert!(
                s.get("board").is_some() || !s["outputs"].as_array().unwrap().is_empty(),
                "{} {} shows something: {r}",
                loadout.name,
                example.path
            );
            ran += 1;
        }
        rig.done().await;
    }
    assert!(ran >= 2, "at least the svg examples ran");
}

// --- tools/list and instructions ------------------------------------------------

#[tokio::test]
async fn tools_carry_annotations_titles_and_the_loadout_enum() {
    let _wd = Watchdog::new(WATCHDOG);
    for sandbox in [true, false] {
        let config = if sandbox {
            worker_config()
        } else {
            open_config()
        };
        let rig = Rig::new(config, options()).await;
        let names: Vec<_> = rig.tools.iter().map(|t| t.name.to_string()).collect();
        assert_eq!(
            names,
            [
                "notebook_close",
                "scry_cell",
                "whiteboard_delete",
                "whiteboard_list",
                "whiteboard_view",
                "whiteboard_write",
            ]
        );
        for cell_tool in ["scry_cell", "whiteboard_write"] {
            let t = rig.tool(cell_tool);
            let a = t.annotations.as_ref().unwrap();
            assert!(t.title.is_some(), "{cell_tool}");
            assert_eq!(a.read_only_hint, Some(false), "{cell_tool}");
            assert_eq!(a.idempotent_hint, Some(false), "{cell_tool}");
            // The sandbox is advisory: allowed libraries can still write
            // files and reach the network, so these hold either way.
            assert_eq!(
                a.destructive_hint,
                Some(true),
                "{cell_tool} sandbox={sandbox}"
            );
            assert_eq!(
                a.open_world_hint,
                Some(true),
                "{cell_tool} sandbox={sandbox}"
            );
        }
        let code_doc =
            rig.tool("whiteboard_write").input_schema["properties"]["code"]["description"]
                .as_str()
                .unwrap()
                .to_string();
        assert!(
            code_doc.contains("preimported (svg loadout): math, random"),
            "{code_doc}"
        );
        let close = rig.tool("notebook_close").annotations.clone().unwrap();
        assert_eq!(
            (close.destructive_hint, close.idempotent_hint),
            (Some(true), Some(true))
        );
        for name in ["whiteboard_list", "whiteboard_view"] {
            let a = rig.tool(name).annotations.clone().unwrap();
            assert_eq!(a.read_only_hint, Some(true), "{name}");
        }
        let delete = rig.tool("whiteboard_delete").annotations.clone().unwrap();
        assert_eq!(
            (delete.read_only_hint, delete.destructive_hint),
            (Some(false), Some(true))
        );

        let py = rig.tool("scry_cell");
        let loadout = &py.input_schema["properties"]["loadout"];
        let expected: Vec<&str> = if sandbox {
            vec!["plot", "science", "svg"]
        } else {
            vec!["open", "plot", "science", "svg"]
        };
        assert_eq!(loadout["enum"], json!(expected), "sandbox={sandbox}");
        assert_eq!(py.input_schema["required"], json!(["notebook", "code"]));
        let out = py.output_schema.as_ref().unwrap();
        assert_eq!(out["type"], "object");
        let loadout_doc = loadout["description"].as_str().unwrap();
        assert!(loadout_doc.contains("default svg"), "{loadout_doc}");
        assert_eq!(
            loadout_doc.contains("open (unavailable)"),
            sandbox,
            "{loadout_doc}"
        );
        assert!(
            rig.instructions.contains(if sandbox {
                "Python sandbox: ON"
            } else {
                "Python sandbox: OFF"
            }),
            "{}",
            rig.instructions
        );
        rig.done().await;
    }
}

#[tokio::test]
async fn instructions_list_the_loadouts_and_how_to_start() {
    let _wd = Watchdog::new(WATCHDOG);
    let rig = Rig::new(worker_config(), options()).await;
    let i = &rig.instructions;
    assert!(i.contains("whiteboard_write"), "{i}");
    for l in [
        "svg (default): Draw with code.",
        "plot: Charts with matplotlib",
        "science: Numerical and symbolic work",
        "open: Unrestricted Python",
    ] {
        assert!(i.contains(l), "{l}: {i}");
    }
    assert!(
        i.contains("open: Unrestricted Python") && i.contains("UNAVAILABLE"),
        "{i}"
    );
    assert!(
        i.contains("Instance: private") && i.contains("Archive: OFF"),
        "{i}"
    );
    rig.done().await;
}

/// The built-in loadouts' probe times, for the record (`--nocapture`).
#[tokio::test]
async fn worker_startup_latency_per_builtin_loadout() {
    let _wd = Watchdog::new(WATCHDOG);
    let mut set = LoadoutSet::builtin();
    set.probe(Arc::new(WorkerExecutor::new(open_config())))
        .await;
    for name in set.names() {
        eprintln!("loadout {name}: {:?}", set.probe_result(&name).unwrap());
    }
    assert!(matches!(set.status("svg", false), Some(Status::Available)));
}

#[tokio::test]
async fn whiteboard_list_is_one_line_of_text_per_board() {
    let _wd = Watchdog::new(WATCHDOG);
    let rig = Rig::new(worker_config(), options()).await;
    for i in 0..9 {
        let r = rig.run(&format!("b{i}"), VALID_SVG_CODE).await;
        assert!(!is_error(&r), "{r}");
    }
    let list = to_json(
        &rig.client
            .call_tool(rmcp::model::CallToolRequestParams::new("whiteboard_list"))
            .await
            .unwrap(),
    );
    assert!(images(&list).is_empty(), "{list}");
    let text = result_text(&list);
    assert_eq!(text.lines().count(), 9, "{text}");
    for line in text.lines() {
        assert!(line.contains(" | v1 | 40x30 | "), "{line}");
    }
    // Most recently updated first.
    assert!(text.lines().next().unwrap().starts_with("b8 |"), "{text}");
    rig.done().await;
}

#[tokio::test]
async fn image_numbers_count_the_board_image_and_mimebundle_extras_are_noted() {
    let _wd = Watchdog::new(WATCHDOG);
    let (png, _) = test_images();
    let rig = Rig::new(worker_config(), options()).await;
    let code = format!(
        "class B:\n    def _repr_mimebundle_(self, include=None, exclude=None):\n        \
         return {{'image/png': \"{png}\", 'application/vnd.fancy+json': {{}}, 'text/plain': 'B'}}\n\
         display(B())\n{VALID_SVG_CODE}"
    );
    let r = rig.run("num", &code).await;
    assert!(!is_error(&r), "{r}");
    let text = result_text(&r);
    assert!(
        text.contains("Shown: image 1 below"),
        "the board is image 1: {text}"
    );
    assert!(text.contains("image/png 12x8, image 2 below"), "{text}");
    assert_eq!(images(&r).len(), 2);
    let notices = sc(&r)["notices"].to_string();
    assert!(
        notices.contains("skipped unsupported type(s) 'application/vnd.fancy+json'"),
        "{notices}"
    );
    rig.done().await;
}

/// `scry.measure` and `scry.inspect` reach the renderer from a sandboxed
/// cell, and a drawing with a problem says so in its result.
#[tokio::test]
async fn cells_can_measure_and_inspect_and_are_told_what_does_not_fit() {
    let _wd = Watchdog::new(WATCHDOG);
    let rig = Rig::new(worker_config(), options()).await;
    let r = rig
        .run(
            "m",
            r#"
size = scry.measure("whiteboard_delete", 16)
w, h, ascent = size
assert (w, h, ascent) == (size.width, size.height, size.ascent)
assert 100 < w < 200 and ascent < h, size
assert scry.measure("wide", 16, font="monospace", weight="bold").width > 0
def doc(box):
    return (f'<svg xmlns="http://www.w3.org/2000/svg" width="400" height="100">'
            f'<rect id="b" x="100" y="20" width="{box}" height="40" fill="none" stroke="red"/>'
            f'<text x="{100 + box / 2}" y="45" text-anchor="middle" font-family="sans-serif" font-size="16">whiteboard_delete</text></svg>')
box, label = scry.inspect(doc(w + 20))
assert box["kind"] == "shape" and box["id"] == "b" and box["x"] == 100, box
assert label["text"] == "whiteboard_delete" and abs(label["width"] - w) < 1, label
for bad in (lambda: scry.measure("a", 0), lambda: scry.inspect("<svg"), lambda: scry.measure("a", 16, weight="x")):
    try:
        bad()
    except ValueError as e:
        print("refused:", e)
svg(doc(w + 20))
"#,
        )
        .await;
    let s = sc(&r);
    assert_eq!(s["cell"]["status"], "ok", "{r}");
    assert_eq!(s["stdout"].as_str().unwrap().matches("refused:").count(), 3);
    assert_eq!(s["notices"], json!([]), "a box sized to its label fits");

    let r = rig.run("m", "svg(doc(60))").await;
    let notices = sc(&r)["notices"].to_string();
    assert!(
        notices.contains("whiteboard_delete") && notices.contains("wider than"),
        "{r}"
    );
    rig.done().await;
}
