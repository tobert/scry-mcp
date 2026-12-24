//! Loadouts: named Python environments a notebook is bound to when it is
//! created.
//!
//! A loadout is a directory that is also a valid [Agent Skill]:
//!
//! ```text
//! <name>/SKILL.md       YAML frontmatter (name, description) + docs for a model
//! <name>/loadout.toml   preload, imports, allow, prelude, env, rlimits
//! <name>/prelude.py     optional; runs in each new notebook before its first cell
//! <name>/examples/*.py  optional; runnable examples
//! ```
//!
//! `loadout.toml`:
//!
//! ```toml
//! preload = ["numpy as np", "matplotlib.pyplot as plt"]  # imported into the namespace
//! imports = "allowlist"      # or "open" (unrestricted; refused under the sandbox)
//! allow = ["numpy", "io"]    # top-level modules `import` accepts under the sandbox
//! prelude = "prelude.py"
//! [env]                      # set in the worker's environment
//! MPLBACKEND = "Agg"
//! [rlimits]                  # optional, per worker
//! address_space_mib = 4096
//! cpu_seconds = 600
//! ```
//!
//! Built-ins (`svg`, `plot`, `science`, `open`) are compiled into the
//! binary from `loadouts/` in the source tree. User loadouts come from
//! `$XDG_CONFIG_HOME/scry/loadouts/*/` and `--loadouts DIR`; a later one
//! with the same name replaces an earlier one (logged). Every loadout is
//! validated strictly: a malformed one stops startup with an error naming
//! the file.
//!
//! Whether a loadout can actually start (its preload imports, its prelude
//! runs) is found out by [`LoadoutSet::probe`], which starts one worker
//! per loadout at startup. A loadout that fails is listed as unavailable
//! with the reason, never hidden.
//!
//! [Agent Skill]: https://agentskills.io/specification

use crate::exec::{Executor, NotebookSpec, Rlimits};
use anyhow::{Context, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The loadout `whiteboard_write` and `scry_cell` use for a new notebook when none
/// is named, unless `--default-loadout` says otherwise.
pub const DEFAULT_LOADOUT: &str = "svg";

/// `SKILL.md`.
pub const SKILL_FILE: &str = "SKILL.md";
/// `loadout.toml`.
pub const LOADOUT_FILE: &str = "loadout.toml";
/// `examples/`.
pub const EXAMPLES_DIR: &str = "examples";

/// A built-in loadout's files, compiled in.
struct BuiltinFiles {
    name: &'static str,
    skill: &'static str,
    toml: &'static str,
    /// `(file name, contents)` of the prelude, if any.
    prelude: Option<(&'static str, &'static str)>,
    examples: &'static [(&'static str, &'static str)],
}

macro_rules! builtin_file {
    ($path:literal) => {
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/loadouts/", $path))
    };
}

/// Every file under `loadouts/` in the source tree. A test checks that
/// this list and the directory agree.
const BUILTINS: &[BuiltinFiles] = &[
    BuiltinFiles {
        name: "open",
        skill: builtin_file!("open/SKILL.md"),
        toml: builtin_file!("open/loadout.toml"),
        prelude: None,
        examples: &[(
            "environment.py",
            builtin_file!("open/examples/environment.py"),
        )],
    },
    BuiltinFiles {
        name: "plot",
        skill: builtin_file!("plot/SKILL.md"),
        toml: builtin_file!("plot/loadout.toml"),
        prelude: Some(("prelude.py", builtin_file!("plot/prelude.py"))),
        examples: &[
            (
                "histogram_grid.py",
                builtin_file!("plot/examples/histogram_grid.py"),
            ),
            ("two_waves.py", builtin_file!("plot/examples/two_waves.py")),
        ],
    },
    BuiltinFiles {
        name: "science",
        skill: builtin_file!("science/SKILL.md"),
        toml: builtin_file!("science/loadout.toml"),
        prelude: None,
        examples: &[
            (
                "fit_and_table.py",
                builtin_file!("science/examples/fit_and_table.py"),
            ),
            (
                "graph_paths.py",
                builtin_file!("science/examples/graph_paths.py"),
            ),
            (
                "symbolic_calculus.py",
                builtin_file!("science/examples/symbolic_calculus.py"),
            ),
        ],
    },
    BuiltinFiles {
        name: "svg",
        skill: builtin_file!("svg/SKILL.md"),
        toml: builtin_file!("svg/loadout.toml"),
        prelude: None,
        examples: &[
            (
                "labelled_boxes.py",
                builtin_file!("svg/examples/labelled_boxes.py"),
            ),
            (
                "seeded_pattern.py",
                builtin_file!("svg/examples/seeded_pattern.py"),
            ),
        ],
    },
];

/// Where a loadout came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Builtin,
    Dir(PathBuf),
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Origin::Builtin => write!(f, "built-in"),
            Origin::Dir(p) => write!(f, "{}", p.display()),
        }
    }
}

