#!/usr/bin/env python3
"""Offline unit and end-to-end stub tests for `dotfiles upgrade`."""

import base64
import http.server
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "dot_local/libexec/dotfiles/executable_upgrade-toolchain.py"

loader = importlib.machinery.SourceFileLoader("upgrade_toolchain", str(SCRIPT))
spec = importlib.util.spec_from_loader("upgrade_toolchain", loader)
mod = importlib.util.module_from_spec(spec)
loader.exec_module(mod)


def test_parse_only():
    assert mod.parse_only(None) == ["mise", "pixi", "fetch", "sheldon", "pi"]
    assert mod.parse_only(["sheldon,mise"]) == ["mise", "sheldon"]
    assert mod.parse_only(["pi", "pixi,fetch"]) == ["pixi", "fetch", "pi"]
    try:
        mod.parse_only(["unknown"])
    except ValueError:
        pass
    else:
        raise AssertionError("expected ValueError for invalid layer")


def test_mise_friendly_names_and_parsers():
    friendly = mod.load_mise_friendly_names({"HOME": "/nonexistent"})
    assert friendly.get("aqua:cli/cli") == "gh", friendly
    assert friendly.get("aqua:mvdan/sh") == "shfmt", friendly
    assert friendly.get("github:xiaosq2000/dotfiles") == "dotfiles-cli", friendly
    assert mod.short_mise_name("aqua:cli/cli", friendly) == "gh"
    assert mod.short_mise_name("npm:@scope/custom-tool", friendly) == "custom-tool"
    assert mod.short_mise_name("rust", friendly) == "rust"

    ls_json = json.dumps({
        "aqua:cli/cli": [
            {"version": "2.82.0", "installed": True, "active": False},
            {"version": "2.83.0", "installed": True, "active": True},
        ],
        "aqua:BurntSushi/ripgrep": [
            {"version": "16.0.0", "installed": True, "active": True},
        ],
    })
    parsed = mod.parse_mise_ls_json(ls_json, friendly)
    assert parsed == {"gh": "2.83.0", "ripgrep": "16.0.0"}, parsed

    outdated_json = json.dumps({
        "aqua:cli/cli": {"name": "aqua:cli/cli", "current": "2.83.0", "latest": "2.84.0"},
        "aqua:mvdan/sh": {"name": "aqua:mvdan/sh", "current": "3.11.0", "latest": "3.12.0"},
    })
    changes = mod.parse_mise_outdated_json(outdated_json, friendly)
    assert [(c.name, c.old, c.new, c.kind) for c in changes] == [
        ("gh", "2.83.0", "2.84.0", "available"),
        ("shfmt", "3.11.0", "3.12.0", "available"),
    ], changes


def test_toml_fallback_without_tomllib():
    mise_toml_text = (ROOT / ".chezmoidata/mise.toml").read_text(encoding="utf-8")
    parsed_fallback = mod._parse_simple_toml(mise_toml_text)
    fallback_map = {
        spec["tool"]: tool_id
        for tool_id, spec in (parsed_fallback.get("mise") or {}).items()
        if isinstance(spec, dict) and isinstance(spec.get("tool"), str)
    }
    assert fallback_map.get("aqua:cli/cli") == "gh", fallback_map
    assert fallback_map.get("aqua:mvdan/sh") == "shfmt", fallback_map
    assert fallback_map.get("aqua:ip7z/7zip") == "7zip", fallback_map
    assert fallback_map.get("github:xiaosq2000/dotfiles") == "dotfiles-cli", fallback_map
    if mod.tomllib is not None:
        stdlib_data = mod.tomllib.loads(mise_toml_text)
        stdlib_map = {
            spec["tool"]: tool_id
            for tool_id, spec in (stdlib_data.get("mise") or {}).items()
            if isinstance(spec, dict) and isinstance(spec.get("tool"), str)
        }
        assert fallback_map == stdlib_map

    sample_lock = '''
version = "0.8.5" # inline comment

[[plugins]] # array entry
name = "fzf-tab" # keep # inside comment out
source_dir = "/opt/sheldon/repos/Aloxaf/fzf-tab"
files = [
    "/opt/sheldon/repos/Aloxaf/fzf-tab/fzf-tab.plugin.zsh",
    "[[plugins]]",
]

[plugins.hooks]
name = "decoy-inside-subtable"
pre = """
[[plugins]]
name = "decoy-inside-multiline"
source_dir = "/opt/decoy"
"""

[[plugins]]
name = 'zsh-vi-mode'
source_dir = '/opt/sheldon/repos/jeffreytse/zsh-vi-mode'
single_line_triple = """ok"""

[templates]
source = """
source "{{ file }}"
"""
'''
    parsed_lock = mod._parse_simple_toml(sample_lock)
    plugins = [(p["name"], p["source_dir"]) for p in parsed_lock["plugins"]]
    assert plugins == [
        ("fzf-tab", "/opt/sheldon/repos/Aloxaf/fzf-tab"),
        ("zsh-vi-mode", "/opt/sheldon/repos/jeffreytse/zsh-vi-mode"),
    ], plugins
    if mod.tomllib is not None:
        stdlib_lock = mod.tomllib.loads(sample_lock)
        assert plugins == [(p["name"], p["source_dir"]) for p in stdlib_lock["plugins"]]

    # Verify load_mise_friendly_names and _load_sheldon_plugins work with tomllib absent.
    orig_tomllib = mod.tomllib
    try:
        mod.tomllib = None
        friendly = mod.load_mise_friendly_names({"HOME": "/nonexistent"})
        assert friendly == fallback_map
        with tempfile.TemporaryDirectory(prefix="dotfiles-upgrade-toml-") as tmp:
            fake_home = Path(tmp)
            lock_path = fake_home / ".local/share/sheldon/plugins.lock"
            lock_path.parent.mkdir(parents=True, exist_ok=True)
            lock_path.write_text(sample_lock, encoding="utf-8")
            loaded = mod._load_sheldon_plugins(fake_home)
            assert loaded == [
                ("fzf-tab", Path("/opt/sheldon/repos/Aloxaf/fzf-tab")),
                ("zsh-vi-mode", Path("/opt/sheldon/repos/jeffreytse/zsh-vi-mode")),
            ], loaded
    finally:
        mod.tomllib = orig_tomllib


