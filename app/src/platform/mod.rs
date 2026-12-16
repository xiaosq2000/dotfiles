//! OS probe boundary. A macOS backend can supply the same probes and types.
use serde::Serialize;

mod linux;
pub(crate) use linux::*;

#[derive(Debug, Clone, Serialize)]
pub struct HostSummary {
    pub os_pretty: String,
    pub kernel: String,
    pub uptime: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct NetDevBytes {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MoshSession {
    pub pid: u32,
    pub target_ip: Option<String>,
    pub label: Option<String>,
}