/// How `import` behaves in a notebook (with the sandbox on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Imports {
    /// Only `allow` (and the preloaded packages) can be imported.
    Allowlist,
    /// Anything can be imported, and builtins are unrestricted. Refused
    /// while the sandbox is on.
    Open,
}

/// One `preload` entry: `module` or `module as alias`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preload {
    pub module: String,
    pub alias: Option<String>,
}

impl Preload {
    /// The name it binds in the namespace (`import a.b` binds `a`).
    pub fn binds(&self) -> &str {
        match &self.alias {
            Some(a) => a,
            None => self.top_level(),
        }
    }

    /// The top-level package (`a` for `a.b`).
    pub fn top_level(&self) -> &str {
        self.module.split('.').next().unwrap_or(&self.module)
    }
}

impl std::fmt::Display for Preload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.alias {
            Some(a) => write!(f, "{} as {a}", self.module),
            None => write!(f, "{}", self.module),
        }
    }
}

/// A file a loadout ships: a prelude or an example.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadoutFile {
    /// Relative to the loadout directory (`prelude.py`, `examples/x.py`).
    pub path: String,
    pub code: String,
}

/// A parsed, validated loadout.
#[derive(Debug, Clone)]
pub struct Loadout {
    pub name: String,
    /// One line from SKILL.md's frontmatter.
    pub description: String,
    /// The whole SKILL.md, frontmatter included.
    pub skill_md: String,
    pub preload: Vec<Preload>,
    pub imports: Imports,
    /// As declared (top-level module names).
    pub allow: Vec<String>,
    pub prelude: Option<LoadoutFile>,
    pub env: BTreeMap<String, String>,
    pub rlimits: Rlimits,
    /// Sorted by path.
    pub examples: Vec<LoadoutFile>,
    pub origin: Origin,
}

impl Loadout {
    /// What `import` accepts under the sandbox: `allow` plus the
    /// preloaded packages (sorted, deduplicated). `None` for open imports.
    pub fn allowlist(&self) -> Option<Vec<String>> {
        match self.imports {
            Imports::Open => None,
            Imports::Allowlist => {
                let mut all: Vec<String> = self
                    .allow
                    .iter()
                    .cloned()
                    .chain(self.preload.iter().map(|p| p.top_level().to_string()))
                    .collect();
                all.sort();
                all.dedup();
                Some(all)
            }
        }
    }

    /// SKILL.md's frontmatter as `T`, every field included.
    pub fn frontmatter<T: serde::de::DeserializeOwned>(&self) -> anyhow::Result<T> {
        let (yaml, _) = split_skill(&self.skill_md).map_err(anyhow::Error::msg)?;
        Ok(serde_yaml_ng::from_str(yaml)?)
    }

    /// SKILL.md without its frontmatter.
    pub fn body(&self) -> &str {
        split_skill(&self.skill_md)
            .expect("checked when it was loaded")
            .1
    }

    /// What a worker needs to set up a notebook on this loadout, without the
    /// guides ([`LoadoutSet::guides`]), which cover every loadout.
    pub fn spec(&self) -> NotebookSpec {
        NotebookSpec {
            loadout: self.name.clone(),
            preload: self
                .preload
                .iter()
                .map(|p| (p.module.clone(), p.alias.clone()))
                .collect(),
            allow: self.allowlist(),
            prelude: self.prelude.as_ref().map(|p| {
                (
                    format!("<loadout {} {}>", self.name, p.path),
                    p.code.clone(),
                )
            }),
            guides: Vec::new(),
            env: self
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            rlimits: self.rlimits,
        }
    }
}

/// SKILL.md's frontmatter: the fields the Agent Skills spec defines.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frontmatter {
    name: String,
    description: String,
    #[serde(default)]
    #[allow(dead_code)] // validated by parsing; not used
    license: Option<String>,
    #[serde(default)]
    compatibility: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    metadata: Option<BTreeMap<String, String>>,
    #[serde(default, rename = "allowed-tools")]
    #[allow(dead_code)]
    allowed_tools: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadoutToml {
    #[serde(default)]
    preload: Vec<String>,
    #[serde(default = "default_imports")]
    imports: Imports,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    prelude: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    rlimits: Option<RlimitsToml>,
}