def test_pixi_parser():
    sample = (
        "\x1b[35mchezmoi\x1b[0m \x1b[2m2.74.2\x1b[0m\n"
        "└── exposed       chezmoi\n\n"
        "ffmpeg 9.1.0\n"
        "└── exposed       ffmpeg, ffplay\n\n"
        "multi\n"
        "├── tool-a 1.2.0\n"
        "└── exposed       tool-a\n"
    )
    parsed = mod.parse_pixi_global_list(sample)
    assert parsed == {"chezmoi": "2.74.2", "ffmpeg": "9.1.0", "multi/tool-a": "1.2.0"}, parsed


def test_doctor_issue_extraction():
    ok_report = {"status": "ok", "checks": {"chezmoi": {"status": "ok"}}}
    assert mod.extract_doctor_issues(ok_report) == []

    mixed = {
        "status": "error",
        "checks": {
            "chezmoi": {"status": "warn", "drifted_count": 2, "drifted": ["M .zshrc", "M .bashrc"]},
            "reconcile": {"status": "warn", "issues": ["alma stale"]},
            "secrets": {"status": "error", "issues": ["age key too open"]},
            "toolchain": {"status": "ok", "issues": []},
        },
    }
    issues = mod.extract_doctor_issues(mixed)
    assert ("warn", "chezmoi: 2 drifted/pending target(s): M .zshrc, M .bashrc") in issues, issues
    assert ("warn", "reconcile: alma stale") in issues, issues
    assert ("error", "secrets: age key too open") in issues, issues


