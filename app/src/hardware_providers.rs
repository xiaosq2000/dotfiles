//! External hardware control provider engine (`~/.local/libexec/dotfiles/hardware.d/`).
//!
//! Enforces explicit allowlist trust, fail-closed filesystem security checks,
//! environment sanitization, bounded parallel status probing, strict v1 JSON
//! schema validation, and interactive foreground escalation on exit code 77.

use crate::model::ChezmoiData;
use crate::tui::app::{PauseMode, PendingAction};
use crate::tui::cards::{ActionKey, CardAction, CardRow, ControlCard, Execution, Presentation, State};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const HARDWARE_DIR_COMPONENTS: &[(&str, &str)] = &[
    (".local", ".local"),
    ("libexec", ".local/libexec"),
    ("dotfiles", ".local/libexec/dotfiles"),
    ("hardware.d", "hardware.d"),
];
pub const PROVIDER_SCHEMA_VERSION: u32 = 1;
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(2000);
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_STDOUT_BYTES: usize = 262_144;
const MAX_STDERR_BYTES: usize = 32 * 1024;
pub const AUTH_REQUIRED_EXIT_CODE: i32 = 77;
pub const BUILTIN_ENV_VAR: &str = "DOTFILES_HARDWARE_BUILTIN";
pub const NONINTERACTIVE_ENV_VAR: &str = "DOTFILES_NONINTERACTIVE";

/// Exact environment allowlist forwarded to hardware provider subprocesses.
pub const ALLOWED_ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "NO_COLOR",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WireState {
    On,
    Off,
    Warn,
    Error,
    Info,
    Muted,
}