fn default_imports() -> Imports {
    Imports::Allowlist
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RlimitsToml {
    address_space_mib: Option<u64>,
    cpu_seconds: Option<u64>,
}

/// The raw files of one loadout, wherever they came from.
struct Files {
    dir_name: String,
    skill: String,
    toml: String,
    /// Reads `name` (relative to the loadout dir) for the prelude.
    prelude: Option<LoadoutFile>,
    examples: Vec<LoadoutFile>,
    origin: Origin,
}

/// A loadout name per the Agent Skills spec: 1-64 of `a-z0-9-`, no
/// leading, trailing or doubled hyphen.
pub fn validate_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--");
    if ok {
        Ok(())
    } else {
        Err(format!(
            "invalid loadout name {name:?}: use 1-64 lowercase letters, digits and single \
             hyphens, not starting or ending with a hyphen (the Agent Skills name rules)"
        ))
    }
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

fn parse_preload(entry: &str) -> Result<Preload, String> {
    let words: Vec<&str> = entry.split_whitespace().collect();
    let (module, alias) = match words.as_slice() {
        [m] => (*m, None),
        [m, "as", a] => (*m, Some(*a)),
        _ => {
            return Err(format!(
                "preload entry {entry:?} must be \"module\" or \"module as name\""
            ));
        }
    };
    if !module.split('.').all(is_identifier) {
        return Err(format!(
            "preload entry {entry:?}: {module:?} is not a module name"
        ));
    }
    if let Some(a) = alias
        && !is_identifier(a)
    {
        return Err(format!(
            "preload entry {entry:?}: {a:?} is not a Python name"
        ));
    }
    let p = Preload {
        module: module.to_string(),
        alias: alias.map(str::to_string),
    };
    crate::exec::check_preload_binding(&p.module, p.alias.as_deref())
        .map_err(|e| format!("preload entry {entry:?}: {e}"))?;
    Ok(p)
}

/// Split SKILL.md into its YAML frontmatter and body.
fn split_skill(skill: &str) -> Result<(&str, &str), String> {
    let rest = skill
        .strip_prefix("---\n")
        .or_else(|| skill.strip_prefix("---\r\n"))
        .ok_or("SKILL.md must start with a YAML frontmatter block (a first line of ---)")?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Ok((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    Err("SKILL.md's frontmatter has no closing --- line".into())
}

fn parse(files: Files) -> anyhow::Result<Loadout> {
    let where_ = match &files.origin {
        Origin::Builtin => format!("built-in loadout {}", files.dir_name),
        Origin::Dir(p) => p.display().to_string(),
    };
    let skill_path = format!("{where_}/{SKILL_FILE}");
    let toml_path = format!("{where_}/{LOADOUT_FILE}");

    let (yaml, _) = split_skill(&files.skill).map_err(|e| anyhow::anyhow!("{skill_path}: {e}"))?;
    let fm: Frontmatter = serde_yaml_ng::from_str(yaml)
        .with_context(|| format!("{skill_path}: invalid frontmatter"))?;
    validate_name(&fm.name).map_err(|e| anyhow::anyhow!("{skill_path}: {e}"))?;
    if fm.name != files.dir_name {
        bail!(
            "{skill_path}: name {:?} must match its directory name {:?}",
            fm.name,
            files.dir_name
        );
    }
    let description = fm.description.trim().to_string();
    if description.is_empty() || description.chars().count() > 1024 {
        bail!("{skill_path}: description must be 1-1024 characters");
    }
    if let Some(c) = &fm.compatibility
        && c.chars().count() > 500
    {
        bail!("{skill_path}: compatibility must be at most 500 characters");
    }

    let toml: LoadoutToml =
        toml::from_str(&files.toml).with_context(|| format!("{toml_path}: invalid"))?;
    let preload = toml
        .preload
        .iter()
        .map(|e| parse_preload(e))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("{toml_path}: {e}"))?;
    let mut bound = std::collections::HashSet::new();
    for p in &preload {
        if !bound.insert(p.binds().to_string()) {
            bail!(
                "{toml_path}: preload binds {:?} twice",
                p.binds().to_string()
            );
        }
    }
    for a in &toml.allow {
        if !is_identifier(a) {
            bail!(
                "{toml_path}: allow entry {a:?} must be a top-level module name (e.g. \
                 \"scipy\", not \"scipy.stats\")"
            );
        }
    }
    if toml.imports == Imports::Open && !toml.allow.is_empty() {
        bail!(
            "{toml_path}: allow has no effect with imports = \"open\" (everything can be \
             imported); remove it"
        );
    }
    for (k, v) in &toml.env {
        if k.is_empty() || k.contains('=') || k.contains('\0') || v.contains('\0') {
            bail!("{toml_path}: env entry {k:?} is not a valid environment variable");
        }
    }
    let rlimits = match toml.rlimits {
        None => Rlimits::default(),
        Some(r) => {
            if r.address_space_mib == Some(0) || r.cpu_seconds == Some(0) {
                bail!("{toml_path}: rlimits must be greater than zero");
            }
            Rlimits {
                address_space_bytes: r.address_space_mib.map(|m| m.saturating_mul(1 << 20)),
                cpu_seconds: r.cpu_seconds,
            }
        }
    };
    let prelude = match (&toml.prelude, files.prelude) {
        (None, None) => None,
        (Some(name), Some(file)) if *name == file.path => Some(file),
        (Some(name), _) => {
            bail!("{toml_path}: prelude {name:?} must name a file in the loadout directory")
        }
        (None, Some(file)) => bail!(
            "{where_}: has {} but {LOADOUT_FILE} doesn't name it as its prelude",
            file.path
        ),
    };
    if let Some(p) = &prelude
        && p.code.contains('\0')
    {
        bail!("{where_}/{}: contains a NUL byte", p.path);
    }

    Ok(Loadout {
        name: fm.name,
        description,
        skill_md: files.skill,
        preload,
        imports: toml.imports,
        allow: toml.allow,
        prelude,
        env: toml.env,
        rlimits,
        examples: files.examples,
        origin: files.origin,
    })
}

fn builtin(files: &BuiltinFiles) -> Loadout {
    parse(Files {
        dir_name: files.name.to_string(),
        skill: files.skill.to_string(),
        toml: files.toml.to_string(),
        prelude: files.prelude.map(|(path, code)| LoadoutFile {
            path: path.to_string(),
            code: code.to_string(),
        }),
        examples: files
            .examples
            .iter()
            .map(|(path, code)| LoadoutFile {
                path: format!("{EXAMPLES_DIR}/{path}"),
                code: code.to_string(),
            })
            .collect(),
        origin: Origin::Builtin,
    })
    .unwrap_or_else(|e| panic!("built-in loadout {} is invalid: {e:#}", files.name))
}

fn read_utf8(path: &Path) -> anyhow::Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{} is not UTF-8", path.display()))
}

/// The largest `SKILL.md` or example. Every worker is sent all of them, so one
/// huge file would slow or stop every notebook, not just its own loadout's.
const MAX_GUIDE_BYTES: usize = 256 << 10;

fn read_guide(path: &Path) -> anyhow::Result<String> {
    let text = read_utf8(path)?;
    if text.len() > MAX_GUIDE_BYTES {
        bail!(
            "{} is {} bytes; guides and examples can be at most {MAX_GUIDE_BYTES}",
            path.display(),
            text.len()
        );
    }
    Ok(text)
}

/// Read and validate the loadout in directory `dir`.
pub fn load_dir(dir: &Path) -> anyhow::Result<Loadout> {
    let dir_name = dir
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| anyhow::anyhow!("{}: not a usable loadout directory name", dir.display()))?
        .to_string();
    let skill_path = dir.join(SKILL_FILE);
    let toml_path = dir.join(LOADOUT_FILE);
    for required in [&skill_path, &toml_path] {
        if !required.is_file() {
            bail!(
                "{}: a loadout directory needs {SKILL_FILE} and {LOADOUT_FILE}; {} is missing",
                dir.display(),
                required.display()
            );
        }
    }
    let skill = read_guide(&skill_path)?;
    let toml_text = read_utf8(&toml_path)?;
    // Read the prelude the toml names (validated in `parse`).
    let prelude = match toml::from_str::<LoadoutToml>(&toml_text) {
        Ok(LoadoutToml {
            prelude: Some(name),
            ..
        }) => {
            if name.is_empty()
                || name.contains('/')
                || name.starts_with('.')
                || !name.ends_with(".py")
            {
                bail!(
                    "{}: prelude {name:?} must be a .py file name in the loadout directory",
                    toml_path.display()
                );
            }
            Some(LoadoutFile {
                code: read_utf8(&dir.join(&name))?,
                path: name,
            })
        }
        // An invalid toml is reported by `parse`, with context.
        _ => None,
    };
    let mut examples = Vec::new();
    let examples_dir = dir.join(EXAMPLES_DIR);
    if examples_dir.is_dir() {
        let mut names: Vec<String> = std::fs::read_dir(&examples_dir)
            .with_context(|| format!("cannot list {}", examples_dir.display()))?
            .map(|e| {
                e.map(|e| e.file_name().to_string_lossy().into_owned())
                    .with_context(|| format!("cannot list {}", examples_dir.display()))
            })
            .collect::<anyhow::Result<_>>()?;
        names.sort();
        for name in names {
            if !name.ends_with(".py") {
                tracing::warn!(
                    "{}: ignoring {name}: examples are .py files",
                    examples_dir.display()
                );
                continue;
            }
            examples.push(LoadoutFile {
                code: read_guide(&examples_dir.join(&name))?,
                path: format!("{EXAMPLES_DIR}/{name}"),
            });
        }
    }
    parse(Files {
        dir_name,
        skill,
        toml: toml_text,
        prelude,
        examples,
        origin: Origin::Dir(dir.to_path_buf()),
    })
}

