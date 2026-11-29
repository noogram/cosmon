# SPDX-License-Identifier: AGPL-3.0-only
"""Issue #212 W8: the two-machine acceptance script, run in its local mode.

``scripts/w8-acceptance.sh`` is what the operator runs with the host on one
machine and client B on another. Its ``local`` mode runs the same sequence on
one machine, with B reaching the adapter only through a loopback relay (the
stand-in for ``ssh -R``). These tests run that mode against binaries built
from this checkout and judge the run by its own evidence files, then remove
one cause (the revocation) to show the script reports the refusal it no
longer sees, and plant each kind of leak to show the evidence scan catches
it.

No compose stack is involved: the adapter, the demo IdP and the clients are
native processes, so these tests carry no ``stack`` marker. Set
``W8_BIN_DIR`` to a directory holding ``cs``, ``cosmon-remote``,
``cosmon-rpp-adapter`` and ``cs-oidc-mock`` to skip the cargo build.
"""
from __future__ import annotations

import json
import os
import shutil
import socket
import subprocess
from pathlib import Path
from typing import Dict, List

import pytest

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "scripts" / "w8-acceptance.sh"

#: Every (step, role) a full local run must leave a verdict for.
EXPECTED_STEPS = {
    ("host-up", "host"),
    ("setup", "A"), ("setup", "B"), ("setup", "C"),
    ("presence", "A"), ("presence", "B"),
    ("third-attach", "C"),
    ("mailbox-send", "A"), ("mailbox-receive", "B"),
    ("checkpoint-publish", "A"), ("checkpoint-read", "B"), ("checkpoint-compare", "A"),
    ("refusal-takeover", "A"), ("unchanged-takeover", "host"),
    ("revoke", "host"), ("after-revoke", "B"), ("unchanged-after-revoke", "host"),
    ("relay", "B"),
    ("restore-check", "host"), ("restore-drill", "host"),
}


@pytest.fixture(scope="module")
def w8_bin_dir() -> Path:
    """The four binaries, from ``W8_BIN_DIR`` or a debug build of this tree.

    Debug, not release: the job already builds two container images and the
    release ``cosmon-remote``, inside a 90-minute limit, and the acceptance
    judges behaviour, not speed.
    """
    pinned = os.environ.get("W8_BIN_DIR")
    if pinned:
        return Path(pinned)
    proc = subprocess.run(
        ["cargo", "build", "--locked", "-p", "cosmon-cli", "-p", "cosmon-remote",
         "-p", "cosmon-rpp-adapter", "-p", "cosmon-oidc-testkit", "--bins"],
        cwd=REPO, capture_output=True, text=True,
    )
    assert proc.returncode == 0, "cargo build of the W8 binaries failed:\n" + proc.stderr[-4000:]
    return REPO / "target" / "debug"


def _free_ports(count: int) -> List[int]:
    sockets = [socket.socket() for _ in range(count)]
    try:
        for s in sockets:
            s.bind(("127.0.0.1", 0))
        return [s.getsockname()[1] for s in sockets]
    finally:
        for s in sockets:
            s.close()


def _run_local(bin_dir: Path, work: Path, **extra: str) -> subprocess.CompletedProcess:
    adapter, idp, relay = _free_ports(3)
    env = dict(os.environ, W8_BIN_DIR=str(bin_dir), W8_ADAPTER_PORT=str(adapter),
               W8_IDP_PORT=str(idp), W8_RELAY_PORT=str(relay), **extra)
    env.pop("W8_EVIDENCE", None)
    return subprocess.run(["bash", str(SCRIPT), "local", str(work)], env=env,
                          capture_output=True, text=True, timeout=600)


def _verdicts(evidence: Path) -> Dict[tuple, str]:
    summary = json.loads((evidence / "summary.json").read_text())
    return {(s["step"], s["role"]): s["verdict"] for s in summary["steps"]}


def test_script_parses():
    assert subprocess.run(["bash", "-n", str(SCRIPT)]).returncode == 0


