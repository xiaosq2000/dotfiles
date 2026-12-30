//! WireGuard's transport adapter. Recovery can call back into WG, so callers
//! must not hold the WG lifecycle lock while calling ensure.
use crate::vpn;

pub fn endpoint(hub: &str) -> Option<String> {
    vpn::resolve_ssh_campus_endpoint_pub(hub)
}

pub fn active(profiles: &[String]) -> bool {
    vpn::has_active_campus_vpn(profiles)
}

pub fn ready(profiles: &[String]) -> bool {
    profiles
        .first()
        .is_none_or(|id| vpn::is_fast_path_ready(Some(id)))
}

pub fn ensure(profiles: &[String], hub: &str, reachable: impl FnOnce(&str) -> bool) {
    if vpn::mesh_dropin_present() {
        return;
    }
    let Some(profile) = profiles.first() else {
        return;
    };
    let probe = endpoint(hub);
    if !probe.as_deref().is_some_and(reachable) {
        let _ = vpn::ensure_campus_for_wg(Some(profile), probe);
    }
}