/// Whether a loadout can be used, as far as scry knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// Not checked (no probe has run).
    Unchecked,
    /// A worker on it started; how long that took.
    Ready(Duration),
    /// A worker on it failed to start: why.
    Failed(String),
}

/// A loadout's status for this server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Available,
    /// Not checked at startup; the first notebook on it will tell.
    Unchecked,
    Unavailable(String),
}

impl Status {
    pub fn usable(&self) -> bool {
        !matches!(self, Status::Unavailable(_))
    }
}

/// The reason an `imports = "open"` loadout can't be used with the sandbox on.
pub fn open_refusal(name: &str) -> String {
    format!(
        "loadout '{name}' has imports = \"open\" (unrestricted Python), which is refused while \
         the sandbox is on: start scry with --no-sandbox to use it"
    )
}

struct Entry {
    loadout: Arc<Loadout>,
    probe: Probe,
}

/// Every loadout this server knows, by name.
pub struct LoadoutSet {
    entries: BTreeMap<String, Entry>,
}

impl std::fmt::Debug for LoadoutSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.entries.iter().map(|(k, e)| (k, &e.probe)))
            .finish()
    }
}

impl LoadoutSet {
    /// The built-in loadouts, unchecked.
    pub fn builtin() -> Self {
        let entries = BUILTINS
            .iter()
            .map(|f| {
                let l = builtin(f);
                (
                    l.name.clone(),
                    Entry {
                        loadout: Arc::new(l),
                        probe: Probe::Unchecked,
                    },
                )
            })
            .collect();
        Self { entries }
    }

