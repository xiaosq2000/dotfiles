use super::*;
use crate::ui::{TaskHandle, TaskStatus};
use anyhow::{Context, Result, ensure};

pub struct Plan {
    catalog: Catalog,
    dirs: sheldon::Dirs,
    options: Options,
    start: Instant,
    report: Report,
    pub cache_age: Option<f64>,
}

fn probe_board_summary(probe: &Probe) -> (TaskStatus, String) {
    match probe.status.as_str() {
        "skipped" => (
            TaskStatus::Skipped,
            probe.summary.clone().unwrap_or_else(|| "skipped".into()),
        ),
        "error" => (
            TaskStatus::Error,
            probe
                .summary
                .clone()
                .unwrap_or_else(|| "probe failed".into()),
        ),
        _ => {
            let updates = probe
                .items
                .iter()
                .filter(|it| it.default_selected && !it.is_held() && it.status != "failed")
                .count();
            let held = probe.items.iter().filter(|it| it.is_held()).count();
            let status = if probe.status == "warn" || probe.failed > 0 {
                TaskStatus::Warn
            } else {
                TaskStatus::Ok
            };
            let summary = if probe.failed > 0 {
                if updates > 0 {
                    format!("{updates} update(s) · {} failed", probe.failed)
                } else {
                    format!("{} lookup(s) failed", probe.failed)
                }
            } else if updates > 0 {
                let noun = if updates == 1 { "update" } else { "updates" };
                format!("{updates} {noun}")
            } else if held > 0 {
                format!("{held} held")
            } else {
                "up to date".into()
            };
            (status, summary)
        }
    }
}

fn probe(
    layer: Layer,
    catalog: &Catalog,
    dirs: &sheldon::Dirs,
    filter: &Selection,
    options: Options,
    progress: &TaskHandle,
) -> Probe {
    let start = Instant::now();
    let mut targets = catalog
        .targets
        .iter()
        .filter(|t| t.layer == layer && filter.keys.contains(&t.key()))
        .collect::<Vec<_>>();
    targets.sort_by_key(|t| &t.id);
    let rolling = options.check_rolling || !filter.targets.is_empty();
    let (name, noun, initial) = match layer {
        Layer::Mise => ("mise", "tools", "checking outdated…"),
        Layer::Pixi => ("pixi", "environments", "checking pixi…"),
        Layer::Fetch => ("dotfiles-fetch", "downloads", "checking releases…"),
        Layer::Sheldon => ("sheldon", "plugins", "checking git origins…"),
    };
    progress.set_running(layer.name(), initial);
    if runner::find(name).is_none() {
        let p = Probe {
            status: "skipped".into(),
            summary: Some(format!("{name} not installed")),
            ..Probe::default()
        };
        let (st, msg) = probe_board_summary(&p);
        progress.finish_task(layer.name(), st, msg);
        return p;
    }
    if targets.is_empty() {
        let p = Probe {
            summary: Some(format!("0 matching {noun}")),
            ..Probe::new(0)
        };
        let (st, msg) = probe_board_summary(&p);
        progress.finish_task(layer.name(), st, msg);
        return p;
    }
    let result = match layer {
        Layer::Mise => mise::probe(catalog, &targets, options.now, progress),
        Layer::Pixi => Ok(pixi::probe(&targets, rolling, progress)),
        Layer::Fetch => fetch::probe(&targets, rolling),
        Layer::Sheldon => sheldon::probe(&targets, dirs),
    };
    let out = match result {
        Ok(mut probe) => {
            // A backend reporting an update cannot override an exact Catalog pin.
            for item in &mut probe.items {
                if item.is_selectable()
                    && let Some(target) = targets
                        .iter()
                        .find(|t| t.id == item.id && t.policy == Policy::Exact)
                {
                    item.status = "pinned".into();
                    item.default_selected = false;
                    item.note = Some(format!("pinned: {}", target.requested));
                }
            }
            probe.finish(layer, start);
            probe
        }
        Err(error) => Probe {
            failed: targets.len(),
            status: "error".into(),
            summary: Some(if layer == Layer::Sheldon {
                format!("{name} probe failed")
            } else {
                format!("{name} outdated failed")
            }),
            error_output: format!("{error:#}"),
            elapsed: elapsed(start),
            ..Probe::new(targets.len())
        },
    };
    let (st, msg) = probe_board_summary(&out);
    progress.finish_task(layer.name(), st, msg);
    out
}

