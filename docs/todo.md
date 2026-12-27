# Remote PDF preview over WireGuard

Use `waypipe` over SSH to display a remote Zathura window on a local Wayland
desktop. Keep interactive sessions on `kitten ssh`. Use a stable display socket
and `waypipe recon` so editors in tmux or Herdr survive a dropped connection.

Set `GDK_BACKEND=x11` only when `WAYLAND_DISPLAY` is unset. Test HiDPI rendering
and bidirectional SyncTeX over the mesh before adding `waypipe` and
`poppler-utils` to the software catalog.