    /// Built-ins, then `$XDG_CONFIG_HOME/scry/loadouts` (`$HOME/.config`
    /// when unset or empty) if it exists, then each of `extra` (which must
    /// exist), later ones replacing earlier ones of the same name.
    pub fn discover(
        xdg_config_home: Option<&OsStr>,
        home: Option<&OsStr>,
        extra: &[PathBuf],
    ) -> anyhow::Result<Self> {
        let mut set = Self::builtin();
        let config = match xdg_config_home.filter(|v| !v.is_empty()) {
            Some(x) => Some(PathBuf::from(x)),
            None => home
                .filter(|h| !h.is_empty())
                .map(|h| Path::new(h).join(".config")),
        };
        match config {
            Some(config) => {
                let dir = config.join("scry").join("loadouts");
                if dir.is_dir() {
                    set.add_dir(&dir)?;
                } else {
                    tracing::debug!("no user loadouts ({} does not exist)", dir.display());
                }
            }
            None => tracing::info!(
                "no user loadout dir: neither XDG_CONFIG_HOME nor HOME is set (use --loadouts)"
            ),
        }
        for dir in extra {
            if !dir.is_dir() {
                bail!("--loadouts {}: not a directory", dir.display());
            }
            set.add_dir(dir)?;
        }
        Ok(set)
    }

    /// Add every loadout in `dir` (each subdirectory is one).
    pub fn add_dir(&mut self, dir: &Path) -> anyhow::Result<()> {
        let mut subdirs = Vec::new();
        for entry in
            std::fs::read_dir(dir).with_context(|| format!("cannot list {}", dir.display()))?
        {
            let entry = entry.with_context(|| format!("cannot list {}", dir.display()))?;
            let path = entry.path();
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            if path.is_dir() {
                subdirs.push(path);
            } else {
                tracing::warn!(
                    "{}: ignoring {}: each loadout is a directory",
                    dir.display(),
                    path.display()
                );
            }
        }
        subdirs.sort();
        for path in subdirs {
            let loadout = load_dir(&path)?;
            self.insert(loadout);
        }
        Ok(())
    }

    /// Add `loadout`, replacing (and logging) one of the same name.
    pub fn insert(&mut self, loadout: Loadout) {
        let name = loadout.name.clone();
        if let Some(old) = self.entries.get(&name) {
            tracing::info!(
                "loadout {name}: {} replaces the {} one",
                loadout.origin,
                old.loadout.origin
            );
        } else {
            tracing::info!("loadout {name}: from {}", loadout.origin);
        }
        self.entries.insert(
            name,
            Entry {
                loadout: Arc::new(loadout),
                probe: Probe::Unchecked,
            },
        );
    }

    pub fn get(&self, name: &str) -> Option<&Arc<Loadout>> {
        self.entries.get(name).map(|e| &e.loadout)
    }

