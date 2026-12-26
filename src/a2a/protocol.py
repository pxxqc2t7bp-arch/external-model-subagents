"""A2A JSON-RPC over HTTP. Included in the optional broker by the Rust CLI."""

import asyncio
import contextlib
import datetime
import fcntl
import json
import os
import secrets
import sqlite3
import ssl
import sys
import time
from pathlib import Path
from urllib.parse import urlsplit
from uuid import uuid4

import aiohttp
from aiohttp import web

# Errors crossing the stdio, socket, HTTP and durable storage boundaries.
REQUEST_ERRORS = (
    OSError,
    ValueError,
    KeyError,
    TypeError,
    AttributeError,
    OverflowError,
    RuntimeError,
    sqlite3.Error,
    aiohttp.ClientError,
)
LIMIT = 512 * 1024
FINAL = {"completed", "failed", "canceled", "rejected"}
PAUSED = {"input-required", "auth-required"}
METHOD = {
    "SendMessage": "message/send",
    "SendStreamingMessage": "message/stream",
    "GetTask": "tasks/get",
    "CancelTask": "tasks/cancel",
    "SubscribeToTask": "tasks/resubscribe",
}


def check(condition, reason):
    if not condition:
        raise ValueError(reason)


def uid():
    return str(uuid4())


def stamp():
    return datetime.datetime.now(datetime.UTC).isoformat().replace("+00:00", "Z")


def message(text, modern, role="agent", **fields):
    part = {"text": text}
    obj = {"messageId": uid(), "parts": [part], **fields}
    if modern:
        obj["role"] = "ROLE_" + role.upper()
    else:
        obj.update(kind="message", role=role)
        part["kind"] = "text"
    return obj


def content(msg):
    return "".join(p.get("text", "") for p in msg.get("parts", []))


def task_view(task, modern):
    state = task["status"]
    if modern:
        state = "TASK_STATE_" + state.upper().replace("-", "_")
    status = {"state": state, "timestamp": task["time"]}
    ids = {"taskId": task["call_id"], "contextId": task["context_id"]}
    if task.get("text"):
        event_id = f"{task['call_id']}-{task['seq']}"
        status["message"] = message(task["text"], modern, messageId=event_id, **ids)
    value = {"id": task["call_id"], "contextId": task["context_id"], "status": status}
    if task.get("question_id"):
        value["metadata"] = {"question_id": task["question_id"]}
    if not modern:
        value["kind"] = "task"
    return value


def agent_card(name, url, modern):
    card = {
        "name": name,
        "description": "External Model Subagents",
        "version": "2.0.0",
        "capabilities": {"streaming": True, "pushNotifications": False},
        "defaultInputModes": ["text/plain"],
        "defaultOutputModes": ["text/plain"],
        "skills": [{"id": name, "name": name, "description": "Dispatch a task", "tags": ["agent"]}],
    }
    if modern:
        card["supportedInterfaces"] = [
            {"protocolBinding": "JSONRPC", "url": url, "protocolVersion": "1.0"}
        ]
    else:
        card.update(protocolVersion="0.3.0", preferredTransport="JSONRPC", url=url)
    return card


def checked_url(url):
    parsed = urlsplit(url)
    check(parsed.hostname and not parsed.username and not parsed.password, "Invalid agent address")
    check(
        parsed.scheme == "https"
        or (parsed.scheme == "http" and parsed.hostname in ("localhost", "127.0.0.1", "::1")),
        "Remote agents require HTTPS",
    )
    return parsed


async def bounded_json(response):
    response.raise_for_status()
    buf = bytearray()
    async for chunk in response.content.iter_chunked(16384):
        check(len(buf) + len(chunk) <= LIMIT, "A2A response too large")
        buf.extend(chunk)
    return json.loads(buf)


async def stream_json(response):
    data = []
    size = 0
    async for raw in response.content:
        line = raw.decode().rstrip("\r\n")
        if line.startswith("data:"):
            size += len(raw)
            check(size <= LIMIT, "A2A event too large")
            data.append(line[5:].lstrip())
        elif not line and data:
            yield json.loads("\n".join(data))
            data.clear()
            size = 0
    if data:
        yield json.loads("\n".join(data))