def test_local_run_passes_and_its_evidence_is_clean(w8_bin_dir, tmp_path):
    work = tmp_path / "w8"
    proc = _run_local(w8_bin_dir, work)
    assert proc.returncode == 0, proc.stdout[-4000:] + proc.stderr[-2000:]
    evidence = work / "evidence"
    verdicts = _verdicts(evidence)
    assert set(verdicts) == EXPECTED_STEPS
    assert set(verdicts.values()) == {"pass"}
    assert "scan: clean" in proc.stdout

    # The verdicts rest on observations, not on exit codes alone.
    receive = json.loads((evidence / "05-mailbox-receive-B.json").read_text())
    inbox = next(o["value"] for o in receive["observed"] if o["label"] == "inbox")
    assert len(inbox["messages"]) == 1, "one admission despite the replay"
    relay = json.loads((evidence / "15-relay-B.json").read_text())
    counts = relay["observed"][0]["value"]
    assert counts["connections_during_A_presence"] == 0 and counts["connections_during_B_presence"] > 0
    drill = json.loads((evidence / "14-restore-drill.json").read_text())
    removed = next(o["value"]["sha256"] for o in drill["observed"] if o["label"] == "removed blob")
    after = next(o["value"] for o in drill["observed"] if o["label"] == "verify")
    assert after["outcome"] == "incomplete"
    assert {e["status"] for c in after["checkpoints"] for e in c["evidence"]
            if e["sha256"] == removed} == {"missing"}

    # restore-check itself, on a damaged copy, fails and names the blob.
    damaged = tmp_path / "damaged"
    shutil.copytree(work / "restored-state", damaged)
    (damaged / "cas" / removed[:2] / removed).unlink()
    out = tmp_path / "damaged-evidence"
    proc = subprocess.run(["bash", str(SCRIPT), "restore-check", str(damaged)],
                          env=dict(os.environ, W8_BIN_DIR=str(w8_bin_dir), W8_EVIDENCE=str(out)),
                          capture_output=True, text=True)
    assert proc.returncode == 1, proc.stdout
    report = json.loads((out / "13-restore-check.json").read_text())
    named = next(c for c in report["checks"] if c["check"] == "references not readable")
    assert f":{removed}:missing" in named["observed"]


def test_without_the_revocation_the_refusal_checks_fail(w8_bin_dir, tmp_path):
    """Remove the cause, not the expectation: B is never revoked."""
    work = tmp_path / "w8-no-revoke"
    proc = _run_local(w8_bin_dir, work, W8_LOCAL_SKIP="host-revoke")
    assert proc.returncode == 1, proc.stdout[-4000:]
    verdicts = _verdicts(work / "evidence")
    failed = {k for k, v in verdicts.items() if v != "pass"}
    assert failed == {("after-revoke", "B"), ("unchanged-after-revoke", "host")}
    after = json.loads((work / "evidence" / "11-after-revoke-B.json").read_text())
    send = next(c for c in after["checks"] if c["check"] == "send after revocation refused")
    assert send["observed"] == "none", "the unrevoked send was admitted, and the script said so"


@pytest.mark.parametrize("leak", ["secret", "jwt", "proof", "home", "hostname", "path", "url"])
def test_scan_catches_each_kind_of_leak(tmp_path, leak):
    evidence = tmp_path / "evidence"
    evidence.mkdir()
    secrets = tmp_path / "secrets"
    # A secret of no recognisable shape: only the secret file can catch it.
    secret = "w8-planted-opaque-secret-7f3a"
    secrets.write_text(secret + "\n")
    # HOME outside the absolute-path rule's roots, so only the HOME rule
    # can catch it. The scan reads the variable; the directory need not exist.
    home = "/w8-scan-test-home"
    env = dict(os.environ, HOME=home)
    clean = {"step": "presence", "observed": [{"attachment": "att-0123456789abcdef"}],
             "label": "machine-A"}
    (evidence / "01-clean.json").write_text(json.dumps(clean))

    def scan() -> int:
        return subprocess.run(["bash", str(SCRIPT), "scan", str(evidence), str(secrets)],
                              env=env, capture_output=True, text=True).returncode

    assert scan() == 0, "the clean file must pass, or the planted leak proves nothing"
    planted = {
        "secret": secret,
        # Shapes with no secret file naming them.
        "jwt": "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ3OCJ9.c2lnbmF0dXJl",  # publish: allow — synthetic unsigned JWT shape, planted to prove the W8 evidence scan refuses it
        "proof": "cap1-" + "0123456789abcdef" * 4,
        "home": home + "/client",
        "hostname": socket.gethostname().split(".")[0],
        "path": "/home/someone/w8/evidence",
        "url": "http://adapter.example:8443",
    }[leak]
    (evidence / "02-leak.json").write_text(json.dumps({"value": f"seen {planted} here"}))
    assert scan() == 1
