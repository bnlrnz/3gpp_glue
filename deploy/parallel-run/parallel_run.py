#!/usr/bin/env python3
"""Parallel-run rehearsal helper for Phase 8 migration (pre-cutover).

The helper prepares side-by-side Glue role configs/state under a new target
root, runs read-only migration dry-runs/applies against legacy workspace state,
starts the migrated Glue roles on loopback listeners, executes offline smoke
checks and RSS measurements, and can stop/rollback the new variant. Legacy
sources are only ever opened read-only and are never modified.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import os
import re
import secrets
import shutil
import signal
import socket
import sqlite3
import stat
import subprocess
import sys
import time
from pathlib import Path

ROLES = ["specs", "scas", "stats", "sa3", "meetings-supervisor", "hub"]
PUBLIC_PORTS = {
    "specs": 18102,
    "scas": 18103,
    "sa3": 18104,
    "meetings-supervisor": 18105,
    "hub": 18101,
}
PUBLIC_ROLES = {"specs", "scas", "sa3", "meetings-supervisor", "hub"}
LEGACY_VOLATILE = {".git", "__pycache__", ".pytest_cache", ".ruff_cache", ".venv"}
MIGRATE_ORDER = ["specs", "scas", "stats", "sa3", "meetings-supervisor", "hub"]


class RehearsalError(RuntimeError):
    pass


def fail(message: str) -> "None":
    raise RehearsalError(message)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def write_private(path: Path, data: str, mode: int = 0o600) -> None:
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    path.write_text(data, encoding="utf-8")
    os.chmod(path, mode)


def save_json(path: Path, value: object, mode: int = 0o640) -> None:
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o750)
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    os.chmod(path, mode)


def load_json(path: Path) -> object:
    return json.loads(path.read_text(encoding="utf-8"))


class Layout:
    def __init__(self, root: Path, legacy_root: Path, binary: Path):
        self.root = root.resolve()
        self.legacy_root = legacy_root.resolve()
        self.binary = binary.resolve()
        self.configs = self.root / "configs"
        self.runtime = self.root / "runtime"
        self.secrets = self.root / "secrets"
        self.state = self.root / "state"
        self.reports = self.root / "reports"
        self.logs = self.root / "logs"
        self.pids = self.root / "pids"

    def state_dir(self, role: str) -> Path:
        name = "meetings" if role == "meetings-supervisor" else role
        return self.state / name

    def internal_socket(self, role: str) -> Path:
        return self.runtime / role / "internal.sock"

    def config(self, role: str) -> Path:
        return self.configs / f"{role}.toml"

    def token(self, role: str) -> Path:
        return self.secrets / f"{role}.operator-token"

    def pid_file(self, role: str) -> Path:
        return self.pids / f"{role}.pid"

    def log_file(self, role: str) -> Path:
        return self.logs / f"{role}.log"

    def legacy_sources(self) -> dict[str, Path]:
        base = self.legacy_root
        return {
            "specs": base / "3gpp_spec_butler",
            "scas_doc": base / "scas_doc_processor",
            "scas_zips": base / "3gpp_spec_downloader",
            "stats": base / "3gpp_stats",
            "sa3": base / "sa3_document_manager",
            "mirko": base / "mirko" / "meetings",
            "hub": base / "3gpp_hub",
        }


def toml_string(value: str) -> str:
    return json.dumps(value)


def validate_roots(layout: Layout) -> None:
    sources = layout.legacy_sources()
    for label, source in sources.items():
        if not source.exists():
            fail(f"legacy {label} source is missing: {source}")
    legacy_paths = [layout.legacy_root, *sources.values()]
    for legacy in legacy_paths:
        if layout.root == legacy or legacy in layout.root.parents or layout.root in legacy.parents:
            fail(f"target root {layout.root} overlaps legacy path {legacy}")
        if not layout.binary.is_file():
            fail(f"glue binary is missing: {layout.binary}")


def write_configs(layout: Layout) -> None:
    layout.root.mkdir(parents=True, mode=0o700, exist_ok=False)
    for directory in (
        layout.configs,
        layout.runtime,
        layout.secrets,
        layout.state,
        layout.reports,
        layout.logs,
        layout.pids,
    ):
        directory.mkdir(parents=True, mode=0o700 if directory == layout.secrets else 0o750)
    os.chmod(layout.root, 0o700)
    for role in ROLES:
        role_state = layout.state_dir(role)
        role_state.mkdir(parents=True, mode=0o750, exist_ok=True)
        os.chmod(role_state, 0o750)
        runtime = layout.internal_socket(role).parent
        runtime.mkdir(parents=True, mode=0o750, exist_ok=True)
        os.chmod(runtime, 0o750)
        write_private(layout.token(role), secrets.token_hex(24) + "\n")

    for role in ROLES:
        lines = [
            f"role = {toml_string(role)}",
            f"state_dir = {toml_string(str(layout.state_dir(role)))}",
            f"internal_listener = {toml_string(str(layout.internal_socket(role)))}",
        ]
        if role in PUBLIC_ROLES:
            lines.append(
                f"public_listener = {toml_string(f'127.0.0.1:{PUBLIC_PORTS[role]}')}"
            )
        lines.extend(
            [
                "",
                "[auth]",
                f"operator_credential = {{ file = {toml_string(str(layout.token(role)))} }}",
                "secure_cookie = false",
            ]
        )
        if role == "specs":
            lines.extend(
                [
                    "",
                    "[specs]",
                    f"archive_dir = {toml_string(str(layout.state_dir(role) / 'archive'))}",
                    f"catalog_path = {toml_string(str(layout.state_dir(role) / 'catalog.json'))}",
                ]
            )
        elif role == "scas":
            lines.extend(
                [
                    "",
                    "[scas]",
                    f"database_path = {toml_string(str(layout.state_dir(role) / 'scas.db'))}",
                    f"archive_dir = {toml_string(str(layout.state_dir(role) / 'archive'))}",
                    f"reports_dir = {toml_string(str(layout.state_dir(role) / 'reports'))}",
                ]
            )
        elif role == "stats":
            lines.extend(
                [
                    "",
                    "[stats]",
                    f"snapshots_dir = {toml_string(str(layout.state_dir(role) / 'snapshots'))}",
                    f"database_path = {toml_string(str(layout.state_dir(role) / '3gpp.sqlite'))}",
                    f"artifacts_dir = {toml_string(str(layout.state_dir(role) / 'artifacts'))}",
                ]
            )
        elif role == "sa3":
            lines.extend(
                [
                    "",
                    "[sa3]",
                    f"workbooks_dir = {toml_string(str(layout.state_dir(role) / 'workbooks'))}",
                    f"downloads_dir = {toml_string(str(layout.state_dir(role) / 'downloads'))}",
                ]
            )
        elif role == "meetings-supervisor":
            base = layout.state_dir(role)
            lines.extend(
                [
                    "",
                    "[meetings]",
                    f"sessions_dir = {toml_string(str(base / 'sessions'))}",
                    f"mail_store_dir = {toml_string(str(base / 'mail'))}",
                    f"registry_path = {toml_string(str(base / 'registry.sqlite'))}",
                    f"trash_dir = {toml_string(str(base / 'trash'))}",
                    f"logs_dir = {toml_string(str(base / 'logs'))}",
                    f"locks_dir = {toml_string(str(base / 'locks'))}",
                ]
            )
        elif role == "hub":
            lines.extend(["", "[hub.peers]"])
            for peer in ["specs", "scas", "stats", "sa3", "meetings-supervisor"]:
                peer_name = "supervisor" if peer == "meetings-supervisor" else peer
                lines.append(
                    f"{peer_name} = {toml_string(str(layout.internal_socket(peer)))}"
                )
            for app in APP_DEFINITIONS:
                lines.extend(
                    [
                        "",
                        "[[hub.apps]]",
                        f"name = {toml_string(app['name'])}",
                        f"url = {toml_string(app['url'])}",
                        f"description = {toml_string(app['description'])}",
                        f"category = {toml_string(app['category'])}",
                    ]
                )
                if app.get("health_url"):
                    lines.append(f"health_url = {toml_string(app['health_url'])}")
                if app.get("status_url"):
                    lines.append(f"status_url = {toml_string(app['status_url'])}")
        config_path = layout.config(role)
        config_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
        os.chmod(config_path, 0o640)

    save_json(
        layout.reports / "config-permissions.json",
        {
            "root": oct(stat.S_IMODE(layout.root.stat().st_mode)),
            "state_dirs": {
                role: oct(stat.S_IMODE(layout.state_dir(role).stat().st_mode))
                for role in ROLES
            },
            "configs": {
                role: oct(stat.S_IMODE(layout.config(role).stat().st_mode))
                for role in ROLES
            },
            "tokens": {
                role: oct(stat.S_IMODE(layout.token(role).stat().st_mode))
                for role in ROLES
            },
        },
    )


APP_DEFINITIONS = [
    {
        "name": "Specs",
        "url": f"http://127.0.0.1:{PUBLIC_PORTS['specs']}",
        "description": "Migrated Specs role",
        "category": "Specifications",
        "health_url": f"http://127.0.0.1:{PUBLIC_PORTS['specs']}/healthz",
    },
    {
        "name": "SCAS",
        "url": f"http://127.0.0.1:{PUBLIC_PORTS['scas']}",
        "description": "Migrated SCAS role",
        "category": "SCAS",
        "health_url": f"http://127.0.0.1:{PUBLIC_PORTS['scas']}/healthz",
    },
    {
        "name": "SA3",
        "url": f"http://127.0.0.1:{PUBLIC_PORTS['sa3']}",
        "description": "Migrated SA3 role",
        "category": "Meetings",
        "health_url": f"http://127.0.0.1:{PUBLIC_PORTS['sa3']}/health",
    },
    {
        "name": "Mirko",
        "url": f"http://127.0.0.1:{PUBLIC_PORTS['meetings-supervisor']}",
        "description": "Migrated Mirko sessions",
        "category": "Meetings",
    },
]


def legacy_manifest(layout: Layout) -> dict[str, dict[str, object]]:
    sources = layout.legacy_sources()
    files: dict[str, Path] = {}

    def add_file(path: Path) -> None:
        if path.is_file() and not path.is_symlink():
            files[str(path.relative_to(layout.legacy_root))] = path

    def add_tree(root: Path, include=None) -> None:
        if not root.exists():
            return
        if root.is_file():
            add_file(root)
            return
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = sorted(
                name for name in dirnames if name not in LEGACY_VOLATILE
            )
            current = Path(dirpath)
            for name in sorted(filenames):
                path = current / name
                if include is not None and not include(path):
                    continue
                add_file(path)

    specs = sources["specs"]
    add_tree(specs / "static")
    add_file(specs / "data" / "spec_titles.json")
    add_file(sources["scas_doc"] / "scas.db")
    add_file(sources["scas_doc"] / "update.log")
    add_tree(sources["scas_zips"], lambda path: path.suffix.lower() == ".zip")

    stats = sources["stats"]
    add_file(stats / "meetings.toml")
    add_tree(stats / "cache")
    add_file(stats / "db" / "3gpp.sqlite")
    add_tree(stats / "out")
    add_tree(stats / "config")
    add_tree(stats / "data")
    add_tree(stats / "gpp_stats" / "resolve")
    for entry in sorted(stats.iterdir()):
        if entry.is_file() and entry.suffix.lower() in {".png", ".gif", ".txt"}:
            add_file(entry)

    sa3 = sources["sa3"]
    for entry in sorted(sa3.iterdir()):
        if entry.is_file() and entry.name.startswith("meeting_index_") and entry.name.endswith(
            ".xlsx"
        ):
            add_file(entry)
    add_tree(sa3 / "downloads")

    mirko = sources["mirko"]
    for dirpath, dirnames, filenames in os.walk(mirko):
        dirnames[:] = sorted(dirnames)
        current = Path(dirpath)
        for name in sorted(filenames):
            if name in {"mirko.sqlite-wal", "mirko.sqlite-shm"}:
                continue
            add_file(current / name)

    hub = sources["hub"]
    for state_name in ("state",):
        add_tree(hub / state_name)

    manifest = {}
    for relative, path in sorted(files.items()):
        metadata = path.stat()
        manifest[relative] = {
            "size": metadata.st_size,
            "mtime_ns": metadata.st_mtime_ns,
            "sha256": sha256_file(path),
        }
    return manifest


def write_legacy_manifest(layout: Layout, name: str) -> dict[str, dict[str, object]]:
    manifest = legacy_manifest(layout)
    save_json(layout.reports / name, manifest)
    return manifest


def verify_legacy_manifest(layout: Layout, name: str) -> dict[str, object]:
    expected_path = layout.reports / name
    if not expected_path.is_file():
        fail(f"legacy baseline manifest is missing: {expected_path}")
    expected = load_json(expected_path)
    current = legacy_manifest(layout)
    changed = sorted(
        path
        for path in set(expected) | set(current)
        if expected.get(path) != current.get(path)
    )
    result = {
        "baseline": name,
        "files_checked": len(current),
        "unchanged": not changed,
        "changed": changed,
    }
    save_json(layout.reports / "legacy-verify.json", result)
    if changed:
        fail(f"legacy sources changed during rehearsal: {changed[:10]}")
    return result


def glue_env(layout: Layout, role: str) -> dict[str, str]:
    env = os.environ.copy()
    env["PATH"] = f"{layout.binary.parent}:{env.get('PATH', '')}"
    env["HOME"] = str(layout.state_dir(role))
    for name in (
        "GLUE_OPERATOR_TOKEN",
        "HUB_SMTP_PASSWORD",
        "GPPSTATS_USER",
        "GPPSTATS_PASSWORD",
        "SPEC_DOWNLOADER",
        "SPEC_BUTLER_STATIC",
        "SPEC_BUTLER_CATALOG",
    ):
        env.pop(name, None)
    return env


def migration_args(layout: Layout, role: str, dry_run: bool) -> list[str]:
    sources = layout.legacy_sources()
    config = str(layout.config(role))
    if role == "specs":
        args = ["migrate", "specs", "-c", config, "--source", str(sources["specs"])]
    elif role == "scas":
        args = [
            "migrate",
            "scas",
            "-c",
            config,
            "--source",
            str(sources["scas_doc"]),
            "--archive-dir",
            str(sources["scas_zips"]),
        ]
    elif role == "stats":
        args = ["migrate", "stats", "-c", config, "--source", str(sources["stats"])]
    elif role == "sa3":
        args = ["migrate", "sa3", "-c", config, "--source", str(sources["sa3"])]
    elif role == "meetings-supervisor":
        args = [
            "migrate",
            "meetings",
            "-c",
            config,
            "--source",
            str(sources["mirko"]),
        ]
    elif role == "hub":
        args = ["migrate", "hub", "-c", config, "--source", str(sources["hub"])]
    else:
        fail(f"unknown migration role: {role}")
    args.append("--json")
    if dry_run:
        args.append("--dry-run")
    return args


def run_glue(layout: Layout, role: str, args: list[str]) -> subprocess.CompletedProcess:
    completed = subprocess.run(
        [str(layout.binary), *args],
        env=glue_env(layout, role),
        text=True,
        capture_output=True,
        check=False,
    )
    if completed.returncode != 0:
        fail(
            f"{role} glue {' '.join(args)} failed ({completed.returncode})\n"
            f"stdout:\n{completed.stdout}\nstderr:\n{completed.stderr}"
        )
    return completed


def summarize_report(role: str, report: object) -> object:
    if not isinstance(report, dict):
        return report
    if role == "specs":
        return {
            "archive": report.get("archive"),
            "archive_entries": report.get("archive_entries"),
            "catalog_entries": report.get("catalog_entries"),
            "warnings": report.get("warnings", []),
        }
    if role == "scas":
        return {
            "database": report.get("database"),
            "update_log": report.get("update_log"),
            "archive": report.get("archive"),
            "ais": report.get("ais"),
            "reports": report.get("reports"),
            "warnings": report.get("warnings", []),
        }
    if role == "stats":
        return {
            "snapshots": report.get("snapshots"),
            "database": report.get("database"),
            "workbooks": report.get("workbooks"),
            "resolution": report.get("resolution"),
            "artifacts": report.get("artifacts"),
            "warnings": report.get("warnings", []),
        }
    if role == "sa3":
        return {
            "workbooks": report.get("workbooks"),
            "manifests": report.get("manifests"),
            "downloads": report.get("downloads"),
            "warnings": report.get("warnings", []),
        }
    if role == "meetings-supervisor":
        sessions = []
        for session in report.get("sessions", []):
            sessions.append(
                {
                    "id": session.get("id"),
                    "slug": session.get("slug"),
                    "share_path": session.get("share_path"),
                    "one_time_password": session.get("one_time_password"),
                    "files": session.get("files"),
                    "database": session.get("database"),
                    "mail_sources": session.get("mail_sources"),
                    "warnings": session.get("warnings", []),
                }
            )
        return {"sessions": sessions, "warnings": report.get("warnings", [])}
    if role == "hub":
        return report
    return report


def state_file_count(layout: Layout) -> int:
    count = 0
    for path in layout.state.rglob("*"):
        if path.is_file():
            count += 1
    return count


def cmd_prepare(layout: Layout, _args: argparse.Namespace) -> None:
    validate_roots(layout)
    write_configs(layout)
    write_legacy_manifest(layout, "legacy-before.json")
    print(f"prepared parallel-run root {layout.root}")
    print(f"legacy baseline: {layout.reports / 'legacy-before.json'}")
    print(f"configs: {layout.configs}")


def cmd_dry_run(layout: Layout, _args: argparse.Namespace) -> None:
    before = state_file_count(layout)
    summary = {}
    for role in MIGRATE_ORDER:
        completed = run_glue(layout, role, migration_args(layout, role, dry_run=True))
        report = json.loads(completed.stdout)
        save_json(layout.reports / "dry-run" / f"{role}.json", report)
        write_private(
            layout.reports / "dry-run" / f"{role}.stderr.txt",
            completed.stderr,
            mode=0o640,
        )
        summary[role] = summarize_report(role, report)
    after = state_file_count(layout)
    if before != after:
        fail(f"dry-run wrote {after - before} target state file(s)")
    save_json(layout.reports / "dry-run" / "summary.json", summary)
    print(json.dumps(summary, indent=2, sort_keys=True))
    print("dry-run wrote no target state files")


def cmd_migrate(layout: Layout, _args: argparse.Namespace) -> None:
    summary = {}
    for role in MIGRATE_ORDER:
        completed = run_glue(layout, role, migration_args(layout, role, dry_run=False))
        report = json.loads(completed.stdout)
        if role == "meetings-supervisor":
            credentials = []
            for session in report.get("sessions", []):
                password = session.get("one_time_password")
                if password:
                    credentials.append(
                        {
                            "id": session.get("id"),
                            "slug": session.get("slug"),
                            "share_path": session.get("share_path"),
                            "one_time_password": password,
                        }
                    )
                    session["one_time_password"] = None
            save_json(
                layout.secrets / "mirko-credentials.json",
                {"sessions": credentials},
                mode=0o600,
            )
        save_json(layout.reports / "migrate" / f"{role}.json", report)
        write_private(
            layout.reports / "migrate" / f"{role}.stderr.txt",
            completed.stderr,
            mode=0o640,
        )
        summary[role] = summarize_report(role, report)
    save_json(layout.reports / "migrate" / "summary.json", summary)
    print(json.dumps(summary, indent=2, sort_keys=True))
    print(f"Mirko credentials saved separately in {layout.secrets / 'mirko-credentials.json'}")


def raw_unix_request(
    socket_path: Path,
    method: str,
    path: str,
    body: bytes | None = None,
    headers: dict[str, str] | None = None,
) -> tuple[int, dict[str, str], bytes]:
    if not socket_path.exists():
        raise OSError(f"Unix socket missing: {socket_path}")
    payload = body or b""
    lines = [
        f"{method} {path} HTTP/1.1",
        "Host: localhost",
        "Connection: close",
    ]
    for name, value in (headers or {}).items():
        lines.append(f"{name}: {value}")
    if payload or method != "GET":
        lines.append(f"Content-Length: {len(payload)}")
    request = ("\r\n".join(lines) + "\r\n\r\n").encode() + payload
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
        conn.settimeout(15)
        conn.connect(str(socket_path))
        conn.sendall(request)
        chunks = []
        while True:
            try:
                chunk = conn.recv(65536)
            except socket.timeout:
                break
            if not chunk:
                break
            chunks.append(chunk)
    raw = b"".join(chunks)
    head, sep, body_bytes = raw.partition(b"\r\n\r\n")
    if not sep:
        raise OSError(f"malformed HTTP response from {socket_path}")
    head_lines = head.decode("latin-1").split("\r\n")
    status = int(head_lines[0].split()[1])
    response_headers: dict[str, str] = {}
    for line in head_lines[1:]:
        if ":" in line:
            name, value = line.split(":", 1)
            response_headers[name.strip().lower()] = value.strip()
    if response_headers.get("transfer-encoding", "").lower() == "chunked":
        body_bytes = decode_chunked(body_bytes)
    elif "content-length" in response_headers:
        body_bytes = body_bytes[: int(response_headers["content-length"])]
    return status, response_headers, body_bytes


def decode_chunked(data: bytes) -> bytes:
    out = b""
    cursor = 0
    while True:
        line_end = data.find(b"\r\n", cursor)
        if line_end < 0:
            return out
        size = int(data[cursor:line_end].split(b";", 1)[0].strip(), 16)
        cursor = line_end + 2
        if size == 0:
            return out
        out += data[cursor : cursor + size]
        cursor += size + 2


def tcp_request(
    port: int,
    method: str,
    path: str,
    body: bytes | None = None,
    headers: dict[str, str] | None = None,
) -> tuple[int, dict[str, str], bytes]:
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    try:
        connection.request(method, path, body=body, headers=headers or {})
        response = connection.getresponse()
        data = response.read()
        return response.status, dict(response.getheaders()), data
    finally:
        connection.close()


def unix_get_json(layout: Layout, role: str, path: str) -> tuple[int, object]:
    status, _, body = raw_unix_request(layout.internal_socket(role), "GET", path)
    return status, json.loads(body) if body else None


def http_json(port: int, path: str) -> tuple[int, object]:
    status, _, body = tcp_request(port, "GET", path)
    return status, json.loads(body) if body else None


def check_health(layout: Layout, role: str) -> dict[str, object]:
    deadline = time.time() + 20
    last_error = None
    while time.time() < deadline:
        try:
            status, _, body = raw_unix_request(
                layout.internal_socket(role), "GET", "/internal/v1/health"
            )
            if status == 200:
                payload = json.loads(body)
                if payload.get("role") == role:
                    return payload
                last_error = f"role mismatch: {payload.get('role')}"
            else:
                last_error = f"HTTP {status}"
        except Exception as error:  # noqa: BLE001 - readiness retry
            last_error = str(error)
        time.sleep(0.1)
    fail(f"role {role} did not become healthy: {last_error}")


def cmd_start(layout: Layout, _args: argparse.Namespace) -> None:
    running = [
        role for role in ROLES if layout.pid_file(role).is_file()
    ]
    if running:
        fail(f"pid files already exist for roles: {running}")
    started = {}
    for role in MIGRATE_ORDER:
        log = layout.log_file(role).open("ab")
        process = subprocess.Popen(
            [
                str(layout.binary),
                "serve",
                "--role",
                role,
                "-c",
                str(layout.config(role)),
            ],
            cwd=layout.state_dir(role),
            env=glue_env(layout, role),
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        log.close()
        layout.pid_file(role).write_text(f"{process.pid}\n", encoding="utf-8")
        os.chmod(layout.pid_file(role), 0o600)
        started[role] = process
    for role in MIGRATE_ORDER:
        health = check_health(layout, role)
        print(f"{role}: {health.get('status')}")
    # Give the supervisor time to spawn/health-check the imported session.
    time.sleep(0.5)
    save_json(
        layout.reports / "started.json",
        {
            role: {
                "pid": int(layout.pid_file(role).read_text().strip()),
                "public_port": PUBLIC_PORTS.get(role),
                "internal_socket": str(layout.internal_socket(role)),
            }
            for role in MIGRATE_ORDER
        },
    )


def sqlite_scalar(path: Path, query: str) -> int:
    if not path.is_file():
        return 0
    connection = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    try:
        row = connection.execute(query).fetchone()
        return int(row[0]) if row and row[0] is not None else 0
    finally:
        connection.close()


def sqlite_rows(path: Path, query: str) -> list[tuple]:
    connection = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    try:
        return connection.execute(query).fetchall()
    finally:
        connection.close()


def read_pids(layout: Layout) -> dict[str, int]:
    pids = {}
    for role in ROLES:
        path = layout.pid_file(role)
        if path.is_file():
            try:
                pids[role] = int(path.read_text().strip())
            except ValueError:
                pass
    return pids


def collect_descendants(pids: list[int]) -> set[int]:
    children: dict[int, list[int]] = {}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            stat_text = (entry / "stat").read_text()
            ppid = int(stat_text.rsplit(")", 1)[1].split()[1])
            children.setdefault(ppid, []).append(int(entry.name))
        except (OSError, ValueError, IndexError):
            continue
    result = set(pids)
    stack = list(pids)
    while stack:
        current = stack.pop()
        for child in children.get(current, []):
            if child not in result:
                result.add(child)
                stack.append(child)
    return result


def stop_layout(layout: Layout) -> dict[str, object]:
    pids = read_pids(layout)
    all_pids = collect_descendants(list(pids.values()))
    for pid in sorted(all_pids, reverse=True):
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
    deadline = time.time() + 20
    surviving = set(all_pids)
    while time.time() < deadline and surviving:
        for pid in list(surviving):
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                surviving.discard(pid)
            except PermissionError:
                pass
        if surviving:
            time.sleep(0.1)
    for pid in sorted(surviving):
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    for role in ROLES:
        path = layout.pid_file(role)
        if path.exists():
            path.unlink()
    return {
        "stopped_pids": sorted(all_pids),
        "forced_killed_pids": sorted(surviving),
        "still_alive": sorted(p for p in all_pids if Path(f"/proc/{p}").exists()),
    }


def cmd_stop(layout: Layout, _args: argparse.Namespace) -> None:
    result = stop_layout(layout)
    save_json(layout.reports / "stop.json", result)
    print(json.dumps(result, indent=2, sort_keys=True))


def record_check(checks: list[dict[str, object]], name: str, fn) -> None:
    try:
        detail = fn()
        checks.append({"name": name, "ok": True, "detail": detail})
        print(f"ok   {name}: {detail}")
    except Exception as error:  # noqa: BLE001 - collected into report
        checks.append({"name": name, "ok": False, "detail": str(error)})
        print(f"FAIL {name}: {error}")


def cmd_smoke(layout: Layout, _args: argparse.Namespace) -> None:
    checks: list[dict[str, object]] = []
    sources = layout.legacy_sources()

    def expect_ok(status: int, context: str) -> None:
        if status != 200:
            fail(f"{context}: HTTP {status}")

    for role in MIGRATE_ORDER:
        record_check(
            checks,
            f"{role}.internal_health",
            lambda role=role: check_health(layout, role),  # type: ignore[misc]
        )

    def specs_status() -> object:
        status, payload = http_json(PUBLIC_PORTS["specs"], "/api/status")
        expect_ok(status, "specs /api/status")
        assert isinstance(payload, dict)
        return payload.get("data", {}).get("counts", payload)

    record_check(checks, "specs.public_status", specs_status)

    def specs_search() -> object:
        status, payload = http_json(PUBLIC_PORTS["specs"], "/api/search?q=33.511")
        expect_ok(status, "specs search")
        return {"total": payload.get("total") if isinstance(payload, dict) else payload}

    record_check(checks, "specs.search_33_511", specs_search)

    def specs_counts() -> object:
        legacy_catalog = load_json(sources["specs"] / "data" / "spec_titles.json")
        target_catalog = load_json(layout.state_dir("specs") / "catalog.json")
        legacy_count = len(legacy_catalog.get("specs", {}))
        target_count = len(target_catalog.get("specs", {}))
        if legacy_count != target_count:
            fail(f"catalog entries differ: legacy={legacy_count} target={target_count}")
        return {"catalog_entries": target_count}

    record_check(checks, "specs.catalog_count_matches_legacy", specs_counts)

    def scas_counts() -> object:
        legacy_db = sources["scas_doc"] / "scas.db"
        legacy = {
            "docs": sqlite_scalar(legacy_db, "SELECT count(*) FROM doc"),
            "tests": sqlite_scalar(legacy_db, "SELECT count(*) FROM test"),
            "links": sqlite_scalar(legacy_db, "SELECT count(*) FROM test_to_doc"),
        }
        status, payload = http_json(PUBLIC_PORTS["scas"], "/api/status")
        expect_ok(status, "scas /api/status")
        counts = payload.get("data", {}).get("counts", {})
        target = {
            "docs": counts.get("documents"),
            "tests": counts.get("tests"),
            "links": counts.get("links"),
        }
        if legacy != target:
            fail(f"SCAS counts differ: legacy={legacy} target={target}")
        return target

    record_check(checks, "scas.counts_match_legacy", scas_counts)

    def scas_search() -> object:
        legacy_db = sources["scas_doc"] / "scas.db"
        term = sqlite_rows(legacy_db, "SELECT test_name FROM test WHERE test_name IS NOT NULL AND test_name != '' LIMIT 1")[0][0]
        word = re.split(r"[^A-Za-z0-9]+", str(term))[0] or "test"
        status, _, body = tcp_request(
            PUBLIC_PORTS["scas"], "GET", f"/search?q={word}"
        )
        expect_ok(status, "scas /search")
        if len(body) == 0:
            fail("empty SCAS search page")
        return {"term": word, "bytes": len(body)}

    record_check(checks, "scas.search_and_updates", scas_search)

    def scas_updates() -> object:
        status, _, body = tcp_request(PUBLIC_PORTS["scas"], "GET", "/updates")
        expect_ok(status, "scas /updates")
        text = body.decode("utf-8", "replace")
        if "update" not in text.lower():
            fail("updates page missing update content")
        return {"bytes": len(body)}

    record_check(checks, "scas.updates_page", scas_updates)

    def stats_counts() -> object:
        legacy_db = sources["stats"] / "db" / "3gpp.sqlite"
        legacy = {
            "meetings": sqlite_scalar(legacy_db, "SELECT count(*) FROM meeting"),
            "persons": sqlite_scalar(legacy_db, "SELECT count(*) FROM person"),
            "orgs": sqlite_scalar(legacy_db, "SELECT count(*) FROM org"),
            "attendance": sqlite_scalar(legacy_db, "SELECT count(*) FROM attendance"),
        }
        status, payload = unix_get_json(layout, "stats", "/internal/v1/stats/status")
        expect_ok(status, "stats status")
        counts = payload["data"]["counts"]
        target = {
            key: counts.get(key)
            for key in ("meetings", "persons", "orgs", "attendance")
        }
        if legacy != target:
            fail(f"Stats counts differ: legacy={legacy} target={target}")
        if not payload["health"]["ok"]:
            fail(f"Stats health not ok: {payload['health']}")
        return target

    record_check(checks, "stats.counts_match_legacy", stats_counts)

    def stats_runs() -> object:
        status, payload = unix_get_json(layout, "stats", "/internal/v1/stats/runs?limit=10")
        expect_ok(status, "stats runs")
        runs = payload.get("runs", []) if isinstance(payload, dict) else payload
        if not runs:
            fail("no imported Stats runs found")
        run_id = runs[0]["run_id"]
        status, manifest = unix_get_json(
            layout, "stats", f"/internal/v1/stats/runs/{run_id}"
        )
        expect_ok(status, "stats run manifest")
        artifact_count = len(manifest.get("artifacts", [])) if isinstance(manifest, dict) else 0
        return {
            "run_id": run_id,
            "recipe": manifest.get("recipe"),
            "artifacts": artifact_count,
        }

    record_check(checks, "stats.imported_run_visible", stats_runs)

    def sa3_status() -> object:
        legacy_count = len(list(sources["sa3"].glob("meeting_index_*.xlsx")))
        status, payload = unix_get_json(layout, "sa3", "/internal/v1/sa3/status")
        expect_ok(status, "sa3 internal status")
        target = payload["data"]["counts"]["indexes"]
        if legacy_count != target:
            fail(f"SA3 workbook count differs: legacy={legacy_count} target={target}")
        status, legacy_payload = http_json(PUBLIC_PORTS["sa3"], "/api/status")
        expect_ok(status, "sa3 legacy /api/status")
        return {
            "indexes": target,
            "manifests": payload["data"]["counts"].get("manifests"),
            "legacy_status_keys": sorted(legacy_payload.keys()),
        }

    record_check(checks, "sa3.cached_indexes_match_legacy", sa3_status)

    def sa3_search() -> object:
        meeting = sorted(p.name.removeprefix("meeting_index_").removesuffix(".xlsx") for p in sources["sa3"].glob("meeting_index_*.xlsx"))[0]
        status, payload = unix_get_json(
            layout,
            "sa3",
            f"/internal/v1/sa3/search?q=a&meeting={meeting}&limit=5",
        )
        expect_ok(status, "sa3 search")
        return {"meeting": meeting, "total_matches": payload.get("total_matches")}

    record_check(checks, "sa3.cached_index_search", sa3_search)

    def mirko_session() -> object:
        status, payload = unix_get_json(
            layout, "meetings-supervisor", "/internal/v1/meetings/sessions"
        )
        expect_ok(status, "meetings sessions")
        sessions = payload.get("sessions", []) if isinstance(payload, dict) else payload
        ids = [session.get("id") for session in sessions]
        if "SA3-130" not in ids:
            fail(f"migrated session SA3-130 missing from registry: {ids}")
        status, session_status = unix_get_json(
            layout,
            "meetings-supervisor",
            "/internal/v1/meetings/sessions/SA3-130/status",
        )
        expect_ok(status, "SA3-130 status")
        health = session_status.get("health", {})
        if not health.get("ok"):
            fail(f"session health not ok: {session_status}")
        counts = session_status.get("counts", {})
        legacy_folder = sources["mirko"] / "SA3-130"
        legacy_db = legacy_folder / "mirko.sqlite"
        legacy_notes = sqlite_scalar(legacy_db, "SELECT count(*) FROM note")
        target_db = layout.state_dir("meetings-supervisor") / "sessions" / "SA3-130" / "mirko.sqlite"
        target_notes = sqlite_scalar(target_db, "SELECT count(*) FROM note")
        if legacy_notes != target_notes:
            fail(f"Mirko note count differs: legacy={legacy_notes} target={target_notes}")
        return {
            "sessions": ids,
            "session_state": session_status.get("session", {}).get("state"),
            "session_health": health,
            "counts": counts,
            "notes": target_notes,
        }

    record_check(checks, "mirko.migrated_session_healthy", mirko_session)

    def mirko_gateway() -> object:
        status, _, body = tcp_request(
            PUBLIC_PORTS["meetings-supervisor"], "GET", "/sa3-130/"
        )
        if status not in (200, 303, 307):
            fail(f"gateway /sa3-130/ HTTP {status}")
        return {"status": status, "bytes": len(body)}

    record_check(checks, "mirko.gateway_route", mirko_gateway)

    def hub_pages() -> object:
        public_paths = [
            "/",
            "/health",
            "/health/data",
            "/activity",
            "/activity/export.json",
            "/api/v1/events",
            "/analytics",
            "/ais-report",
            "/api/status",
        ]
        operator_paths = ["/meetings", "/mail"]
        results = {}
        for path in public_paths:
            status, _, body = tcp_request(PUBLIC_PORTS["hub"], "GET", path)
            if status != 200:
                fail(f"Hub {path} HTTP {status}")
            results[path] = {"status": status, "bytes": len(body)}
        for path in operator_paths:
            status, _, body = tcp_request(PUBLIC_PORTS["hub"], "GET", path)
            if status not in (200, 303):
                fail(f"Hub {path} HTTP {status}")
            results[path] = {"status": status, "bytes": len(body)}
        return results

    record_check(checks, "hub.pages_and_exports", hub_pages)

    def hub_health_peers() -> object:
        status, payload = http_json(PUBLIC_PORTS["hub"], "/health/data")
        expect_ok(status, "hub /health/data")
        health = payload.get("health", {}) if isinstance(payload, dict) else {}
        services = health.get("services", [])
        down = [
            service.get("name")
            for service in services
            if service.get("ok") is False
        ]
        warnings = health.get("warnings", [])
        if down:
            fail(f"Hub health probes reported failures: {down}")
        return {
            "services": [
                {
                    "name": service.get("name"),
                    "ok": service.get("ok"),
                    "status_code": service.get("status_code"),
                }
                for service in services
            ],
            "warnings": warnings,
        }

    record_check(checks, "hub.health_peer_manifest", hub_health_peers)

    def target_sqlite_integrity() -> object:
        databases = [
            layout.state_dir("scas") / "scas.db",
            layout.state_dir("stats") / "3gpp.sqlite",
            layout.state_dir("meetings-supervisor") / "registry.sqlite",
            layout.state_dir("meetings-supervisor")
            / "sessions"
            / "SA3-130"
            / "mirko.sqlite",
        ]
        results = {}
        for path in databases:
            connection = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
            try:
                result = connection.execute("PRAGMA integrity_check").fetchone()[0]
            finally:
                connection.close()
            if result != "ok":
                fail(f"integrity_check failed for {path}: {result}")
            results[str(path.relative_to(layout.root))] = result
        return results

    record_check(checks, "target.databases_integrity", target_sqlite_integrity)

    def credentials_separated() -> object:
        credential_path = layout.secrets / "mirko-credentials.json"
        report_path = layout.reports / "migrate" / "meetings-supervisor.json"
        mode = stat.S_IMODE(credential_path.stat().st_mode)
        if mode != 0o600:
            fail(f"Mirko credential file mode is {oct(mode)}, expected 0o600")
        credentials = load_json(credential_path)
        passwords = [
            session["one_time_password"]
            for session in credentials.get("sessions", [])
            if session.get("one_time_password")
        ]
        if not passwords:
            fail("no Mirko one-time password saved in credentials file")
        report_text = report_path.read_text(encoding="utf-8")
        if any(password in report_text for password in passwords):
            fail("Mirko one-time password leaked into migration report")
        return {"sessions": len(passwords), "mode": oct(mode)}

    record_check(checks, "migration.credentials_separated", credentials_separated)

    save_json(
        layout.reports / "smoke.json",
        {"ok": all(check["ok"] for check in checks), "checks": checks},
    )
    failed = [check["name"] for check in checks if not check["ok"]]
    if failed:
        fail(f"smoke checks failed: {failed}")


def read_proc_status(pid: int) -> dict[str, int]:
    result = {}
    try:
        text = Path(f"/proc/{pid}/status").read_text()
    except OSError as error:
        fail(f"cannot read /proc/{pid}/status: {error}")
    for line in text.splitlines():
        if line.startswith("VmRSS:"):
            result["rss_kib"] = int(line.split()[1])
        elif line.startswith("VmHWM:"):
            result["peak_kib"] = int(line.split()[1])
    return result


def process_cmdline(pid: int) -> str:
    try:
        raw = Path(f"/proc/{pid}/cmdline").read_bytes()
    except OSError:
        return ""
    return " ".join(part.decode("utf-8", "replace") for part in raw.split(b"\0") if part)


def cmd_rss(layout: Layout, _args: argparse.Namespace) -> None:
    pids = read_pids(layout)
    if not pids:
        fail("no running role pid files found; run `start` first")
    time.sleep(0.2)
    report: dict[str, object] = {"roles": {}}
    for role in ROLES:
        pid = pids[role]
        status = read_proc_status(pid)
        entry: dict[str, object] = {
            "pid": pid,
            "rss_mib": round(status.get("rss_kib", 0) / 1024.0, 2),
            "peak_rss_mib": round(status.get("peak_kib", 0) / 1024.0, 2),
            "cmdline": process_cmdline(pid),
        }
        if role == "meetings-supervisor":
            descendants = sorted(collect_descendants([pid]) - {pid})
            children = []
            for child in descendants:
                cmdline = process_cmdline(child)
                if "meeting" not in cmdline:
                    continue
                child_status = read_proc_status(child)
                children.append(
                    {
                        "pid": child,
                        "rss_mib": round(child_status.get("rss_kib", 0) / 1024.0, 2),
                        "peak_rss_mib": round(child_status.get("peak_kib", 0) / 1024.0, 2),
                        "cmdline": cmdline,
                    }
                )
            entry["session_children"] = children
            entry["rss_total_with_sessions_mib"] = round(
                entry["rss_mib"] + sum(child["rss_mib"] for child in children), 2
            )
            entry["peak_total_with_sessions_mib"] = round(
                entry["peak_rss_mib"] + sum(child["peak_rss_mib"] for child in children),
                2,
            )
        report["roles"][role] = entry
    save_json(layout.reports / "rss.json", report)
    print(json.dumps(report, indent=2, sort_keys=True))


def cmd_verify_legacy(layout: Layout, _args: argparse.Namespace) -> None:
    result = verify_legacy_manifest(layout, "legacy-before.json")
    print(json.dumps(result, indent=2, sort_keys=True))


def cmd_rollback(layout: Layout, _args: argparse.Namespace) -> None:
    stopped = stop_layout(layout)
    rollback_root = layout.root / "rolled-back"
    rollback_root.mkdir(parents=True, mode=0o700, exist_ok=True)
    moved = []
    for name in ("state", "runtime"):
        source = layout.root / name
        target = rollback_root / name
        if source.exists():
            if target.exists():
                fail(f"rollback target already exists: {target}")
            shutil.move(str(source), str(target))
            moved.append({"from": str(source), "to": str(target)})
    legacy = verify_legacy_manifest(layout, "legacy-before.json")
    result = {
        "stopped": stopped,
        "moved_aside": moved,
        "legacy_unchanged": legacy["unchanged"],
        "legacy_files_checked": legacy["files_checked"],
        "legacy_rollback_source_intact": True,
    }
    save_json(layout.reports / "rollback.json", result)
    print(json.dumps(result, indent=2, sort_keys=True))


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root",
        required=True,
        type=Path,
        help="New, non-existing parallel-run target root (state/configs/reports).",
    )
    parser.add_argument(
        "--legacy-root",
        default=Path("/home/ben/Workspace"),
        type=Path,
        help="Workspace containing the read-only legacy repositories (default: /home/ben/Workspace).",
    )
    parser.add_argument(
        "--binary",
        default=Path(__file__).resolve().parents[2] / "target" / "release" / "glue",
        type=Path,
        help="Path to the release `glue` binary.",
    )
    subparsers = parser.add_subparsers(dest="command", required=True)
    for name in (
        "prepare",
        "dry-run",
        "migrate",
        "start",
        "smoke",
        "rss",
        "stop",
        "verify-legacy",
        "rollback",
    ):
        subparsers.add_parser(name)
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    layout = Layout(args.root, args.legacy_root, args.binary)
    commands = {
        "prepare": cmd_prepare,
        "dry-run": cmd_dry_run,
        "migrate": cmd_migrate,
        "start": cmd_start,
        "smoke": cmd_smoke,
        "rss": cmd_rss,
        "stop": cmd_stop,
        "verify-legacy": cmd_verify_legacy,
        "rollback": cmd_rollback,
    }
    try:
        commands[args.command](layout, args)
    except RehearsalError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
