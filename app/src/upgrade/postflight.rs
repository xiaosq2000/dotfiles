use super::{Issue, Layer, Postflight, elapsed, runner, state};
use serde_json::Value;
use std::collections::BTreeSet;
use std::process::Command;
use std::time::Instant;

impl Postflight {
    pub fn error(msg: String) -> Self {
        Self {
            status: "error".into(),
            error_output: msg,
            ..Self::default()
        }
    }
    fn issue(&mut self, severity: &str, message: impl Into<String>) {
        self.issues.push(Issue {
            severity: severity.into(),
            message: message.into(),
        });
    }
    fn skipped(name: &str) -> Self {
        Self {
            status: "skipped".into(),
            summary: Some(format!("{name} not installed")),
            ..Self::default()
        }
    }
    fn domain(&mut self, name: &str, domain: &Value) {
        if domain["status"] == "deferred" {
            self.notes.push(format!(
                "{name}: {}",
                domain["summary"].as_str().unwrap_or("deferred")
            ));
        }
        for action in strings(&domain["actions"]) {
            let note = format!("{name}: {action}");
            if !self.notes.iter().any(|n| n == action || n == &note) {
                self.notes.push(note);
            }
        }
        for issue in strings(&domain["issues"]) {
            let sev = if self.status == "error" || domain["status"] == "error" {
                "error"
            } else {
                "warn"
            };
            self.issue(sev, format!("{name}: {issue}"));
        }
    }
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub fn reconcile(layers: &BTreeSet<Layer>, verbose: bool) -> Postflight {
    let start = Instant::now();
    let path = match crate::infra::ValidatedRuntime::resolve() {
        Ok(rt) => rt.helper("dotfiles-reconcile"),
        Err(err) => return Postflight::error(format!("{err:#}; pending marker kept")),
    };
    let csv = layers
        .iter()
        .map(|l| l.name())
        .collect::<Vec<_>>()
        .join(",");
    let output = runner::run(
        crate::provider_exec::reconcile_command(&path)
            .env_remove("DOTFILES_UPGRADE_BATCH")
            .args(["--trigger", "upgrade", "--layers", &csv, "--json"]),
        180,
        verbose,
    );
    let data: Value = serde_json::from_str(&output.out).unwrap_or_default();
    let status = data["status"].as_str().unwrap_or_default().to_lowercase();
    let mut result = Postflight::default();
    result.status = if output.code != 0 {
        result.error_output = output.tail();
        "error".into()
    } else if matches!(status.as_str(), "ok" | "deferred" | "warn" | "error") {
        status
    } else {
        result.issue(
            "error",
            if output.out.is_empty() {
                "reconcile produced no JSON status; pending marker kept"
            } else if data.is_object() {
                "reconcile returned missing/unrecognized status; pending marker kept"
            } else {
                "reconcile emitted non-JSON output"
            },
        );
        result.error_output = output.tail();
        "error".into()
    };
    for act in strings(&data["actions"]) {
        if !result.notes.iter().any(|n| n == act) {
            result.notes.push(act.into());
        }
    }
    match &data["domains"] {
        Value::Object(map) => {
            for (name, domain) in map {
                result.domain(name, domain);
            }
        }
        Value::Array(items) => {
            for domain in items {
                result.domain(domain["domain"].as_str().unwrap_or("reconcile"), domain);
            }
        }
        _ => {}
    }
    // Only a successful process AND a positive JSON acknowledgement consume the record.
    if result.status == "ok"
        && let Err(e) = state::pending().and_then(|mut pending| {
            pending.retain(|layer| !layers.contains(layer));
            state::save(&pending)
        })
    {
        result = Postflight::error(format!("could not update upgrade recovery record: {e}"));
    }
    result.summary = Some(match result.status.as_str() {
        "ok" => format!("reconciled ({csv})"),
        "deferred" => format!("reconcile deferred ({csv}; pending marker kept)"),
        _ => format!("reconcile failed ({csv})"),
    });
    result.elapsed = elapsed(start);
    result
}

pub fn doctor() -> Postflight {
    let start = Instant::now();
    let Some(bin) = crate::infra::which("dotfiles") else {
        return Postflight::skipped("dotfiles");
    };
    let output = runner::run(
        Command::new(bin)
            .env_remove("DOTFILES_UPGRADE_BATCH")
            .args(["doctor", "--json"]),
        60,
        false,
    );
    let data: Value = serde_json::from_str(&output.out).unwrap_or_default();
    let status = match data["status"].as_str() {
        Some("warn") => "warn",
        Some("error") => "error",
        _ if output.code != 0 => "error",
        _ => "ok",
    };
    let mut result = Postflight {
        status: status.into(),
        elapsed: elapsed(start),
        ..Postflight::default()
    };
    for item in data["issues"].as_array().into_iter().flatten() {
        if let Some(msg) = item
            .as_str()
            .or_else(|| item["message"].as_str())
            .or_else(|| item["summary"].as_str())
        {
            result.issue(item["severity"].as_str().unwrap_or("warn"), msg);
        }
    }
    if status != "ok" {
        result.error_output = output.tail();
        if result.issues.is_empty()
            && let Some(checks) = data["checks"].as_object()
        {
            for (name, check) in checks {
                if let Some(sev @ ("warn" | "error")) = check["status"].as_str() {
                    result.issue(
                        sev,
                        format!("{name}: {}", check["summary"].as_str().unwrap_or(sev)),
                    );
                }
            }
        }
    }
    let count = result.issues.len().max(1);
    result.summary = Some(match status {
        "ok" => "all checks passed".into(),
        "warn" => format!("{count} warning(s)"),
        _ if !data.is_object() => format!("dotfiles doctor exited {}", output.code),
        _ => format!("{count} error(s)"),
    });
    result
}
