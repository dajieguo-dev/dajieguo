#!/usr/bin/env python3
"""用无模型环境和回环脚本模型测试三个 stdio 客户端。"""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from threading import Event, Lock, Thread
import time

ROOT = Path(__file__).resolve().parent


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if not self.path.startswith("/__count"):
            self.send_error(404)
            return
        from urllib.parse import parse_qs, urlparse
        marker = parse_qs(urlparse(self.path).query).get("marker", [""])[0]
        with self.server.lock:
            count = sum(1 for p in self.server.prompts if marker in p)
        body = json.dumps({"count": count}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        user_text = ""
        for msg in req["messages"]:
            if msg.get("role") == "user" and isinstance(msg.get("content"), str):
                user_text = msg["content"]
        with self.server.lock:
            self.server.prompts.append(user_text)
        if any(msg.get("content") == "hold" for msg in req["messages"]):
            self.server.release.wait(15)
        reply_text = "loopback reply"
        if user_text.startswith("echo:"):
            reply_text = user_text[len("echo:") :]
        parts = [reply_text[i : i + 4] for i in range(0, len(reply_text), 4)] or [""]
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            for part in parts:
                if part:
                    chunk = json.dumps({
                        "id": "fixture", "object": "chat.completion.chunk",
                        "choices": [{"index": 0, "delta": {"content": part}}],
                    }, ensure_ascii=False)
                    self.wfile.write(f"data: {chunk}\n\n".encode())
                    self.wfile.flush()
                    time.sleep(0.003)
            finish = json.dumps({
                "id": "fixture", "object": "chat.completion.chunk",
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            })
            usage = json.dumps({
                "id": "fixture", "object": "chat.completion.chunk", "choices": [],
                "usage": {"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15},
            })
            self.wfile.write(f"data: {finish}\n\ndata: {usage}\n\ndata: [DONE]\n\n".encode())
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            # 取消运行时客户端可以提前关闭流。
            pass


def test_all(env):
    # Windows 若无 gcc（race 检测器依赖 cgo C 编译器），仍跑真实子进程测试但省略 -race。
    go_cmd = ["go", "test", "-count=1"]
    if os.name != "nt" or shutil.which("gcc"):
        go_cmd.append("-race")
    go_cmd.append("./...")
    ts_tests = [str(p) for p in sorted((ROOT / "typescript").glob("*.test.js"))]
    for cmd, cwd in (
        ([sys.executable, "-B", "-m", "unittest", "discover", "-s", "python", "-v"], ROOT),
        (["node", "--test", *ts_tests], ROOT),
        (go_cmd, ROOT / "go"),
    ):
        subprocess.run(cmd, cwd=cwd, env=env, check=True, timeout=300)


if __name__ == "__main__":
    default_bin = ROOT.parent / "target/debug" / ("djg.exe" if os.name == "nt" else "djg")
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else default_bin).resolve(strict=True)
    env = dict(
        os.environ,
        DJG_BIN=str(binary),
        PYTHONPATH=str(ROOT / "python"),
        PYTHON=sys.executable,
        PYTHONUTF8="1",
    )
    env.pop("DJG_TEST_CONFIG", None)
    test_all(env)

    with ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
        server.release = Event()
        server.prompts = []
        server.lock = Lock()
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