def test_traffic_proxy_helpers_and_protocols():
    assert mod._format_bytes(0) == "0 B"
    assert mod._format_bytes(512) == "512 B"
    assert mod._format_bytes(2048) == "2.0 KB"
    assert mod._format_bytes(5 * 1024 * 1024) == "5.0 MB"
    assert mod._format_bytes(int(1.5 * 1024 * 1024 * 1024)) == "1.50 GB"

    # no_proxy matching: wildcard, exact/subdomain, port, CIDR, IPv6.
    assert mod._matches_no_proxy("github.com", 443, "*")
    assert mod._matches_no_proxy("api.github.com", 443, ".github.com")
    assert mod._matches_no_proxy("github.com", 443, ".github.com")
    assert mod._matches_no_proxy("github.com", 443, "github.com:443")
    assert not mod._matches_no_proxy("github.com", 80, "github.com:443")
    assert mod._matches_no_proxy("10.1.2.3", 8080, "10.0.0.0/8")
    assert not mod._matches_no_proxy("192.168.1.1", 8080, "10.0.0.0/8")
    assert mod._matches_no_proxy("::1", 80, "[::1]:80")
    assert not mod._matches_no_proxy("::1", 443, "[::1]:80")

    # Upstream proxy parsing & resolution precedence.
    p = mod._parse_proxy_url("http://alice:s%3Aecret@proxy.local:8080")
    assert p is not None and p.scheme == "http" and p.host == "proxy.local" and p.port == 8080
    assert p.username == "alice" and p.password == "s:ecret"
    assert p.basic_auth_header() == "Basic " + base64.b64encode(b"alice:s:ecret").decode("ascii")

    res = mod._resolve_upstream_proxy(
        {"https_proxy": "http://h.local:7890", "all_proxy": "socks5://s.local:1080", "no_proxy": "internal.lan"},
        "https",
        "github.com",
        443,
    )
    assert res is not None and res.host == "h.local" and res.port == 7890
    assert (
        mod._resolve_upstream_proxy(
            {"https_proxy": "http://h.local:7890", "no_proxy": "internal.lan"},
            "https",
            "pkg.internal.lan",
            443,
        )
        is None
    )

    # Local origin HTTP server (fixed-length, chunked, HEAD, 304, POST echo).
    payload_fixed = b"A" * 4096
    payload_chunked_parts = [b"hello-", b"chunked-" * 128, b"done"]

    class OriginHandler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, _fmt, *_args):
            pass

        def do_GET(self):
            if self.path == "/fixed":
                self.send_response(200)
                self.send_header("Content-Length", str(len(payload_fixed)))
                self.end_headers()
                self.wfile.write(payload_fixed)
            elif self.path == "/chunked":
                self.send_response(200)
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()
                for part in payload_chunked_parts:
                    self.wfile.write(f"{len(part):x}\r\n".encode("ascii") + part + b"\r\n")
                self.wfile.write(b"0\r\n\r\n")
            elif self.path == "/not-modified":
                self.send_response(304)
                self.end_headers()
            else:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()

        def do_HEAD(self):
            self.send_response(200)
            self.send_header("Content-Length", str(len(payload_fixed)))
            self.end_headers()

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            body = self.rfile.read(length)
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    # Local TCP echo-and-push server for CONNECT tunnel tests.
    tunnel_banner = b"Z" * 8192

    class TunnelTargetHandler(socketserver.BaseRequestHandler):
        def handle(self):
            req = self.request.recv(1024)
            if req:
                self.request.sendall(tunnel_banner)

    class _ReuseThreadingTCPServer(socketserver.ThreadingTCPServer):
        allow_reuse_address = True
        daemon_threads = True

    origin_srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), OriginHandler)
    origin_port = origin_srv.server_address[1]
    threading.Thread(target=origin_srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()

    tunnel_srv = _ReuseThreadingTCPServer(("127.0.0.1", 0), TunnelTargetHandler)
    tunnel_port = tunnel_srv.server_address[1]
    threading.Thread(target=tunnel_srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()

    # Mock upstream HTTP proxy recording requests & auth headers.
    upstream_http_log = []

    class MockUpstreamHttpProxy(socketserver.BaseRequestHandler):
        def handle(self):
            raw_head, leftover = mod._read_http_head(self.request)
            if not raw_head:
                return
            start, hdrs = mod._parse_header_lines(raw_head)
            method, target, version = start.split(" ", 2)
            auth = dict((k.lower(), v) for k, v in hdrs).get("proxy-authorization")
            upstream_http_log.append({"method": method, "target": target, "auth": auth})
            if method == "CONNECT":
                host, port = mod._parse_host_port(target, 443)
                dst = socket.create_connection((host, port), timeout=5.0)
                try:
                    self.request.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    if leftover:
                        dst.sendall(leftover)
                    mod._relay_bidirectional(self.request, dst, None, None)
                finally:
                    dst.close()
            else:
                parsed = mod.urllib.parse.urlsplit(target)
                dst = socket.create_connection((parsed.hostname, parsed.port or 80), timeout=5.0)
                try:
                    path = (parsed.path or "/") + (f"?{parsed.query}" if parsed.query else "")
                    out_hdrs = [f"{method} {path} {version}"]
                    for k, v in hdrs:
                        if k.lower() not in ("proxy-authorization", "proxy-connection", "connection"):
                            out_hdrs.append(f"{k}: {v}")
                    out_hdrs.append("Connection: close")
                    dst.sendall(("\r\n".join(out_hdrs) + "\r\n\r\n").encode("iso-8859-1"))
                    if leftover:
                        dst.sendall(leftover)
                    while True:
                        chunk = dst.recv(65536)
                        if not chunk:
                            break
                        self.request.sendall(chunk)
                finally:
                    dst.close()

    up_http_srv = _ReuseThreadingTCPServer(("127.0.0.1", 0), MockUpstreamHttpProxy)
    up_http_port = up_http_srv.server_address[1]
    threading.Thread(target=up_http_srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()

    # Mock upstream SOCKS5 proxy supporting no-auth and RFC 1929 username/password auth.
    socks5_log = []

    class MockSocks5Proxy(socketserver.BaseRequestHandler):
        def handle(self):
            ver, nmethods = mod._read_exact(self.request, 2)
            assert ver == 5
            methods = list(mod._read_exact(self.request, nmethods))
            authed_user = None
            if 2 in methods:
                self.request.sendall(b"\x05\x02")
                _aver, ulen = mod._read_exact(self.request, 2)
                user = mod._read_exact(self.request, ulen).decode("utf-8")
                plen = mod._read_exact(self.request, 1)[0]
                pwd = mod._read_exact(self.request, plen).decode("utf-8")
                authed_user = f"{user}:{pwd}"
                self.request.sendall(b"\x01\x00")
            else:
                self.request.sendall(b"\x05\x00")
            ver, cmd, _rsv, atyp = mod._read_exact(self.request, 4)
            assert ver == 5 and cmd == 1
            if atyp == 1:
                host = socket.inet_ntoa(mod._read_exact(self.request, 4))
            elif atyp == 3:
                dlen = mod._read_exact(self.request, 1)[0]
                host = mod._read_exact(self.request, dlen).decode("utf-8")
            else:
                host = socket.inet_ntop(socket.AF_INET6, mod._read_exact(self.request, 16))
            port = struct.unpack("!H", mod._read_exact(self.request, 2))[0]
            socks5_log.append({"host": host, "port": port, "auth": authed_user})
            dst = socket.create_connection((host, port), timeout=5.0)
            try:
                self.request.sendall(b"\x05\x00\x00\x01\x7f\x00\x00\x01\x00\x00")
                mod._relay_bidirectional(self.request, dst, None, None)
            finally:
                dst.close()

    socks_srv = _ReuseThreadingTCPServer(("127.0.0.1", 0), MockSocks5Proxy)
    socks_port = socks_srv.server_address[1]
    threading.Thread(target=socks_srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()

    try:
        # 1. Direct mode: fixed GET, chunked GET, HEAD, 304, POST, and CONNECT tunnel.
        with mod.TrafficProxy({}) as proxy:
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({"http": proxy.url}))
            body = opener.open(f"http://127.0.0.1:{origin_port}/fixed", timeout=5).read()
            assert body == payload_fixed
            assert proxy.rx_bytes >= len(payload_fixed)

            rx_before = proxy.rx_bytes
            cbody = opener.open(f"http://127.0.0.1:{origin_port}/chunked", timeout=5).read()
            assert cbody == b"".join(payload_chunked_parts)
            assert proxy.rx_bytes - rx_before >= len(cbody)

            head_req = urllib.request.Request(f"http://127.0.0.1:{origin_port}/fixed", method="HEAD")
            assert opener.open(head_req, timeout=5).read() == b""

            try:
                opener.open(f"http://127.0.0.1:{origin_port}/not-modified", timeout=5)
                raise AssertionError("expected HTTP 304")
            except urllib.error.HTTPError as exc:
                assert exc.code == 304

            post_req = urllib.request.Request(
                f"http://127.0.0.1:{origin_port}/echo",
                data=b"payload-1234",
                method="POST",
            )
            assert opener.open(post_req, timeout=5).read() == b"payload-1234"

            rx_before = proxy.rx_bytes
            with socket.create_connection(("127.0.0.1", proxy.port), timeout=5) as s:
                s.sendall(f"CONNECT 127.0.0.1:{tunnel_port} HTTP/1.1\r\nHost: 127.0.0.1:{tunnel_port}\r\n\r\n".encode())
                head, extra = mod._read_http_head(s)
                assert b"200" in head, head
                s.sendall(b"ping")
                got = bytearray(extra)
                while len(got) < len(tunnel_banner):
                    chunk = s.recv(4096)
                    if not chunk:
                        break
                    got.extend(chunk)
                assert bytes(got) == tunnel_banner
            assert proxy.rx_bytes - rx_before == len(tunnel_banner), (proxy.rx_bytes - rx_before, len(tunnel_banner))

        # 2. Chained through upstream HTTP proxy with Basic auth (plain HTTP + CONNECT).
        up_url = f"http://u1:p1@127.0.0.1:{up_http_port}"
        with mod.TrafficProxy({"http_proxy": up_url, "https_proxy": up_url}) as proxy:
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({"http": proxy.url}))
            assert opener.open(f"http://127.0.0.1:{origin_port}/fixed", timeout=5).read() == payload_fixed
            with socket.create_connection(("127.0.0.1", proxy.port), timeout=5) as s:
                s.sendall(f"CONNECT 127.0.0.1:{tunnel_port} HTTP/1.1\r\nHost: 127.0.0.1:{tunnel_port}\r\n\r\n".encode())
                head, _ = mod._read_http_head(s)
                assert b"200" in head
                s.sendall(b"go")
                got = b""
                while len(got) < len(tunnel_banner):
                    chunk = s.recv(4096)
                    if not chunk:
                        break
                    got += chunk
                assert got == tunnel_banner
            assert proxy.rx_bytes >= len(payload_fixed) + len(tunnel_banner)
        expected_auth = "Basic " + base64.b64encode(b"u1:p1").decode("ascii")
        assert len(upstream_http_log) == 2 and all(e["auth"] == expected_auth for e in upstream_http_log), upstream_http_log

        # 3. NO_PROXY bypasses upstream HTTP proxy while still counting traffic directly.
        before_up_count = len(upstream_http_log)
        with mod.TrafficProxy({"http_proxy": up_url, "no_proxy": "127.0.0.1"}) as proxy:
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({"http": proxy.url}))
            assert opener.open(f"http://127.0.0.1:{origin_port}/fixed", timeout=5).read() == payload_fixed
            assert proxy.rx_bytes >= len(payload_fixed)
        assert len(upstream_http_log) == before_up_count

        # 4. Chained through upstream SOCKS5 proxy with RFC 1929 auth (plain HTTP + CONNECT).
        socks_url = f"socks5h://suser:spass@127.0.0.1:{socks_port}"
        with mod.TrafficProxy({"all_proxy": socks_url}) as proxy:
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({"http": proxy.url}))
            assert opener.open(f"http://127.0.0.1:{origin_port}/fixed", timeout=5).read() == payload_fixed
            with socket.create_connection(("127.0.0.1", proxy.port), timeout=5) as s:
                s.sendall(f"CONNECT 127.0.0.1:{tunnel_port} HTTP/1.1\r\nHost: 127.0.0.1:{tunnel_port}\r\n\r\n".encode())
                head, _ = mod._read_http_head(s)
                assert b"200" in head
                s.sendall(b"go")
                got = b""
                while len(got) < len(tunnel_banner):
                    chunk = s.recv(4096)
                    if not chunk:
                        break
                    got += chunk
                assert got == tunnel_banner
            assert proxy.rx_bytes >= len(payload_fixed) + len(tunnel_banner)
        assert len(socks5_log) == 2 and all(e["auth"] == "suser:spass" for e in socks5_log), socks5_log
    finally:
        origin_srv.shutdown()
        origin_srv.server_close()
        tunnel_srv.shutdown()
        tunnel_srv.server_close()
        up_http_srv.shutdown()
        up_http_srv.server_close()
        socks_srv.shutdown()
        socks_srv.server_close()


