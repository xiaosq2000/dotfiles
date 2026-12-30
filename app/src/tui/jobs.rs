//! One receiver per kind of work. Replacing a receiver invalidates older replies.
use super::app::{App, PendingAction, Tab, UpgradeProbeUpdate};
use super::docs::{MachineDocAvailability, discover_machine_docs, discover_shared_network_docs};
use crate::doctor::build_snapshot;
use crate::herdr::{self, HerdrProbeUpdate};
use crate::host::HostReport;
use crate::infra::home_dir;
use crate::model::FullSnapshot;
use crate::network::{self, MuxState, NetDevBytes, ProbeUpdate};
use crate::upgrade::{Catalog, Options, Plan};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Duration;

pub(super) struct Dashboard {
    state: FullSnapshot,
    catalog: Option<Catalog>,
    inventory: super::software::Inventory,
    docs: BTreeMap<String, MachineDocAvailability>,
    shared: MachineDocAvailability,
}

impl Dashboard {
    fn load() -> Self {
        let state = build_snapshot();
        let home = home_dir();
        let docs = state
            .data
            .iter()
            .flat_map(|data| &data.hosts)
            .map(|(name, spec)| (name.clone(), discover_machine_docs(&home, name, &spec.docs)))
            .collect();
        let (catalog, inventory) = super::software::Inventory::load();
        Self {
            state,
            catalog,
            inventory,
            docs,
            shared: discover_shared_network_docs(&home),
        }
    }
}

pub(super) enum SnapshotMessage {
    Plain(String),
    Hosts((String, String)),
}

pub(super) enum Update {
    Snapshot(Box<Dashboard>, Option<SnapshotMessage>),
    Theme {
        generation: u64,
        slug: String,
        result: anyhow::Result<String>,
    },
    Hardware {
        report: Box<HostReport>,
        message: String,
        masked_message: Option<String>,
    },
    Mux(Vec<(String, MuxState)>, (String, String)),
    Foreground(PendingAction),
    Message {
        raw: String,
        masked: Option<String>,
    },
}

#[derive(Default)]
pub(super) struct Jobs {
    refresh: Option<Receiver<Update>>,
    applying_theme: bool,
    network: Option<Receiver<ProbeUpdate>>,
    herdr: Option<Receiver<HerdrProbeUpdate>>,
    upgrade: Option<Receiver<UpgradeProbeUpdate>>,
    rates: Option<Receiver<BTreeMap<String, NetDevBytes>>>,
    doc: Option<Receiver<(PathBuf, Result<String, String>)>>,
}

fn spawn<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Receiver<T> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx
}

fn take<T>(slot: &mut Option<Receiver<T>>, app: &mut App) -> Option<T> {
    let result = match slot.as_ref()?.try_recv() {
        Ok(value) => Some(value),
        Err(TryRecvError::Empty) => return None,
        Err(TryRecvError::Disconnected) => {
            app.status_msg = Some("Background task stopped before reporting a result.".into());
            None
        }
    };
    *slot = None;
    result
}

impl Jobs {
    pub(super) fn invalidate_upgrades(&mut self, app: &mut App) {
        self.upgrade = None;
        app.upgrade_probe_in_flight = false;
        app.clear_upgrade_badges();
    }

    pub(super) fn run(&mut self, app: &mut App, work: impl FnOnce() -> Update + Send + 'static) {
        app.refreshing = true;
        self.refresh = Some(spawn(work));
    }

    pub(super) fn applying_theme(&self) -> bool {
        self.applying_theme
    }

    pub(super) fn apply_theme(&mut self, app: &mut App, slug: String) {
        if app.refreshing || self.applying_theme {
            return;
        }
        self.applying_theme = true;
        app.theme_generation = app.theme_generation.wrapping_add(1);
        let generation = app.theme_generation;
        app.status_msg = Some(format!("Applying {slug}..."));
        self.run(app, move || Update::Theme {
            generation,
            result: crate::theme::apply_from_tui(&slug),
            slug,
        });
    }

    pub(super) fn refresh(&mut self, app: &mut App, message: Option<String>) {
        self.run(app, move || {
            Update::Snapshot(
                Box::new(Dashboard::load()),
                message.map(SnapshotMessage::Plain),
            )
        });
    }