    /// Every loadout, sorted by name.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<Loadout>> {
        self.entries.values().map(|e| &e.loadout)
    }

    pub fn names(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    pub fn probe_result(&self, name: &str) -> Option<&Probe> {
        self.entries.get(name).map(|e| &e.probe)
    }

    /// Whether `name` can be used on a server with the sandbox on or off,
    /// and if not, why.
    pub fn status(&self, name: &str, sandbox: bool) -> Option<Status> {
        let e = self.entries.get(name)?;
        if sandbox && e.loadout.imports == Imports::Open {
            return Some(Status::Unavailable(open_refusal(name)));
        }
        Some(match &e.probe {
            Probe::Unchecked => Status::Unchecked,
            Probe::Ready(_) => Status::Available,
            Probe::Failed(why) => Status::Unavailable(why.clone()),
        })
    }

    /// Names of loadouts that aren't known to be unavailable, sorted.
    pub fn usable_names(&self, sandbox: bool) -> Vec<String> {
        self.entries
            .keys()
            .filter(|n| self.status(n, sandbox).is_some_and(|s| s.usable()))
            .cloned()
            .collect()
    }

    /// What `scry.guide` offers: each usable loadout's guide, ending with
    /// what to read next, and each example as `<loadout>/examples/<file>`.
    pub fn guides(&self, sandbox: bool) -> Vec<(String, String)> {
        let names = self.usable_names(sandbox);
        let mut all = Vec::new();
        for name in &names {
            let l = &self.entries[name].loadout;
            let call = |n: &str| format!("`scry.guide(\"{n}\")`");
            let examples: Vec<String> = l
                .examples
                .iter()
                .map(|e| format!("{name}/{}", e.path))
                .collect();
            let mut text = l.body().trim().to_string();
            text.push_str("\n\n## Read next\n");
            if !examples.is_empty() {
                let calls: Vec<_> = examples.iter().map(|n| call(n)).collect();
                text.push_str(&format!("\n- Examples: {}", calls.join(", ")));
            }
            let others: Vec<_> = names
                .iter()
                .filter(|n| *n != name)
                .map(|n| call(n))
                .collect();
            if !others.is_empty() {
                text.push_str(&format!("\n- Other loadouts: {}", others.join(", ")));
            }
            all.push((name.clone(), text));
            for (n, e) in examples.into_iter().zip(&l.examples) {
                all.push((n, format!("```python\n{}\n```", e.code.trim_end())));
            }
        }
        all
    }

    /// Start one worker per loadout (in parallel, each bounded by the
    /// executor's startup timeout) and record which ones start. Loadouts
    /// refused under the sandbox aren't started.
    pub async fn probe(&mut self, executor: Arc<dyn Executor>) {
        let sandbox = executor.sandboxed();
        let mut tasks = tokio::task::JoinSet::new();
        for (name, e) in &self.entries {
            if sandbox && e.loadout.imports == Imports::Open {
                continue;
            }
            let spec = Arc::new(e.loadout.spec());
            let executor = executor.clone();
            let name = name.clone();
            tasks.spawn(async move { (name, executor.probe(spec).await) });
        }
        while let Some(joined) = tasks.join_next().await {
            let (name, result) = match joined {
                Ok(r) => r,
                Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
                Err(e) => panic!("a loadout probe was cancelled: {e}"),
            };
            let probe = match result {
                Ok(took) => {
                    tracing::info!(
                        "loadout {name}: available (worker ready in {:.2}s)",
                        took.as_secs_f64()
                    );
                    Probe::Ready(took)
                }
                Err(why) => {
                    tracing::warn!("loadout {name}: UNAVAILABLE: {why}");
                    Probe::Failed(why)
                }
            };
            if let Some(e) = self.entries.get_mut(&name) {
                e.probe = probe;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(name: &str, skill: &str, toml: &str) -> Files {
        Files {
            dir_name: name.into(),
            skill: skill.into(),
            toml: toml.into(),
            prelude: None,
            examples: vec![],
            origin: Origin::Builtin,
        }
    }

    const SKILL: &str = "---\nname: t\ndescription: A test loadout.\n---\n\n# t\n";

    #[test]
    fn builtins_parse_and_are_sorted() {
        let set = LoadoutSet::builtin();
        assert_eq!(set.names(), ["open", "plot", "science", "svg"]);
        for l in set.iter() {
            assert!(!l.description.is_empty());
            assert!(!l.examples.is_empty(), "{} has examples", l.name);
        }
    }

    #[test]
    fn builtin_list_matches_the_source_tree() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("loadouts");
        let mut on_disk = Vec::new();
        for dir in std::fs::read_dir(&root).unwrap() {
            let dir = dir.unwrap().path();
            let name = dir.file_name().unwrap().to_str().unwrap().to_string();
            let disk = load_dir(&dir).unwrap();
            let compiled = LoadoutSet::builtin()
                .get(&name)
                .cloned()
                .unwrap_or_else(|| {
                    panic!("loadouts/{name} is not compiled in: add it to BUILTINS")
                });
            assert_eq!(disk.skill_md, compiled.skill_md, "{name}");
            assert_eq!(disk.prelude, compiled.prelude, "{name}");
            assert_eq!(disk.examples, compiled.examples, "{name}: examples");
            on_disk.push(name);
        }
        on_disk.sort();
        assert_eq!(on_disk, LoadoutSet::builtin().names());
    }

    #[test]
    fn svg_is_the_classic_stdlib_set() {
        let set = LoadoutSet::builtin();
        let svg = set.get("svg").unwrap();
        let modules: Vec<_> = svg.preload.iter().map(|p| p.module.as_str()).collect();
        assert_eq!(modules, crate::exec::SAFE_MODULES);
        let mut safe: Vec<_> = crate::exec::SAFE_MODULES
            .iter()
            .map(|s| s.to_string())
            .collect();
        safe.sort();
        assert_eq!(svg.allowlist().unwrap(), safe);
        assert_eq!(svg.spec(), crate::exec::NotebookSpec::stdlib());
    }

    #[test]
    fn open_is_refused_under_the_sandbox_only() {
        let set = LoadoutSet::builtin();
        match set.status("open", true).unwrap() {
            Status::Unavailable(why) => assert!(why.contains("--no-sandbox"), "{why}"),
            s => panic!("{s:?}"),
        }
        assert!(!set.usable_names(true).contains(&"open".to_string()));
        assert_eq!(set.status("open", false), Some(Status::Unchecked));
        assert!(set.usable_names(false).contains(&"open".to_string()));
    }

    #[test]
    fn preload_entries_parse_strictly() {
        let p = parse_preload("matplotlib.pyplot as plt").unwrap();
        assert_eq!(p.module, "matplotlib.pyplot");
        assert_eq!(p.binds(), "plt");
        assert_eq!(parse_preload("os.path").unwrap().binds(), "os");
        for bad in [
            "",
            "a as",
            "a as b c",
            "from a import b",
            "a-b",
            "a as 1x",
            "a..b",
        ] {
            assert!(parse_preload(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn allowlist_includes_preloaded_packages() {
        let l = parse(files(
            "t",
            SKILL,
            "preload = [\"numpy as np\", \"matplotlib.pyplot as plt\"]\nallow = [\"io\"]\n",
        ))
        .unwrap();
        assert_eq!(l.allowlist().unwrap(), ["io", "matplotlib", "numpy"]);
    }

    #[test]
    fn malformed_loadouts_are_errors_naming_the_file() {
        let cases: &[(&str, &str, &str)] = &[
            ("no frontmatter", "# t\n", "loadout.toml"),
            (
                "unclosed frontmatter",
                "---\nname: t\ndescription: x\n",
                "SKILL.md",
            ),
            (
                "unknown frontmatter field",
                "---\nname: t\ndescription: x\nflavor: mint\n---\n",
                "SKILL.md",
            ),
            ("missing description", "---\nname: t\n---\n", "SKILL.md"),
            (
                "name mismatch",
                "---\nname: other\ndescription: x\n---\n",
                "SKILL.md",
            ),
            (
                "bad name",
                "---\nname: T_t\ndescription: x\n---\n",
                "SKILL.md",
            ),
        ];
        for (what, skill, file) in cases {
            let err = parse(files("t", skill, "")).expect_err(what);
            let msg = format!("{err:#}");
            assert!(
                msg.contains(file) || msg.contains("SKILL.md"),
                "{what}: {msg}"
            );
        }
        let tomls: &[(&str, &str)] = &[
            ("unknown key", "preloads = []\n"),
            ("bad imports", "imports = \"some\"\n"),
            ("dotted allow", "allow = [\"scipy.stats\"]\n"),
            ("open with allow", "imports = \"open\"\nallow = [\"x\"]\n"),
            ("bad preload", "preload = [\"from x import y\"]\n"),
            ("duplicate binding", "preload = [\"a as x\", \"b as x\"]\n"),
            (
                "binding __builtins__",
                "preload = [\"builtins as __builtins__\"]\n",
            ),
            ("binding a dunder", "preload = [\"json as __name__\"]\n"),
            ("a dunder package", "preload = [\"__phony__.x\"]\n"),
            ("zero rlimit", "[rlimits]\ncpu_seconds = 0\n"),
            ("unknown rlimit", "[rlimits]\nstack = 1\n"),
            ("missing prelude", "prelude = \"p.py\"\n"),
            ("not toml", "preload = [\n"),
        ];
        for (what, toml) in tomls {
            let err = parse(files("t", SKILL, toml)).expect_err(what);
            let msg = format!("{err:#}");
            assert!(msg.contains("loadout.toml"), "{what}: {msg}");
        }
    }

    #[test]
    fn names_follow_the_agent_skills_rules() {
        for ok in ["svg", "a", "plot-2d", "x9"] {
            validate_name(ok).unwrap();
        }
        let long = "a".repeat(65);
        for bad in ["", "-a", "a-", "a--b", "A", "a_b", "a b", long.as_str()] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
    }

    fn write_loadout(root: &Path, name: &str, toml: &str) -> PathBuf {
        let dir = root.join(name);
        std::fs::create_dir_all(dir.join("examples")).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: User {name}.\n---\nDocs.\n"),
        )
        .unwrap();
        std::fs::write(dir.join("loadout.toml"), toml).unwrap();
        std::fs::write(dir.join("examples/one.py"), "1 + 1\n").unwrap();
        dir
    }

    #[test]
    fn user_dirs_override_builtins_and_each_other() {
        let tmp = tempfile::tempdir().unwrap();
        let xdg = tmp.path().join("xdg");
        write_loadout(&xdg.join("scry/loadouts"), "svg", "preload = [\"math\"]\n");
        let extra = tmp.path().join("extra");
        write_loadout(&extra, "svg", "preload = [\"json\"]\n");
        write_loadout(&extra, "mine", "prelude = \"p.py\"\n");
        std::fs::write(extra.join("mine/p.py"), "X = 1\n").unwrap();
        std::fs::write(extra.join("README"), "not a loadout").unwrap();

        let set = LoadoutSet::discover(Some(xdg.as_os_str()), None, &[]).unwrap();
        assert_eq!(set.get("svg").unwrap().preload[0].module, "math");
        assert_eq!(
            set.get("svg").unwrap().origin,
            Origin::Dir(xdg.join("scry/loadouts/svg"))
        );

        let set = LoadoutSet::discover(Some(xdg.as_os_str()), None, std::slice::from_ref(&extra))
            .unwrap();
        assert_eq!(set.get("svg").unwrap().preload[0].module, "json");
        let mine = set.get("mine").unwrap();
        assert_eq!(mine.prelude.as_ref().unwrap().code, "X = 1\n");
        assert_eq!(mine.examples[0].path, "examples/one.py");
        assert_eq!(set.names(), ["mine", "open", "plot", "science", "svg"]);

        // HOME/.config when XDG_CONFIG_HOME is unset or empty.
        let home = tmp.path().join("home");
        write_loadout(&home.join(".config/scry/loadouts"), "homey", "");
        let set = LoadoutSet::discover(Some(OsStr::new("")), Some(home.as_os_str()), &[]).unwrap();
        assert!(set.get("homey").is_some());
    }

    #[test]
    fn a_malformed_user_loadout_stops_discovery_naming_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = write_loadout(tmp.path(), "broken", "imports = \"sometimes\"\n");
        let err = LoadoutSet::discover(None, None, &[tmp.path().to_path_buf()])
            .expect_err("malformed loadout");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&dir.join("loadout.toml").display().to_string()),
            "{msg}"
        );
        // A directory without the two files is an error too, not a skip.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("empty")).unwrap();
        let err = LoadoutSet::discover(None, None, &[tmp.path().to_path_buf()])
            .expect_err("empty loadout dir");
        assert!(format!("{err:#}").contains("SKILL.md"), "{err:#}");
        // And a missing --loadouts dir.
        let err =
            LoadoutSet::discover(None, None, &[tmp.path().join("nope")]).expect_err("missing dir");
        assert!(format!("{err:#}").contains("not a directory"), "{err:#}");
    }

    #[test]
    fn an_oversized_guide_or_example_is_refused_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = write_loadout(tmp.path(), "big", "");
        let example = dir.join(EXAMPLES_DIR).join("huge.py");
        std::fs::write(&example, "#".repeat(MAX_GUIDE_BYTES)).unwrap();
        load_dir(&dir).unwrap();
        std::fs::write(&example, "#".repeat(MAX_GUIDE_BYTES + 1)).unwrap();
        let e = load_dir(&dir).unwrap_err().to_string();
        assert!(e.contains("huge.py") && e.contains("at most"), "{e}");
    }

    #[test]
    fn a_guide_is_the_body_without_frontmatter_whatever_the_line_endings() {
        let skill = "---\nname: x\ndescription: d\n---\n# Body\n\n---\nmore\n";
        assert_eq!(split_skill(skill).unwrap().1, "# Body\n\n---\nmore\n");
        let crlf = skill.replace('\n', "\r\n");
        assert_eq!(
            split_skill(&crlf).unwrap().1,
            "# Body\r\n\r\n---\r\nmore\r\n"
        );
    }
}