class Peer:
    def __init__(self, http, config):
        self.http = http
        self.config = config
        self.headers = {}
        if config.get("token_env"):
            self.headers["Authorization"] = "Bearer " + os.environ[config["token_env"]]
        self.tls = ssl.create_default_context(cafile=config["ca"]) if config.get("ca") else True

    async def discover(self):
        origin = checked_url(self.config["card"])
        discovery_headers = dict(self.headers)
        if self.config.get("version") == "1.0":
            discovery_headers["A2A-Version"] = "1.0"
        async with self.http.get(
            self.config["card"], headers=discovery_headers, ssl=self.tls, allow_redirects=False
        ) as response:
            check(response.status == 200, "Agent Card unavailable")
            card = await bounded_json(response)
        self.streaming = card.get("capabilities", {}).get("streaming") is True
        interfaces = card.get("supportedInterfaces", [])
        chosen = next(
            (
                i
                for i in interfaces
                if i.get("protocolBinding") == "JSONRPC"
                and i.get("protocolVersion") in ("1.0", "1.0.0")
            ),
            None,
        )
        self.modern = chosen is not None
        if self.config.get("version"):
            check(
                self.config["version"] == ("1.0" if self.modern else "0.3"), "A2A version mismatch"
            )
        if chosen:
            self.headers["A2A-Version"] = "1.0"
            self.url = chosen["url"]
        else:
            check(
                card.get("protocolVersion", "").startswith("0.3")
                and card.get("preferredTransport", "JSONRPC") == "JSONRPC",
                "Unsupported A2A version or binding",
            )
            self.url = card["url"]
        target = checked_url(self.url)
        check(
            (origin.scheme, origin.netloc) == (target.scheme, target.netloc),
            "Agent Card changed origin",
        )

    async def rpc(self, method, params):
        streaming = method in ("SendStreamingMessage", "SubscribeToTask")
        request = {
            "jsonrpc": "2.0",
            "id": uid(),
            "method": method if self.modern else METHOD[method],
            "params": params,
        }
        headers = {
            **self.headers,
            "Accept": "text/event-stream" if streaming else "application/json",
        }
        async with self.http.post(
            self.url, json=request, headers=headers, ssl=self.tls, allow_redirects=False
        ) as response:
            check(response.status == 200, f"A2A HTTP status {response.status}")
            if streaming and response.content_type == "text/event-stream":
                async for item in stream_json(response):
                    yield self.decode(item, request["id"])
            else:
                yield self.decode(await bounded_json(response), request["id"])

    @staticmethod
    def decode(item, expected):
        check(item.get("id") == expected, "Mismatched RPC id")
        if "error" in item:
            raise ValueError("A2A RPC error " + str(item["error"].get("code")))
        return item["result"]

    def consume(self, task, event):
        row = event
        if self.modern:
            for key in ("task", "statusUpdate", "artifactUpdate", "message"):
                if key in event:
                    row = event[key]
                    break
        if row.get("contextId"):
            check(
                task.get("remote_context", row["contextId"]) == row["contextId"],
                "Unexpected A2A context",
            )
            task["remote_context"] = row["contextId"]
        if "parts" in row:
            return "completed", content(row)
        identity = row.get("taskId") or row.get("id")
        if identity:
            check(task.get("remote_id", identity) == identity, "Unexpected task ID")
            task["remote_id"] = identity
        artifacts = task.setdefault("artifacts", {})
        for artifact in row.get("artifacts", []) + ([row["artifact"]] if "artifact" in row else []):
            key = artifact.get("artifactId", "output")
            prefix = artifacts.get(key, "") if row.get("append") else ""
            artifacts[key] = prefix + content(artifact)
            check(
                len(artifacts) <= 64 and sum(map(len, artifacts.values())) <= 131072,
                "Artifact budget exceeded",
            )
        status = row.get("status", {})
        state = status.get("state", "working").removeprefix("TASK_STATE_").lower().replace("_", "-")
        text = content(status.get("message", {}))
        if (
            state == "input-required"
            and self.config.get("gemini")
            and not text
            and not row.get("metadata", {}).get("question_id")
        ):
            state = "completed"
        if state == "completed":
            text = "\n".join(artifacts.values()) or text
        return state, text
