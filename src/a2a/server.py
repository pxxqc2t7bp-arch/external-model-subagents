"""Private IPC and authenticated A2A routes."""


def version(request):
    value = request.headers.get("A2A-Version", "0.3")
    check(value in ("0.3", "1.0"), "Unsupported A2A version")
    return value == "1.0"


def authorize(hub, request, name):
    check("Origin" not in request.headers, "Browser requests disabled")
    auth = request.headers.get("Authorization", "")
    for owner, entry in hub.controllers.items():
        source = entry.get("token_env")
        if source and secrets.compare_digest(
            auth.encode(), ("Bearer " + os.environ[source]).encode()
        ):
            check(hub.allowed(owner, name), "Target not authorized")
            return owner
    raise web.HTTPUnauthorized()


def packet(rid, result):
    return {"jsonrpc": "2.0", "id": rid, "result": result}


async def follow(hub, request, rid, t, modern):
    response = web.StreamResponse(
        headers={"Content-Type": "text/event-stream", "Cache-Control": "no-cache"}
    )
    await response.prepare(request)
    first = True
    seq = 0
    while True:
        if seq != t["seq"]:
            seq = t["seq"]
            view = task_view(t, modern)
            if first:
                data = {"task": view} if modern else view
                first = False
            else:
                event = {
                    "taskId": t["call_id"],
                    "contextId": t["context_id"],
                    "status": view["status"],
                }
                if "metadata" in view:
                    event["metadata"] = view["metadata"]
                if modern:
                    data = {"statusUpdate": event}
                else:
                    data = dict(event, kind="status-update", final=t["status"] in FINAL | PAUSED)
            frame = "data: " + json.dumps(packet(rid, data), ensure_ascii=False) + "\n\n"
            await asyncio.wait_for(response.write(frame.encode()), 10)
        if t["status"] in FINAL | PAUSED or request.transport is None:
            return response
        await asyncio.sleep(0.2)
        t = hub.load(t["call_id"])


