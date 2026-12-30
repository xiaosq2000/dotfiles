mod alma;
mod cli;
mod doctor;
mod hardware_providers;
mod infra;
mod platform;
mod herdr;
mod host;
mod jail;
mod mesh;
mod model;
mod network;
mod overlay;
mod process;
mod provider_exec;
mod ssh_config;
mod theme;
mod tui;
mod ui;
mod upgrade;
mod underlay;
mod vpn;
mod wg;

use std::process::ExitCode;

fn main() -> ExitCode {
    match cli::run() {
        Ok(code) => ExitCode::from(code as u8),
        Err(err) => {
            ui::Ui::stderr().print_err_stderr("error", Some(&format!("{err:#}")));
            ExitCode::from(1)
        }
    }
}