    pub(super) fn change(&mut self, app: &mut App, work: impl FnOnce() -> String + Send + 'static) {
        self.run(app, move || {
            let message = SnapshotMessage::Plain(work());
            Update::Snapshot(Box::new(Dashboard::load()), Some(message))
        });
    }

    pub(super) fn change_hosts(
        &mut self,
        app: &mut App,
        work: impl FnOnce() -> (String, String) + Send + 'static,
    ) {
        self.run(app, move || {
            let message = SnapshotMessage::Hosts(work());
            Update::Snapshot(Box::new(Dashboard::load()), Some(message))
        });
    }

    fn apply(&mut self, app: &mut App, update: Update) {
        match update {
            Update::Snapshot(dashboard, message) => {
                // Results (including document contents) belong to the snapshot they started on.
                *self = Self::default();
                app.last_probe_at = None;
                app.last_rate_at = None;
                app.inventory = dashboard.inventory;
                app.machine_docs = dashboard.docs;
                app.shared_network_docs = dashboard.shared;
                app.update_snapshot(dashboard.state, dashboard.catalog);
                match message {
                    Some(SnapshotMessage::Plain(raw)) => app.status_msg = Some(raw),
                    Some(SnapshotMessage::Hosts(messages)) => app.set_host_status(messages),
                    None => {}
                }
            }
            Update::Theme { generation, slug, result } => {
                if generation != app.theme_generation {
                    return;
                }
                match result {
                    Ok(summary) => {
                        app.status_msg = Some(summary);
                        app.activate_theme(slug);
                    }
                    Err(err) => app.status_msg = Some(format!("Theme change failed: {err}")),
                }
            }
            Update::Mux(states, message) => {
                self.network = None;
                app.last_probe_at = None;
                for (name, state) in states {
                    if let Some(peer) = app
                        .snapshot
                        .network
                        .peers
                        .iter_mut()
                        .find(|p| p.name == name)
                    {
                        peer.mux_state = state;
                    }
                }
                app.set_host_status(message);
            }
            Update::Hardware {
                report,
                message,
                masked_message,
            } => {
                app.snapshot.host = *report;
                app.refresh_hardware();
                app.status_msg = Some(if app.mask_ips {
                    masked_message.unwrap_or(message)
                } else {
                    message
                });
            }
            Update::Foreground(action) => app.pending_action = Some(action),
            Update::Message { raw, masked } => {
                app.status_msg = Some(if app.mask_ips {
                    masked.unwrap_or(raw)
                } else {
                    raw
                });
            }
        }
    }

    pub(super) fn poll(&mut self, app: &mut App) {
        if self.refresh.is_some() {
            if let Some(update) = take(&mut self.refresh, app) {
                self.apply(app, update);
            }
            if self.refresh.is_some() {
                return;
            }
            self.applying_theme = false;
            app.refreshing = false;
            app.initial_hydrating = false;
        }
        if let Some(upd) = take(&mut self.network, app) {
            app.apply_probe_update(upd);
        }
        if let Some(upd) = take(&mut self.herdr, app) {
            app.apply_herdr_probe_update(upd);
        }
        if let Some(upd) = take(&mut self.upgrade, app) {
            app.apply_upgrade_probe_update(upd);
        }
        if let Some(counters) = take(&mut self.rates, app) {
            app.sample_interface_rates(&counters);
        }
        if let Some((path, content)) = take(&mut self.doc, app) {
            app.machine_doc_cache.insert(path, content);
        }
        app.probe_in_flight = self.network.is_some();
        app.herdr_probe_in_flight = self.herdr.is_some();
        app.upgrade_probe_in_flight = self.upgrade.is_some();
    }