async def rpc(hub, request):
    name = request.match_info.get("name") or hub.config.get("default")
    rid = None
    try:
        owner = authorize(hub, request, name)
        hub.touch(owner)
        modern = version(request)
        if request.method == "GET":
            base = hub.config["base_url"].rstrip("/")
            return web.json_response(agent_card(name, base + "/" + name, modern))
        body = await request.json()
        rid = body["id"]
        check(body["jsonrpc"] == "2.0", "Invalid JSON-RPC version")
        method, params = body["method"], body.get("params", {})
        if not modern:
            method = next((m for m, legacy in METHOD.items() if legacy == method), None)
        if method == "ListTasks":
            limit = min(32, max(1, int(params.get("pageSize", 16))))
            offset = int(params.get("pageToken") or 0)
            check(offset >= 0, "Invalid pageToken")
            where = """(json_extract(body,'$.owner')=? OR json_extract(body,'$.controller')=?)
                       AND json_extract(body,'$.binding')=?"""
            values = [owner, owner, name]
            if params.get("contextId"):
                where += " AND json_extract(body,'$.context_id')=?"
                values.append(params["contextId"])
            total = hub.db.execute("SELECT count(*) FROM tasks WHERE " + where, values).fetchone()[
                0
            ]
            rows = hub.db.execute(
                "SELECT body FROM tasks WHERE " + where + " ORDER BY rowid DESC LIMIT ? OFFSET ?",
                (*values, limit, offset),
            )
            tasks = [task_view(json.loads(row[0]), modern) for row in rows]
            token = str(offset + limit) if offset + limit < total else ""
            result = {"tasks": tasks, "pageSize": limit, "totalSize": total, "nextPageToken": token}
            return web.json_response(packet(rid, result))
        if method in ("SendMessage", "SendStreamingMessage"):
            msg = params["message"]
            check(msg["role"] == ("ROLE_USER" if modern else "user"), "User message required")
            text = required(content(msg), "message")
            meta = msg.get("metadata", {})
            hops = meta.get("ext_models_hops", [])
            check(
                isinstance(hops, list) and len(hops) < 4 and hub.config["node"] not in hops,
                "Repeated dispatch or hop limit",
            )
            if msg.get("taskId"):
                t = hub.get(owner, msg["taskId"], name)
                check(msg.get("contextId", t["context_id"]) == t["context_id"], "Context mismatch")
                prior = hub.db.execute(
                    "SELECT body,id FROM messages WHERE owner=? AND key=?",
                    (owner, required(msg["messageId"], "messageId", 160)),
                ).fetchone()
                if prior:
                    previous = json.loads(prior[0])
                    check(
                        prior[1] == t["call_id"]
                        and previous.get("text") == text
                        and previous.get("question_id")
                        == meta.get("question_id", previous.get("question_id")),
                        "message_id conflict",
                    )
                    if method == "SendStreamingMessage":
                        return await follow(hub, request, rid, t, modern)
                    view = task_view(t, modern)
                    return web.json_response(packet(rid, {"task": view} if modern else view))
                action = "reply" if t["status"] == "input-required" else "steer"
                data = {
                    "call_id": t["call_id"],
                    "action": action,
                    "text": text,
                    "question_id": meta.get("question_id", t.get("question_id")),
                    "message_id": msg["messageId"],
                }
                if action == "steer":
                    with hub.db:
                        hub.remember(owner, msg["messageId"], data, t)
                await hub.manage(owner, data)
                t = hub.load(t["call_id"])
            else:
                data = {
                    "prompt": text,
                    "binding": name,
                    "message_id": msg["messageId"],
                    "context_id": msg.get("contextId"),
                    "hops": hops,
                }
                data.update(
                    {
                        k: meta[k]
                        for k in ("wake", "timeout_ms", "backup", "failover_ms")
                        if k in meta
                    }
                )
                t = hub.submit(owner, name, data)
        elif method in ("GetTask", "SubscribeToTask", "CancelTask"):
            t = hub.get(owner, params["id"], name)
            if method == "CancelTask":
                check(t["controller"] == owner, "Task handed over")
                t = await hub.stop(t)
        else:
            return web.json_response(
                {
                    "jsonrpc": "2.0",
                    "id": rid,
                    "error": {"code": -32601, "message": "Method not supported"},
                }
            )
        if method in ("SendStreamingMessage", "SubscribeToTask"):
            return await follow(hub, request, rid, t, modern)
        if method == "SendMessage" and params.get("configuration", {}).get("blocking"):
            while t["status"] not in FINAL | PAUSED and request.transport is not None:
                await asyncio.sleep(0.2)
                t = hub.load(t["call_id"])
        result = task_view(t, modern)
        if modern and method == "SendMessage":
            result = {"task": result}
        return web.json_response(packet(rid, result))
    except (
        ValueError,
        KeyError,
        TypeError,
        AttributeError,
        TimeoutError,
        aiohttp.ClientError,
    ) as error:
        reason = str(error) if isinstance(error, ValueError) else "Invalid or unavailable request"
        code = -32001 if reason == "Task not found" else -32602
        return web.json_response(
            {"jsonrpc": "2.0", "id": rid, "error": {"code": code, "message": reason}}
        )


async def local_request(hub, reader, writer):
    try:
        async with asyncio.timeout(24):
            result = await hub.local(json.loads(await reader.readline()))
            response = {"ok": True, **result}
    except REQUEST_ERRORS as error:
        text = str(error) if isinstance(error, ValueError) else type(error).__name__
        response = {"ok": False, "reason": text}
    try:
        writer.write(json.dumps(response, ensure_ascii=False).encode())
        await writer.drain()
    finally:
        writer.close()


