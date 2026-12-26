"""Offline end-to-end broker tests. Run python3 tests/a2a.py after cargo build."""

import json
import os
from pathlib import Path
import secrets
import signal
import socket
import subprocess
import tempfile
import time
import unittest
import urllib.error
import urllib.request

BIN = Path(__file__).resolve().parents[1] / "target/debug/ext-models-mcp"


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


class BrokerTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.port = free_port()
        self.base = f"http://127.0.0.1:{self.port}"
        self.env = dict(
            os.environ,
            EXT_MODELS_A2A_DIR=str(self.root),
            EXT_MODELS_HARNESSES_FILE=str(self.root / "commands.json"),
            TEST_A=secrets.token_hex(),
            TEST_B=secrets.token_hex(),
        )
        self.env.pop("EXT_MODELS_CONTROLLER", None)
        (self.root / "worker.py").write_text("""
import sys, time, json
text = sys.stdin.read()
if 'SLOW_TEST' in text:
    time.sleep(25)
if 'ASK_TEST' in text and 'Answer:' not in text:
    print(json.dumps({'ext_models_question':'Branch?'}))
else:
    print('main-ok' if 'main-branch' in text else 'done')
""")
        (self.root / "commands.json").write_text(
            json.dumps([{"id": "fixture", "binary": "python3", "args": ["worker.py"]}])
        )
        self.config = {
            "node": "test",
            "port": self.port,
            "default": "demo",
            "controllers": {
                "a": {"allow": ["demo"], "token_env": "TEST_A"},
                "b": {"allow": ["demo"], "token_env": "TEST_B"},
            },
            "targets": {
                "demo": {"harness": "fixture", "cwd": str(self.root)},
                "other": {"harness": "fixture", "cwd": str(self.root)},
            },
        }
        self.start()
        self.addCleanup(self.stop)

    def start(self):
        (self.root / "config.json").write_text(json.dumps(self.config))
        self.proc = subprocess.Popen(
            [BIN, "a2a", "serve"], env=self.env, stdout=subprocess.PIPE, text=True
        )
        self.assertIn("A2A ready", self.proc.stdout.readline())

    def stop(self):
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGINT)
            self.proc.wait(timeout=10)
        self.proc.stdout.close()

    def cli(self, *args, owner="local", fail=False):
        cmd = [BIN, *[json.dumps(x) if isinstance(x, dict) else x for x in args]]
        reply = subprocess.run(
            cmd,
            env=dict(self.env, EXT_MODELS_CONTROLLER=owner),
            text=True,
            capture_output=True,
            timeout=28,
        )
        if fail:
            self.assertNotEqual(reply.returncode, 0, reply.stdout)
            return reply.stderr
        self.assertEqual(reply.returncode, 0, reply.stderr)
        return json.loads(reply.stdout)

    def wait(self, ident, status, owner="local"):
        deadline = time.monotonic() + 14
        while True:
            view = self.cli("manage", {"call_id": ident, "action": "inspect"}, owner=owner)
            run = view["run"]
            if run["status"] == status:
                return run
            if time.monotonic() > deadline or run["status"] in ("failed", "completed", "canceled"):
                self.fail(view)
            time.sleep(0.15)

    def test_mcp_dispatch_and_reply(self):
        proc = subprocess.Popen(
            [BIN, "mcp"], env=self.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
        )
        self.addCleanup(proc.wait, 5)
        self.addCleanup(proc.stdout.close)
        self.addCleanup(proc.stdin.close)

        def rpc(method, params):
            request = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
            print(json.dumps(request), file=proc.stdin, flush=True)
            response = json.loads(proc.stdout.readline())["result"]
            self.assertFalse(response.get("isError"), response)
            return response

        rpc("initialize", {"clientInfo": {"name": "claude-code"}, "capabilities": {}})
        schema = rpc("tools/list", {})["tools"][0]["inputSchema"]["properties"]
        self.assertIn("binding", schema)
        args = {"binding": "demo", "mode": "plan", "capabilities": "code",
                "prompt": "ASK_TEST"}
        receipt = rpc("tools/call", {"name": "dispatch", "arguments": args})
        ident = receipt["structuredContent"]["call_id"]
        task = self.wait(ident, "input-required")
        reply = {"action": "reply", "call_id": ident, "question_id": task["question_id"],
                 "text": "main-branch"}
        rpc("tools/call", {"name": "dispatch", "arguments": {"manage_run": reply}})
        self.assertEqual(self.wait(ident, "completed")["text"], "main-ok")

    def test_resume_handoff_and_dedup(self):
        data = {
            "binding": "demo",
            "prompt": "ASK_TEST",
            "backup": "b",
            "failover_ms": 300,
            "message_id": "job",
        }
        ident = self.cli("a2a", "dispatch", data)["call_id"]
        self.assertEqual(self.cli("a2a", "dispatch", data)["call_id"], ident)
        self.cli("a2a", "dispatch", dict(data, prompt="changed"), fail=True)
        t = self.wait(ident, "input-required")
        self.assertEqual(t["text"], "Branch?")
        self.stop()
        self.start()
        self.cli("a2a", "disconnect")
        time.sleep(0.9)
        reply = {
            "action": "reply",
            "call_id": ident,
            "text": "main-branch",
            "question_id": t["question_id"],
            "message_id": "answer",
        }
        self.cli("manage", reply, fail=True)
        self.cli("manage", reply, owner="b")
        self.cli("manage", reply, owner="b")
        self.cli("manage", dict(reply, message_id="late"), owner="b", fail=True)
        self.cli("a2a", "connect")
        self.assertEqual(self.wait(ident, "completed")["text"], "main-ok")

    def test_cancel_and_parallel(self):
        receipt = self.cli(
            "a2a", "dispatch", {"targets": [{"binding": "demo"}] * 4, "prompt": "small"}
        )
        self.assertEqual(len(set(t["call_id"] for t in receipt["runs"])), 4)
        for task in receipt["runs"]:
            self.wait(task["call_id"], "completed")
        ident = self.cli("a2a", "dispatch", {"binding": "demo", "prompt": "SLOW_TEST"})["call_id"]
        for _ in range(40):
            if self.wait(ident, "working").get("native_call"):
                break
            time.sleep(0.1)
        self.cli("manage", {"action": "cancel", "call_id": ident})
        self.wait(ident, "canceled")

    def request(self, method, params, modern=True, owner="a", stream=False):
        headers = {
            "Authorization": "Bearer " + self.env["TEST_" + owner.upper()],
            "Content-Type": "application/json",
        }
        if modern:
            headers["A2A-Version"] = "1.0"
        data = json.dumps(
            {"jsonrpc": "2.0", "id": "probe", "method": method, "params": params}
        ).encode()
        with urllib.request.urlopen(
            urllib.request.Request(self.base + "/demo", data, headers), timeout=15
        ) as res:
            if stream:
                return [json.loads(line[5:])["result"] for line in res if line.startswith(b"data:")]
            return json.load(res)

    def test_both_versions_and_ownership(self):
        for modern in (True, False):
            msg = {
                "role": "ROLE_USER" if modern else "user",
                "parts": [{"text": "small"}],
                "messageId": secrets.token_hex(),
            }
            if not modern:
                msg["kind"] = "message"
                msg["parts"][0]["kind"] = "text"
            events = self.request(
                "SendStreamingMessage" if modern else "message/stream",
                {"message": msg},
                modern,
                stream=True,
            )
            task = events[0]["task"] if modern else events[0]
            result = self.request("GetTask" if modern else "tasks/get", {"id": task["id"]}, modern)
            self.assertEqual(result["result"]["status"]["message"]["parts"][0]["text"], "done")
            self.assertIn("error", self.request("CancelTask", {"id": task["id"]}, owner="b"))
        self.cli("a2a", "dispatch", {"binding": "other", "prompt": "test"}, owner="b", fail=True)

    def test_recovery_before_deadline_and_cancel(self):
        self.stop()
        self.config["controllers"]["a"].update(backups=["b"], lease_ms=600)
        self.start()
        ident = self.cli(
            "run",
            "--binding",
            "demo",
            "--wake",
            "manual",
            "--backup",
            "b",
            "--failover-ms",
            "1600",
            "ASK_TEST",
            owner="a",
        )["call_id"]
        task = self.wait(ident, "input-required", owner="a")
        self.cli("a2a", "disconnect", owner="a")
        self.cli("a2a", "connect", owner="a")
        self.cli("manage", {"action": "cancel", "call_id": ident}, owner="a")
        reply = {
            "call_id": ident,
            "action": "reply",
            "text": "main-branch",
            "question_id": task["question_id"],
        }
        self.cli("manage", reply, owner="a", fail=True)
        self.wait(ident, "canceled", owner="a")
        with self.assertRaises(urllib.error.HTTPError) as response:
            urllib.request.urlopen(self.base + "/.well-known/agent-card.json")
        response.exception.close()
        self.assertEqual(response.exception.code, 401)

    def test_desktop_binding(self):
        self.stop()
        executable = self.root / "agentapi"
        destination = self.root / "delivered"
        executable.write_text(f"""#!/bin/sh
printf '%s\\n' "$1" "$2" > "{destination}"
""")
        executable.chmod(0o700)
        self.config["targets"]["desktop"] = {
            "agentapi": str(executable),
            "conversation": "only-a",
            "reporter": "a",
        }
        self.start()
        ident = self.cli("run", "--binding", "desktop", "Query A")["call_id"]
        for _ in range(50):
            if destination.exists():
                break
            time.sleep(0.1)
        self.assertEqual(destination.read_text().splitlines(), ["send-message", "only-a"])
        args = {"call_id": ident, "status": "completed", "text": "answer"}
        self.cli("a2a", "report", args, owner="b", fail=True)
        self.cli("a2a", "report", args, owner="a")
        self.assertEqual(self.wait(ident, "completed")["text"], "answer")

    def test_tls_peer(self):
        self.stop()
        cert, key = self.root / "cert.pem", self.root / "key.pem"
        subprocess.run(
            [
                "openssl",
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-addext",
                "subjectAltName=IP:127.0.0.1",
                "-keyout",
                key,
                "-out",
                cert,
            ],
            stderr=subprocess.DEVNULL,
            check=True,
        )
        self.base = self.base.replace("http:", "https:")
        self.config.update(base_url=self.base, cert=str(cert), key=str(key), remote=True)
        self.start()
        self.peer(str(cert))

    def test_peer(self):
        self.peer(None)

    def peer(self, ca):
        with tempfile.TemporaryDirectory() as second:
            root = Path(second)
            config = {
                "node": "peer",
                "port": free_port(),
                "targets": {
                    "peer": {
                        "card": self.base + "/demo/.well-known/agent-card.json",
                        "token_env": "TEST_A",
                        "ca": ca,
                        "version": "1.0" if ca else "0.3",
                    }
                },
            }
            (root / "config.json").write_text(json.dumps(config))
            self.env["EXT_MODELS_A2A_DIR"] = second
            with subprocess.Popen(
                [BIN, "a2a", "serve"], env=self.env, stdout=subprocess.PIPE, text=True
            ) as peer:
                try:
                    self.assertIn("A2A ready", peer.stdout.readline())
                    ident = self.cli("a2a", "dispatch", {"binding": "peer", "prompt": "ASK_TEST"})[
                        "call_id"
                    ]
                    task = self.wait(ident, "input-required")
                    self.cli(
                        "manage",
                        {
                            "action": "reply",
                            "call_id": ident,
                            "text": "main-branch",
                            "question_id": task["question_id"],
                        },
                    )
                    self.assertEqual(self.wait(ident, "completed")["text"], "main-ok")
                finally:
                    peer.send_signal(signal.SIGINT)


if __name__ == "__main__":
    unittest.main(verbosity=2)
