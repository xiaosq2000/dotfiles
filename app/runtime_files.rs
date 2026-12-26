pub const RECONCILE_MODULES: [&str; 12] = [
    "__init__.py",
    "cli.py",
    "common.py",
    "fonts.py",
    "handoff.py",
    "integrations.py",
    "overlay.py",
    "secrets.py",
    "skills.py",
    "system.py",
    "toolchain.py",
    "user_services.py",
];

pub const ENTRYPOINTS: [&str; 4] = [
    "dotfiles-reconcile",
    "dotfiles-fetch",
    "alma-server-sandbox",
    "machine",
];