    pub(super) fn schedule(&mut self, app: &mut App) {
        if app.refreshing || app.pending_action.is_some() || app.should_quit {
            return;
        }
        if app.request_upgrade_probe && self.upgrade.is_none() {
            app.request_upgrade_probe = false;
            app.upgrade_probe_in_flight = true;
            app.status_msg =
                Some("Probing upstream updates (mise, pixi, fetch, sheldon)...".into());
            self.upgrade = Some(spawn(probe_upgrade));
        }
        if app.tab == Tab::Machines
            && !app.mask_ips
            && self.doc.is_none()
            && let Some(page) = app.active_machine_doc_page()
            && !app.machine_doc_cache.contains_key(&page.abs_path)
        {
            self.doc = Some(spawn(move || {
                let content = std::fs::read_to_string(&page.abs_path).map_err(|e| e.to_string());
                (page.abs_path, content)
            }));
        }
        if app.tab == Tab::Network {
            if self.rates.is_none()
                && app
                    .last_rate_at
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
            {
                self.rates = Some(spawn(network::read_proc_net_dev));
            }
            if app
                .last_probe_at
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(2500))
            {
                self.probe_network(app);
            }
        }
    }

    pub(super) fn probe_network(&mut self, app: &mut App) {
        if app.probe_in_flight {
            return;
        }
        let report = app.snapshot.network.clone();
        let (vpns, vpn_catalog) = app
            .snapshot
            .data
            .as_ref()
            .map(|d| {
                let v = d
                    .active_target()
                    .ok()
                    .map(|m| m.vpns)
                    .unwrap_or_default();
                (v, d.vpns.clone())
            })
            .unwrap_or_default();
        app.probe_in_flight = true;
        self.network = Some(spawn(move || {
            network::run_probe_cycle(&report, &vpns, &vpn_catalog)
        }));
    }

    pub(super) fn probe_herdr(&mut self, app: &mut App) {
        if app.herdr_probe_in_flight {
            return;
        }
        if !app.snapshot.herdr.entries.iter().any(|e| e.saved) {
            app.status_msg = Some("No saved Herdr machines to probe.".to_string());
            return;
        }
        app.herdr_probe_in_flight = true;
        app.status_msg = Some("Probing Herdr SSH machines...".to_string());
        self.herdr = Some(spawn(herdr::run_tui_herdr_probe));
    }
}