impl From<WireState> for State {
    fn from(value: WireState) -> Self {
        match value {
            WireState::On => State::On,
            WireState::Off => State::Off,
            WireState::Warn => State::Warn,
            WireState::Error => State::Error,
            WireState::Info => State::Info,
            WireState::Muted => State::Muted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum WireCardRow {
    Kv {
        key: String,
        value: String,
    },
    Section {
        title: String,
    },
    Text {
        text: String,
    },
    Dim {
        text: String,
    },
    Warn {
        text: String,
    },
    Error {
        text: String,
    },
    Device {
        id: String,
        name: String,
        status: String,
        state: WireState,
        #[serde(default)]
        hint: String,
    },
}

impl WireCardRow {
    pub fn to_card_row(&self) -> CardRow {
        match self {
            Self::Kv { key, value } => CardRow::Kv(key.clone(), value.clone()),
            Self::Section { title } => CardRow::Section(title.clone()),
            Self::Text { text } => CardRow::Text(text.clone()),
            Self::Dim { text } => CardRow::Dim(text.clone()),
            Self::Warn { text } => CardRow::Warn(text.clone()),
            Self::Error { text } => CardRow::Error(text.clone()),
            Self::Device {
                id,
                name,
                status,
                state,
                hint,
            } => CardRow::Device {
                id: id.clone(),
                name: name.clone(),
                status: status.clone(),
                state: (*state).into(),
                hint: hint.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct WireMasked {
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub rows: Vec<WireCardRow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WireActionKey {
    Toggle,
    Restart,
    Edit,
    Sync,
}

impl From<WireActionKey> for ActionKey {
    fn from(value: WireActionKey) -> Self {
        match value {
            WireActionKey::Toggle => ActionKey::Toggle,
            WireActionKey::Restart => ActionKey::Restart,
            WireActionKey::Edit => ActionKey::Edit,
            WireActionKey::Sync => ActionKey::Sync,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderActionMode {
    Background,
    Foreground,
    Refresh,
    Sync,
    Edit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WirePauseMode {
    Never,
    OnError,
    Always,
}

impl From<WirePauseMode> for PauseMode {
    fn from(value: WirePauseMode) -> Self {
        match value {
            WirePauseMode::Never => PauseMode::Never,
            WirePauseMode::OnError => PauseMode::OnError,
            WirePauseMode::Always => PauseMode::Always,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct WireAction {
    id: String,
    key: WireActionKey,
    #[serde(default)]
    label: Option<String>,
    mode: ProviderActionMode,
    #[serde(default)]
    pause: Option<WirePauseMode>,
}

#[derive(Debug, Clone, Deserialize)]
struct WireProviderStatus {
    schema_version: u32,
    id: String,
    title: String,
    state: WireState,
    #[serde(default)]
    state_label: String,
    #[serde(default)]
    heading: String,
    #[serde(default)]
    subtitle: String,
    #[serde(default)]
    cli_summary: Option<String>,
    #[serde(default)]
    rows: Vec<WireCardRow>,
    #[serde(default)]
    masked: Option<WireMasked>,
    #[serde(default)]
    edit_path: Option<String>,
    #[serde(default)]
    actions: Vec<WireAction>,
    #[serde(default)]
    data: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderActionSpec {
    pub id: String,
    pub key: WireActionKey,
    pub label: String,
    pub mode: ProviderActionMode,
    pub pause: WirePauseMode,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderRecord {
    pub schema_version: u32,
    pub id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub title: String,
    pub state: WireState,
    pub state_label: String,
    pub heading: String,
    pub subtitle: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli_summary: Option<String>,
    pub rows: Vec<WireCardRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub masked: Option<WireMasked>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit_path: Option<String>,
    pub actions: Vec<ProviderActionSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl ProviderRecord {
    pub fn error_card(id: &str, message: impl Into<String>) -> Self {
        let message = message.into();
        let display_id = if id.is_empty() {
            "invalid-provider"
        } else {
            id
        };
        let brief = first_non_empty_line(&message).unwrap_or_else(|| "provider failed".to_string());
        Self {
            schema_version: PROVIDER_SCHEMA_VERSION,
            id: display_id.to_string(),
            ok: false,
            error: Some(message.clone()),
            title: display_id.to_string(),
            state: WireState::Error,
            state_label: "error".to_string(),
            heading: format!("Hardware · {display_id}"),
            subtitle: brief.clone(),
            cli_summary: Some(format!("error: {brief}")),
            rows: vec![
                WireCardRow::Kv {
                    key: "Provider".to_string(),
                    value: display_id.to_string(),
                },
                WireCardRow::Error { text: message },
                WireCardRow::Dim {
                    text: "Press R to retry or a to run `dotfiles sync`.".to_string(),
                },
            ],
            masked: Some(WireMasked {
                subtitle: Some("provider error".to_string()),
                rows: vec![WireCardRow::Error {
                    text: "Hardware provider error (hidden in privacy mode).".to_string(),
                }],
            }),
            edit_path: None,
            actions: default_recovery_actions(),
            data: None,
        }
    }

    pub fn bootstrap_placeholder(id: &str) -> Self {
        Self {
            schema_version: PROVIDER_SCHEMA_VERSION,
            id: id.to_string(),
            ok: true,
            error: None,
            title: id.to_string(),
            state: WireState::Muted,
            state_label: "checking".to_string(),
            heading: format!("Hardware · {id}"),
            subtitle: "checking...".to_string(),
            cli_summary: None,
            rows: vec![WireCardRow::Dim {
                text: "Probing hardware provider...".to_string(),
            }],
            masked: None,
            edit_path: None,
            actions: default_recovery_actions(),
            data: None,
        }
    }

    pub fn to_control_card(&self) -> ControlCard {
        let content = Presentation {
            subtitle: self.subtitle.clone(),
            rows: self.rows.iter().map(WireCardRow::to_card_row).collect(),
        };
        let masked = self.masked.as_ref().map(|m| Presentation {
            subtitle: m.subtitle.clone().unwrap_or_default(),
            rows: m.rows.iter().map(WireCardRow::to_card_row).collect(),
        });
        let actions = self
            .actions
            .iter()
            .map(|act| CardAction {
                key: act.key.into(),
                label: act.label.clone(),
                execution: Execution::Provider {
                    provider_id: self.id.clone(),
                    action_id: act.id.clone(),
                    mode: act.mode,
                    pause: act.pause.into(),
                    edit_path: if act.mode == ProviderActionMode::Edit {
                        self.edit_path.clone()
                    } else {
                        None
                    },
                },
            })
            .collect();

        ControlCard {
            id: self.id.clone(),
            title: self.title.clone(),
            state: self.state.into(),
            state_label: self.state_label.clone(),
            heading: self.heading.clone(),
            content,
            masked,
            latency_key: None,
            latency_title: None,
            rtt_ms: None,
            latency_warn_ms: None,
            latency_paused_msg: None,
            interface: None,
            actions,
        }
    }
}

fn default_recovery_actions() -> Vec<ProviderActionSpec> {
    vec![
        ProviderActionSpec {
            id: "refresh".to_string(),
            key: WireActionKey::Restart,
            label: "refresh".to_string(),
            mode: ProviderActionMode::Refresh,
            pause: WirePauseMode::Never,
        },
        ProviderActionSpec {
            id: "sync".to_string(),
            key: WireActionKey::Sync,
            label: "sync".to_string(),
            mode: ProviderActionMode::Sync,
            pause: WirePauseMode::Always,
        },
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionOutcome {
    Success { message: String },
    NeedsForeground,
    Failed { code: i32, message: String },
}

/// Validate a hardware provider ID or action ID (`^[a-z0-9][a-z0-9_-]{0,63}$`).
pub fn valid_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

/// Validate a safe relative source-tree path for `edit_path`.
pub fn valid_edit_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.contains('\0') || path.contains('\\') {
        return false;
    }
    let p = Path::new(path);
    if p.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for comp in p.components() {
        match comp {
            Component::Normal(seg) if !seg.is_empty() => has_normal = true,
            _ => return false,
        }
    }
    has_normal
}

/// Resolve `rel` inside `source_root`, verifying canonical containment and rejecting symlink escapes.
pub fn resolve_edit_path(source_root: &Path, rel: &str) -> std::result::Result<PathBuf, String> {
    if !valid_edit_path(rel) {
        return Err(format!("invalid edit_path: {rel:?}"));
    }
    let canon_root = fs::canonicalize(source_root)
        .map_err(|e| format!("cannot resolve source directory {}: {e}", source_root.display()))?;
    if !canon_root.is_dir() {
        return Err(format!(
            "source directory is not a directory: {}",
            canon_root.display()
        ));
    }

    let candidate = canon_root.join(rel);
    if let Ok(canon_target) = fs::canonicalize(&candidate) {
        if !canon_target.starts_with(&canon_root) || canon_target == canon_root {
            return Err(format!("edit_path '{rel}' escapes source tree"));
        }
        return Ok(canon_target);
    }

    // Target does not resolve as an existing path. Walk components to reject broken/escaping
    // symlinks and verify the nearest existing ancestor's canonical path stays within `canon_root`.
    let mut probe = canon_root.clone();
    let mut remaining = Vec::new();
    let mut missing = false;
    for comp in Path::new(rel).components() {
        let Component::Normal(seg) = comp else {
            return Err(format!("invalid edit_path component: {rel:?}"));
        };
        if missing {
            remaining.push(seg.to_os_string());
            continue;
        }
        let next = probe.join(seg);
        match fs::symlink_metadata(&next) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    let resolved = fs::canonicalize(&next).map_err(|_| {
                        format!("edit_path '{rel}' traverses a broken symlink")
                    })?;
                    if !resolved.starts_with(&canon_root) || resolved == canon_root {
                        return Err(format!("edit_path '{rel}' escapes source tree"));
                    }
                    probe = resolved;
                } else {
                    probe = next;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                missing = true;
                remaining.push(seg.to_os_string());
            }
            Err(e) => {
                return Err(format!("cannot inspect edit_path '{rel}': {e}"));
            }
        }
    }

    let canon_ancestor = fs::canonicalize(&probe)
        .map_err(|e| format!("cannot resolve ancestor for edit_path '{rel}': {e}"))?;
    if !canon_ancestor.starts_with(&canon_root) {
        return Err(format!("edit_path '{rel}' escapes source tree"));
    }
    let mut resolved = canon_ancestor;
    for seg in remaining {
        resolved.push(seg);
    }
    if !resolved.starts_with(&canon_root) || resolved == canon_root {
        return Err(format!("edit_path '{rel}' escapes source tree"));
    }
    Ok(resolved)
}

#[cfg(test)]
pub fn hardware_dir_for_home(home: &Path) -> PathBuf {
    let mut path = home.to_path_buf();
    for &(component, _) in HARDWARE_DIR_COMPONENTS {
        path.push(component);
    }
    path
}

pub fn builtin_override_enabled() -> bool {
    env::var(BUILTIN_ENV_VAR).as_deref() == Ok("1")
}

/// Resolve the active machine's ordered list of trusted hardware provider IDs.
pub fn trusted_providers(data: Option<&ChezmoiData>) -> Vec<String> {
    if builtin_override_enabled() {
        return Vec::new();
    }
    let machine_override = env::var("DOTFILES_MACHINE").ok();
    trusted_providers_with_overrides(data, None, machine_override.as_deref())
}

/// Pure helper for resolving trusted hardware providers without mutating process env.
pub fn trusted_providers_with_overrides(
    data: Option<&ChezmoiData>,
    builtin_env: Option<&str>,
    machine_override: Option<&str>,
) -> Vec<String> {
    if builtin_env == Some("1") {
        return Vec::new();
    }
    let Some(data) = data else {
        return Vec::new();
    };
    let active_machine = crate::infra::active_machine_name_with_override(data, machine_override);
    let Some(machine) = data.machines.get(&active_machine) else {
        return Vec::new();
    };
    if let Some(list) = &machine.hardware_providers {
        return list.clone();
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for bundle_name in &machine.bundles {
        if let Some(bundle) = data.bundles.get(bundle_name) {
            for provider_id in &bundle.hardware_providers {
                if seen.insert(provider_id.clone()) {
                    out.push(provider_id.clone());
                }
            }
        }
    }
    out
}

/// Zero-subprocess placeholder cards for instant TUI first paint.
pub fn collect_bootstrap_cards(trusted: &[String]) -> Vec<ProviderRecord> {
    let mut seen = BTreeSet::new();
    trusted
        .iter()
        .map(|id| {
            if !valid_id(id) {
                ProviderRecord::error_card(id, format!("invalid provider id: {id:?}"))
            } else if !seen.insert(id.clone()) {
                ProviderRecord::error_card(id, format!("duplicate provider id: '{id}'"))
            } else {
                ProviderRecord::bootstrap_placeholder(id)
            }
        })
        .collect()
}

fn validate_trusted_dir(path: &Path, label: &str, euid: u32) -> std::result::Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            format!("{label} directory missing ({})", path.display())
        } else {
            format!("cannot stat {label}: {e}")
        }
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!("{label} must not be a symlink"));
    }
    if !meta.is_dir() {
        return Err(format!("{label} is not a directory"));
    }
    let uid = meta.uid();
    if uid != euid && uid != 0 {
        return Err(format!("{label} has untrusted owner uid {uid}"));
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o022 != 0 {
        return Err(format!(
            "{label} is group/world-writable (mode 0o{mode:04o})"
        ));
    }
    Ok(())
}

/// Fail-closed filesystem verification for `home` down through `hardware.d/` and `<hardware.d>/<id>`.
pub fn resolve_trusted_provider_path(
    home: &Path,
    id: &str,
) -> std::result::Result<PathBuf, String> {
    if !valid_id(id) {
        return Err(format!("invalid provider id: {id:?}"));
    }

    // SAFETY: `geteuid` is always safe to call and has no preconditions.
    let euid = unsafe { libc::geteuid() };

    let mut cur = home.to_path_buf();
    validate_trusted_dir(&cur, "home", euid)?;
    for &(component, label) in HARDWARE_DIR_COMPONENTS {
        cur.push(component);
        validate_trusted_dir(&cur, label, euid)?;
    }
    let hardware_dir = cur;

    let canon_dir = fs::canonicalize(&hardware_dir)
        .map_err(|e| format!("cannot canonicalize hardware.d: {e}"))?;
    let candidate = hardware_dir.join(id);
    let cand_lmeta = fs::symlink_metadata(&candidate).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            format!("provider '{id}' not found in hardware.d")
        } else {
            format!("cannot stat provider '{id}': {e}")
        }
    })?;
    if cand_lmeta.file_type().is_symlink() {
        let link_uid = cand_lmeta.uid();
        if link_uid != euid && link_uid != 0 {
            return Err(format!(
                "provider '{id}' symlink has untrusted owner uid {link_uid}"
            ));
        }
    }

    let canon_file = fs::canonicalize(&candidate)
        .map_err(|e| format!("cannot resolve provider '{id}': {e}"))?;
    if !canon_file.starts_with(&canon_dir) || canon_file == canon_dir {
        return Err(format!("provider '{id}' escapes hardware.d"));
    }

    // Verify any intermediate subdirectories strictly inside `canon_dir`.
    if let Some(mut parent) = canon_file.parent() {
        while parent != canon_dir {
            let pmeta = fs::metadata(parent)
                .map_err(|e| format!("cannot stat parent dir for '{id}': {e}"))?;
            let puid = pmeta.uid();
            if puid != euid && puid != 0 {
                return Err(format!(
                    "provider '{id}' parent dir has untrusted owner uid {puid}"
                ));
            }
            let pmode = pmeta.mode() & 0o7777;
            if pmode & 0o022 != 0 {
                return Err(format!(
                    "provider '{id}' parent dir is group/world-writable (mode 0o{pmode:04o})"
                ));
            }
            match parent.parent() {
                Some(next) => parent = next,
                None => break,
            }
        }
    }

    let file_meta = fs::metadata(&canon_file)
        .map_err(|e| format!("cannot stat resolved provider '{id}': {e}"))?;
    if !file_meta.is_file() {
        return Err(format!("provider '{id}' is not a regular file"));
    }
    let file_uid = file_meta.uid();
    if file_uid != euid && file_uid != 0 {
        return Err(format!(
            "provider '{id}' has untrusted owner uid {file_uid}"
        ));
    }
    let file_mode = file_meta.mode() & 0o7777;
    if file_mode & 0o022 != 0 {
        return Err(format!(
            "provider '{id}' is group/world-writable (mode 0o{file_mode:04o})"
        ));
    }
    if file_mode & 0o111 == 0 {
        return Err(format!(
            "provider '{id}' is not executable (mode 0o{file_mode:04o})"
        ));
    }

    Ok(canon_file)
}

/// Clear all inherited environment variables and apply only the explicit allowlist.
pub fn apply_sanitized_env(cmd: &mut Command, interactive: bool) {
    let vars: Vec<(&str, std::ffi::OsString)> = ALLOWED_ENV_VARS
        .iter()
        .filter_map(|&k| env::var_os(k).map(|v| (k, v)))
        .collect();
    apply_sanitized_env_from(
        cmd,
        interactive,
        vars.iter().map(|(k, v)| (*k, v.as_os_str())),
    );
}

fn apply_sanitized_env_from<'a, I>(cmd: &mut Command, interactive: bool, vars: I)
where
    I: IntoIterator<Item = (&'a str, &'a OsStr)>,
{
    cmd.env_clear();
    for (key, val) in vars {
        if ALLOWED_ENV_VARS.contains(&key) {
            cmd.env(key, val);
        }
    }
    if !interactive {
        cmd.env(NONINTERACTIVE_ENV_VAR, "1");
    }
}

/// Probe all trusted providers in parallel under `$HOME/.local/libexec/dotfiles/hardware.d`.
pub fn probe_providers(home: &Path, trusted: &[String]) -> Vec<ProviderRecord> {
    probe_providers_for_home(home, trusted, PROBE_TIMEOUT)
}

/// Probe a single trusted provider (verifying allowlist membership first).
pub fn probe_single_provider(home: &Path, id: &str, trusted: &[String]) -> ProviderRecord {
    if !valid_id(id) {
        return ProviderRecord::error_card(id, format!("invalid provider id: {id:?}"));
    }
    if !trusted.iter().any(|p| p == id) {
        return ProviderRecord::error_card(
            id,
            format!("provider '{id}' is not in hardware_providers allowlist"),
        );
    }
    probe_one(home, id, PROBE_TIMEOUT)
}

/// Probe providers under `home/.local/libexec/dotfiles/hardware.d` in parallel with a deadline.
pub fn probe_providers_for_home(
    home: &Path,
    trusted: &[String],
    timeout: Duration,
) -> Vec<ProviderRecord> {
    if trusted.is_empty() {
        return Vec::new();
    }

    enum Slot<'a> {
        Probe(&'a str),
        Immediate(Box<ProviderRecord>),
    }

    let mut seen = BTreeSet::new();
    let slots: Vec<Slot<'_>> = trusted
        .iter()
        .map(|id| {
            if !valid_id(id) {
                Slot::Immediate(Box::new(ProviderRecord::error_card(
                    id,
                    format!("invalid provider id: {id:?}"),
                )))
            } else if !seen.insert(id.clone()) {
                Slot::Immediate(Box::new(ProviderRecord::error_card(
                    id,
                    format!("duplicate provider id: '{id}'"),
                )))
            } else {
                Slot::Probe(id.as_str())
            }
        })
        .collect();

    thread::scope(|scope| {
        let handles: Vec<_> = slots
            .into_iter()
            .map(|slot| match slot {
                Slot::Immediate(rec) => (None, Some(*rec)),
                Slot::Probe(id) => (
                    Some(scope.spawn(move || probe_one(home, id, timeout))),
                    None,
                ),
            })
            .collect();

        handles
            .into_iter()
            .zip(trusted.iter())
            .map(|((handle, imm), id)| match (handle, imm) {
                (_, Some(rec)) => rec,
                (Some(h), None) => h.join().unwrap_or_else(|_| {
                    ProviderRecord::error_card(id, "provider probe thread panicked")
                }),
                (None, None) => unreachable!(),
            })
            .collect()
    })
}

fn probe_one(home: &Path, id: &str, timeout: Duration) -> ProviderRecord {
    let canon_path = match resolve_trusted_provider_path(home, id) {
        Ok(p) => p,
        Err(err) => return ProviderRecord::error_card(id, err),
    };

    let mut cmd = Command::new(&canon_path);
    cmd.arg("status");
    apply_sanitized_env(&mut cmd, false);

    match capture_provider_command(&mut cmd, timeout, MAX_STDOUT_BYTES) {
        CaptureOutcome::Exited {
            code: 0, stdout, ..
        } => match parse_provider_status(id, &stdout) {
            Ok(rec) => rec,
            Err(err) => ProviderRecord::error_card(id, err),
        },
        CaptureOutcome::Exited {
            code,
            stdout,
            stderr,
        } => {
            let detail = first_line_from_bytes(&stderr)
                .or_else(|| first_line_from_bytes(&stdout))
                .unwrap_or_default();
            let msg = if detail.is_empty() {
                format!("provider exited with status {code}")
            } else {
                format!("provider exited with status {code}: {detail}")
            };
            ProviderRecord::error_card(id, msg)
        }
        CaptureOutcome::TimedOut => ProviderRecord::error_card(
            id,
            format!("provider timed out after {} ms", timeout.as_millis()),
        ),
        CaptureOutcome::StdoutOverflow => ProviderRecord::error_card(
            id,
            format!("provider stdout exceeded {MAX_STDOUT_BYTES} bytes (256 KiB)"),
        ),
        CaptureOutcome::SpawnError(err) => {
            ProviderRecord::error_card(id, format!("failed to execute provider: {err}"))
        }
    }
}

/// Strictly parse and validate a provider's v1 status JSON payload.
pub fn parse_provider_status(
    expected_id: &str,
    raw_stdout: &[u8],
) -> std::result::Result<ProviderRecord, String> {
    if raw_stdout.len() > MAX_STDOUT_BYTES {
        return Err(format!(
            "provider stdout exceeded {MAX_STDOUT_BYTES} bytes (256 KiB)"
        ));
    }
    let text = std::str::from_utf8(raw_stdout)
        .map_err(|e| format!("provider emitted invalid UTF-8: {e}"))?;
    let wire: WireProviderStatus =
        serde_json::from_str(text.trim()).map_err(|e| format!("invalid provider JSON: {e}"))?;

    if wire.schema_version != PROVIDER_SCHEMA_VERSION {
        return Err(format!(
            "incompatible schema_version {} (expected {PROVIDER_SCHEMA_VERSION})",
            wire.schema_version
        ));
    }
    if !valid_id(&wire.id) {
        return Err(format!("invalid provider id in payload: {:?}", wire.id));
    }
    if wire.id != expected_id {
        return Err(format!(
            "spoofed provider id: expected '{expected_id}', got '{}'",
            wire.id
        ));
    }
    if wire.title.trim().is_empty() {
        return Err("provider title must not be empty".to_string());
    }
    if let Some(ref edit_path) = wire.edit_path
        && !valid_edit_path(edit_path)
    {
        return Err(format!("unsafe edit_path rejected: {edit_path:?}"));
    }

    let mut actions = Vec::with_capacity(wire.actions.len());
    for act in wire.actions {
        if !valid_id(&act.id) {
            return Err(format!("invalid action id: {:?}", act.id));
        }
        if act.mode == ProviderActionMode::Edit && wire.edit_path.is_none() {
            return Err(format!(
                "edit action '{}' requires a valid edit_path",
                act.id
            ));
        }
        let label = act
            .label
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| act.id.clone());
        let pause = act.pause.unwrap_or(match act.mode {
            ProviderActionMode::Sync => WirePauseMode::Always,
            _ => WirePauseMode::Never,
        });
        actions.push(ProviderActionSpec {
            id: act.id,
            key: act.key,
            label,
            mode: act.mode,
            pause,
        });
    }

    let heading = if wire.heading.trim().is_empty() {
        wire.title.clone()
    } else {
        wire.heading
    };

    Ok(ProviderRecord {
        schema_version: wire.schema_version,
        id: wire.id,
        ok: true,
        error: None,
        title: wire.title,
        state: wire.state,
        state_label: wire.state_label,
        heading,
        subtitle: wire.subtitle,
        cli_summary: wire.cli_summary.filter(|s| !s.trim().is_empty()),
        rows: wire.rows,
        masked: wire.masked,
        edit_path: wire.edit_path,
        actions,
        data: wire.data,
    })
}

/// Execute `<provider> run <action_id>` after re-validating allowlist and filesystem checks.
pub fn run_provider_action(
    home: &Path,
    id: &str,
    action_id: &str,
    interactive: bool,
    trusted: &[String],
) -> Result<ActionOutcome> {
    run_provider_action_for_home(home, id, action_id, interactive, trusted, ACTION_TIMEOUT)
}

pub fn run_provider_action_for_home(
    home: &Path,
    id: &str,
    action_id: &str,
    interactive: bool,
    trusted: &[String],
    timeout: Duration,
) -> Result<ActionOutcome> {
    if !valid_id(id) {
        bail!("invalid provider id: {id:?}");
    }
    if !valid_id(action_id) {
        bail!("invalid action id: {action_id:?}");
    }
    if !trusted.iter().any(|p| p == id) {
        bail!("provider '{id}' is not in hardware_providers allowlist");
    }

    let canon_path = resolve_trusted_provider_path(home, id).map_err(anyhow::Error::msg)?;
    let mut cmd = Command::new(&canon_path);
    cmd.args(["run", action_id]);
    apply_sanitized_env(&mut cmd, interactive);

    if interactive {
        let status = cmd
            .status()
            .with_context(|| format!("failed to execute hardware provider '{id}'"))?;
        let code = status.code().unwrap_or(1);
        return Ok(match code {
            0 => ActionOutcome::Success {
                message: String::new(),
            },
            AUTH_REQUIRED_EXIT_CODE => ActionOutcome::NeedsForeground,
            _ => ActionOutcome::Failed {
                code,
                message: String::new(),
            },
        });
    }

    match capture_provider_command(&mut cmd, timeout, MAX_STDOUT_BYTES) {
        CaptureOutcome::Exited {
            code: 0, stdout, ..
        } => {
            let text = String::from_utf8_lossy(&stdout);
            let message = text
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("Completed: {id} {action_id}"));
            Ok(ActionOutcome::Success { message })
        }
        CaptureOutcome::Exited { code, .. } if code == AUTH_REQUIRED_EXIT_CODE => {
            Ok(ActionOutcome::NeedsForeground)
        }
        CaptureOutcome::Exited {
            code,
            stdout,
            stderr,
        } => {
            let message = first_line_from_bytes(&stderr)
                .or_else(|| first_line_from_bytes(&stdout))
                .unwrap_or_else(|| format!("exit {code}"));
            Ok(ActionOutcome::Failed { code, message })
        }
        CaptureOutcome::TimedOut => Ok(ActionOutcome::Failed {
            code: 124,
            message: format!("timed out after {} ms", timeout.as_millis()),
        }),
        CaptureOutcome::StdoutOverflow => Ok(ActionOutcome::Failed {
            code: 1,
            message: format!("provider stdout exceeded {MAX_STDOUT_BYTES} bytes (256 KiB)"),
        }),
        CaptureOutcome::SpawnError(err) => {
            bail!("failed to execute hardware provider '{id}': {err}")
        }
    }
}

/// Validate a foreground provider action request and build a safe `PendingAction::RunProvider`.
pub fn build_foreground_command(
    home: &Path,
    id: &str,
    action_id: &str,
    pause: PauseMode,
    label: String,
    trusted: &[String],
) -> Result<PendingAction> {
    if !valid_id(id) {
        bail!("invalid provider id: {id:?}");
    }
    if !valid_id(action_id) {
        bail!("invalid action id: {action_id:?}");
    }
    if !trusted.iter().any(|p| p == id) {
        bail!("provider '{id}' is not in hardware_providers allowlist");
    }
    let _canon = resolve_trusted_provider_path(home, id).map_err(anyhow::Error::msg)?;
    Ok(PendingAction::RunProvider {
        label,
        provider_id: id.to_string(),
        action_id: action_id.to_string(),
        pause,
        trusted: trusted.to_vec(),
    })
}

#[derive(Debug)]
enum CaptureOutcome {
    Exited {
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    TimedOut,
    StdoutOverflow,
    SpawnError(String),
}

fn set_nonblocking(fd: std::os::fd::RawFd) -> bool {
    // SAFETY: `fd` is a valid open pipe descriptor owned by this process.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return false;
        }
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    }
}

fn kill_process_group(pgid: Option<libc::pid_t>) {
    if let Some(pgid) = pgid
        && pgid > 1
    {
        // SAFETY: `pre_exec` placed the child into its own process group (`pgid == pid > 1`).
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

struct ProcessGroupGuard(Option<libc::pid_t>);

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        kill_process_group(self.0);
    }
}

fn kill_child_group(child: &mut std::process::Child, pgid: Option<libc::pid_t>) {
    kill_process_group(pgid);
    let _ = child.kill();
    let _ = child.wait();
}

enum DrainResult {
    Ok,
    Overflow,
}

fn drain_stdout_strict<R: Read>(
    slot: &mut Option<R>,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> DrainResult {
    let mut chunk = [0u8; 4096];
    let mut close = false;
    let max_iters = (max_bytes / chunk.len()) + 2;
    if let Some(reader) = slot.as_mut() {
        for _ in 0..max_iters {
            match reader.read(&mut chunk) {
                Ok(0) => {
                    close = true;
                    break;
                }
                Ok(n) => {
                    if buf.len().saturating_add(n) > max_bytes {
                        *slot = None;
                        return DrainResult::Overflow;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    close = true;
                    break;
                }
            }
        }
    }
    if close {
        *slot = None;
    }
    DrainResult::Ok
}

fn drain_stderr_bounded<R: Read>(slot: &mut Option<R>, buf: &mut Vec<u8>) {
    let mut chunk = [0u8; 4096];
    let mut close = false;
    if let Some(reader) = slot.as_mut() {
        for _ in 0..8 {
            match reader.read(&mut chunk) {
                Ok(0) => {
                    close = true;
                    break;
                }
                Ok(n) => {
                    let keep = n.min(MAX_STDERR_BYTES.saturating_sub(buf.len()));
                    buf.extend_from_slice(&chunk[..keep]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    close = true;
                    break;
                }
            }
        }
    }
    if close {
        *slot = None;
    }
}

fn capture_provider_command(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout: usize,
) -> CaptureOutcome {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // SAFETY: `setpgid(0, 0)` is async-signal-safe and isolates the non-interactive
    // child into its own process group so timeout/overflow cleanup kills grandchildren too.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => return CaptureOutcome::SpawnError(err.to_string()),
    };
    let pgid = libc::pid_t::try_from(child.id()).ok().filter(|&p| p > 1);
    let _pg_guard = ProcessGroupGuard(pgid);

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let stdout_ok = stdout_pipe
        .as_ref()
        .is_some_and(|p| set_nonblocking(p.as_raw_fd()));
    let stderr_ok = stderr_pipe
        .as_ref()
        .is_some_and(|p| set_nonblocking(p.as_raw_fd()));
    if !stdout_ok || !stderr_ok {
        drop(stdout_pipe);
        drop(stderr_pipe);
        kill_child_group(&mut child, pgid);
        return CaptureOutcome::SpawnError("failed to configure non-blocking pipes".to_string());
    }

    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    let deadline = Instant::now() + timeout;

    loop {
        if matches!(
            drain_stdout_strict(&mut stdout_pipe, &mut out_bytes, max_stdout),
            DrainResult::Overflow
        ) {
            drop(stdout_pipe);
            drop(stderr_pipe);
            kill_child_group(&mut child, pgid);
            return CaptureOutcome::StdoutOverflow;
        }
        drain_stderr_bounded(&mut stderr_pipe, &mut err_bytes);

        match child.try_wait() {
            Ok(Some(status)) => {
                if matches!(
                    drain_stdout_strict(&mut stdout_pipe, &mut out_bytes, max_stdout),
                    DrainResult::Overflow
                ) {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    kill_process_group(pgid);
                    return CaptureOutcome::StdoutOverflow;
                }
                drain_stderr_bounded(&mut stderr_pipe, &mut err_bytes);
                drop(stdout_pipe);
                drop(stderr_pipe);
                kill_process_group(pgid);
                return CaptureOutcome::Exited {
                    code: status.code().unwrap_or(1),
                    stdout: out_bytes,
                    stderr: err_bytes,
                };
            }
            Ok(None) => {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    kill_child_group(&mut child, pgid);
                    return CaptureOutcome::TimedOut;
                };
                if rem.is_zero() {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    kill_child_group(&mut child, pgid);
                    return CaptureOutcome::TimedOut;
                }

                let mut fds = [libc::pollfd {
                    fd: -1,
                    events: libc::POLLIN,
                    revents: 0,
                }; 2];
                let mut nfds: libc::nfds_t = 0;
                if let Some(p) = stdout_pipe.as_ref() {
                    fds[nfds as usize].fd = p.as_raw_fd();
                    nfds += 1;
                }
                if let Some(p) = stderr_pipe.as_ref() {
                    fds[nfds as usize].fd = p.as_raw_fd();
                    nfds += 1;
                }
                if nfds > 0 {
                    let wait_ms = rem.as_millis().clamp(1, 15) as libc::c_int;
                    // SAFETY: `fds` holds `nfds` valid open pipe descriptors.
                    unsafe {
                        let _ = libc::poll(fds.as_mut_ptr(), nfds, wait_ms);
                    }
                } else {
                    thread::sleep(rem.min(Duration::from_millis(15)));
                }
            }
            Err(err) => {
                drop(stdout_pipe);
                drop(stderr_pipe);
                kill_child_group(&mut child, pgid);
                return CaptureOutcome::SpawnError(err.to_string());
            }
        }
    }
}

fn first_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(ToString::to_string)
}

fn first_line_from_bytes(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    first_non_empty_line(&text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BundleSpec, MachineSpec};
    use std::collections::BTreeMap;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

    struct TempSandbox {
        root: PathBuf,
    }

    impl TempSandbox {
        fn new(label: &str) -> Self {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = env::temp_dir().join(format!(
                "dotfiles-hw-test-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).expect("create sandbox root");
            fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
            Self { root }
        }

        fn hardware_dir(&self) -> PathBuf {
            let mut cur = self.root.clone();
            fs::create_dir_all(&cur).expect("create sandbox root");
            fs::set_permissions(&cur, fs::Permissions::from_mode(0o755)).unwrap();
            for &(comp, _) in HARDWARE_DIR_COMPONENTS {
                cur.push(comp);
                fs::create_dir_all(&cur).expect("create hardware ancestor dir");
                fs::set_permissions(&cur, fs::Permissions::from_mode(0o755)).unwrap();
            }
            cur
        }

        fn write_provider(&self, id: &str, body: &str, mode: u32) -> PathBuf {
            let dir = self.hardware_dir();
            let path = dir.join(id);
            fs::write(&path, body).expect("write provider script");
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            path
        }
    }

    impl Drop for TempSandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn valid_status_script(id: &str, title: &str) -> String {
        format!(
            r#"#!/bin/sh
if [ "$1" = "status" ]; then
  cat <<'EOF'
{{
  "schema_version": 1,
  "id": "{id}",
  "title": "{title}",
  "state": "on",
  "state_label": "80%",
  "heading": "{title} Heading",
  "subtitle": "real subtitle",
  "cli_summary": "summary for {id}",
  "rows": [
    {{ "type": "kv", "key": "Mode", "value": "active" }},
    {{ "type": "section", "title": "Details" }},
    {{ "type": "text", "text": "Plain text" }},
    {{ "type": "dim", "text": "Dim text" }},
    {{ "type": "warn", "text": "Warn text" }},
    {{ "type": "device", "id": "0001:0001", "name": "Test KB", "status": "remapped", "state": "on", "hint": "" }}
  ],
  "masked": {{
    "subtitle": "masked subtitle",
    "rows": [
      {{ "type": "kv", "key": "Mode", "value": "redacted" }}
    ]
  }},
  "edit_path": "system/desktop/etc/demo.conf",
  "actions": [
    {{ "id": "toggle", "key": "toggle", "label": "toggle", "mode": "background" }},
    {{ "id": "edit", "key": "edit", "label": "edit", "mode": "edit" }},
    {{ "id": "sync", "key": "sync", "label": "sync", "mode": "sync" }}
  ],
  "data": {{ "ok": true, "provider": "{id}" }}
}}
EOF
  exit 0
fi
exit 1
"#
        )
    }

    #[test]
    fn valid_id_and_edit_path_rules() {
        assert!(valid_id("a"));
        assert!(valid_id("battery"));
        assert!(valid_id("gpu_0-ctrl"));
        assert!(valid_id(&"a".repeat(64)));

        assert!(!valid_id(""));
        assert!(!valid_id(&"a".repeat(65)));
        assert!(!valid_id("-leading"));
        assert!(!valid_id("_leading"));
        assert!(!valid_id("Upper"));
        assert!(!valid_id("../escape"));
        assert!(!valid_id("a/b"));
        assert!(!valid_id("a b"));

        assert!(valid_edit_path("system/desktop/etc/keyd/default.conf"));
        assert!(valid_edit_path("file.conf"));
        assert!(!valid_edit_path(""));
        assert!(!valid_edit_path("/etc/passwd"));
        assert!(!valid_edit_path("../etc/passwd"));
        assert!(!valid_edit_path("system/../../etc/passwd"));
        assert!(!valid_edit_path("foo\0bar"));
        assert!(!valid_edit_path("."));
    }

    #[test]
    fn trusted_providers_precedence_and_builtin_override() {
        let mut bundles = BTreeMap::new();
        bundles.insert(
            "desktop".to_string(),
            BundleSpec {
                hardware_providers: vec!["keymap".into(), "logid".into()],
                ..Default::default()
            },
        );
        bundles.insert(
            "mobile".to_string(),
            BundleSpec {
                hardware_providers: vec!["keymap".into(), "dgpu".into(), "battery".into()],
                ..Default::default()
            },
        );
        let mut machines = BTreeMap::new();
        machines.insert(
            "box-a".to_string(),
            MachineSpec {
                bundles: vec!["desktop".into(), "mobile".into()],
                ..Default::default()
            },
        );
        machines.insert(
            "box-b".to_string(),
            MachineSpec {
                bundles: vec!["desktop".into(), "mobile".into()],
                hardware_providers: Some(vec!["battery".into(), "custom".into()]),
                ..Default::default()
            },
        );
        machines.insert(
            "box-disabled".to_string(),
            MachineSpec {
                bundles: vec!["desktop".into(), "mobile".into()],
                hardware_providers: Some(vec![]),
                ..Default::default()
            },
        );
        machines.insert(
            "server".to_string(),
            MachineSpec {
                bundles: vec![],
                ..Default::default()
            },
        );

        let data = ChezmoiData {
            machine: "box-a".to_string(),
            machines,
            bundles,
            ..Default::default()
        };

        // Bundle union preserves order and deduplicates.
        assert_eq!(
            trusted_providers_with_overrides(Some(&data), None, None),
            vec!["keymap", "logid", "dgpu", "battery"]
        );
        // Machine override wins over bundles.
        assert_eq!(
            trusted_providers_with_overrides(Some(&data), None, Some("box-b")),
            vec!["battery", "custom"]
        );
        // Explicit empty machine override (`hardware_providers = []`) disables bundle providers.
        assert!(
            trusted_providers_with_overrides(Some(&data), None, Some("box-disabled")).is_empty()
        );
        // Clean server has empty allowlist.
        assert!(trusted_providers_with_overrides(Some(&data), None, Some("server")).is_empty());
        // DOTFILES_HARDWARE_BUILTIN=1 bypasses all external providers.
        assert!(trusted_providers_with_overrides(Some(&data), Some("1"), None).is_empty());
        assert!(trusted_providers_with_overrides(Some(&data), Some("1"), Some("box-b")).is_empty());

        // Deserialization distinguishes omitted (`None`) from explicit empty (`Some([])`).
        let omitted: MachineSpec = serde_json::from_str(r#"{"bundles":["desktop"]}"#).unwrap();
        assert_eq!(omitted.hardware_providers, None);
        let explicit_empty: MachineSpec =
            serde_json::from_str(r#"{"bundles":["desktop"],"hardware_providers":[]}"#).unwrap();
        assert_eq!(explicit_empty.hardware_providers, Some(vec![]));
    }

    #[test]
    fn chaos_matrix_json_schema_spoofing_duplicates_and_edit_path() {
        let sb = TempSandbox::new("schema");
        sb.write_provider("good", &valid_status_script("good", "Good Control"), 0o755);
        sb.write_provider("badjson", "#!/bin/sh\necho '{not valid json'\n", 0o755);
        sb.write_provider(
            "badver",
            r#"#!/bin/sh
echo '{"schema_version":2,"id":"badver","title":"V2","state":"on"}'
"#,
            0o755,
        );
        sb.write_provider(
            "spoof",
            r#"#!/bin/sh
echo '{"schema_version":1,"id":"other","title":"Spoof","state":"on"}'
"#,
            0o755,
        );
        sb.write_provider(
            "badedit",
            r#"#!/bin/sh
echo '{"schema_version":1,"id":"badedit","title":"BadEdit","state":"on","edit_path":"../etc/passwd","actions":[{"id":"edit","key":"edit","label":"edit","mode":"edit"}]}'
"#,
            0o755,
        );
        sb.write_provider(
            "noeditpath",
            r#"#!/bin/sh
echo '{"schema_version":1,"id":"noeditpath","title":"NoEdit","state":"on","actions":[{"id":"edit","key":"edit","label":"edit","mode":"edit"}]}'
"#,
            0o755,
        );
        sb.write_provider(
            "rogue",
            &valid_status_script("rogue", "Untrusted Rogue"),
            0o755,
        );

        let trusted = vec![
            "good".to_string(),
            "badjson".to_string(),
            "badver".to_string(),
            "spoof".to_string(),
            "badedit".to_string(),
            "noeditpath".to_string(),
            "missing".to_string(),
            "good".to_string(), // duplicate!
            "../invalid".to_string(),
        ];

        let records = probe_providers(&sb.root, &trusted);
        assert_eq!(records.len(), trusted.len());
        // Untrusted "rogue" must never appear.
        assert!(!records.iter().any(|r| r.id == "rogue"));

        assert!(records[0].ok);
        assert_eq!(records[0].id, "good");
        assert_eq!(records[0].state, WireState::On);
        assert_eq!(
            records[0].data.as_ref().and_then(|v| v.get("provider")).and_then(|v| v.as_str()),
            Some("good")
        );

        // Every chaos failure produces a fail-visible State::Error card with R + a recovery actions.
        let expected_err_fragments = [
            (1, "invalid provider JSON"),
            (2, "incompatible schema_version 2"),
            (3, "spoofed provider id"),
            (4, "unsafe edit_path rejected"),
            (5, "requires a valid edit_path"),
            (6, "not found"),
            (7, "duplicate provider id"),
            (8, "invalid provider id"),
        ];
        for (idx, needle) in expected_err_fragments {
            let rec = &records[idx];
            assert!(!rec.ok, "record {idx} should fail: {rec:?}");
            assert_eq!(rec.state, WireState::Error);
            let err = rec.error.as_deref().unwrap_or("");
            assert!(
                err.contains(needle),
                "record {idx} error {err:?} missing {needle:?}"
            );
            let card = rec.to_control_card();
            assert!(matches!(card.state, State::Error));
            assert!(card.actions.iter().any(|a| a.key == ActionKey::Restart));
            assert!(card.actions.iter().any(|a| a.key == ActionKey::Sync));
        }

        // Direct action against untrusted provider fails closed.
        let untrusted_res = run_provider_action(&sb.root, "rogue", "toggle", false, &trusted);
        assert!(untrusted_res.is_err());
        assert!(
            untrusted_res
                .unwrap_err()
                .to_string()
                .contains("allowlist")
        );
    }

    #[test]
    fn filesystem_security_checks_reject_writable_and_symlinks() {
        // 1. Group-writable & world-writable provider file rejected.
        let sb = TempSandbox::new("fs-file");
        sb.write_provider("gwrite", &valid_status_script("gwrite", "GW"), 0o775);
        sb.write_provider("wwrite", &valid_status_script("wwrite", "WW"), 0o757);
        sb.write_provider("noexec", &valid_status_script("noexec", "NE"), 0o644);
        let outside = sb.root.join("outside-provider");
        fs::write(&outside, valid_status_script("escape", "Escape")).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&outside, sb.hardware_dir().join("escape")).unwrap();

        let trusted = vec![
            "gwrite".to_string(),
            "wwrite".to_string(),
            "noexec".to_string(),
            "escape".to_string(),
        ];
        let recs = probe_providers(&sb.root, &trusted);
        assert!(recs[0].error.as_deref().unwrap().contains("group/world-writable"));
        assert!(recs[1].error.as_deref().unwrap().contains("group/world-writable"));
        assert!(recs[2].error.as_deref().unwrap().contains("not executable"));
        assert!(recs[3].error.as_deref().unwrap().contains("escapes hardware.d"));

        // 2. Group/world-writable hardware.d directory rejected.
        let sb_dir = TempSandbox::new("fs-dir");
        sb_dir.write_provider("ok", &valid_status_script("ok", "Ok"), 0o755);
        fs::set_permissions(sb_dir.hardware_dir(), fs::Permissions::from_mode(0o775)).unwrap();
        let recs_dir = probe_providers(&sb_dir.root, &["ok".to_string()]);
        assert!(!recs_dir[0].ok);
        assert!(
            recs_dir[0]
                .error
                .as_deref()
                .unwrap()
                .contains("hardware.d is group/world-writable")
        );

        // 3. Symlinked hardware.d directory rejected.
        let sb_sym = TempSandbox::new("fs-symdir");
        let real_dir = sb_sym.root.join("real-hardware");
        fs::create_dir_all(&real_dir).unwrap();
        fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let p = real_dir.join("ok");
        fs::write(&p, valid_status_script("ok", "Ok")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        let mut parent = sb_sym.root.clone();
        for &(comp, _) in &HARDWARE_DIR_COMPONENTS[..HARDWARE_DIR_COMPONENTS.len() - 1] {
            parent.push(comp);
            fs::create_dir_all(&parent).unwrap();
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        }
        symlink(&real_dir, hardware_dir_for_home(&sb_sym.root)).unwrap();
        let recs_sym = probe_providers(&sb_sym.root, &["ok".to_string()]);
        assert!(!recs_sym[0].ok);
        assert!(
            recs_sym[0]
                .error
                .as_deref()
                .unwrap()
                .contains("hardware.d must not be a symlink")
        );

        // 4. Group-writable ancestor directory (`.local/libexec` 0o775) rejected.
        let sb_anc = TempSandbox::new("fs-anc-mode");
        sb_anc.write_provider("ok", &valid_status_script("ok", "Ok"), 0o755);
        fs::set_permissions(
            sb_anc.root.join(".local/libexec"),
            fs::Permissions::from_mode(0o775),
        )
        .unwrap();
        let recs_anc = probe_providers(&sb_anc.root, &["ok".to_string()]);
        assert!(!recs_anc[0].ok);
        assert!(
            recs_anc[0]
                .error
                .as_deref()
                .unwrap()
                .contains(".local/libexec is group/world-writable"),
            "{:?}",
            recs_anc[0].error
        );

        // 5. Symlinked ancestor directory (`.local/libexec/dotfiles` symlink) rejected.
        let sb_anc_sym = TempSandbox::new("fs-anc-sym");
        let real_dotfiles = sb_anc_sym.root.join("real-dotfiles");
        let real_hwd = real_dotfiles.join("hardware.d");
        fs::create_dir_all(&real_hwd).unwrap();
        fs::set_permissions(&real_dotfiles, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&real_hwd, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(real_hwd.join("ok"), valid_status_script("ok", "Ok")).unwrap();
        fs::set_permissions(real_hwd.join("ok"), fs::Permissions::from_mode(0o755)).unwrap();
        let mut libexec = sb_anc_sym.root.clone();
        for comp in [".local", "libexec"] {
            libexec.push(comp);
            fs::create_dir_all(&libexec).unwrap();
            fs::set_permissions(&libexec, fs::Permissions::from_mode(0o755)).unwrap();
        }
        symlink(&real_dotfiles, libexec.join("dotfiles")).unwrap();
        let recs_anc_sym = probe_providers(&sb_anc_sym.root, &["ok".to_string()]);
        assert!(!recs_anc_sym[0].ok);
        assert!(
            recs_anc_sym[0]
                .error
                .as_deref()
                .unwrap()
                .contains(".local/libexec/dotfiles must not be a symlink"),
            "{:?}",
            recs_anc_sym[0].error
        );
    }

    fn pid_exited(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only probes process existence without delivering a signal.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        }
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| rest.starts_with('Z')))
            .unwrap_or(false)
    }

    fn assert_pid_exits_promptly(pid: libc::pid_t, label: &str) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if pid_exited(pid) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        // Clean up before failing so a test failure never leaks a sleeper.
        unsafe {
            let _ = libc::kill(pid, libc::SIGKILL);
        }
        panic!("{label} (pid {pid}) outlived provider probe");
    }

    #[test]
    fn oversized_stdout_rejected_and_timeout_does_not_stall_sibling() {
        let sb = TempSandbox::new("limits");
        let overflow_gc_pid = sb.root.join("overflow-grandchild.pid");
        sb.write_provider(
            "huge",
            &format!(
                "#!/bin/sh\nsleep 30 >/dev/null 2>&1 &\necho $! > '{}'\nhead -c 300000 /dev/zero | tr '\\0' 'a'\n",
                overflow_gc_pid.display()
            ),
            0o755,
        );
        sb.write_provider("slow", "#!/bin/sh\nsleep 10\n", 0o755);
        sb.write_provider("fast", &valid_status_script("fast", "Fast Card"), 0o755);
        // Grandchild inheriting stdout/stderr must not stall probe completion and must be killed on exit.
        let gc_pid_file = sb.root.join("grandchild.pid");
        sb.write_provider(
            "grandchild",
            &format!(
                "#!/bin/sh\nsleep 30 >/dev/stdout 2>/dev/stderr &\necho $! > '{}'\n{}\n",
                gc_pid_file.display(),
                valid_status_script("grandchild", "Grandchild")
                    .strip_prefix("#!/bin/sh\n")
                    .unwrap()
            ),
            0o755,
        );

        let t0 = Instant::now();
        let recs = probe_providers_for_home(
            &sb.root,
            &[
                "huge".into(),
                "slow".into(),
                "fast".into(),
                "grandchild".into(),
            ],
            Duration::from_millis(350),
        );
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "parallel probe stalled: {elapsed:?}"
        );

        assert!(!recs[0].ok);
        assert!(
            recs[0]
                .error
                .as_deref()
                .unwrap()
                .contains("exceeded 262144 bytes")
        );

        assert!(!recs[1].ok);
        assert!(recs[1].error.as_deref().unwrap().contains("timed out"));

        assert!(recs[2].ok, "fast sibling failed: {:?}", recs[2]);
        assert_eq!(recs[2].title, "Fast Card");

        assert!(recs[3].ok, "grandchild provider failed: {:?}", recs[3]);
        assert_eq!(recs[3].title, "Grandchild");

        let gc_pid: libc::pid_t = fs::read_to_string(&gc_pid_file)
            .expect("grandchild pid file")
            .trim()
            .parse()
            .expect("parse grandchild pid");
        assert_pid_exits_promptly(gc_pid, "normal-exit grandchild");

        let ov_pid: libc::pid_t = fs::read_to_string(&overflow_gc_pid)
            .expect("overflow grandchild pid file")
            .trim()
            .parse()
            .expect("parse overflow grandchild pid");
        assert_pid_exits_promptly(ov_pid, "overflow grandchild");
    }

    #[test]
    fn privacy_masking_omits_raw_subtitle_and_masks_error_cards() {
        let raw_json = br#"{
            "schema_version": 1,
            "id": "demo",
            "title": "Demo",
            "state": "on",
            "subtitle": "secret-device-serial-999",
            "rows": [
                { "type": "kv", "key": "Serial", "value": "999" }
            ],
            "masked": {
                "rows": [
                    { "type": "kv", "key": "Serial", "value": "redacted" }
                ]
            }
        }"#;
        let rec = parse_provider_status("demo", raw_json).expect("parse masked-without-subtitle");
        let card = rec.to_control_card();
        assert_eq!(card.presentation(false).subtitle, "secret-device-serial-999");
        assert_eq!(card.presentation(true).subtitle, "");

        let err_rec = ProviderRecord::error_card(
            "demo",
            "/srv/private/secret.conf: stderr leaked secret-token",
        );
        let err_card = err_rec.to_control_card();
        let masked = err_card.presentation(true);
        assert_eq!(masked.subtitle, "provider error");
        assert!(matches!(
            masked.rows.as_slice(),
            [CardRow::Error(msg)] if msg == "Hardware provider error (hidden in privacy mode)."
        ));
    }

    #[test]
    fn resolve_edit_path_rejects_symlink_escapes_and_allows_contained_paths() {
        let sb = TempSandbox::new("edit-path");
        let source_root = sb.root.join("source");
        let outside_dir = sb.root.join("outside");
        fs::create_dir_all(source_root.join("system/desktop")).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let valid_file = source_root.join("system/desktop/keyd.conf");
        fs::write(&valid_file, "[main]\n").unwrap();
        let outside_file = outside_dir.join("secret.conf");
        fs::write(&outside_file, "secret\n").unwrap();

        // Valid existing and non-existent paths strictly inside source_root succeed.
        let ok_existing = resolve_edit_path(&source_root, "system/desktop/keyd.conf").unwrap();
        assert_eq!(ok_existing, fs::canonicalize(&valid_file).unwrap());
        let ok_new = resolve_edit_path(&source_root, "system/desktop/new.conf").unwrap();
        assert_eq!(
            ok_new,
            fs::canonicalize(&source_root)
                .unwrap()
                .join("system/desktop/new.conf")
        );

        // Symlinked file pointing outside source_root is rejected.
        symlink(&outside_file, source_root.join("system/escape.conf")).unwrap();
        let err_file = resolve_edit_path(&source_root, "system/escape.conf").unwrap_err();
        assert!(err_file.contains("escapes source tree"), "{err_file}");

        // Symlinked directory pointing outside source_root with non-existent child is rejected.
        symlink(&outside_dir, source_root.join("system/escape-dir")).unwrap();
        let err_dir = resolve_edit_path(&source_root, "system/escape-dir/future.conf").unwrap_err();
        assert!(err_dir.contains("escapes source tree"), "{err_dir}");

        // Dangling symlink pointing outside source_root is rejected.
        symlink(
            outside_dir.join("nonexistent.conf"),
            source_root.join("system/dangling.conf"),
        )
        .unwrap();
        let err_dangling = resolve_edit_path(&source_root, "system/dangling.conf").unwrap_err();
        assert!(
            err_dangling.contains("broken symlink") || err_dangling.contains("escapes"),
            "{err_dangling}"
        );
    }

    #[test]
    fn default_two_second_deadline_runs_providers_in_parallel_without_stalling() {
        let sb = TempSandbox::new("parallel-2s");
        sb.write_provider("stuck-a", "#!/bin/sh\nsleep 10\n", 0o755);
        sb.write_provider("stuck-b", "#!/bin/sh\nsleep 10\n", 0o755);
        sb.write_provider("fast", &valid_status_script("fast", "Fast Sibling"), 0o755);

        let t0 = Instant::now();
        let recs = probe_providers(
            &sb.root,
            &["stuck-a".into(), "stuck-b".into(), "fast".into()],
        );
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(1900) && elapsed < Duration::from_millis(3800),
            "expected ~2s parallel deadline for two stuck providers, got {elapsed:?}"
        );
        assert!(!recs[0].ok);
        assert!(recs[0].error.as_deref().unwrap().contains("timed out after 2000 ms"));
        assert!(!recs[1].ok);
        assert!(recs[1].error.as_deref().unwrap().contains("timed out after 2000 ms"));
        assert!(recs[2].ok);
        assert_eq!(recs[2].title, "Fast Sibling");
    }

    #[test]
    fn sanitized_env_strips_secrets_and_sets_noninteractive_flag() {
        let sb = TempSandbox::new("env");
        sb.write_provider(
            "envcheck",
            r#"#!/bin/sh
if [ "$1" = "status" ]; then
  printf '{"schema_version":1,"id":"envcheck","title":"Env","state":"on","data":{"gh":"%s","openai":"%s","aws":"%s","ssh":"%s","ni":"%s"}}\n' \
    "${GH_TOKEN:-}" "${OPENAI_API_KEY:-}" "${AWS_SECRET_ACCESS_KEY:-}" "${SSH_AUTH_SOCK:-}" "${DOTFILES_NONINTERACTIVE:-}"
  exit 0
fi
exit 1
"#,
            0o755,
        );

        // 1. Direct simulated parent env with secrets: only allowlisted keys pass through.
        let mut cmd = Command::new(sb.hardware_dir().join("envcheck"));
        cmd.arg("status");
        cmd.env("GH_TOKEN", "preexisting_secret");
        let fake_parent = [
            ("PATH", OsStr::new("/usr/bin:/bin")),
            ("HOME", OsStr::new("/tmp/home")),
            ("GH_TOKEN", OsStr::new("ghp_secret")),
            ("GITHUB_TOKEN", OsStr::new("ghp_secret2")),
            ("OPENAI_API_KEY", OsStr::new("sk-secret")),
            ("ANTHROPIC_API_KEY", OsStr::new("sk-ant-secret")),
            ("AWS_SECRET_ACCESS_KEY", OsStr::new("aws-secret")),
            ("SSH_AUTH_SOCK", OsStr::new("/tmp/ssh.sock")),
        ];
        apply_sanitized_env_from(&mut cmd, false, fake_parent);
        match capture_provider_command(&mut cmd, PROBE_TIMEOUT, MAX_STDOUT_BYTES) {
            CaptureOutcome::Exited {
                code: 0, stdout, ..
            } => {
                let rec = parse_provider_status("envcheck", &stdout).expect("parse envcheck");
                let data = rec.data.expect("data object");
                assert_eq!(data["gh"], "");
                assert_eq!(data["openai"], "");
                assert_eq!(data["aws"], "");
                assert_eq!(data["ssh"], "");
                assert_eq!(data["ni"], "1");
            }
            other => panic!("unexpected capture outcome: {other:?}"),
        }

        // 2. Interactive mode omits DOTFILES_NONINTERACTIVE and still strips secrets.
        let mut fg_cmd = Command::new(sb.hardware_dir().join("envcheck"));
        fg_cmd.arg("status");
        apply_sanitized_env_from(&mut fg_cmd, true, fake_parent);
        match capture_provider_command(&mut fg_cmd, PROBE_TIMEOUT, MAX_STDOUT_BYTES) {
            CaptureOutcome::Exited {
                code: 0, stdout, ..
            } => {
                let rec = parse_provider_status("envcheck", &stdout).expect("parse envcheck");
                let data = rec.data.expect("data object");
                assert_eq!(data["gh"], "");
                assert_eq!(data["openai"], "");
                assert_eq!(data["aws"], "");
                assert_eq!(data["ssh"], "");
                assert_eq!(data["ni"], "");
            }
            other => panic!("unexpected capture outcome: {other:?}"),
        }

        // 3. Real probe_providers path never leaks secrets into child env.
        let recs = probe_providers(&sb.root, &["envcheck".to_string()]);
        assert!(recs[0].ok, "{:?}", recs[0]);
        let data = recs[0].data.as_ref().expect("data");
        assert_eq!(data["gh"], "");
        assert_eq!(data["openai"], "");
        assert_eq!(data["aws"], "");
        assert_eq!(data["ssh"], "");
        assert_eq!(data["ni"], "1");
    }

    #[test]
    fn run_provider_action_supports_exit_77_escalation_and_foreground_success() {
        let sb = TempSandbox::new("action77");
        sb.write_provider(
            "elev",
            r#"#!/bin/sh
if [ "$1" = "run" ] && [ "$2" = "toggle" ]; then
  if [ "${DOTFILES_NONINTERACTIVE:-0}" = "1" ]; then
    exit 77
  fi
  echo "elevated ok"
  exit 0
fi
if [ "$1" = "run" ] && [ "$2" = "ok" ]; then
  echo "first line"
  echo "Applied toggle cleanly"
  exit 0
fi
if [ "$1" = "run" ] && [ "$2" = "fail" ]; then
  echo "permission denied" >&2
  exit 3
fi
exit 2
"#,
            0o755,
        );
        let trusted = vec!["elev".to_string()];

        // Background non-interactive run hits exit 77 -> NeedsForeground.
        let bg = run_provider_action(&sb.root, "elev", "toggle", false, &trusted).unwrap();
        assert_eq!(bg, ActionOutcome::NeedsForeground);

        // Foreground interactive run omits DOTFILES_NONINTERACTIVE -> succeeds!
        let fg = run_provider_action(&sb.root, "elev", "toggle", true, &trusted).unwrap();
        assert_eq!(
            fg,
            ActionOutcome::Success {
                message: String::new()
            }
        );

        // Background success uses last non-empty stdout line.
        let ok = run_provider_action(&sb.root, "elev", "ok", false, &trusted).unwrap();
        assert_eq!(
            ok,
            ActionOutcome::Success {
                message: "Applied toggle cleanly".to_string()
            }
        );

        // Background failure reports exit code and first stderr line.
        let fail = run_provider_action(&sb.root, "elev", "fail", false, &trusted).unwrap();
        assert_eq!(
            fail,
            ActionOutcome::Failed {
                code: 3,
                message: "permission denied".to_string()
            }
        );

        // Foreground builder validates trust and returns PendingAction::RunProvider.
        let pending = build_foreground_command(
            &sb.root,
            "elev",
            "toggle",
            PauseMode::OnError,
            "elev toggle".into(),
            &trusted,
        )
        .unwrap();
        assert!(matches!(
            pending,
            PendingAction::RunProvider {
                provider_id,
                action_id,
                pause: PauseMode::OnError,
                ..
            } if provider_id == "elev" && action_id == "toggle"
        ));
    }
}