async def serve():
    os.umask(0o077)
    binary, root = sys.argv[1], Path(sys.argv[2])
    root.mkdir(parents=True, exist_ok=True, mode=0o700)
    check(
        root.stat().st_uid == os.getuid() and root.stat().st_mode & 0o077 == 0,
        "A2A directory must be private (0700)",
    )
    lock = (root / "service.lock").open("w")
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    config = json.loads((root / "config.json").read_text())
    check(sys.version_info >= (3, 11), "Python 3.11 or newer required")
    required(config["node"], "node", 80)
    host = config.get("host", "127.0.0.1")
    port = int(config.get("port", 8765))
    local = host in ("127.0.0.1", "::1", "localhost")
    tls = None
    if config.get("cert"):
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(config["cert"], config["key"])
    check(
        local or (tls and config.get("remote") is True),
        "Remote binding requires remote=true and TLS",
    )
    config.setdefault("base_url", f"http://127.0.0.1:{port}")
    base = checked_url(config["base_url"])
    check((base.scheme == "https") == bool(tls), "Check base_url scheme")
    tokens = set()
    for name, route in config.get("controllers", {}).items():
        check(name != "local", "local is reserved")
        if "session_id" in route:
            check(
                route.get("harness") in ("claude", "codex", "antigravity", "gemini")
                and route["session_id"] != "last"
                and Path(route["cwd"]).is_dir(),
                "Native controller requires a bound session and working directory",
            )
        if "token_env" in route:
            token = os.environ[route["token_env"]]
            check(
                len(token) >= 24 and token not in tokens,
                "Use distinct controller tokens of 24+ characters",
            )
            tokens.add(token)
    for name, route in config["targets"].items():
        check(name and all(c.isalnum() or c in "-_." for c in name), "Invalid binding name")
        check(
            sum(key in route for key in ("card", "conversation", "harness")) == 1,
            "Ambiguous binding",
        )
        if "acp" in route:
            check(
                "harness" in route and isinstance(route["acp"], list) and route["acp"],
                "ACP requires a named harness and command array",
            )
        if "harness" in route:
            check(
                route["harness"] != "auto"
                and Path(route["cwd"]).is_absolute()
                and Path(route["cwd"]).is_dir(),
                "Bind an explicit CLI and absolute project directory",
            )
        if "conversation" in route:
            check(
                route.get("reporter") in config.get("controllers", {}),
                "Configure a Sidecar reporter",
            )
    timeout = aiohttp.ClientTimeout(total=None, sock_connect=10, sock_read=90)
    async with aiohttp.ClientSession(timeout=timeout, read_bufsize=LIMIT) as http:
        hub = Broker(root, config, binary, http)
        app = web.Application(client_max_size=LIMIT)

        async def handler(request):
            return await rpc(hub, request)

        app.router.add_get("/.well-known/agent-card.json", handler)
        app.router.add_get("/{name}/.well-known/agent-card.json", handler)
        app.router.add_post("/{name}", handler)
        runner = web.AppRunner(app, access_log=None, shutdown_timeout=2)
        await runner.setup()
        await web.TCPSite(runner, host, port, ssl_context=tls).start()
        path = root / "hub.sock"
        path.unlink(missing_ok=True)
        server = await asyncio.start_unix_server(
            lambda r, w: local_request(hub, r, w), path, limit=LIMIT
        )
        print("A2A ready", config["base_url"], flush=True)
        try:
            async with server:
                await hub.supervise()
        finally:
            path.unlink(missing_ok=True)
            await runner.cleanup()
            jobs = list(hub.pending)
            for job in jobs:
                job.cancel()
            await asyncio.gather(*jobs, return_exceptions=True)
            await hub.workers.close()
            hub.db.close()


if __name__ == "__main__":
    try:
        asyncio.run(serve())
    except KeyboardInterrupt:
        pass
    except (ValueError, KeyError, OSError) as error:
        raise SystemExit(f"A2A startup: {error}")
