//! TOML + Tera config schema.
//!
//! Two layers:
//! - [`Config`]: the raw TOML deserialization target.
//! - [`ResolvedConfig`]: [`Config`] + pre-compiled regex patterns + validated
//!   cross-references. Everything you actually want to use at dispatch time.
//!
//! Tera expansion happens at dispatch time (not load time) because rule.group
//! and todoke.* templates can reference per-input context.
//!
//! A config file may pull in other files with a root-level `include = [...]`;
//! see [`load_file`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context as _, Result, anyhow};
use directories::BaseDirs;
use regex::Regex;
use serde::Deserialize;
use toml_parser::{Source, lexer::TokenKind};

use crate::input::InputKind;

pub const DEFAULT_CONFIG_TOML: &str = include_str!("../assets/default.toml");

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub vars: BTreeMap<String, toml::Value>,
    /// Scalar tool-wide settings (`[options]`). Currently the background
    /// auto-update behaviour.
    #[serde(default)]
    pub options: Options,
    /// Named targets for delivery. Keyed by handler name, referenced from
    /// `rule.to`.
    #[serde(default)]
    pub todoke: BTreeMap<String, Target>,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

/// Tool-wide scalar settings under `[options]`.
#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
pub struct Options {
    /// Background auto-update behaviour. Defaults to [`AutoUpdateMode::Install`]
    /// (opt-out silent install). Overridden at runtime by the
    /// `TODOKE_NO_AUTOUPDATE` env kill-switch, which always wins.
    #[serde(default)]
    pub auto_update: AutoUpdateMode,
    /// Throttle interval between background update checks (humantime, e.g.
    /// `"24h"` / `"1d"` / `"30m"`). Unset => 24h. An unparseable value falls
    /// back to the 24h default at runtime.
    #[serde(default)]
    pub update_interval: Option<String>,
}

/// How todoke handles a newer GitHub release found in the background.
#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AutoUpdateMode {
    /// Never check for or install updates.
    Off,
    /// Check in the background and print a one-line banner when a newer
    /// release exists, but never install it.
    Notify,
    /// Silently download + swap the binary in the background (the default).
    /// The running process keeps the old binary; the new version applies on
    /// the next launch.
    #[default]
    Install,
}

/// A named delivery target. Describes what happens when a rule picks this
/// entry: a command to spawn, optional per-mode arg lists, and optional
/// neovim-specific fields when `kind = "neovim"`.
#[derive(Debug, Clone, Deserialize)]
pub struct Target {
    /// `"exec"` (default) spawns `command` with the resolved args.
    /// `"neovim"` enables msgpack-RPC reuse of a running nvim on `listen`.
    #[serde(default)]
    pub kind: TargetKind,
    pub command: String,
    #[serde(default)]
    pub listen: Option<String>,
    /// Per-mode arg lists. `args.default` (if present) is the fallback when
    /// the rule's `mode` has no matching key in this map.
    #[serde(default)]
    pub args: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Controls whether the exec backend appends each input's display
    /// string as a trailing positional arg after the rendered `args` list.
    ///
    /// - `None` / omitted (**auto**, the default): appended **unless** any
    ///   `args` template references `{{ input }}` / `{{ file_* }}` /
    ///   `{{ url_* }}` — in which case the trailing append is skipped so
    ///   the same value isn't passed twice. `{{ cap.* }}` is **not** a
    ///   signal (cap can be used for extraction unrelated to input
    ///   reconstruction).
    /// - `Some(true)`: force append regardless of templates.
    /// - `Some(false)`: force skip regardless of templates.
    #[serde(default)]
    pub append_inputs: Option<bool>,
    /// Controls whether passthrough-rule argv (`+42`, `-c :set …`, …) is
    /// appended after the rendered `args` list. Same auto / true / false
    /// semantics as [`Self::append_inputs`], but the auto trigger is
    /// a `{{ passthrough }}` reference (any form).
    #[serde(default)]
    pub append_passthrough: Option<bool>,
    /// Set to `true` when the handler is a **GUI** application (neovide,
    /// nvim-qt, vscode, firefox, …). On Windows, detached spawns then use
    /// `CREATE_NO_WINDOW + DETACHED_PROCESS` instead of the default
    /// `cmd /c start` wrapper, so no transient cmd window flashes before
    /// the GUI appears. On Unix this flag is a no-op.
    ///
    /// Leave unset / `false` for console / TUI handlers (nvim in a terminal,
    /// helix, bat, …) — those rely on the fresh console window that
    /// `cmd /c start` allocates.
    #[serde(default)]
    pub gui: bool,
}

impl Target {
    /// Look up the arg list for a given mode, falling back to `args.default`
    /// and then to an empty list.
    pub fn args_for(&self, mode: &str) -> &[String] {
        self.args
            .get(mode)
            .or_else(|| self.args.get("default"))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    #[default]
    Exec,
    Neovim,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Rule {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(rename = "match")]
    pub match_: StringOrVec,
    /// Negative filter. When any `exclude` pattern hits the input, this rule
    /// does NOT apply even if `match` hits — todoke keeps looking at
    /// subsequent rules. Accepts a single pattern or an array.
    #[serde(default)]
    pub exclude: Option<StringOrVec>,
    /// Name of a `[todoke.<name>]` entry to deliver the matched input to.
    /// Tera-templated — `to = "{{ vars.gui }}"` works.
    ///
    /// **Optional only for `passthrough = true` rules.** A passthrough
    /// rule with no `to` acts as "collect argv, let another rule decide
    /// the target": at Phase 2b, the passthrough is merged into the
    /// already-built batch that shares its resolved `group` (target
    /// isn't required to match). If no such batch exists, the
    /// passthrough is dropped with a warning. Useful for generic flag
    /// rules like `match = '^[-+]'` that should ride along with whoever
    /// the other rules decided to deliver to.
    ///
    /// Normal (non-passthrough) rules and joined rules still require `to`.
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    /// Free-form mode string. For `kind = "neovim"` the reserved values
    /// `"remote"` and `"new"` select RPC reuse vs fresh spawn. For
    /// `kind = "exec"` the value is used purely to pick the matching
    /// `target.args.<mode>` list.
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub sync: bool,
    /// Restrict which [`crate::input::InputKind`]s this rule can match.
    /// Accepts a single kind (`"file"`) or an array (`["file", "raw"]`).
    /// Omitted = no restriction (all kinds allowed).
    ///
    /// Needed because auto-detection treats bare words like `HEAD` / `main`
    /// as files — a rule that wants to handle those as git refs should set
    /// `input_type = "raw"` so it only fires for `--as raw HEAD`.
    #[serde(default)]
    pub input_type: Option<InputTypes>,
    /// When true, this rule matches against the space-joined argv (all
    /// inputs concatenated) instead of each input individually. On a hit,
    /// the named capture `input` is re-classified via `Input::from_arg`
    /// and becomes the sole input of the resulting batch; the remaining
    /// captures are available to the target's arg templates as
    /// `{{ cap.<name> }}`.
    ///
    /// Designed for the `$EDITOR=todoke +42 file.txt` pattern where the
    /// caller passes editor-specific flags ahead of the file. Mutually
    /// exclusive with `passthrough`.
    #[serde(default)]
    pub joined: bool,
    /// When true, inputs matched by this rule are NOT opened (no `:edit`,
    /// no URL open, no positional append). Instead, the raw argv string is
    /// injected into the target's start-up argv as a passthrough flag.
    /// Use for rules like `match = '^[-+]'` that catch editor flags
    /// (`+42`, `-c :set ft=...`) and forward them verbatim to the handler
    /// command line.
    ///
    /// Mutually exclusive with `joined` (joined achieves the same effect
    /// via capture-driven arg templates).
    #[serde(default)]
    pub passthrough: bool,
    /// Number of following argv items to **also** forward as passthrough
    /// when this rule matches. Only meaningful when `passthrough = true`.
    ///
    /// Designed for spaced-value editor flags like `-c :set ft=md` where
    /// the value (`:set ft=md`) is its own argv. With `consumes = 1`,
    /// matching `^-c$` on the flag pulls the next argv along so both
    /// strings reach the target's start-up command line intact.
    #[serde(default)]
    pub consumes: usize,
    /// Regex. When set, `-p a.txt b.txt c.txt` style multi-value flags
    /// can be absorbed wholesale: the passthrough rule matches `-p`,
    /// then todoke keeps eating argv until one matches this regex
    /// (or argv ends). The stopper argv itself is NOT consumed.
    ///
    /// Typical values: `'^[-+]'` (stop at next flag), `'^--$'` (stop at
    /// GNU separator). Mutually exclusive with `consumes` and
    /// `consumes_rest`; only valid when `passthrough = true`.
    #[serde(default)]
    pub consumes_until: Option<String>,
    /// Consume every remaining argv as part of this passthrough. Useful
    /// for "trailing args are all for this target" patterns.
    ///
    /// Mutually exclusive with `consumes` and `consumes_until`; only
    /// valid when `passthrough = true`.
    #[serde(default)]
    pub consumes_rest: bool,
}

/// One or many [`InputKind`]s — mirrors [`StringOrVec`] so TOML users can
/// write `input_type = "raw"` or `input_type = ["file", "raw"]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum InputTypes {
    One(InputKind),
    Many(Vec<InputKind>),
}

