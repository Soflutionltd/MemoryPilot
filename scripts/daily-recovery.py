"""Local macOS launch agent. No secret in the configuration, logs or argv."""
import datetime
import fcntl
import hashlib
import json
import os
from pathlib import Path
import resource
import signal
import subprocess
import sys

HOME = Path.home()
ROOT = HOME / ".MemoryPilot/config/daily-recovery"
CLOUD = HOME / "Library/Mobile Documents/com~apple~CloudDocs/MemoryPilot"
HUB = HOME / ".local/bin/McpHub"
BINARY = ROOT / "MemoryPilot"
STATE = ROOT / "last-verified.json"


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def signed(path, identifier):
    requirement = f'anchor apple generic and identifier "{identifier}" and certificate leaf[subject.OU] = "TB8CC687M3"'
    subprocess.run(["/usr/bin/codesign", "--verify", "--strict", "-R=" + requirement, path],
                   check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def request(hub, method, params, number=None):
    body = {"jsonrpc": "2.0", "method": method, "params": params}
    if number is not None:
        body["id"] = number
    hub.stdin.write((json.dumps(body) + "\n").encode())
    hub.stdin.flush()
    if number is None:
        return
    while True:
        response = json.loads(hub.stdout.readline())
        if response.get("id") == number:
            require("error" not in response, "hub")
            return response["result"]


def vault(hub, tool, args, number):
    response = request(hub, "tools/call", {
        "name": "mcphub_call",
        "arguments": {"server": "localvault", "tool": tool, "arguments": args, "bypass_cache": True},
    }, number)
    require(not response.get("isError"), "vault")
    record = json.loads(response["content"][0]["text"])
    require(record.get("ok") is True, "vault")
    return record


def recovery_key(hub, config):
    request(hub, "initialize", {"protocolVersion": "2025-03-26", "capabilities": {},
                                "clientInfo": {"name": "MemoryPilot recovery", "version": "1"}}, 1)
    request(hub, "notifications/initialized", {})
    items = vault(hub, "search_items", {"query": config["title"]}, 2)["items"]
    require(len(items) == 1, "ambiguous item")
    row = items[0]
    require(all(row[key] == config[key] for key in ("account_id", "vault_id", "id", "title"))
            and row["has_password"] and not row["archived"] and not row["deleted"], "ownership")
    field = vault(hub, "get_field", {"field": "password", "item_id": row["id"]}, 3)
    require(field["item_id"] == row["id"] and field["field"] == "password", "field")
    value = field.pop("value")
    require(len(value) == 64 and value.isascii() and value.isalnum(), "format")
    return hashlib.sha256(value.encode()).digest()


def timeout(*unused):
    raise TimeoutError()


def recover(action, folder, key):
    proc = subprocess.run([BINARY, "--recovery", action, folder], input=key,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=900, check=True)
    reply = json.loads(proc.stdout)
    return {name: reply[name] for name in ("snapshot", "memories", "conversations")}


def backup():
    today = datetime.date.today().isoformat()
    if STATE.exists() and json.loads(STATE.read_text())["date"] == today:
        return
    require(CLOUD.is_dir() and CLOUD.resolve() == CLOUD, "cloud")
    signed(BINARY, "MemoryPilot")
    signed(HUB, "com.soflution.mcphub")
    config = json.loads((ROOT / "reference.json").read_text())
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(90)
    with subprocess.Popen([HUB, "stdio"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL) as hub:
        try:
            key = recovery_key(hub, config)
        finally:
            signal.alarm(0)
            hub.stdin.close()
            try:
                hub.wait(timeout=4)
            except subprocess.TimeoutExpired:
                hub.kill()
    version = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    folder = CLOUD / version
    saved = recover("save", folder, key)
    require(saved == recover("verify", folder, key), "verification")
    status = dict(saved, date=today, version=version)
    pending = STATE.with_suffix(".pending")
    with pending.open("w") as stream:
        json.dump(status, stream)
        stream.flush()
        os.fsync(stream.fileno())
    pending.replace(STATE)


if __name__ == "__main__":
    os.umask(0o077)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    try:
        with (ROOT / "lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            backup()
    except Exception as error:
        print(datetime.datetime.now().isoformat(), "Backup failed", type(error).__name__, file=sys.stderr)
        sys.exit(1)