fn valid_cache(
    probes: &BTreeMap<String, Probe>,
    catalog: &Catalog,
    filter: &Selection,
    options: Options,
) -> bool {
    let mut seen = BTreeSet::new();
    probes.len() == filter.layers.len()
        && filter.layers.iter().all(|&layer| {
            probes.get(layer.name()).is_some_and(|probe| {
                if probe.status != "ok" || probe.failed > 0 {
                    return false;
                }
                probe.items.iter().all(|item| {
                    let Some(target) = catalog
                        .targets
                        .iter()
                        .find(|t| t.layer == layer && t.id == item.id)
                    else {
                        return false;
                    };
                    let selected = match item.status.as_str() {
                        "available" | "estimated" | "live_check" => true,
                        "cooldown" | "pinned" | "failed" => false,
                        "rolling" => options.check_rolling || !filter.targets.is_empty(),
                        _ => return false,
                    };
                    (target.policy != Policy::Exact || item.status == "pinned")
                        && seen.insert(&item.key)
                        && filter.keys.contains(&item.key)
                        && item.key == target.key()
                        && item.layer == layer.name()
                        && item.backend_id == target.backend_id
                        && item.default_selected == selected
                        && (layer != Layer::Sheldon || sheldon::validate(item))
                })
            })
        })
}

impl Plan {
    pub fn check(catalog: Catalog, filter: Selection, options: Options) -> Result<Self> {
        Self::check_with_progress(catalog, filter, options, &TaskHandle::noop())
    }

    pub fn check_with_progress(
        catalog: Catalog,
        filter: Selection,
        options: Options,
        progress: &TaskHandle,
    ) -> Result<Self> {
        crate::infra::ValidatedRuntime::resolve()?;
        let start = Instant::now();
        let dirs = if filter.layers.contains(&Layer::Sheldon) {
            sheldon::dirs(&catalog)
        } else {
            Default::default()
        };
        let proxy_warning = runner::proxy_warning();
        let key = state::Key::new(&catalog, &dirs, &filter, options)?;
        let cached = if options.refresh {
            None
        } else {
            key.read()
                .filter(|(p, _)| valid_cache(p, &catalog, &filter, options))
        };
        let (probes, cache_age) = if let Some((probes, age)) = cached {
            for (&layer, probe) in filter
                .layers
                .iter()
                .filter_map(|l| probes.get(l.name()).map(|p| (l, p)))
            {
                let (st, msg) = probe_board_summary(probe);
                progress.finish_task(layer.name(), st, format!("{msg} (cached)"));
            }
            (probes, Some(age))
        } else {
            let results = runner::parallel(&filter.layers, Layer::ALL.len(), |&layer| {
                (
                    layer.to_string(),
                    probe(layer, &catalog, &dirs, &filter, options, progress),
                )
            });
            let probes = results.into_iter().collect();
            if !filter.layers.is_empty() {
                key.write(&probes);
            }
            (probes, None)
        };
        let error = probes.values().any(|p| p.status == "error");
        let report = Report {
            schema_version: 2,
            mode: "dry_run",
            filter,
            probes,
            proxy_warning,
            elapsed: elapsed(start),
            status: if error { "error" } else { "ok" }.into(),
            exit_code: i32::from(error),
            ..Report::default()
        };
        Ok(Self {
            catalog,
            dirs,
            options,
            start,
            report,
            cache_age,
        })
    }

    pub fn report(&self) -> &Report {
        &self.report
    }
    pub fn items(&self) -> impl Iterator<Item = &Item> {
        self.report
            .filter
            .layers
            .iter()
            .flat_map(|layer| &self.report.probes[layer.name()].items)
    }
    pub fn load_changelog(&self, item: &Item) -> impl FnOnce() -> Changelog + Send + use<> {
        let item = item.clone();
        let dirs = self.dirs.clone();
        move || github::changelog(&item, &dirs)
    }

