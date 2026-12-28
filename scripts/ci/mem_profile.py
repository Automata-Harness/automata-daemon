#!/usr/bin/env python3
# SPDX-License-Identifier: MIT OR Apache-2.0
"""Profile automatad memory growth against a local mock provider.

Starts a fresh workspace, a scripted local SSE provider and automatad, runs
--prompts completed rounds (2 KiB prompt and answer each), and prints JSON with
per-prompt VmRSS/VmHWM samples, anonymous smaps chunks and API payload sizes.
Exits 1 when the final VmRSS exceeds --max-rss-kb.
"""

from __future__ import annotations

import argparse
import http.client
import http.server
import json
import os
import pathlib
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

PROMPT_SIZE = 2048
ANSWER_SIZE = 2048
SMAPS_HEADER = re.compile(r"^[0-9a-f]+-[0-9a-f]+ ")


class Provider(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length)
        try:
            payload = json.loads(body)
        except ValueError:
            payload = {}
        messages = payload.get("messages", []) if isinstance(payload, dict) else []
        is_title = any(
            "You name coding sessions" in str(message.get("content", ""))
            for message in messages
            if isinstance(message, dict)
        )
        content = "Direct topic" if is_title else "A" * ANSWER_SIZE + "\n\nSTOP"
        chunks = (
            {
                "choices": [{"delta": {"content": content}}],
            },
            {
                "choices": [{"delta": {}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 50},
            },
        )
        raw = "data: " + json.dumps(chunks[0]) + "\n\ndata: " + json.dumps(chunks[1])
        raw += "\n\ndata: [DONE]\n\n"
        data = raw.encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def free_port() -> int:
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def status_fields(pid: int) -> dict:
    try:
        text = pathlib.Path(f"/proc/{pid}/status").read_text()
    except OSError:
        return {}
    fields = {}
    for line in text.splitlines():
        if line.startswith(("VmRSS:", "VmHWM:", "VmData:", "Threads:")):
            key, value = line.split(":", 1)
            parts = value.split()
            fields[key] = int(parts[0]) if parts and parts[0].isdigit() else parts[0]
    return fields


def smaps_anonymous(pid: int) -> dict:
    """Count anonymous mappings above 1 MiB and their resident KiB."""
    chunks = 0
    rss_kb = 0
    try:
        lines = pathlib.Path(f"/proc/{pid}/smaps").read_text().splitlines()
    except OSError:
        return {"chunks": None, "rss_kb": None}
    index = 0
    while index < len(lines):
        header = lines[index]
        if not SMAPS_HEADER.match(header):
            index += 1
            continue
        named = len(header.split()) > 5
        size = rss = 0
        index += 1
        while index < len(lines) and not SMAPS_HEADER.match(lines[index]):
            line = lines[index]
            if line.startswith("Size:"):
                size = int(line.split()[1])
            elif line.startswith("Rss:"):
                rss = int(line.split()[1])
            index += 1
        if not named and size >= 1024:
            chunks += 1
            rss_kb += rss
    return {"chunks": chunks, "rss_kb": rss_kb}


def request(port: int, method: str, path: str, body=None):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=120)
    headers = {"X-Automata-UI": "1"}
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    conn.request(method, path, body=data, headers=headers)
    response = conn.getresponse()
    payload = response.read()
    conn.close()
    return response.status, payload


def resolve_python() -> pathlib.Path:
    explicit = os.environ.get("AUTOMATA_PYTHON_PATH")
    if explicit:
        return pathlib.Path(explicit)
    repo = pathlib.Path(__file__).resolve().parents[2]
    for candidate in (
        repo.parent / "automata-base" / "python",
        repo.parent / "base" / "python",
        repo.parent.parent / "components" / "base" / "python",
    ):
        if (candidate / "automata_runtime" / "__init__.py").is_file():
            return candidate
    raise SystemExit("cannot find automata_runtime; set AUTOMATA_PYTHON_PATH")


