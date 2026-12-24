use std::ffi::CString;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::{env, fs, io};

mod runtime_files;

fn copy(src: &Path, dst: &Path, mode: u32) -> io::Result<()> {
    println!("cargo:rerun-if-changed={}", src.display());
    if !src.symlink_metadata()?.is_file() {
        return Err(io::Error::other(format!("not a file: {}", src.display())));
    }
    fs::copy(src, dst)?;
    fs::set_permissions(dst, fs::Permissions::from_mode(mode))
}

// A plain rename cannot atomically replace a nonempty directory on Linux.
fn publish(stage: &Path, dest: &Path) -> io::Result<()> {
    if !dest.try_exists()? {
        return fs::rename(stage, dest);
    }
    unsafe extern "C" {
        fn renameat2(a: i32, old: *const i8, b: i32, new: *const i8, flags: u32) -> i32;
    }
    let old = CString::new(stage.as_os_str().as_encoded_bytes())?;
    let new = CString::new(dest.as_os_str().as_encoded_bytes())?;
    const AT_FDCWD: i32 = -100;
    const RENAME_EXCHANGE: u32 = 2;
    // SAFETY: both NUL-terminated paths remain valid throughout the call.
    if unsafe {
        renameat2(
            AT_FDCWD,
            old.as_ptr().cast(),
            AT_FDCWD,
            new.as_ptr().cast(),
            RENAME_EXCHANGE,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    fs::remove_dir_all(stage)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    for input in ["Cargo.toml", "runtime_files.rs", "runtime"] {
        println!("cargo:rerun-if-changed={input}");
    }
    let reconcile = Path::new("runtime/reconcile");
    let mut modules = Vec::new();
    for entry in fs::read_dir(reconcile)? {
        let entry = entry?;
        if entry.path().extension().is_some_and(|ext| ext == "py") {
            modules.push(entry.file_name());
        }
    }
    modules.sort();
    if modules != runtime_files::RECONCILE_MODULES {
        return Err(format!("runtime/reconcile differs from runtime_files.rs: {modules:?}").into());
    }
    let out = env::var("OUT_DIR")?;
    let profile = Path::new(&out)
        .ancestors()
        .nth(3)
        .ok_or("invalid OUT_DIR")?;
    // Newer Cargo uses build/<crate>/<hash>/out instead of build/<crate>-<hash>/out.
    let profile = if profile.ends_with("build")
        && Path::new(&out)
            .ancestors()
            .nth(2)
            .is_some_and(|p| p.ends_with("dotfiles"))
    {
        profile.parent().ok_or("missing Cargo profile")?
    } else {
        profile
    };
    let libexec = profile.join("libexec");
    fs::create_dir_all(&libexec)?;
    // Cargo inherits the user's umask (often 0002). Secure the build prefix too.
    for dir in [profile, &libexec] {
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir() {
            return Err(format!("invalid build directory: {}", dir.display()).into());
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(meta.mode() & !0o022))?;
    }
    let stage = libexec.join(format!(".runtime-{}", std::process::id()));
    fs::create_dir(&stage)?;
    fs::create_dir(stage.join("reconcile"))?;
    for dir in [&stage, &stage.join("reconcile")] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    }
    for name in runtime_files::ENTRYPOINTS {
        copy(&Path::new("runtime").join(name), &stage.join(name), 0o755)?;
    }
    for name in runtime_files::RECONCILE_MODULES {
        copy(
            &reconcile.join(name),
            &stage.join("reconcile").join(name),
            0o644,
        )?;
    }
    let version = stage.join("RUNTIME_VERSION");
    fs::write(&version, format!("{}\n", env!("CARGO_PKG_VERSION")))?;
    fs::set_permissions(version, fs::Permissions::from_mode(0o644))?;
    publish(&stage, &libexec.join("dotfiles"))?;
    Ok(())
}
