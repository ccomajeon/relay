"""Weekly subscription windows from Codex or locally observed Claude account usage."""
import functools
import gzip
import hashlib
import json
import math
import os
import re
import select
import shutil
import struct
import subprocess
import threading
import time
from datetime import datetime
from email.utils import parsedate_to_datetime
from pathlib import Path

HOME = Path.home()
CLAUDE_APP = HOME / "Library/Application Support/Claude"
CLAUDE_CONFIG = Path(os.environ.get("CLAUDE_CONFIG_DIR", HOME / ".claude"))
_guard = threading.Lock()
_codex = None
_next_check = 0


def window(used, observed, reset, source):
    if isinstance(used, bool) or not isinstance(used, (int, float)) or not 0 <= used <= 100:
        return None
    if not isinstance(observed, (int, float)) or not math.isfinite(observed) or observed <= 0:
        return None
    return dict(used=used, observed=observed, reset=reset, source=source)


def binary(name, locations):
    return shutil.which(name) or next((str(p) for p in locations if os.access(p, os.X_OK)), None)


def read_codex():
    exe = binary("codex", [HOME / ".local/bin/codex", Path("/Applications/Codex.app/Contents/Resources/codex")])
    if not exe:
        return None
    proc = subprocess.Popen([exe, "app-server", "--listen", "stdio://"], stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, bufsize=0)
    def send(data):
        proc.stdin.write(json.dumps(data).encode() + b"\n")
    try:
        send(dict(id=1, method="initialize", params=dict(clientInfo=dict(name="relay", title="Relay", version="1"))))
        stop = time.monotonic() + 12
        while time.monotonic() < stop:
            if not select.select([proc.stdout], [], [], max(0, stop - time.monotonic()))[0]:
                break
            line = proc.stdout.readline()
            if not line:
                break
            reply = json.loads(line)
            if reply.get("id") == 1 and "result" in reply:
                send(dict(method="initialized"))
                send(dict(id=2, method="account/rateLimits/read", params={}))
            if reply.get("id") == 2:
                result = reply.get("result") or {}
                bucket = (result.get("rateLimitsByLimitId") or {}).get("codex") or result.get("rateLimits") or {}
                if bucket.get("limitId") not in (None, "codex"):
                    return None
                for period in ("primary", "secondary"):
                    win = bucket.get(period) or {}
                    if win.get("windowDurationMins") == 7 * 24 * 60:
                        return window(win.get("usedPercent"), time.time(), win.get("resetsAt"), "Codex 계정")
                return None
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        proc.stdin.close()
        proc.stdout.close()


def refresh_codex():
    global _codex
    try:
        value = read_codex()
        with _guard:
            _codex = value
    except (OSError, ValueError, subprocess.SubprocessError):
        pass


@functools.lru_cache(maxsize=12)
def cached_claude_response(path, key, modified):
    # Chromium simple cache stores the response body between the key and first EOF record.
    data = path.read_bytes()
    if len(data) < 48 or struct.unpack_from("<I", data, 12)[0] != len(key) or data[24:24+len(key)] != key:
        return None
    start = 24 + len(key)
    end = data.find(bytes.fromhex("d8410d97456ffaf4"), start)
    if end < start or end-start > 512000:
        return None
    body = data[start:end]
    if body.startswith(bytes.fromhex("28b52ffd")):
        node = binary("node", [Path("/usr/local/bin/node"), Path("/opt/homebrew/bin/node")])
        if not node:
            return None
        unpack = "process.stdout.write(require('node:zlib').zstdDecompressSync(require('node:fs').readFileSync(0),{maxOutputLength:1048576}))"
        body = subprocess.run([node, "-e", unpack], input=body, capture_output=True, check=True, timeout=3).stdout
    elif body.startswith(b"\x1f\x8b"):
        body = gzip.decompress(body)
    record = json.loads(body).get("seven_day") or {}
    date = re.search(rb"(?:^|\x00)date:\s*([^\x00\r\n]+)", data[end:], re.I)
    if not date:
        return None
    observed = parsedate_to_datetime(date[1].decode()).timestamp()
    reset = record.get("resets_at")
    return window(record.get("utilization"), observed,
                  datetime.fromisoformat(reset.replace("Z", "+00:00")).timestamp() if reset else None,
                  "Claude 앱")


def read_claude():
    config = CLAUDE_CONFIG / ".claude.json"
    if not config.exists():
        config = HOME / ".claude.json"
    try:
        org = (json.loads(config.read_text()).get("oauthAccount") or {}).get("organizationUuid")
    except (OSError, ValueError):
        return None
    if not org:
        return None
    records = []
    for suffix in ("", "?via=plan", "?skip_spend=1"):
        key = f"1/0/https://claude.ai/api/organizations/{org}/usage{suffix}".encode()
        name = hashlib.sha1(key).digest()[:8][::-1].hex() + "_0"
        path = CLAUDE_APP / "Cache/Cache_Data" / name
        try:
            record = cached_claude_response(path, key, path.stat().st_mtime_ns)
            if record:
                records.append(record)
        except (OSError, ValueError, TypeError, EOFError, subprocess.SubprocessError):
            pass
    try:
        history = json.loads((CLAUDE_APP / "plan-usage-history.json").read_text())
        for row in history.get("samples", []):
            if row.get("org") == org:
                r = window(row.get("u", {}).get("sd"), row["t"]/1000, None, "Claude 앱 이력")
                if r:
                    records.append(r)
    except (OSError, ValueError, KeyError, TypeError):
        pass
    if not records:
        return None
    latest = max(records, key=lambda v: v["observed"])
    if not latest["reset"]:
        # A later history sample can belong to the same verified seven-day window.
        resets = [v["reset"] for v in records if v["reset"] and v["observed"] <= latest["observed"] < v["reset"]]
        if resets:
            latest = dict(latest, reset=min(resets))
    return latest


def snapshot():
    global _next_check
    with _guard:
        if time.monotonic() >= _next_check:
            _next_check = time.monotonic() + 120
            threading.Thread(target=refresh_codex, daemon=True).start()
        codex = _codex
    return {"Codex": codex, "Claude Code": read_claude()}
