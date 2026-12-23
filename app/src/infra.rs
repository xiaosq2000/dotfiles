//! Shared paths, tool lookup and chezmoi data access. No domain probes.
use crate::model::ChezmoiData;
use crate::process::run_probe;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::{env, fs};

pub fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn xdg_config_home(home: &Path) -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"))
}

pub fn xdg_state_home(home: &Path) -> PathBuf {
    env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/state"))
}

pub fn xdg_data_home(home: &Path) -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"))
}

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

pub fn which(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_executable(&p).then_some(p);
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub fn find_tool(home: &Path, name: &str) -> Option<String> {
    let managed = [
        home.join(".local/opt/dotfiles/bin"),
        home.join(".local/share/mise/shims"),
        home.join(".pixi/bin"),
        home.join(".local/share/pnpm/bin"),
        home.join(".local/bin"),
    ];
    for dir in &managed {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    which(name).map(|p| p.to_string_lossy().into_owned())
}

pub fn load_chezmoi_data() -> Result<ChezmoiData, String> {
    if which("chezmoi").is_none() {
        return Err("chezmoi not found on PATH".to_string());
    }
    let (rc, out, err) = run_probe("chezmoi", &["data", "--format", "json"]);
    if rc != 0 {
        return Err(format!(
            "chezmoi data failed: {}",
            if err.is_empty() { out } else { err }
        ));
    }
    serde_json::from_str::<ChezmoiData>(&out).map_err(|e| format!("invalid chezmoi data: {e}"))
}

#[derive(serde::Deserialize)]
struct Context {
    schema_version: u32,
    source_dir: String,
    working_tree: String,
    #[serde(flatten)]
    data: ChezmoiData,
}

fn read_context(path: &Path) -> Option<Context> {
    let ctx: Context = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    (ctx.schema_version == 1
        && !ctx.source_dir.is_empty()
        && !ctx.working_tree.is_empty()
        && ctx.data.machines.contains_key(&ctx.data.machine))
    .then_some(ctx)
}

pub fn read_context_data(path: &Path) -> Option<ChezmoiData> {
    read_context(path).map(|ctx| ctx.data)
}

// Only readers of the deployed configuration use the cache. Doctor, sync and
// source editing commands must see undeployed changes via chezmoi data.
pub fn deployed_context(home: &Path) -> (Option<String>, ChezmoiData) {
    if let Some(ctx) = read_context(&xdg_config_home(home).join("dotfiles/context.json")) {
        return (Some(ctx.source_dir), ctx.data);
    }
    let source = xdg_data_home(home).join("chezmoi");
    (
        source.is_dir().then(|| source.display().to_string()),
        load_chezmoi_data().unwrap_or_default(),
    )
}

/// Return the active machine name from `data`, honoring a non-empty `DOTFILES_MACHINE` override.
pub fn active_machine_name(data: &ChezmoiData) -> String {
    active_machine_name_with_override(data, env::var("DOTFILES_MACHINE").ok().as_deref())
}

/// Pure helper for resolving the active machine name without mutating process env.
pub fn active_machine_name_with_override(
    data: &ChezmoiData,
    machine_override: Option<&str>,
) -> String {
    machine_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(data.machine.as_str())
        .to_string()
}

/// Honor the explicit host override used by service commands and provisioning.
pub fn current_machine() -> (String, Option<crate::model::MachineSpec>) {
    let (_, mut data) = deployed_context(&home_dir());
    let machine = active_machine_name(&data);
    let spec = data.machines.remove(&machine);
    (machine, spec)
}

pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in msg.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_reads_versioned_machine_context() {
        let path = env::temp_dir().join(format!("context-{}.json", std::process::id()));
        assert!(read_context(&path).is_none());
        let mut value = serde_json::json!({
            "schema_version": 1, "machine":"dev", "theme":"light",
            "source_dir":"/src", "working_tree":"/tree",
            "machines":{"dev":{"bundles":["core"]}}
        });
        fs::write(&path, value.to_string()).unwrap();
        let ctx = read_context(&path).unwrap();
        assert_eq!(ctx.data.machines["dev"].bundles, ["core"]);
        assert_eq!(ctx.data.theme, "light");
        value["schema_version"] = 2.into();
        fs::write(&path, value.to_string()).unwrap();
        assert!(read_context(&path).is_none());
        fs::remove_file(path).unwrap();
    }
}