def _init_git_repo(path, env):
    path.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "init", "-b", "main", str(path)], env=env, check=True, capture_output=True)
    subprocess.run(["git", "-C", str(path), "config", "user.name", "Test"], env=env, check=True)
    subprocess.run(["git", "-C", str(path), "config", "user.email", "test@example.com"], env=env, check=True)


def test_end_to_end_structured_diff_and_flags():
    # Local origin + upstream proxy so stub tools perform real counted downloads
    # and prove upstream proxy chaining end-to-end.
    upstream_hits = []

    class _FixtureOrigin(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, _fmt, *_args):
            pass

        def do_GET(self):
            size = int(self.path.lstrip("/") or "0")
            body = b"x" * size
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    class _FixtureUpstream(socketserver.BaseRequestHandler):
        def handle(self):
            raw_head, leftover = mod._read_http_head(self.request)
            if not raw_head:
                return
            start, hdrs = mod._parse_header_lines(raw_head)
            method, target, version = start.split(" ", 2)
            upstream_hits.append(target)
            parsed = mod.urllib.parse.urlsplit(target)
            dst = socket.create_connection((parsed.hostname, parsed.port or 80), timeout=5.0)
            try:
                path = (parsed.path or "/") + (f"?{parsed.query}" if parsed.query else "")
                out_hdrs = [f"{method} {path} {version}"]
                for k, v in hdrs:
                    if k.lower() not in ("proxy-connection", "connection"):
                        out_hdrs.append(f"{k}: {v}")
                out_hdrs.append("Connection: close")
                dst.sendall(("\r\n".join(out_hdrs) + "\r\n\r\n").encode("iso-8859-1"))
                if leftover:
                    dst.sendall(leftover)
                while True:
                    chunk = dst.recv(65536)
                    if not chunk:
                        break
                    self.request.sendall(chunk)
            finally:
                dst.close()

    class _ReuseTCP(socketserver.ThreadingTCPServer):
        allow_reuse_address = True
        daemon_threads = True

    origin_srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _FixtureOrigin)
    origin_port = origin_srv.server_address[1]
    threading.Thread(target=origin_srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()

    upstream_srv = _ReuseTCP(("127.0.0.1", 0), _FixtureUpstream)
    upstream_port = upstream_srv.server_address[1]
    threading.Thread(target=upstream_srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()
    upstream_proxy_url = f"http://127.0.0.1:{upstream_port}"

    try:
      with tempfile.TemporaryDirectory(prefix="dotfiles-upgrade-") as tmp:
        base = Path(tmp)
        home = base / "home"
        stubs = base / "stubs"
        state_dir = base / "state"
        log_file = base / "calls.jsonl"
        home.mkdir()
        stubs.mkdir()
        state_dir.mkdir()

        git_env = {**os.environ, "HOME": str(home), "GIT_CONFIG_GLOBAL": "/dev/null"}

        # Set up a real local bare remote + cloned sheldon plugin repo so dry-run git ls-remote
        # and real upgrade git pull both produce real commit SHAs.
        remote_bare = base / "remotes/zsh-vi-mode.git"
        remote_bare.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "init", "--bare", "-b", "main", str(remote_bare)], env=git_env, check=True, capture_output=True)

        work_src = base / "work-src"
        _init_git_repo(work_src, git_env)
        (work_src / "plugin.zsh").write_text("v1\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(work_src), "add", "."], env=git_env, check=True)
        subprocess.run(["git", "-C", str(work_src), "commit", "-m", "v1"], env=git_env, check=True, capture_output=True)
        subprocess.run(["git", "-C", str(work_src), "remote", "add", "origin", str(remote_bare)], env=git_env, check=True)
        subprocess.run(["git", "-C", str(work_src), "push", "-u", "origin", "main"], env=git_env, check=True, capture_output=True)
        old_sha = subprocess.check_output(["git", "-C", str(work_src), "rev-parse", "--short", "HEAD"], env=git_env, text=True).strip()

        plugin_repo = home / ".local/share/sheldon/repos/github.com/jeffreytse/zsh-vi-mode"
        plugin_repo.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(["git", "clone", str(remote_bare), str(plugin_repo)], env=git_env, check=True, capture_output=True)

        # Advance bare remote by one commit so dry-run & upgrade observe old_sha -> new_sha.
        (work_src / "plugin.zsh").write_text("v2\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(work_src), "add", "."], env=git_env, check=True)
        subprocess.run(["git", "-C", str(work_src), "commit", "-m", "v2"], env=git_env, check=True, capture_output=True)
        subprocess.run(["git", "-C", str(work_src), "push", "origin", "main"], env=git_env, check=True, capture_output=True)
        new_sha = subprocess.check_output(["git", "-C", str(work_src), "rev-parse", "--short", "HEAD"], env=git_env, text=True).strip()

        sheldon_lock = home / ".local/share/sheldon/plugins.lock"
        sheldon_lock.write_text(
            f'[[plugins]]\nname = "zsh-vi-mode"\nsource_dir = "{plugin_repo}"\n',
            encoding="utf-8",
        )

        # Initial lock/state files for fetch, pi, mise, pixi.
        fetch_lock = home / ".local/state/dotfiles/downloads.lock.json"
        fetch_lock.parent.mkdir(parents=True, exist_ok=True)
        fetch_lock.write_text(json.dumps({"resources": {"zotero": {"version": "7.0.29"}}}), encoding="utf-8")

        pi_npm = home / ".pi/agent/npm"
        (pi_npm / "node_modules/pi-subagents").mkdir(parents=True, exist_ok=True)
        (pi_npm / "package.json").write_text(json.dumps({"dependencies": {"pi-subagents": "^0.89.0"}}), encoding="utf-8")
        (pi_npm / "node_modules/pi-subagents/package.json").write_text(
            json.dumps({"name": "pi-subagents", "version": "0.89.0"}), encoding="utf-8"
        )

        (state_dir / "mise_ver").write_text("2.83.0", encoding="utf-8")
        (state_dir / "pixi_ver").write_text("9.0.1", encoding="utf-8")

        logger_preamble = (
            "import json, os, subprocess, sys, urllib.request\n"
            "from pathlib import Path\n"
            'with Path(os.environ["UPGRADE_TEST_LOG"]).open("a") as fh:\n'
            '    fh.write(json.dumps({"cmd": Path(sys.argv[0]).name, "args": sys.argv[1:], '
            '"http_proxy": os.environ.get("http_proxy"), "https_proxy": os.environ.get("https_proxy"), '
            '"all_proxy": os.environ.get("all_proxy"), "socks_proxy": os.environ.get("socks_proxy"), '
            '"min_age": os.environ.get("MISE_MINIMUM_RELEASE_AGE"), '
            '"upgrade_batch": os.environ.get("DOTFILES_UPGRADE_BATCH")}) + "\\n")\n'
            "def _download(nbytes):\n"
            '    url = f"{os.environ[\'UPGRADE_FIXTURE_ORIGIN\']}/{nbytes}"\n'
            "    urllib.request.urlopen(url, timeout=5).read()\n"
        )

        def make_stub(path, body):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"#!/usr/bin/env python3\n{logger_preamble}\n{body}\n", encoding="utf-8")
            path.chmod(0o755)

        make_stub(
            stubs / "mise",
            """
state = Path(os.environ["UPGRADE_STATE_DIR"]) / "mise_ver"
ver = state.read_text().strip()
args = sys.argv[1:]
if args[:3] == ["ls", "--global", "--json"]:
    print(json.dumps({
        "aqua:cli/cli": [{"version": ver, "installed": True, "active": True}],
        "aqua:BurntSushi/ripgrep": [{"version": "16.0.0", "installed": True, "active": True}],
    }))
elif args[:1] == ["outdated"]:
    _download(2048)
    if "--json" in args:
        print(json.dumps({"aqua:cli/cli": {"name": "aqua:cli/cli", "current": ver, "latest": "2.84.0"}}))
    else:
        print(f"aqua:cli/cli {ver} -> 2.84.0")
elif args[:1] == ["upgrade"]:
    if os.environ.get("FAIL_MISE") == "1":
        print("simulated mise failure", file=sys.stderr)
        sys.exit(1)
    if ver != "2.84.0":
        _download(10240)
    state.write_text("2.84.0")
    print("mise upgraded aqua:cli/cli")
elif args[:1] == ["reshim"]:
    pass
""",
        )

        make_stub(
            stubs / "pixi",
            """
state = Path(os.environ["UPGRADE_STATE_DIR"]) / "pixi_ver"
ver = state.read_text().strip()
args = sys.argv[1:]
if args[:2] == ["global", "list"]:
    print(f"chezmoi 2.74.2\\n└── exposed       chezmoi\\n\\nffmpeg {ver}\\n└── exposed       ffmpeg\\n")
elif args[:2] == ["global", "update"]:
    if os.environ.get("FAIL_PIXI") == "1":
        _download(4096)
        print("pixi network error", file=sys.stderr)
        sys.exit(1)
    state.write_text("9.1.0")
    print("(updated)   ffmpeg 9.1.0")
""",
        )

        make_stub(
            home / ".local/libexec/dotfiles/dotfiles-fetch",
            """
args = sys.argv[1:]
pfd = os.environ.get("DOTFILES_FETCH_PROGRESS_FD")
if pfd:
    with os.fdopen(os.dup(int(pfd)), "w") as pf:
        pf.write(json.dumps({"message": "checking 1/1 (zotero)..."}) + "\\n")
        pf.flush()
lock = Path(os.environ["HOME"]) / ".local/state/dotfiles/downloads.lock.json"
if args[:1] == ["outdated"]:
    if "--json" in args:
        print(json.dumps({
            "checked": 3,
            "failed": 0,
            "items": [
                {"id": "zotero", "current": "7.0.29", "latest": "7.0.30", "pinned": None, "status": "outdated"},
                {"id": "better-bibtex", "current": "v1", "latest": "v2", "pinned": "v1", "status": "pinned"},
                {"id": "pingfang", "current": "sha256-abc", "latest": None, "pinned": None, "status": "untracked"},
            ],
        }))
    else:
        print("zotero 7.0.29 -> 7.0.30")
elif args[:1] == ["update"]:
    cur = json.loads(lock.read_text()).get("resources", {}).get("zotero", {}).get("version")
    if cur != "7.0.30":
        _download(20480)
    lock.write_text(json.dumps({"resources": {"zotero": {"version": "7.0.30"}}}))
    print("updated zotero 7.0.29 -> 7.0.30")
""",
        )

        make_stub(
            stubs / "sheldon",
            f"""
before = subprocess.check_output(["git", "-C", {str(plugin_repo)!r}, "rev-parse", "--short", "HEAD"], text=True).strip()
subprocess.run(["git", "-C", {str(plugin_repo)!r}, "pull", "--ff-only", "origin", "main"], check=True, capture_output=True)
after = subprocess.check_output(["git", "-C", {str(plugin_repo)!r}, "rev-parse", "--short", "HEAD"], text=True).strip()
if before != after:
    print(f"Updated https://github.com/jeffreytse/zsh-vi-mode ({{before}} to {{after}})")
else:
    print("Checked https://github.com/jeffreytse/zsh-vi-mode")
""",
        )

        make_stub(
            stubs / "pi",
            """
pkg = Path(os.environ["HOME"]) / ".pi/agent/npm/node_modules/pi-subagents/package.json"
pkg.write_text(json.dumps({"name": "pi-subagents", "version": "0.90.0"}))
print("updated pi-subagents")
""",
        )

        make_stub(
            home / ".local/libexec/dotfiles/dotfiles-reconcile",
            """
args = sys.argv[1:]
mode = os.environ.get("RECONCILE_MODE", "noop")
if "--json" in args:
    if mode == "actions":
        print(json.dumps({
            "status": "ok",
            "trigger": "upgrade",
            "domains": {"skills": {"status": "ok", "summary": "synced zotero-cli"}},
            "actions": ["synced zotero-cli skill", "restarted alma-server.service"],
        }))
        sys.exit(0)
    if mode == "deferred":
        print(json.dumps({
            "status": "deferred",
            "trigger": "upgrade",
            "domains": {
                "integrations": {
                    "status": "deferred",
                    "summary": "zotero deferred (profile_locked)",
                    "retry_hint": "Close Zotero",
                    "issues": ["close Zotero to install Better BibTeX"],
                }
            },
            "actions": [],
        }))
        sys.exit(0)
    if mode == "error":
        print(json.dumps({
            "status": "error",
            "trigger": "upgrade",
            "domains": {
                "user-services": {
                    "status": "error",
                    "summary": "restart failed",
                    "issues": ["alma-server restart failed"],
                }
            },
            "actions": [],
        }))
        sys.exit(1)
    print(json.dumps({"status": "ok", "trigger": "upgrade", "domains": {}, "actions": []}))
    sys.exit(0)
print("VERBOSE RECONCILE OUTPUT")
""",
        )

        make_stub(
            stubs / "dotfiles",
            """
args = sys.argv[1:]
mode = os.environ.get("DOCTOR_MODE", "ok")
if args == ["doctor", "--json"]:
    if mode == "warn":
        print(json.dumps({
            "status": "warn",
            "checks": {"chezmoi": {"status": "warn", "drifted_count": 1}},
        }))
        sys.exit(0)
    if mode == "error":
        print(json.dumps({
            "status": "error",
            "checks": {"secrets": {"status": "error", "issues": ["key permissions too open"]}},
        }))
        sys.exit(1)
    print(json.dumps({"status": "ok", "checks": {"chezmoi": {"status": "ok"}}}))
    sys.exit(0)
print("VERBOSE DOCTOR FULL OUTPUT")
""",
        )

        env = {
            **os.environ,
            "HOME": str(home),
            "PATH": f"{stubs}{os.pathsep}{os.environ['PATH']}",
            "UPGRADE_TEST_LOG": str(log_file),
            "UPGRADE_STATE_DIR": str(state_dir),
            "UPGRADE_FIXTURE_ORIGIN": f"http://127.0.0.1:{origin_port}",
            "http_proxy": upstream_proxy_url,
            "https_proxy": upstream_proxy_url,
            "socks_proxy": "socks5://unused.example:1080",
            "GITHUB_TOKEN": "stub-token",
            "NO_COLOR": "1",
        }
        for k in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "all_proxy", "SOCKS_PROXY", "no_proxy", "NO_PROXY"):
            env.pop(k, None)

        # 1. Dry-run renders unified A -> B across mise, fetch (with pinned + untracked note),
        #    and real read-only sheldon git ls-remote, while noting pixi/pi lack dry-run probes,
        #    and reports download traffic for dry-run metadata fetches.
        dry = subprocess.run(
            [sys.executable, str(SCRIPT), "--dry-run"],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert "inheriting shell proxy" in dry.stdout
        assert "gh" in dry.stdout and "2.83.0" in dry.stdout and "2.84.0" in dry.stdout, dry.stdout
        assert "zotero" in dry.stdout and "7.0.29" in dry.stdout and "7.0.30" in dry.stdout, dry.stdout
        assert "better-bibtex" in dry.stdout and "pinned: v1" in dry.stdout, dry.stdout
        assert "1 URL download checked by `dotfiles fetch update`" in dry.stdout, dry.stdout
        assert "zsh-vi-mode" in dry.stdout and old_sha in dry.stdout and new_sha in dry.stdout, dry.stdout
        assert "no dry-run probe" in dry.stdout, dry.stdout
        assert "doctor" not in dry.stdout, dry.stdout
        mise_dry_line = next(line for line in dry.stdout.splitlines() if "mise" in line and "available" in line)
        assert "↓" in mise_dry_line and "KB" in mise_dry_line, mise_dry_line
        assert "dry-run complete" in dry.stdout and "↓" in dry.stdout.splitlines()[-1], dry.stdout
        assert any(h.endswith("/2048") for h in upstream_hits), upstream_hits
        upstream_hits.clear()

        dry_calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
        dry_invoked = [(c["cmd"], c["args"]) for c in dry_calls]
        assert ("mise", ["outdated", "--json"]) in dry_invoked, dry_invoked
        assert ("dotfiles-fetch", ["outdated", "--json"]) in dry_invoked, dry_invoked
        assert ("mise", ["upgrade"]) not in dry_invoked
        assert ("dotfiles", ["doctor", "--json"]) not in dry_invoked
        assert all(c["min_age"] is None for c in dry_calls), dry_calls
        assert all(c["socks_proxy"] is None for c in dry_calls), dry_calls
        log_file.unlink()

        # 2. Full structured upgrade computes exact A -> B for all 5 layers, reports per-layer
        #    and total download bytes, collapses healthy doctor, and preserves doctor's original proxy env.
        up = subprocess.run(
            [sys.executable, str(SCRIPT)],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        for token in (
            "gh", "2.83.0", "2.84.0",
            "ffmpeg", "9.0.1", "9.1.0",
            "zotero", "7.0.29", "7.0.30",
            "zsh-vi-mode", old_sha, new_sha,
            "pi-subagents", "0.89.0", "0.90.0",
            "doctor", "healthy",
            "5 updated",
        ):
            assert token in up.stdout, f"missing {token!r} in:\n{up.stdout}"
        assert "VERBOSE DOCTOR FULL OUTPUT" not in up.stdout
        assert "\x1b[" not in up.stderr, up.stderr

        # mise (10 KB) and fetch (20 KB) downloaded; pixi/sheldon/pi/doctor did not (0 B omitted).
        mise_line = next(line for line in up.stdout.splitlines() if "mise" in line and "1 updated" in line)
        fetch_line = next(line for line in up.stdout.splitlines() if "fetch" in line and "1 updated" in line)
        pixi_line = next(line for line in up.stdout.splitlines() if "pixi" in line and "1 updated" in line)
        doctor_line = next(line for line in up.stdout.splitlines() if "doctor" in line and "healthy" in line)
        footer_line = up.stdout.splitlines()[-1]
        assert "↓" in mise_line and "KB" in mise_line, mise_line
        assert "↓" in fetch_line and "KB" in fetch_line, fetch_line
        assert "↓" not in pixi_line, pixi_line
        assert "↓" not in doctor_line, doctor_line
        assert "5 updated" in footer_line and "↓" in footer_line and "KB" in footer_line, footer_line
        assert any(h.endswith("/10240") for h in upstream_hits) and any(h.endswith("/20480") for h in upstream_hits), upstream_hits
        upstream_hits.clear()

        calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
        assert calls
        for call in calls:
            assert call["min_age"] is None, call
            if call["cmd"] in ("dotfiles", "dotfiles-reconcile"):
                # doctor and reconcile must receive original caller proxy env, not the ephemeral counting proxy.
                assert call["http_proxy"] == upstream_proxy_url, call
                assert call["https_proxy"] == upstream_proxy_url, call
                assert call["socks_proxy"] == "socks5://unused.example:1080", call
                assert call["upgrade_batch"] is None, call
            else:
                assert call["http_proxy"].startswith("http://127.0.0.1:"), call
                assert call["http_proxy"] != upstream_proxy_url, call
                assert call["https_proxy"] == call["http_proxy"], call
                assert call["socks_proxy"] is None, call
                assert call["upgrade_batch"] == "1", call
        invoked = [(c["cmd"], c["args"]) for c in calls]
        assert ("mise", ["upgrade"]) in invoked
        assert ("mise", ["reshim"]) in invoked
        assert ("pixi", ["global", "update"]) in invoked
        assert ("dotfiles-fetch", ["update"]) in invoked
        assert ("sheldon", ["--non-interactive", "lock", "--update"]) in invoked
        assert ("pi", ["update", "--extensions"]) in invoked
        rec_idx = invoked.index(("dotfiles-reconcile", ["--trigger", "upgrade", "--layers", "mise,pixi,fetch,sheldon,pi", "--json"]))
        doc_idx = invoked.index(("dotfiles", ["doctor", "--json"]))
        assert rec_idx < doc_idx, invoked
        assert "reconcile" not in up.stdout, "noop reconcile should stay quiet"
        log_file.unlink()

        # 3. Second run with no changes collapses every layer to "up to date" and reports 0 B in footer.
        noop = subprocess.run(
            [sys.executable, str(SCRIPT)],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert "all up to date" in noop.stdout, noop.stdout
        assert "↓ 0 B" in noop.stdout.splitlines()[-1], noop.stdout
        log_file.unlink()

        # 4. --now passes MISE_MINIMUM_RELEASE_AGE=0; --no-doctor skips doctor; --only still runs doctor by default.
        subprocess.run(
            [sys.executable, str(SCRIPT), "--dry-run", "--now", "--only", "mise"],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        now_dry = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
        assert len(now_dry) == 1, now_dry
        assert now_dry[0]["cmd"] == "mise" and now_dry[0]["args"] == ["outdated", "--json"], now_dry
        assert now_dry[0]["http_proxy"].startswith("http://127.0.0.1:"), now_dry
        assert now_dry[0]["https_proxy"] == now_dry[0]["http_proxy"], now_dry
        assert now_dry[0]["min_age"] == "0", now_dry
        log_file.unlink()

        subprocess.run(
            [sys.executable, str(SCRIPT), "--now", "--only", "mise", "--no-doctor"],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        now_calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
        assert all(c["cmd"] != "dotfiles" for c in now_calls), now_calls
        mise_now = [c for c in now_calls if c["cmd"] == "mise"]
        assert all(c["min_age"] == "0" for c in mise_now), mise_now
        assert ("mise", ["upgrade"]) in [(c["cmd"], c["args"]) for c in mise_now]
        assert ("mise", ["reshim"]) in [(c["cmd"], c["args"]) for c in mise_now]
        log_file.unlink()

        # 5. --verbose streams raw output, prints per-layer traffic when > 0, and invokes full human `dotfiles doctor`.
        (state_dir / "mise_ver").write_text("2.83.0", encoding="utf-8")
        verb = subprocess.run(
            [sys.executable, str(SCRIPT), "--verbose", "--only", "mise"],
            env=env,
            text=True,
            capture_output=True,
            check=True,
        )
        assert "$ mise upgrade" in verb.stdout and "VERBOSE DOCTOR FULL OUTPUT" in verb.stdout, verb.stdout
        assert "↓" in verb.stdout and "KB" in verb.stdout, verb.stdout
        v_calls = [json.loads(line) for line in log_file.read_text(encoding="utf-8").splitlines()]
        assert ("dotfiles", ["doctor"]) in [(c["cmd"], c["args"]) for c in v_calls], v_calls
        log_file.unlink()

        # 6. Doctor warnings expand cleanly (exit 0); doctor errors expand cleanly (exit 1).
        doc_warn = subprocess.run(
            [sys.executable, str(SCRIPT), "--only", "pi"],
            env={**env, "DOCTOR_MODE": "warn"},
            text=True,
            capture_output=True,
            check=True,
        )
        assert "1 warning" in doc_warn.stdout and "chezmoi: 1 drifted/pending target(s)" in doc_warn.stdout, doc_warn.stdout
        log_file.unlink()

        # 6b. Reconcile actions, deferred (exit 0), and error (exit 1) rendering.
        rec_act = subprocess.run(
            [sys.executable, str(SCRIPT), "--only", "mise,fetch", "--no-doctor"],
            env={**env, "RECONCILE_MODE": "actions"},
            text=True,
            capture_output=True,
            check=True,
        )
        assert "reconcile" in rec_act.stdout and "2 reconciled" in rec_act.stdout, rec_act.stdout
        assert "synced zotero-cli skill" in rec_act.stdout, rec_act.stdout
        log_file.unlink()

        rec_def = subprocess.run(
            [sys.executable, str(SCRIPT), "--only", "fetch", "--no-doctor"],
            env={**env, "RECONCILE_MODE": "deferred"},
            text=True,
            capture_output=True,
            check=True,
        )
        assert "reconcile" in rec_def.stdout and "1 deferred" in rec_def.stdout, rec_def.stdout
        assert "close Zotero to install Better BibTeX" in rec_def.stdout, rec_def.stdout
        assert "upgrade complete (pending reconciliation)" in rec_def.stdout, rec_def.stdout
        log_file.unlink()

        rec_err = subprocess.run(
            [sys.executable, str(SCRIPT), "--only", "fetch", "--no-doctor"],
            env={**env, "RECONCILE_MODE": "error"},
            text=True,
            capture_output=True,
            check=False,
        )
        assert rec_err.returncode == 1
        assert "alma-server restart failed" in rec_err.stdout, rec_err.stdout
        log_file.unlink()

        doc_err = subprocess.run(
            [sys.executable, str(SCRIPT), "--only", "pi"],
            env={**env, "DOCTOR_MODE": "error"},
            text=True,
            capture_output=True,
            check=False,
        )
        assert doc_err.returncode == 1
        assert "key permissions too open" in doc_err.stdout, doc_err.stdout
        log_file.unlink()

        # 7. Layer failure continues remaining layers, surfaces stderr inline, and reports partial traffic.
        fail = subprocess.run(
            [sys.executable, str(SCRIPT), "--only", "pixi,pi", "--no-doctor"],
            env={**env, "FAIL_PIXI": "1"},
            text=True,
            capture_output=True,
            check=False,
        )
        assert fail.returncode == 1
        assert "pixi network error" in fail.stdout, fail.stdout
        assert "pi" in fail.stdout and "up to date" in fail.stdout, fail.stdout
        assert "upgrade finished with errors" in fail.stdout and "↓" in fail.stdout.splitlines()[-1], fail.stdout
    finally:
        origin_srv.shutdown()
        origin_srv.server_close()
        upstream_srv.shutdown()
        upstream_srv.server_close()


if __name__ == "__main__":
    test_parse_only()
    test_mise_friendly_names_and_parsers()
    test_toml_fallback_without_tomllib()
    test_pixi_parser()
    test_doctor_issue_extraction()
    test_traffic_proxy_helpers_and_protocols()
    test_end_to_end_structured_diff_and_flags()
    print("ok       dotfiles upgrade: structured diffs, traffic counting, dry-run, doctor, flags, and proxy chaining pass")