impl InputTypes {
    pub fn contains(&self, kind: InputKind) -> bool {
        match self {
            InputTypes::One(k) => *k == kind,
            InputTypes::Many(v) => v.contains(&kind),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

impl StringOrVec {
    pub fn as_slice(&self) -> Vec<&str> {
        match self {
            StringOrVec::One(s) => vec![s.as_str()],
            StringOrVec::Many(v) => v.iter().map(String::as_str).collect(),
        }
    }
}

pub const DEFAULT_GROUP: &str = "default";
pub const DEFAULT_MODE: &str = "remote";

fn default_mode() -> String {
    DEFAULT_MODE.to_string()
}

fn is_template(s: &str) -> bool {
    s.contains("{{") || s.contains("{%")
}

/// Config + ahead-of-time regex compilation + cross-reference validation.
#[derive(Debug)]
pub struct ResolvedConfig {
    pub raw: Config,
    pub rule_regexes: Vec<Vec<Regex>>,
    /// Parallel to [`Self::rule_regexes`]. Empty Vec for rules without an
    /// `exclude` clause.
    pub rule_excludes: Vec<Vec<Regex>>,
    /// Parallel to [`Self::rule_regexes`]. `Some` when the rule has
    /// `consumes_until`, else `None`.
    pub rule_consumes_until: Vec<Option<Regex>>,
}

impl ResolvedConfig {
    pub fn rule(&self, idx: usize) -> &Rule {
        &self.raw.rules[idx]
    }

    pub fn target(&self, name: &str) -> Result<&Target> {
        self.raw
            .todoke
            .get(name)
            .ok_or_else(|| anyhow!("rule references unknown todoke target: {name}"))
    }

    fn compile(raw: Config) -> Result<Self> {
        // validate rule.to references; skip rules whose `to` is a Tera
        // template (e.g. `"{{ vars.gui }}"`) — those resolve at dispatch time
        // and the dispatcher surfaces a clear error if the rendered name is
        // still not a known target.
        for (i, rule) in raw.rules.iter().enumerate() {
            if rule.joined && rule.passthrough {
                return Err(anyhow!(
                    "rule[{i}] ({}) sets both joined = true and passthrough = true — these are mutually exclusive; joined already lets args templates place captures anywhere, so passthrough is redundant",
                    rule.name.as_deref().unwrap_or("<unnamed>"),
                ));
            }
            let consumes_forms = (rule.consumes > 0) as u8
                + rule.consumes_until.is_some() as u8
                + rule.consumes_rest as u8;
            if consumes_forms > 1 {
                return Err(anyhow!(
                    "rule[{i}] ({}) sets more than one of consumes / consumes_until / consumes_rest — pick exactly one",
                    rule.name.as_deref().unwrap_or("<unnamed>"),
                ));
            }
            if consumes_forms > 0 && !rule.passthrough {
                return Err(anyhow!(
                    "rule[{i}] ({}) has consumes* set but passthrough = false — consume options only apply to passthrough rules",
                    rule.name.as_deref().unwrap_or("<unnamed>"),
                ));
            }
            match &rule.to {
                None => {
                    if !rule.passthrough {
                        return Err(anyhow!(
                            "rule[{i}] ({}) has no `to` — only `passthrough = true` rules may omit it (they merge into another rule's batch)",
                            rule.name.as_deref().unwrap_or("<unnamed>"),
                        ));
                    }
                }
                Some(to) => {
                    if is_template(to) {
                        continue;
                    }
                    if !raw.todoke.contains_key(to) {
                        return Err(anyhow!(
                            "rule[{i}] ({}) references unknown todoke target '{}'. Known targets: {}",
                            rule.name.as_deref().unwrap_or("<unnamed>"),
                            to,
                            raw.todoke.keys().cloned().collect::<Vec<_>>().join(", ")
                        ));
                    }
                }
            }
        }

        // compile all match regexes
        let rule_regexes = raw
            .rules
            .iter()
            .enumerate()
            .map(|(i, rule)| {
                rule.match_
                    .as_slice()
                    .iter()
                    .map(|p| {
                        Regex::new(p).with_context(|| {
                            format!("rule[{i}]: failed to compile match pattern '{p}'")
                        })
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .collect::<Result<Vec<_>>>()?;

        // compile all exclude regexes (empty Vec when the rule has no exclude)
        let rule_excludes = raw
            .rules
            .iter()
            .enumerate()
            .map(|(i, rule)| match &rule.exclude {
                None => Ok(Vec::new()),
                Some(patterns) => patterns
                    .as_slice()
                    .iter()
                    .map(|p| {
                        Regex::new(p).with_context(|| {
                            format!("rule[{i}]: failed to compile exclude pattern '{p}'")
                        })
                    })
                    .collect::<Result<Vec<_>>>(),
            })
            .collect::<Result<Vec<_>>>()?;

        let rule_consumes_until = raw
            .rules
            .iter()
            .enumerate()
            .map(|(i, rule)| match &rule.consumes_until {
                None => Ok(None),
                Some(p) => Regex::new(p)
                    .map(Some)
                    .with_context(|| format!("rule[{i}]: failed to compile consumes_until '{p}'")),
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(Self {
            raw,
            rule_regexes,
            rule_excludes,
            rule_consumes_until,
        })
    }
}

/// Resolve which config file todoke should load.
///
/// Priority:
/// 1. Explicit `--config <path>` argument.
/// 2. `$TODOKE_CONFIG` env var.
/// 3. `~/.config/todoke/todoke.toml` on every platform. We deliberately pick
///    the XDG-style layout on Windows too (instead of `%APPDATA%\todoke\`) so
///    the same dotfiles repo works everywhere — the common setup for users
///    of chezmoi / stow / yadm, who put configs under `.config/` on all OSes.
pub fn resolve_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Ok(env_path) = std::env::var("TODOKE_CONFIG") {
        return Ok(PathBuf::from(env_path));
    }
    let home = BaseDirs::new()
        .map(|d| d.home_dir().to_path_buf())
        .ok_or_else(|| anyhow!("could not determine home directory"))?;
    Ok(home.join(".config").join("todoke").join("todoke.toml"))
}

/// Load + parse config. Falls back to the embedded default when the file does
/// not exist (but NOT when it exists and is broken — that should always error).
pub fn load(explicit: Option<&Path>) -> Result<ResolvedConfig> {
    let path = resolve_path(explicit)?;
    if !path.exists() {
        return load_from_str(DEFAULT_CONFIG_TOML);
    }
    let loaded = load_shared(teravars::ConfigSource::path(path.as_path()));
    let raw = match loaded {
        Ok(loaded) if needs_compatibility(&loaded)? => {
            load_file(&path, &mut HashSet::new(), false)?
                .table
                .try_into()
                .context("failed to parse TOML")
        }
        Ok(loaded) => parse_shared(loaded),
        Err(err) => match load_file(&path, &mut HashSet::new(), false) {
            Ok(loaded) if loaded.compat_include || local_binding_error(&err) => {
                loaded.table.try_into().context("failed to parse TOML")
            }
            Err(compat_err) if include_compat_error(&err) => return Err(compat_err),
            _ => return Err(err),
        },
    }
    .with_context(|| format!("failed to parse TOML at {}", path.display()))?;
    ResolvedConfig::compile(raw)
}

// v0.7 does not expand ~, accumulates vars across sibling includes, and
// defers mixed expressions without capturing source-local bindings.
fn needs_compatibility(loaded: &teravars::RenderedConfig) -> Result<bool> {
    for source in &loaded.sources {
        if let Some(path) = source.id.as_path() {
            let raw = std::fs::read_to_string(path)?;
            if raw.contains("{%") && compatibility_vars(&raw)?.1 {
                return Ok(true);
            }
        }
        let table: toml::Table = toml::from_str(&source.rendered)?;
        if table
            .get("include")
            .and_then(toml::Value::as_array)
            .is_some_and(|paths| {
                paths
                    .iter()
                    .any(|path| path.as_str().is_some_and(|path| path.starts_with("~/")))
                    || paths.len() > 1
            })
        {
            return Ok(true);
        }
        if !source.is_root && mixed_dispatch_expression(&source.rendered) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn mixed_dispatch_expression(text: &str) -> bool {
    static MIXED: OnceLock<Regex> = OnceLock::new();
    let expr = MIXED.get_or_init(|| Regex::new(r"(?s)\{\{.*?\}\}").expect("static regex"));
    expr.find_iter(text).any(|tag| {
        let words = || {
            tag.as_str()
                .split(|c: char| !c.is_alphanumeric() && c != '_')
        };
        words().any(|word| matches!(word, "vars" | "env"))
            && crate::template::dispatch_names().any(|name| words().any(|word| word == name))
    })
}

fn include_compat_error(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<teravars::Error>(),
        Some(teravars::Error::Io(_) | teravars::Error::Extract(_))
    )
}

fn local_binding_error(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<teravars::Error>(),
        Some(teravars::Error::Render(message))
            if message.contains("cannot be mixed with a load-time local variable")
    )
}

// The shared extractor intentionally skips conditional sections. Existing
// todoke configs can reference vars declared inside those sections.
fn compatibility_vars(text: &str) -> Result<(toml::Table, bool)> {
    static CONTROL_LINE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?m)^[ \t]*\{%[^\r\n]*?%\}[ \t]*\r?$").expect("static regex")
    });
    let vars = teravars::extract_vars(text)?;
    let cleaned = CONTROL_LINE.replace_all(text, "");
    if let Ok(legacy) = teravars::extract_vars(&cleaned) {
        if legacy != vars {
            return Ok((legacy, true));
        }
    }
    Ok((vars, false))
}

/// Alternative loader that parses from an explicit string (useful for tests).
pub fn load_from_str(text: &str) -> Result<ResolvedConfig> {
    let raw = match load_shared(teravars::ConfigSource::string("<config>", text)) {
        Ok(_) if compatibility_vars(text)?.1 => {
            let rendered = prerender_compat(text, toml::Table::new(), None, true)?;
            toml::from_str(&rendered).context("failed to parse TOML")?
        }
        Ok(loaded) => parse_shared(loaded)?,
        Err(err) if local_binding_error(&err) || compatibility_vars(text)?.1 => {
            let rendered = prerender_compat(text, toml::Table::new(), None, true)?;
            toml::from_str(&rendered).context("failed to parse TOML")?
        }
        Err(err) => return Err(err),
    };
    ResolvedConfig::compile(raw)
}

fn parse_shared(loaded: teravars::RenderedConfig) -> Result<Config> {
    if loaded.sources.len() == 1 {
        toml::from_str(loaded.rendered_root().expect("single root"))
    } else {
        loaded.merged.config.try_into()
    }
    .context("failed to parse TOML")
}

fn load_shared(source: teravars::ConfigSource<'_>) -> Result<teravars::RenderedConfig> {
    let mut context = teravars::Context::new();
    context.insert("env", &std::env::vars().collect::<HashMap<_, _>>());
    let options = crate::template::dispatch_load_options();
    let loaded = teravars::load_merged_rendered_with(
        [source],
        &mut crate::template::new_engine(),
        &context,
        &options,
    )
    .map_err(|err| {
        let prefix = match &err {
            teravars::Error::IncludeCycle { .. } => "config file is included more than once",
            teravars::Error::Io(_) => "failed to read config file included from config",
            teravars::Error::Extract(message) if message.contains("`include`") => {
                "invalid `include`"
            }
            teravars::Error::Extract(_) | teravars::Error::Toml(_) => "failed to parse TOML",
            _ => "Tera pre-render failed",
        };
        anyhow::Error::new(err).context(prefix)
    })?;
    let mut identities = HashSet::new();
    for path in loaded
        .sources
        .iter()
        .filter_map(|source| source.id.as_path())
    {
        if !identities.insert(same_file::Handle::from_path(path)?) {
            return Err(anyhow!(
                "config file is included more than once: {}",
                path.display()
            ));
        }
    }
    Ok(loaded)
}

/// A config file after its includes were applied.
struct Loaded {
    /// The file's own text after pre-render.
    rendered: String,
    /// The included files, in order, with this file merged on top.
    table: toml::Table,
    compat_include: bool,
}

/// Load `path` and the files its root-level `include = [...]` names.
///
/// Included files are loaded first, in order, each with its own includes.
/// Their `[vars]` are in scope while `path` itself is pre-rendered, and
/// `path` is then merged on top: tables merge key by key, scalars are
/// replaced, arrays are appended. So the including file overrides what it
/// includes, and `[[rules]]` from included files are matched first.
///
/// Relative include paths resolve against the including file's directory.
/// A file may be loaded only once per config: that rules out cycles, and a
/// file reached twice would append its rules twice.
fn load_file(
    path: &Path,
    visited: &mut HashSet<same_file::Handle>,
    show_only: bool,
) -> Result<Loaded> {
    let identity = same_file::Handle::from_path(path)
        .with_context(|| format!("failed to read config file: {}", path.display()))?;
    if !visited.insert(identity) {
        return Err(anyhow!(
            "config file is included more than once (include cycle or duplicate): {}",
            path.display()
        ));
    }

    let mut text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read config file: {}", path.display()))?;
    let include_context = || format!("invalid `include` in {}", path.display());
    let include = extract_include(&text).with_context(include_context)?;

    let mut table = toml::Table::new();
    let mut compat_include = compatibility_vars(&text)?.1;
    let mut include_toml = None;
    if let Some(include) = include {
        compat_include |= include.paths.len() > 1;
        let mut rendered_paths = Vec::with_capacity(include.paths.len());
        for entry in include.paths {
            let rendered =
                prerender_with(&entry, toml::Table::new(), None).with_context(include_context)?;
            let target = resolve_include(path, &rendered).with_context(include_context)?;
            compat_include |= rendered.starts_with("~/") || rendered.contains('\\');
            let loaded = load_file(&target, visited, false)
                .with_context(|| format!("included from {}", path.display()))?;
            compat_include |= loaded.compat_include;
            teravars::deep_merge(&mut table, loaded.table);
            rendered_paths.push(toml::Value::String(rendered));
        }
        // Expand each path only once, then emit it as a TOML string, not as
        // raw text inside the original quotes (e.g. `C:\Users\...`).
        include_toml = Some(toml::Value::Array(rendered_paths).to_string());
        text.replace_range(include.assignment, "include = {{ __todoke_include_toml }}");
    }

    let inherited = match table.get("vars") {
        Some(toml::Value::Table(vars)) => vars.clone(),
        _ => toml::Table::new(),
    };
    let rendered = prerender_compat(&text, inherited, include_toml.as_deref(), !show_only)
        .with_context(|| format!("Tera pre-render failed for {}", path.display()))?;
    let mut own: toml::Table = if show_only {
        toml::Table::new()
    } else {
        toml::from_str(&rendered)
            .with_context(|| format!("failed to parse TOML at {}", path.display()))?
    };
    own.remove("include");
    teravars::deep_merge(&mut table, own);

    Ok(Loaded {
        rendered,
        table,
        compat_include,
    })
}

/// The text of `path` after pre-render, with the `[vars]` of its includes in
/// scope (what `todoke config show --rendered` prints).
pub fn prerender_file(path: &Path) -> Result<String> {
    match load_shared(teravars::ConfigSource::path(path)) {
        Ok(loaded) if needs_compatibility(&loaded)? => {
            Ok(load_file(path, &mut HashSet::new(), false)?.rendered)
        }
        Ok(loaded) => {
            let raw = std::fs::read_to_string(path)?;
            if teravars::strip_toml_comments(&raw) != raw {
                Ok(load_file(path, &mut HashSet::new(), true)?.rendered)
            } else {
                Ok(loaded.rendered_root().expect("single root").to_owned())
            }
        }
        Err(err) if local_binding_error(&err) => {
            Ok(load_file(path, &mut HashSet::new(), false)?.rendered)
        }
        Err(err) => match load_file(path, &mut HashSet::new(), true) {
            Ok(loaded) if loaded.compat_include || include_compat_error(&err) => {
                let rendered = loaded.rendered;
                if let Err(err) = toml::from_str::<toml::Table>(&rendered) {
                    eprintln!("warning: the rendered config is not valid TOML: {err}");
                }
                Ok(rendered)
            }
            Err(compat_err) if include_compat_error(&err) => Err(compat_err),
            _ => Err(err),
        },
    }
}

struct Include {
    assignment: Range<usize>,
    paths: Vec<String>,
}

/// Read just the root `include` assignment as TOML. Other root values and
/// the first table header can still be surrounded by Tera syntax.
fn extract_include(text: &str) -> Result<Option<Include>> {
    use TokenKind::*;

    #[derive(Deserialize)]
    struct Root {
        include: Vec<String>,
    }

    let mut found = None;
    let mut assignment = None;
    let mut at_start = true;
    let mut depth = 0usize;
    let mut offset = 0;
    let mut assignment_end = None;
    let mut source = Source::new(text);
    let mut tokens = source.lex().peekable();
    while let Some(token) = tokens.next() {
        let kind = token.kind();
        let start = offset + token.span().start();
        if kind == Eof || (depth == 0 && matches!(kind, Comment | Newline)) {
            if let Some(begin) = assignment.take() {
                if found.is_some() {
                    return Err(anyhow!("duplicate `include` key"));
                }
                let end = assignment_end.take().unwrap_or(start);
                let raw = text[begin..end].trim_end_matches([' ', '\t']);
                let root: Root = toml::from_str(raw)
                    .context(r#"expected an array of paths, e.g. include = ["local.toml"]"#)?;
                found = Some(Include {
                    assignment: begin..begin + raw.len(),
                    paths: root.include,
                });
            }
            at_start = true;
            continue;
        }
        if matches!(kind, Whitespace | Comment | Newline) {
            continue;
        }
        if kind == LeftCurlyBracket {
            // The TOML lexer already skipped over strings and comments.
            // Skip standalone Tera syntax before it can lex quotes or brackets
            // inside a tag as TOML.
            let close = match text.as_bytes().get(start + 1) {
                Some(b'%') => "%}",
                Some(b'{') => "}}",
                Some(b'#') => "#}",
                _ => "",
            };
            if !close.is_empty() {
                if close == "#}" && depth == 0 && assignment.is_some() {
                    assignment_end.get_or_insert(start);
                }
                let Some(end) = text[start + 2..].find(close) else {
                    break; // pre-render reports the unclosed tag
                };
                offset = start + 2 + end + close.len();
                source = Source::new(&text[offset..]);
                tokens = source.lex().peekable();
                continue;
            }
        }
        if at_start {
            if kind == LeftSquareBracket {
                break;
            }
            at_start = false;
            if matches!(kind, Atom | BasicString | LiteralString) {
                let mut key = std::borrow::Cow::Borrowed("");
                let mut error = None;
                source.get(token).unwrap().decode_key(&mut key, &mut error);
                if error.is_none() && key == "include" {
                    while tokens.next_if(|t| t.kind() == Whitespace).is_some() {}
                    if tokens.peek().is_some_and(|t| t.kind() == Equals) {
                        assignment = Some(start);
                    }
                }
            }
        }
        match kind {
            LeftSquareBracket | LeftCurlyBracket => depth += 1,
            RightSquareBracket | RightCurlyBracket => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(found)
}

/// Turn a pre-rendered `include` entry into a path.
fn resolve_include(including: &Path, entry: &str) -> Result<PathBuf> {
    let target = match entry.strip_prefix("~/") {
        Some(rest) => BaseDirs::new()
            .map(|dirs| dirs.home_dir().join(rest))
            .ok_or_else(|| anyhow!("could not determine home directory"))?,
        None => PathBuf::from(entry),
    };
    Ok(match including.parent() {
        Some(dir) if target.is_relative() => dir.join(target),
        _ => target,
    })
}

/// Render the embedded config through the same loader used for dispatch.
pub fn prerender(text: &str) -> Result<String> {
    if teravars::strip_toml_comments(text) != text || compatibility_vars(text)?.1 {
        return prerender_with(text, toml::Table::new(), None);
    }
    let mut loaded = load_shared(teravars::ConfigSource::string("<config>", text))?;
    Ok(loaded.sources.pop().expect("single root").rendered)
}

/// Compatibility renderer for paths and invalid TOML that v0.7 cannot load.
fn prerender_with(text: &str, vars: toml::Table, include_toml: Option<&str>) -> Result<String> {
    prerender_compat(text, vars, include_toml, false)
}

fn prerender_compat(
    text: &str,
    mut vars: toml::Table,
    include_toml: Option<&str>,
    bind_scalar: bool,
) -> Result<String> {
    teravars::deep_merge(&mut vars, compatibility_vars(text)?.0);

    let mut tera = crate::template::new_engine();
    let mut ctx = teravars::Context::new();
    if let Some(include_toml) = include_toml {
        ctx.insert("__todoke_include_toml", &include_toml);
    }

    let vars_map: HashMap<String, toml::Value> = vars.into_iter().collect();
    ctx.insert("vars", &vars_map);

    let env_map: HashMap<String, String> = std::env::vars().collect();
    ctx.insert("env", &env_map);

    let protected = if bind_scalar {
        for name in
            crate::template::dispatch_names().filter(|name| !matches!(*name, "cap" | "passthrough"))
        {
            ctx.insert(name, &format!("{{{{ {name} }}}}"));
        }
        defer_dispatch_exprs(text, true)
    } else {
        defer_dispatch_exprs(text, false)
    };

    // Preserve the full expression for the later dispatch pass.
    crate::template::render(&mut tera, &protected, &ctx).map(|rendered| restore_deferred(&rendered))
}

/// Sentinels from the Unicode private-use area — vanishingly unlikely to appear
/// in a real config and never produced by Tera itself — used to hide `{{`/`}}`
/// delimiters from the pre-render pass.
const DEFER_OPEN: &str = "\u{E000}";
const DEFER_CLOSE: &str = "\u{E001}";

/// Preserve whole runtime expressions in the diagnostic/legacy-path renderer.
/// The shared loader handles deferral for normal configs.
fn defer_dispatch_exprs(text: &str, bind_scalar: bool) -> String {
    // Compiled once — pre-render is cold, but a `OnceLock` static avoids
    // recompiling on every config load and matches `input.rs`'s pattern.
    static MUSTACHE: OnceLock<Regex> = OnceLock::new();
    static DISPATCH_REF: OnceLock<Regex> = OnceLock::new();
    static NON_SCALAR: OnceLock<Regex> = OnceLock::new();
    let mustache = MUSTACHE.get_or_init(|| Regex::new(r"(?s)\{\{.*?\}\}").expect("static regex"));
    let dispatch_ref = DISPATCH_REF.get_or_init(|| {
        Regex::new(&format!(
            r"\b(?:{})\b",
            crate::template::dispatch_names()
                .collect::<Vec<_>>()
                .join("|")
        ))
        .expect("static regex")
    });
    let dispatch_ref = if bind_scalar {
        NON_SCALAR.get_or_init(|| Regex::new(r"\b(?:cap|passthrough)\b").expect("static regex"))
    } else {
        dispatch_ref
    };
    mustache
        .replace_all(text, |caps: &regex::Captures| {
            // `replace_all`'s closure `Replacer` is higher-ranked over the
            // `&Captures` lifetime, so the return value can't borrow from it —
            // it has to be owned. (Borrowing non-matching blocks would need a
            // manual `captures_iter` loop, not worth it: the closure only fires
            // per `{{ … }}` match, and pre-render is cold.)
            let expr = &caps[0];
            if dispatch_ref.is_match(expr) {
                expr.replace("{{", DEFER_OPEN).replace("}}", DEFER_CLOSE)
            } else {
                expr.to_string()
            }
        })
        .into_owned()
}

/// Restore the `{{`/`}}` delimiters hidden by [`defer_dispatch_exprs`].
fn restore_deferred(text: &str) -> String {
    text.replace(DEFER_OPEN, "{{").replace(DEFER_CLOSE, "}}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_default_when_absent_is_install() {
        // No `[options]` table at all => auto_update defaults to Install
        // (opt-out silent install) and update_interval is None.
        let text = r#"
            [todoke.a]
            command = "echo"

            [[rules]]
            match = ".*"
            to = "a"
        "#;
        let cfg = load_from_str(text).unwrap();
        assert_eq!(cfg.raw.options.auto_update, AutoUpdateMode::Install);
        assert_eq!(cfg.raw.options.update_interval, None);
    }

    #[test]
    fn load_accepts_positional_capture_in_args() {
        // Regression for #95: a config value referencing a numbered capture
        // must survive pre-render (cap is only known at dispatch) and reach the
        // parsed config verbatim, ready for the dispatch-time render.
        let text = r#"
            [[rules]]
            match = "issue:(\\d+)"
            to = "gh-issue"

            [todoke.gh-issue]
            command = "echo"
            args.default = ['https://example.com/issues/{{ cap["1"] }}']
        "#;
        let cfg = load_from_str(text).expect("config with a cap reference should load");
        let arg = &cfg.raw.todoke["gh-issue"].args["default"][0];
        assert_eq!(arg, r#"https://example.com/issues/{{ cap["1"] }}"#);
    }

    #[test]
    fn load_accepts_named_capture_and_passthrough_filter() {
        // Named captures and `passthrough`-filter expressions are dispatch-only
        // too and must survive pre-render literally.
        let text = r#"
            [[rules]]
            match = "(?P<id>\\d+)"
            to = "a"

            [todoke.a]
            command = "echo"
            args.default = ["{{ cap.id }}", "{{ passthrough | join(sep=' ') }}"]
        "#;
        let cfg = load_from_str(text).expect("named cap + passthrough filter should load");
        let args = &cfg.raw.todoke["a"].args["default"];
        assert_eq!(args[0], "{{ cap.id }}");
        assert_eq!(args[1], "{{ passthrough | join(sep=' ') }}");
    }

    #[test]
    fn deferred_capture_renders_at_dispatch() {
        // The end-to-end path the isolated tests missed (#95): a load-deferred
        // `{{ cap["1"] }}` must render with a real capture at dispatch time.
        use crate::template::{Context as TemplateCtx, build_context, new_engine, render};

        let text = r#"
            [[rules]]
            match = "issue:(\\d+)"
            to = "gh-issue"

            [todoke.gh-issue]
            command = "echo"
            args.default = ['https://example.com/issues/{{ cap["1"] }}']
        "#;
        let cfg = load_from_str(text).unwrap();
        let tmpl = cfg.raw.todoke["gh-issue"].args["default"][0].clone();

        let mut cap = BTreeMap::new();
        cap.insert("0".to_string(), "issue:42".to_string());
        cap.insert("1".to_string(), "42".to_string());
        let passthrough: Vec<String> = Vec::new();
        let ctx = build_context(TemplateCtx {
            input: None,
            command: "echo",
            cwd: "/cwd",
            group: "",
            rule_name: "gh-issue",
            vars: &BTreeMap::new(),
            cap: &cap,
            passthrough: &passthrough,
        });
        let mut engine = new_engine();
        let out = render(&mut engine, &tmpl, &ctx).unwrap();
        assert_eq!(out, "https://example.com/issues/42");
    }

    #[test]
    fn options_auto_update_off_parses() {
        let text = r#"
            [options]
            auto_update = "off"

            [todoke.a]
            command = "echo"

            [[rules]]
            match = ".*"
            to = "a"
        "#;
        let cfg = load_from_str(text).unwrap();
        assert_eq!(cfg.raw.options.auto_update, AutoUpdateMode::Off);
    }

    #[test]
    fn options_auto_update_notify_parses() {
        let text = r#"
            [options]
            auto_update = "notify"

            [todoke.a]
            command = "echo"

            [[rules]]
            match = ".*"
            to = "a"
        "#;
        let cfg = load_from_str(text).unwrap();
        assert_eq!(cfg.raw.options.auto_update, AutoUpdateMode::Notify);
    }

    #[test]
    fn options_auto_update_install_parses() {
        let text = r#"
            [options]
            auto_update = "install"

            [todoke.a]
            command = "echo"

            [[rules]]
            match = ".*"
            to = "a"
        "#;
        let cfg = load_from_str(text).unwrap();
        assert_eq!(cfg.raw.options.auto_update, AutoUpdateMode::Install);
    }

    #[test]
    fn options_empty_table_keeps_install_default() {
        // An `[options]` table with no keys still resolves to the Install
        // default (serde field default), matching the embedded config.
        let text = r#"
            [options]

            [todoke.a]
            command = "echo"

            [[rules]]
            match = ".*"
            to = "a"
        "#;
        let cfg = load_from_str(text).unwrap();
        assert_eq!(cfg.raw.options.auto_update, AutoUpdateMode::Install);
    }

    #[test]
    fn options_update_interval_parses() {
        let text = r#"
            [options]
            update_interval = "12h"

            [todoke.a]
            command = "echo"

            [[rules]]
            match = ".*"
            to = "a"
        "#;
        let cfg = load_from_str(text).unwrap();
        assert_eq!(cfg.raw.options.update_interval.as_deref(), Some("12h"));
    }

    #[test]
    fn parses_default_config() {
        let cfg = load_from_str(DEFAULT_CONFIG_TOML).expect("default config must parse");
        assert!(cfg.raw.todoke.contains_key("nvim"));
        let names: Vec<&str> = cfg
            .raw
            .rules
            .iter()
            .map(|r| r.name.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(
            names,
            vec!["editor-callback", "nvim-value-flag", "any-flag", "default"],
        );
        // Only editor-callback blocks; passthrough/default rules don't.
        assert!(cfg.raw.rules[0].sync);
        assert!(!cfg.raw.rules[3].sync);
        // Passthrough rules are passthrough; nvim-value-flag eats its next argv.
        assert!(cfg.raw.rules[1].passthrough);
        assert_eq!(cfg.raw.rules[1].consumes, 1);
        assert!(cfg.raw.rules[2].passthrough);
    }

    #[test]
    fn rejects_unknown_to_reference() {
        let text = r#"
            [todoke.a]
            command = "echo"

            [[rules]]
            match = ".*"
            to = "does-not-exist"
        "#;
        let err = load_from_str(text).unwrap_err();
        assert!(
            err.to_string().contains("unknown todoke target"),
            "got: {err}"
        );
    }

    #[test]
    fn rejects_invalid_regex() {
        let text = r#"
            [todoke.a]
            command = "echo"

            [[rules]]
            match = "[unterminated"
            to = "a"
        "#;
        let err = load_from_str(text).unwrap_err();
        assert!(
            err.to_string().contains("failed to compile match pattern"),
            "got: {err}"
        );
    }

    #[test]
    fn rejects_multiple_consume_forms() {
        let text = r#"
            [todoke.a]
            command = "echo"

            [[rules]]
            match = '.*'
            to = "a"
            passthrough = true
            consumes = 1
            consumes_rest = true
        "#;
        let err = load_from_str(text).unwrap_err();
        assert!(err.to_string().contains("pick exactly one"), "got: {err}");
    }

    #[test]
    fn rejects_consumes_until_without_passthrough() {
        let text = r#"
            [todoke.a]
            command = "echo"

            [[rules]]
            match = '.*'
            to = "a"
            consumes_until = '^[-+]'
        "#;
        let err = load_from_str(text).unwrap_err();
        assert!(
            err.to_string().contains("consume options only apply"),
            "got: {err}"
        );
    }

    #[test]
    fn rejects_invalid_consumes_until_regex() {
        let text = r#"
            [todoke.a]
            command = "echo"

            [[rules]]
            match = '.*'
            to = "a"
            passthrough = true
            consumes_until = '[unterminated'
        "#;
        let err = load_from_str(text).unwrap_err();
        assert!(err.to_string().contains("consumes_until"), "got: {err}");
    }

    #[test]
    fn passthrough_rule_can_omit_to() {
        let text = r#"
            [todoke.a]
            command = "echo"

            [[rules]]
            name = "any-flag"
            match = '^-'
            passthrough = true
        "#;
        let cfg = load_from_str(text).expect("passthrough rule should allow omitted `to`");
        assert!(cfg.raw.rules[0].to.is_none());
    }

    #[test]
    fn non_passthrough_rule_requires_to() {
        let text = r#"
            [todoke.a]
            command = "echo"

            [[rules]]
            name = "orphan"
            match = '.*'
        "#;
        let err = load_from_str(text).unwrap_err();
        assert!(err.to_string().contains("has no `to`"), "got: {err}");
    }

    #[test]
    fn rejects_consumes_without_passthrough() {
        let text = r#"
            [todoke.a]
            command = "echo"

            [[rules]]
            match = '.*'
            to = "a"
            consumes = 1
        "#;
        let err = load_from_str(text).unwrap_err();
        assert!(
            err.to_string().contains("consume options only apply"),
            "got: {err}"
        );
    }

    #[test]
    fn rejects_joined_and_passthrough_both_true() {
        let text = r#"
            [todoke.a]
            command = "echo"

            [[rules]]
            match = '.*'
            to = "a"
            joined = true
            passthrough = true
        "#;
        let err = load_from_str(text).unwrap_err();
        assert!(err.to_string().contains("mutually exclusive"), "got: {err}");
    }

    #[test]
    fn mode_defaults_to_remote_kind_defaults_to_exec() {
        let text = r#"
            [todoke.a]
            command = "echo"

            [[rules]]
            match = ".*"
            to = "a"
        "#;
        let cfg = load_from_str(text).unwrap();
        assert_eq!(cfg.raw.rules[0].mode, "remote");
        assert!(!cfg.raw.rules[0].sync);
        assert!(cfg.raw.rules[0].group.is_none());
        assert_eq!(cfg.raw.todoke["a"].kind, TargetKind::Exec);
        // gui is a new public field; lock in the backward-compatible default.
        assert!(!cfg.raw.todoke["a"].gui);
    }

    #[test]
    fn target_gui_parses_true() {
        let text = r#"
            [todoke.a]
            command = "neovide"
            gui = true

            [[rules]]
            match = ".*"
            to = "a"
        "#;
        let cfg = load_from_str(text).unwrap();
        assert!(cfg.raw.todoke["a"].gui);
    }

    #[test]
    fn args_per_mode_with_default_fallback() {
        let text = r#"
            [todoke.a]
            command = "echo"
            [todoke.a.args]
            remote = ["--reuse"]
            default = ["--fallback"]

            [[rules]]
            match = ".*"
            to = "a"
        "#;
        let cfg = load_from_str(text).unwrap();
        let t = &cfg.raw.todoke["a"];
        assert_eq!(t.args_for("remote"), &["--reuse".to_string()]);
        assert_eq!(t.args_for("new"), &["--fallback".to_string()]);
        assert_eq!(t.args_for("anything-else"), &["--fallback".to_string()]);
    }

    #[test]
    fn tera_conditional_blocks_are_applied_at_load_time() {
        let src = r#"
            [vars]
            use_neovide = true

            [todoke.nvim]
            kind = "neovim"
            command = "nvim"
            listen = "/tmp/sock"

            {% if vars.use_neovide %}
            [todoke.nvim-gui]
            kind = "neovim"
            command = "neovide"
            listen = "/tmp/sock-gui"
            [todoke.nvim-gui.args]
            remote = ["--"]
            {% endif %}

            [[rules]]
            match = ".*"
            to = "nvim"
        "#;
        let cfg = load_from_str(src).unwrap();
        assert!(cfg.raw.todoke.contains_key("nvim-gui"));

        let src_off = src.replace("use_neovide = true", "use_neovide = false");
        let cfg2 = load_from_str(&src_off).unwrap();
        assert!(!cfg2.raw.todoke.contains_key("nvim-gui"));
        assert!(cfg2.raw.todoke.contains_key("nvim"));
    }

    #[test]
    fn dispatch_time_placeholders_survive_prerender() {
        let src = r#"
            [todoke.nvim]
            kind = "neovim"
            command = "nvim"
            listen = '/tmp/nvim-todoke-{{ group }}.sock'

            [[rules]]
            match = ".*"
            to = "nvim"
            group = "{{ file_stem }}"
        "#;
        let cfg = load_from_str(src).unwrap();
        assert_eq!(
            cfg.raw.todoke["nvim"].listen.as_deref(),
            Some("/tmp/nvim-todoke-{{ group }}.sock"),
        );
        assert_eq!(cfg.raw.rules[0].group.as_deref(), Some("{{ file_stem }}"));
    }

    #[test]
    fn vars_value_substitutes_top_level() {
        let src = r#"
            [vars]
            gui = "neovide"

            [todoke.nvim]
            kind = "neovim"
            command = "{{ vars.gui }}"
            listen = "/tmp/sock"

            [[rules]]
            match = ".*"
            to = "nvim"
        "#;
        let cfg = load_from_str(src).unwrap();
        assert_eq!(cfg.raw.todoke["nvim"].command, "neovide");
    }

    #[test]
    fn vars_subtables_are_picked_up() {
        let src = r#"
            [vars]
            gui = "neovide"

            [vars.colors]
            primary = "blue"

            [todoke.nvim]
            kind = "neovim"
            command = "{{ vars.gui }}"
            listen = "/tmp/{{ vars.colors.primary }}"

            [[rules]]
            match = ".*"
            to = "nvim"
        "#;
        let cfg = load_from_str(src).unwrap();
        assert_eq!(cfg.raw.todoke["nvim"].command, "neovide");
        assert_eq!(cfg.raw.todoke["nvim"].listen.as_deref(), Some("/tmp/blue"));
    }

    /// A fresh directory holding the given `(relative path, content)` files.
    fn config_dir(files: &[(&str, &str)]) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("todoke-include-test-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (name, content) in files {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        dir
    }

    #[test]
    fn include_supplies_vars_and_the_including_file_wins() {
        let dir = config_dir(&[
            (
                "machine.toml",
                r#"
[vars]
gui = "neovide"
sock = "/tmp/machine"

[todoke.gui]
command = "from-include"
gui = true

[[rules]]
name = "machine"
match = '\.md$'
to = "gui"
"#,
            ),
            (
                "todoke.toml",
                r#"
# Not valid TOML until Tera has run: the include must still be found.
include = ["machine.toml"]

{% if vars.gui == "neovide" %}
[todoke.gui]
command = "{{ vars.gui }}"
listen = "{{ vars.sock }}"
[todoke.gui.args]
remote = ["--"]
{% endif %}

[vars]
sock = "/tmp/main"

[[rules]]
name = "default"
match = ".*"
to = "gui"
"#,
            ),
        ]);

        let cfg = load(Some(&dir.join("todoke.toml"))).unwrap();

        let gui = &cfg.raw.todoke["gui"];
        // The included var is in scope for the including file's templates,
        // value-level and block-level.
        assert_eq!(gui.command, "neovide");
        assert_eq!(gui.args["remote"], ["--"]);
        // The including file's own var and keys win ...
        assert_eq!(gui.listen.as_deref(), Some("/tmp/main"));
        // ... while a key only the include sets survives the merge.
        assert!(gui.gui);
        // Included rules are matched first.
        let names: Vec<_> = cfg.raw.rules.iter().map(|r| r.name.as_deref()).collect();
        assert_eq!(names, [Some("machine"), Some("default")]);
    }

    #[test]
    fn include_paths_are_relative_to_the_including_file() {
        let dir = config_dir(&[
            ("todoke.toml", "include = [\"sub/a.toml\"]\n"),
            ("sub/a.toml", "include = [\n  \"b.toml\",\n]\n"),
            (
                "sub/b.toml",
                "[todoke.x]\ncommand = \"echo\"\n\n[[rules]]\nmatch = \".*\"\nto = \"x\"\n",
            ),
        ]);

        let cfg = load(Some(&dir.join("todoke.toml"))).unwrap();
        assert_eq!(cfg.raw.todoke["x"].command, "echo");
    }

    #[test]
    fn include_expansion_preserves_backslashes_in_rendered_toml() {
        let name = r"sub\Upper/local.toml";
        let dir = config_dir(&[
            (
                "todoke.toml",
                r#"include = ["sub{{ '\\\\' | truncate(length=1, end='') }}Upper/local.toml"]"#,
            ),
            (name, "[todoke.x]\ncommand = \"echo\"\n"),
        ]);
        let path = dir.join("todoke.toml");
        let cfg = load(Some(&path)).unwrap();
        assert_eq!(cfg.raw.todoke["x"].command, "echo");
        let rendered: toml::Table = toml::from_str(&prerender_file(&path).unwrap()).unwrap();
        assert_eq!(rendered["include"][0].as_str(), Some(name));
    }

    #[test]
    fn include_ignores_multiline_string_contents() {
        let dir = config_dir(&[(
            "todoke.toml",
            r#"
notes = '''
include = ["gone.toml"]
'''
[todoke.x]
command = "echo"
"#,
        )]);
        let cfg = load(Some(&dir.join("todoke.toml"))).unwrap();
        assert_eq!(cfg.raw.todoke["x"].command, "echo");
    }

    #[test]
    fn include_accepts_trailing_tera_comment() {
        let dir = config_dir(&[
            (
                "todoke.toml",
                "include = [\"a.toml\"] {# local settings #}\n",
            ),
            ("a.toml", "[todoke.x]\ncommand = \"echo\"\n"),
        ]);
        let path = dir.join("todoke.toml");
        assert_eq!(load(Some(&path)).unwrap().raw.todoke["x"].command, "echo");
    }

    #[test]
    fn sibling_includes_do_not_inherit_each_others_vars() {
        let dir = config_dir(&[
            ("todoke.toml", "include = [\"a.toml\", \"b.toml\"]\n"),
            ("a.toml", "[vars]\nsuffix = \"a\"\n"),
            (
                "b.toml",
                r#"
[todoke.x]
command = '{{ vars.suffix | default(value="b") }}'
"#,
            ),
        ]);
        let cfg = load(Some(&dir.join("todoke.toml"))).unwrap();
        assert_eq!(cfg.raw.todoke["x"].command, "b");
        assert_eq!(cfg.raw.vars["suffix"].as_str(), Some("a"));
        std::fs::write(
            dir.join("b.toml"),
            r#"
[todoke.x]
{% if vars.suffix is defined %}
command = "{{ vars.missing }}"
{% else %}
command = "b"
{% endif %}
"#,
        )
        .unwrap();
        let path = dir.join("todoke.toml");
        assert_eq!(load(Some(&path)).unwrap().raw.todoke["x"].command, "b");
        assert!(prerender_file(&path).is_ok());
    }

    #[test]
    fn home_include_accepts_trailing_tera_comment() {
        let dir = config_dir(&[("a.toml", "[todoke.x]\ncommand = \"echo\"\n")]);
        let target = dir.join("a.toml");
        let home = BaseDirs::new().unwrap();
        let home = home.home_dir();
        let relative = home
            .ancestors()
            .enumerate()
            .find_map(|(depth, ancestor)| {
                let tail = target.strip_prefix(ancestor).ok()?;
                let mut relative: PathBuf = std::iter::repeat_n("..", depth).collect();
                relative.push(tail);
                Some(relative)
            })
            .unwrap_or(target);
        let entry = format!("~/{}", relative.to_string_lossy().replace('\\', "/"));
        let path = dir.join("todoke.toml");
        std::fs::write(
            &path,
            format!("include = [\"{entry}\"] {{# local settings #}}\n"),
        )
        .unwrap();
        let cfg = load(Some(&path)).unwrap();
        assert_eq!(cfg.raw.todoke["x"].command, "echo");
        assert!(prerender_file(&path).is_ok());
    }

    #[test]
    fn rendered_embedded_default_preserves_comments() {
        let rendered = prerender(DEFAULT_CONFIG_TOML).unwrap();
        assert!(rendered.contains("# todoke default config."));
        assert!(!rendered.contains("{% if is_windows() %}"));
    }

    #[test]
    fn include_rejects_hard_link_duplicates() {
        let dir = config_dir(&[
            ("todoke.toml", "include = [\"a.toml\", \"b.toml\"]\n"),
            ("a.toml", "[todoke.x]\ncommand = \"echo\"\n"),
        ]);
        std::fs::hard_link(dir.join("a.toml"), dir.join("b.toml")).unwrap();
        let err = format!("{:#}", load(Some(&dir.join("todoke.toml"))).unwrap_err());
        assert!(err.contains("included more than once"), "{err}");
    }

    #[test]
    fn rendered_invalid_toml_retains_inherited_vars_and_runtime_expression() {
        let dir = config_dir(&[
            (
                "todoke.toml",
                r#"include = ["a.toml"] {# local settings #}
[todoke.x]
command = "{{ vars.cmd }}"
listen = "{{ group ~ vars.cmd }}"
invalid = ???
"#,
            ),
            ("a.toml", "[vars]\ncmd = \"echo\"\n"),
        ]);
        let path = dir.join("todoke.toml");
        assert!(load(Some(&path)).is_err());
        let rendered = prerender_file(&path).unwrap();
        assert!(rendered.contains("command = \"echo\""), "{rendered}");
        assert!(rendered.contains("{{ group ~ vars.cmd }}"), "{rendered}");
        assert!(rendered.contains("invalid = ???"), "{rendered}");
    }

    #[test]
    fn conditional_vars_supply_load_time_bindings() {
        let text = r#"{% if true %}
[vars]
cmd = "echo"
{% endif %}
[todoke.x]
command = "{{ vars.cmd }}"
"#;
        let dir = config_dir(&[("todoke.toml", text)]);
        let path = dir.join("todoke.toml");
        assert_eq!(load(Some(&path)).unwrap().raw.todoke["x"].command, "echo");
        assert_eq!(load_from_str(text).unwrap().raw.todoke["x"].command, "echo");
        assert!(
            prerender_file(&path)
                .unwrap()
                .contains("command = \"echo\"")
        );
        let text = text.replace(
            r#"command = "{{ vars.cmd }}""#,
            r#"command = '{{ vars.cmd | default(value="fallback") }}'"#,
        );
        std::fs::write(&path, &text).unwrap();
        assert_eq!(load(Some(&path)).unwrap().raw.todoke["x"].command, "echo");
        assert_eq!(
            load_from_str(&text).unwrap().raw.todoke["x"].command,
            "echo"
        );
        assert!(prerender_file(&path).unwrap().contains("command = 'echo'"));
        assert!(prerender(&text).unwrap().contains("command = 'echo'"));
        std::fs::write(dir.join("child.toml"), &text).unwrap();
        std::fs::write(&path, "include = [\"child.toml\"]\n").unwrap();
        assert_eq!(load(Some(&path)).unwrap().raw.todoke["x"].command, "echo");
    }

    #[test]
    fn mixed_dispatch_expression_retains_tera_local() {
        let text = r#"{% set suffix = "local" %}
[todoke.x]
command = "echo"
listen = '{{ group ~ suffix }}'
"#;
        let dir = config_dir(&[("todoke.toml", text)]);
        let path = dir.join("todoke.toml");
        for cfg in [load(Some(&path)).unwrap(), load_from_str(text).unwrap()] {
            let mut ctx = teravars::Context::new();
            ctx.insert("group", "g-");
            let template = cfg.raw.todoke["x"].listen.as_deref().unwrap();
            assert_eq!(
                crate::template::render(&mut crate::template::new_engine(), template, &ctx)
                    .unwrap(),
                "g-local"
            );
        }
        assert!(prerender_file(&path).unwrap().contains("{{ group }}local"));
    }

    #[test]
    fn mixed_dispatch_expression_retains_load_bindings() {
        let cfg = load_from_str(
            r#"
[vars]
suffix = "ok"
[todoke.x]
command = "echo"
listen = "{{ group ~ vars.suffix }}"
"#,
        )
        .unwrap();
        let template = cfg.raw.todoke["x"].listen.as_deref().unwrap();
        assert_eq!(template, "{{ group ~ vars.suffix }}");
        let mut ctx = teravars::Context::new();
        ctx.insert("vars", &cfg.raw.vars);
        ctx.insert("group", "g-");
        assert_eq!(
            crate::template::render(&mut crate::template::new_engine(), template, &ctx).unwrap(),
            "g-ok"
        );
    }

    #[test]
    fn include_does_not_accept_config_relative_tilde_directory() {
        let unique = format!("todoke-home-include-{}.toml", std::process::id());
        let entry = format!("~/{unique}");
        let home = BaseDirs::new().unwrap().home_dir().join(&unique);
        assert!(!home.exists());
        let dir = config_dir(&[
            ("todoke.toml", &format!("include = [\"{entry}\"]\n")),
            (&entry, "[todoke.x]\ncommand = \"wrong\"\n"),
        ]);
        let path = dir.join("todoke.toml");
        let shared = load_shared(teravars::ConfigSource::path(path.as_path())).unwrap();
        assert!(needs_compatibility(&shared).unwrap());
        assert!(load(Some(&path)).is_err());
        assert!(prerender_file(&path).is_err());
    }

    #[test]
    fn mixed_dispatch_expression_retains_include_local_bindings() {
        let dir = config_dir(&[
            (
                "todoke.toml",
                "include = [\"a.toml\"]\n[vars]\nsuffix = \"root\"\n",
            ),
            (
                "a.toml",
                r#"
[vars]
suffix = "local"
[todoke.x]
command = "echo"
listen = "{{ group ~ vars.suffix }}"
"#,
            ),
        ]);
        let cfg = load(Some(&dir.join("todoke.toml"))).unwrap();
        assert_eq!(cfg.raw.vars["suffix"].as_str(), Some("root"));
        let mut ctx = teravars::Context::new();
        ctx.insert("vars", &cfg.raw.vars);
        ctx.insert("group", "g-");
        let template = cfg.raw.todoke["x"].listen.as_deref().unwrap();
        assert_eq!(
            crate::template::render(&mut crate::template::new_engine(), template, &ctx).unwrap(),
            "g-local"
        );
    }

    #[test]
    fn include_errors_name_the_files_involved() {
        let rule = "[todoke.x]\ncommand = \"echo\"\n\n[[rules]]\nmatch = \".*\"\nto = \"x\"\n";

        let dir = config_dir(&[
            ("todoke.toml", "include = [\"a.toml\"]\n"),
            ("a.toml", "include = [\"todoke.toml\"]\n"),
        ]);
        let err = format!("{:#}", load(Some(&dir.join("todoke.toml"))).unwrap_err());
        assert!(err.contains("included more than once"), "{err}");

        for key in ["include", "\"include\"", "'include'", r#""\u0069nclude""#] {
            let dir = config_dir(&[("todoke.toml", &format!("{key} = [\"gone.toml\"]\n{rule}"))]);
            let err = format!("{:#}", load(Some(&dir.join("todoke.toml"))).unwrap_err());
            assert!(
                err.contains("gone.toml") && err.contains("included from"),
                "{key}: {err}"
            );
        }

        let dir = config_dir(&[("todoke.toml", &format!("include = \"a.toml\"\n{rule}"))]);
        let err = format!("{:#}", load(Some(&dir.join("todoke.toml"))).unwrap_err());
        assert!(err.contains("invalid `include`"), "{err}");
    }
}
