#!/usr/bin/env python3
"""用无模型环境和回环脚本模型测试三个 stdio 客户端。"""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
from threading import Event, Thread

ROOT = Path(__file__).resolve().parent


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if any(msg.get("content") == "hold" for msg in req["messages"]):
            self.server.release.wait(15)
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            for choice in (
                {"index": 0, "delta": {"content": "loopback reply"}},
                {"index": 0, "delta": {}, "finish_reason": "stop"},
            ):
                chunk = json.dumps({"id": "fixture", "object": "chat.completion.chunk", "choices": [choice]})
                self.wfile.write(f"data: {chunk}\n\n".encode())
            self.wfile.write(b"data: [DONE]\n\n")
        except (BrokenPipeError, ConnectionResetError):
            # 取消运行时客户端可以提前关闭流。
            pass


def test_all(env):
    for cmd, cwd in (
        ([sys.executable, "-B", "-m", "unittest", "discover", "-s", "python", "-v"], ROOT),
        (["node", "--test", "typescript/client.test.js"], ROOT),
        (["go", "test", "-count=1", "-race", "./..."], ROOT / "go"),
    ):
        subprocess.run(cmd, cwd=cwd, env=env, check=True, timeout=120)


if __name__ == "__main__":
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else ROOT.parent / "target/debug/djg").resolve(strict=True)
    env = dict(os.environ, DJG_BIN=str(binary), PYTHONPATH=str(ROOT / "python"))
    env.pop("DJG_TEST_CONFIG", None)
    test_all(env)

    with ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        server.release = Event()
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            test_all(
                dict(env, DJG_TEST_CONFIG=f"""
[defaults]
provider = "fixture"
model = "fixture"
[providers.fixture]
protocol = "openai-chat"
base_url = "http://127.0.0.1:{server.server_port}/v1"
[[providers.fixture.models]]
id = "fixture"
""")
            )
        finally:
            server.release.set()
            server.shutdown()
            thread.join()
