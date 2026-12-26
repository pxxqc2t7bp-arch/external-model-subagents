"""ACP v1 transport for a locally configured stdio agent."""


class Acp:
    def __init__(self, config, env):
        self.config = config
        self.env = env
        self.process = None
        self.session_id = None
        self.text = ""

    async def write(self, **fields):
        data = json.dumps({"jsonrpc": "2.0", **fields}).encode()
        self.process.stdin.write(data + b"\n")
        await self.process.stdin.drain()

    async def call(self, method, **params):
        identifier = uid()
        await self.write(id=identifier, method=method, params=params)
        while line := await self.process.stdout.readline():
            response = json.loads(line)
            if response.get("id") == identifier and "method" not in response:
                check("result" in response, "ACP request failed: " + method)
                return response["result"]
            if "method" in response and "id" in response:
                if response["method"] == "session/request_permission":
                    await self.write(
                        id=response["id"], result={"outcome": {"outcome": "cancelled"}}
                    )
                else:
                    await self.write(
                        id=response["id"], error={"code": -32601, "message": "Not available"}
                    )
            elif method == "session/prompt" and response.get("method") == "session/update":
                data = response["params"]
                if data["sessionId"] != self.session_id:
                    continue
                update = data["update"]
                if update["sessionUpdate"] == "agent_message_chunk":
                    self.text += update["content"].get("text", "")
                    check(len(self.text) <= 131072, "ACP result too large")
        raise ValueError("ACP server closed")

    async def run(self, t, bind):
        args = self.config["acp"]
        self.process = await asyncio.create_subprocess_exec(
            *args, cwd=self.config["cwd"], env=self.env, stdin=-1, stdout=-1, stderr=-3, limit=LIMIT
        )
        try:
            async with asyncio.timeout(60):
                hello = await self.call("initialize", protocolVersion=1, clientCapabilities={})
                check(hello.get("protocolVersion") == 1, "ACP v1 required")
                options = {"cwd": self.config["cwd"], "mcpServers": []}
                if t.get("session_id"):
                    check(
                        hello.get("agentCapabilities", {}).get("loadSession"),
                        "ACP resume not available",
                    )
                    self.session_id = t["session_id"]
                    session = await self.call("session/load", sessionId=self.session_id, **options)
                else:
                    session = await self.call("session/new", **options)
                    self.session_id = session["sessionId"]
                t["session_id"] = self.session_id
                mode = self.config.get("acp_mode", "plan")
                modes = session.get("modes", {})
                if modes.get("currentModeId") != mode:
                    check(
                        any(m["id"] == mode for m in modes.get("availableModes", [])),
                        "Requested ACP mode unavailable",
                    )
                    await self.call("session/set_mode", sessionId=self.session_id, modeId=mode)
                bind()
            result = await self.call(
                "session/prompt",
                sessionId=self.session_id,
                prompt=[{"type": "text", "text": t["prompt"] + CONTROL_PROMPT}],
            )
            check(result.get("stopReason") == "end_turn", "ACP did not complete the turn")
            return self.text.strip()
        except asyncio.CancelledError:
            if self.session_id:
                with contextlib.suppress(OSError, TimeoutError):
                    async with asyncio.timeout(1):
                        await self.write(
                            method="session/cancel", params={"sessionId": self.session_id}
                        )
            raise
        finally:
            self.process.stdin.close()
            try:
                await asyncio.wait_for(self.process.wait(), 3)
            except TimeoutError:
                self.process.kill()
                await self.process.wait()