fn probe_upgrade() -> UpgradeProbeUpdate {
    let check = || {
        let catalog = Catalog::load()?;
        let filter = catalog.select(&[], &[], &[])?;
        Plan::check(catalog, filter, Options::default())
    };
    match check() {
        Ok(plan) => {
            let probes = &plan.report().probes;
            let failed_layers = probes.values().filter(|p| p.status == "error").count();
            let failed_items: usize = probes.values().map(|p| p.failed).sum();
            let probed_layers = probes.values().filter(|p| p.status != "skipped").count();
            let items = plan.items().cloned().collect::<Vec<_>>();
            let report_error = plan.report().exit_code != 0;
            let avail = items.iter().filter(|it| it.default_selected).count();
            let held = items.iter().filter(|it| it.is_held()).count();
            let summary = if report_error || failed_layers > 0 || failed_items > 0 {
                let errs = failed_layers.max(failed_items).max(1);
                if avail > 0 {
                    format!("{avail} upgrade(s) available · {errs} probe failure(s)")
                } else {
                    format!("Upgrade probe finished with {errs} failure(s)")
                }
            } else if probed_layers == 0 {
                "No active toolchain layers to probe.".to_string()
            } else if avail == 0 && held == 0 {
                format!("All {probed_layers} probed toolchain layer(s) up to date.")
            } else if held > 0 {
                format!("{avail} upgrade(s) available · {held} held back (press U to upgrade)")
            } else {
                format!("{avail} upgrade(s) available across toolchains (press U to upgrade)")
            };
            UpgradeProbeUpdate { items, summary }
        }
        Err(e) => UpgradeProbeUpdate {
            items: Vec::new(),
            summary: format!("Upgrade probe failed: {e}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::build_bootstrap_snapshot;
    use crate::tui::docs::MachineDocPage;

    #[test]
    fn foreground_tool_changes_discard_badges_and_queued_results() {
        let mut app = App::new(build_bootstrap_snapshot());
        let mut jobs = Jobs::default();
        let (tx, rx) = mpsc::channel();
        jobs.upgrade = Some(rx);
        app.upgrade_probe_in_flight = true;
        app.upgrade_probe_summary = Some("old".into());
        tx.send(UpgradeProbeUpdate {
            items: vec![],
            summary: "obsolete".into(),
        })
        .unwrap();
        jobs.invalidate_upgrades(&mut app);
        jobs.poll(&mut app);
        assert!(!app.upgrade_probe_in_flight && app.upgrade_probe_summary.is_none());
    }

    #[test]
    fn refresh_invalidates_already_queued_probes_and_document_reads() {
        let mut app = App::new(build_bootstrap_snapshot());
        app.initial_hydrating = true;
        app.user_interacted = true;
        app.set_tab(Tab::Software);
        app.upgrade_probe_in_flight = true;
        let mut jobs = Jobs::default();
        let (probe_tx, probe_rx) = mpsc::channel();
        jobs.upgrade = Some(probe_rx);
        probe_tx
            .send(UpgradeProbeUpdate {
                items: vec![],
                summary: "obsolete".into(),
            })
            .unwrap();
        let (doc_tx, doc_rx) = mpsc::channel();
        jobs.doc = Some(doc_rx);
        doc_tx.send(("old".into(), Ok("obsolete".into()))).unwrap();
        let (tx, rx) = mpsc::channel();
        jobs.refresh = Some(rx);
        let dashboard = Dashboard {
            state: build_bootstrap_snapshot(),
            catalog: None,
            inventory: Default::default(),
            docs: BTreeMap::new(),
            shared: MachineDocAvailability::NoSkillDocs,
        };
        assert!(tx.send(Update::Snapshot(Box::new(dashboard), None)).is_ok());
        jobs.poll(&mut app);
        assert_eq!(app.tab, Tab::Software);
        assert!(!app.initial_hydrating && !app.upgrade_probe_in_flight);
        assert!(app.upgrade_probe_summary.is_none());
        assert!(app.machine_doc_cache.is_empty());
    }

    #[test]
    fn navigation_and_quit_work_while_a_control_is_pending() {
        use crossterm::event::{KeyCode, KeyModifiers};
        let mut app = App::new(build_bootstrap_snapshot());
        let expected_tab = app.visible_tabs()[1];
        let mut jobs = Jobs::default();
        let (tx, rx) = mpsc::channel();
        jobs.run(&mut app, move || {
            rx.recv().unwrap();
            Update::Message {
                raw: "done".into(),
                masked: None,
            }
        });
        jobs.poll(&mut app);
        assert!(app.refreshing);
        for key in [KeyCode::Tab, KeyCode::Char('q')] {
            super::super::handle_key(&mut app, key, KeyModifiers::NONE, &mut jobs);
        }
        assert_eq!(app.tab, expected_tab);
        assert!(app.should_quit);
        tx.send(()).unwrap();
    }

    #[test]
    fn theme_jobs_serialize_and_ignore_obsolete_results() {
        let mut app = App::new(build_bootstrap_snapshot());
        let mut jobs = Jobs::default();
        let (tx, rx) = mpsc::channel();
        jobs.refresh = Some(rx);
        jobs.applying_theme = true;
        app.refreshing = true;
        let generation = app.theme_generation;
        jobs.apply_theme(&mut app, "second".into());
        assert_eq!(app.theme_generation, generation);
        let reply = |slug: &str| Update::Theme {
            generation,
            slug: slug.into(),
            result: Ok("done".into()),
        };
        assert!(tx.send(reply("first")).is_ok());
        jobs.poll(&mut app);
        assert!(!app.refreshing && !jobs.applying_theme());
        assert_eq!(app.snapshot.report.checks.chezmoi.theme.as_deref(), Some("first"));
        app.update_snapshot(app.snapshot.clone(), None);
        jobs.apply(&mut app, reply("late"));
        assert_eq!(app.snapshot.report.checks.chezmoi.theme.as_deref(), Some("first"));
    }

    #[test]
    fn disconnected_worker_does_not_leave_controls_disabled() {
        let mut app = App::new(build_bootstrap_snapshot());
        let mut jobs = Jobs::default();
        app.refreshing = true;
        jobs.refresh = Some(mpsc::channel().1);
        jobs.poll(&mut app);
        assert!(!app.refreshing && jobs.refresh.is_none());
        assert!(app.status_msg.unwrap().contains("stopped"));
    }

    #[test]
    fn masked_documents_are_not_scheduled_for_reading() {
        let snap = build_bootstrap_snapshot();
        let mut app = App::new(snap.clone());
        app.set_tab(Tab::Machines);
        app.shared_network_docs = MachineDocAvailability::Available(vec![MachineDocPage {
            slug: "test".into(),
            label: "Test".into(),
            rel_path: "test".into(),
            abs_path: PathBuf::from("/dev/null"),
        }]);
        app.update_snapshot(snap, None);
        app.machine_idx = app.machine_entries.len() - 1;
        let mut jobs = Jobs::default();
        app.mask_ips = true;
        jobs.schedule(&mut app);
        assert!(jobs.doc.is_none());
        app.mask_ips = false;
        jobs.schedule(&mut app);
        assert!(jobs.doc.is_some());
    }
}