    // Resolve keys once, before mutation. Never accept backend arguments from the UI.
    fn approved(&self, keys: &[String]) -> Result<Vec<&Item>> {
        let mut seen = BTreeSet::new();
        keys.iter()
            .filter(|k| seen.insert(*k))
            .map(|key| {
                self.items()
                    .find(|item| item.key == *key && item.is_selectable())
                    .with_context(|| {
                        format!("cannot approve unprobed or non-selectable target {key}")
                    })
            })
            .collect()
    }
    fn execute(
        &self,
        keys: &[String],
        verbose: bool,
        results: &mut Vec<Outcome>,
        progress: &TaskHandle,
    ) -> Result<Option<Postflight>> {
        crate::infra::ValidatedRuntime::resolve()?;
        let approved = self.approved(keys)?;
        if approved.is_empty() {
            return Ok(None);
        }
        let _lock = state::lock().context("lock failure")?;
        ensure!(
            Catalog::load()? == self.catalog
                && (!self.report.filter.layers.contains(&Layer::Sheldon)
                    || sheldon::dirs(&self.catalog) == self.dirs),
            "upgrade catalog changed; review a new plan"
        );
        let mut pending = state::pending()?;
        let mut changed = BTreeSet::new();
        state::invalidate();
        for layer in Layer::ALL {
            let ops = approved
                .iter()
                .copied()
                .filter(|item| item.layer == layer.name())
                .collect::<Vec<_>>();
            if ops.is_empty() {
                continue;
            }
            let start = Instant::now();
            let noun = if ops.len() == 1 { "item" } else { "items" };
            progress.set_running(layer.name(), format!("upgrading {} {noun}…", ops.len()));
            let new_marker = matches!(layer, Layer::Mise | Layer::Fetch) && pending.insert(layer);
            if new_marker {
                state::save(&pending).context("failed to persist pending-reconcile breadcrumb")?;
            }
            let mut result = match layer {
                Layer::Mise => mise::apply(&self.catalog, &ops, self.options.now, verbose),
                Layer::Pixi => pixi::apply(&ops, verbose, progress),
                Layer::Fetch => fetch::apply(&ops, verbose),
                Layer::Sheldon => sheldon::apply(&ops, &self.dirs, verbose),
            };
            result.elapsed = elapsed(start);
            let board_status = if result.status == "error" {
                TaskStatus::Error
            } else {
                TaskStatus::Ok
            };
            let board_summary = if result.status == "error" {
                format!("{} failed", result.failed_keys.len().max(1))
            } else if !result.changes.is_empty() {
                format!("{} upgraded", result.changes.len())
            } else if result.mutated {
                "updated".into()
            } else {
                "no changes".into()
            };
            progress.finish_task(layer.name(), board_status, board_summary);
            if result.mutated && matches!(layer, Layer::Mise | Layer::Fetch) {
                changed.insert(layer);
            }
            let rollback = new_marker && !result.mutated;
            results.push(result);
            if rollback {
                pending.remove(&layer);
                state::save(&pending)?;
            }
        }
        state::invalidate();
        // Historical layers outside this operation require an explicit --recover.
        if changed.is_empty() {
            progress.finish_task("reconcile", TaskStatus::Skipped, "not needed");
            Ok(None)
        } else {
            let csv = changed
                .iter()
                .map(|l| l.name())
                .collect::<Vec<_>>()
                .join(", ");
            progress.set_running("reconcile", format!("reconciling {csv}…"));
            let post = postflight::reconcile(&changed, verbose);
            let st = match post.status.as_str() {
                "ok" => TaskStatus::Ok,
                "warn" | "deferred" => TaskStatus::Warn,
                "skipped" => TaskStatus::Skipped,
                _ => TaskStatus::Error,
            };
            progress.finish_task(
                "reconcile",
                st,
                post.summary.as_deref().unwrap_or(&post.status),
            );
            Ok(Some(post))
        }
    }

    #[expect(dead_code, reason = "keep non-progress apply helper for unit tests and callers")]
    pub fn apply(self, keys: &[String], verbose: bool, doctor: bool) -> Report {
        self.apply_with_progress(keys, verbose, doctor, &TaskHandle::noop())
    }

