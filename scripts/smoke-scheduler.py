#!/usr/bin/env python3
"""在隔离目录用本地模型验证后台定时任务。"""

import argparse
import http.server
import json
import os
import pathlib
import subprocess
import tempfile
import threading
import time


class Model(http.server.BaseHTTPRequestHandler):
    seconds = 38

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for _ in range(self.seconds):
            self.wfile.write(b'data: {"choices":[{"index":0,"delta":{"content":"test "}}]}\n\n')
            self.wfile.flush()
            time.sleep(1)
        self.wfile.write(b'data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n')


def run(binary, server, home, kind):
    home.mkdir()
    data = home / ".dajieguo"
    data.mkdir()
    (data / "config.toml").write_text(
        '[defaults]\nprovider = "deepseek"\nmodel = "deepseek-chat"\n\n'
        '[providers.deepseek]\n'
        'name = "Loopback Fixture"\n'
        'protocol = "openai-chat"\n'
        f'base_url = "http://127.0.0.1:{server.server_port}/v1"\n'
        'api_key_env = "DEEPSEEK_API_KEY"\n\n'
        '[[providers.deepseek.models]]\n'
        'id = "deepseek-chat"\n\n'
        '[agent]\nauto_title = false\n',
        encoding="utf-8",
    )
    at = int(time.time() * 1000) + 2000
    schedule = {"kind": "once", "at": at} if kind == "once" else {"kind": "every", "minutes": 5}
    task_file = data / "schedules.json"
    task_file.write_text(json.dumps({"tasks": [{
        "id": "smoke", "name": "Background smoke test", "prompt": "Reply test",
        "schedule": schedule, "next_run": at, "reviewed_policy": True,
        "permission_mode": "plan", "sandbox_mode": "read-only",
    }]}), encoding="utf-8")
    environment = {
        "HOME": str(home), "ZDOTDIR": str(home), "DAJIEGUO_HOME": str(data),
        "SHELL": "/bin/zsh", "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "TMPDIR": tempfile.gettempdir(), "DEEPSEEK_API_KEY": "loopback-fixture",
    }
    app = subprocess.Popen([str(binary), "--background"], cwd=home, env=environment)
    try:
        deadline = time.monotonic() + Model.seconds + 40
        while time.monotonic() < deadline:
            task = json.loads(task_file.read_text(encoding="utf-8"))["tasks"][0]
            last = task.get("last_run", {})
            if last.get("status") == "done":
                log = data / "sessions" / f'{last["session_id"]}.jsonl'
                events = [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()]
                assert any(e.get("finish") == "stop" for e in events), "会话未正常结束"
                if kind == "once":
                    assert not task.get("next_run"), "一次性任务不应该继续排期"
                    assert app.wait(timeout=40) == 0, "一次性任务结束后应用应正常退出"
                print(f"{kind}，{Model.seconds} 秒，通过", flush=True)
                return
            if app.poll() is not None or last.get("status") in {"failed", "interrupted"}:
                raise RuntimeError(f"后台任务未完成：{last}")
            time.sleep(0.25)
        raise TimeoutError(f"后台任务超过测试时限：{kind}")
    finally:
        if app.poll() is None:
            app.terminate()
            try:
                app.wait(timeout=5)
            except subprocess.TimeoutExpired:
                app.kill()
                app.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=pathlib.Path, help="本地构建的 dajieguo 可执行文件")
    parser.add_argument("--seconds", type=int, nargs="+", default=[38, 90])
    parser.add_argument("--kind", nargs="+", choices=("once", "repeat"), default=["once", "repeat"])
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="dajieguo-background-smoke-") as directory:
        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            for duration in args.seconds:
                Model.seconds = duration
                for kind in args.kind:
                    run(binary, server, pathlib.Path(directory) / f"{kind}-{duration}", kind)
            server.shutdown()


if __name__ == "__main__":
    main()