def run_profile(args, workdir: pathlib.Path, provider_port: int) -> dict:
    ws = workdir / "ws"
    home = workdir / "home"
    state_dir = workdir / "state"
    for directory in (ws / ".automata", home / ".automata", state_dir):
        directory.mkdir(parents=True, exist_ok=True)
    (home / ".automata" / "config.toml").write_text(
        f"""schema_version = 1
[providers.catalog.local-fixture]
kind = "local"
base_url = "http://127.0.0.1:{provider_port}/v1"
default_model = "fixture-model"
[routing]
approved = ["local-fixture"]
[routing.roles]
implementation = ["fixture-model"]
[routing.models.fixture-model]
provider = "local-fixture"
model = "fixture-model"
context = 1048576
cost = "low"
languages = ["python"]
vision = false
max_size = 4
"""
    )
    (ws / ".automata" / "config.toml").write_text(
        'version = "1.0"\n\n[permissions]\nmode = "allow"\n'
    )
    port = free_port()
    env = os.environ.copy()
    env.update(
        {
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home),
            "AUTOMATA_STATE_DIR": str(state_dir),
            "AUTOMATA_PYTHON_PATH": str(resolve_python()),
        }
    )
    if args.malloc_arena_max is not None:
        env["MALLOC_ARENA_MAX"] = str(args.malloc_arena_max)
    log_path = workdir / "daemon.log"
    log = log_path.open("w")
    daemon = subprocess.Popen(
        [
            str(args.binary),
            "serve",
            "--root",
            str(ws),
            "--socket",
            str(ws / "automata.sock"),
            "--web-port",
            str(port),
            "--headless",
        ],
        cwd=ws,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    started = time.time()
    while time.time() - started < 30:
        if daemon.poll() is not None:
            break
        try:
            status, _ = request(port, "GET", "/api/health")
            if status == 200:
                break
        except OSError:
            time.sleep(0.05)
    else:
        daemon.kill()
        log.close()
        raise SystemExit(f"daemon did not start: {log_path.read_text()[-1500:]}")
    pid = daemon.pid
    samples = [{"prompt": 0, **status_fields(pid)}]
    aborted = None
    for index in range(1, args.prompts + 1):
        text = f"prompt {index} " + "P" * PROMPT_SIZE
        while True:
            status, payload = request(
                port, "POST", "/api/action", {"type": "submit", "text": text}
            )
            if status == 200:
                break
            if status == 429:
                time.sleep(11)
                continue
            raise SystemExit(f"submit {index} failed: {status} {payload[:300]!r}")
        deadline = time.time() + 120
        while time.time() < deadline:
            hstatus, hpayload = request(port, "GET", "/api/health")
            if hstatus == 200 and not json.loads(hpayload)["daemon"]["busy"]:
                break
            time.sleep(0.05)
        else:
            raise SystemExit(f"prompt {index} did not complete")
        if index % 10 == 0 or index == args.prompts:
            sample = {"prompt": index, **status_fields(pid)}
            samples.append(sample)
            print(json.dumps({"progress": sample}), file=sys.stderr, flush=True)
        if args.max_rss_kb and status_fields(pid).get("VmRSS", 0) > args.max_rss_kb:
            aborted = index
            break
    elapsed = round(time.time() - started, 2)
    state_status, state_payload = request(port, "GET", "/api/state")
    tui_status, tui_payload = request(port, "GET", "/api/tui/state")
    result = {
        "binary": str(args.binary),
        "prompts": args.prompts,
        "aborted_prompt": aborted,
        "elapsed_s": elapsed,
        "malloc_arena_max": args.malloc_arena_max,
        "samples": samples,
        "final": status_fields(pid),
        "smaps": smaps_anonymous(pid),
        "api_state_bytes": len(state_payload) if state_status == 200 else None,
        "api_tui_state_bytes": len(tui_payload) if tui_status == 200 else None,
        "workdir": str(workdir),
    }
    daemon.send_signal(signal.SIGTERM)
    try:
        daemon.wait(timeout=10)
    except subprocess.TimeoutExpired:
        daemon.kill()
    log.close()
    return result


def main() -> int:
    repo = pathlib.Path(__file__).resolve().parents[2]
    parser = argparse.ArgumentParser()
    parser.add_argument("--prompts", type=int, default=110)
    parser.add_argument(
        "--binary", type=pathlib.Path, default=repo / "target" / "release" / "automatad"
    )
    parser.add_argument("--max-rss-kb", type=int, default=0)
    parser.add_argument("--malloc-arena-max", type=int)
    parser.add_argument("--keep", action="store_true")
    parser.add_argument("--workdir", type=pathlib.Path)
    args = parser.parse_args()
    args.binary = args.binary.resolve()
    if not args.binary.is_file():
        print(f"missing binary {args.binary}", file=sys.stderr)
        return 2
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    provider_port = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()
    workdir = args.workdir or pathlib.Path(
        tempfile.mkdtemp(prefix="automata-mem-profile-")
    )
    if args.workdir and args.workdir.exists():
        shutil.rmtree(args.workdir)
    if not workdir.exists():
        workdir.mkdir(parents=True)
    try:
        result = run_profile(args, workdir, provider_port)
    finally:
        server.shutdown()
    print(json.dumps(result, indent=1))
    if not args.keep and not args.workdir:
        shutil.rmtree(workdir, ignore_errors=True)
    if args.max_rss_kb and result["final"].get("VmRSS", 0) > args.max_rss_kb:
        print(
            f"RSS {result['final'].get('VmRSS')} kB exceeds --max-rss-kb {args.max_rss_kb}",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