    pub fn apply_with_progress(
        self,
        keys: &[String],
        verbose: bool,
        doctor: bool,
        progress: &TaskHandle,
    ) -> Report {
        let mut results = Vec::new();
        let post = self.execute(keys, verbose, &mut results, progress);
        let mut report = self.report;
        report.mode = "apply";
        match post {
            Ok(reconcile) => {
                report.reconcile = reconcile;
                report.doctor = doctor.then(|| {
                    progress.set_running("doctor", "verifying host health…");
                    let doc = postflight::doctor();
                    let st = match doc.status.as_str() {
                        "ok" => TaskStatus::Ok,
                        "warn" => TaskStatus::Warn,
                        "skipped" => TaskStatus::Skipped,
                        _ => TaskStatus::Error,
                    };
                    progress.finish_task(
                        "doctor",
                        st,
                        doc.summary.as_deref().unwrap_or(&doc.status),
                    );
                    doc
                });
            }
            Err(e) => results.push(Outcome {
                status: "error".into(),
                error_output: format!("refusing to apply: {e:#}"),
                ..Outcome::new("upgrade")
            }),
        }
        let failed = results
            .iter()
            .flat_map(|r| r.failed_keys.iter().cloned())
            .collect::<BTreeSet<_>>();
        if !failed.is_empty() {
            report.retry_command = Some(format!(
                "dotfiles upgrade {}",
                failed.into_iter().collect::<Vec<_>>().join(" ")
            ));
        }
        let posts = || report.reconcile.iter().chain(&report.doctor);
        if results.iter().any(|r| r.status == "error") || posts().any(|p| p.status == "error") {
            report.exit_code = 1;
        }
        report.status = if report.exit_code != 0 {
            "error"
        } else if posts().any(|p| matches!(p.status.as_str(), "warn" | "deferred")) {
            "warn"
        } else if keys.is_empty() {
            "noop"
        } else {
            "ok"
        }
        .into();
        report.results = results;
        report.elapsed = elapsed(self.start);
        report
    }
}

pub fn recover(verbose: bool) -> Report {
    let start = Instant::now();
    let mut report = Report {
        schema_version: 2,
        mode: "recover",
        ..Report::default()
    };
    let mut run = || -> Result<Option<Postflight>> {
        crate::infra::ValidatedRuntime::resolve()?;
        let _lock = state::lock()?;
        let layers = state::pending()?;
        report.filter.layers = layers.iter().copied().collect();
        report.filter.layers.sort_by_key(|l| l.name());
        Ok((!layers.is_empty()).then(|| postflight::reconcile(&layers, verbose)))
    };
    report.reconcile = run().unwrap_or_else(|e| Some(Postflight::error(format!("{e:#}"))));
    report.status = report
        .reconcile
        .as_ref()
        .map_or_else(|| "noop".into(), |p| p.status.clone());
    report.exit_code = i32::from(!matches!(report.status.as_str(), "noop" | "ok"));
    report.elapsed = elapsed(start);
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Plan {
        let catalog = Catalog::parse(
            r#"{"upgrade_catalog":{"schema_version":1,"targets":[
            {"layer":"mise","id":"tool","backend_id":"aqua:org/tool","policy":"latest"},
            {"layer":"mise","id":"held","backend_id":"held","policy":"exact"}
        ],"groups":{}}}"#,
        )
        .unwrap();
        let filter = catalog.select(&[], &[], &[]).unwrap();
        let mut probe = Probe::new(2);
        probe
            .items
            .push(Item::new(&catalog.targets[0], "1", Some("2"), "available"));
        probe
            .items
            .push(Item::new(&catalog.targets[1], "1", Some("2"), "pinned"));
        let report = Report {
            filter,
            probes: BTreeMap::from([("mise".into(), probe)]),
            ..Default::default()
        };
        Plan {
            catalog,
            report,
            dirs: Default::default(),
            options: Options::default(),
            cache_age: None,
            start: Instant::now(),
        }
    }

    #[test]
    fn approval_never_expands_or_reinterprets_keys() {
        let plan = fixture();
        let key = String::from("mise:tool");
        let ops = plan.approved(&[key.clone(), key.clone()]).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].backend_id, "aqua:org/tool");
        for invalid in ["mise:held", "mise:absent", "pixi:tool", "@group", "*"] {
            assert!(plan.approved(&[key.clone(), invalid.into()]).is_err());
        }
    }

    #[test]
    fn cache_cannot_supply_other_backend_arguments() {
        let mut plan = fixture();
        let valid =
            |p: &Plan| valid_cache(&p.report.probes, &p.catalog, &p.report.filter, p.options);
        assert!(valid(&plan));
        plan.report.probes.get_mut("mise").unwrap().items[0].backend_id = "other".into();
        assert!(!valid(&plan));
        let mut plan = fixture();
        plan.report.probes.get_mut("mise").unwrap().items[1].default_selected = true;
        assert!(!valid(&plan));
    }
}
