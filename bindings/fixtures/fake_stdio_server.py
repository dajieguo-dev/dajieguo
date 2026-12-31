"""跨语言客户端测试共用的可控 stdio 服务端（通过 FAKE_MODE 环境变量切换行为）。"""

import json
import os
import signal
import sys
import threading
import time

CAPABILITIES = [
    "initialize", "ping", "shutdown", "session/create", "session/list", "session/resume",
    "run/start", "run/status", "run/result", "run/cancel", "event/subscribe", "event/unsubscribe",
]

MAX_LINE = 8 * 1024 * 1024
MODE = os.environ.get("FAKE_MODE", "normal")
write_lock = threading.Lock()


def send_bytes(data: bytes) -> None:
    with write_lock:
        sys.stdout.buffer.write(data)
        sys.stdout.buffer.flush()


def send_obj(obj: dict) -> None:
    send_bytes((json.dumps(obj, ensure_ascii=False, separators=(",", ":")) + "\n").encode("utf-8"))


def reply(req: dict, result: dict) -> None:
    send_obj({"jsonrpc": "2.0", "id": req.get("id"), "result": result})


def main() -> None:
    initialized = False
    ping_count = 0
    runs_by_key = {}
    exec_count = 0
    log_path = os.environ.get("FAKE_LOG", "")
    for raw in sys.stdin.buffer:
        line = raw.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        method = msg.get("method")
        if not initialized and method == "initialize":
            reply(msg, {
                "type": "initialized",
                "protocol_version": {"major": 1, "minor": 0},
                "capabilities": CAPABILITIES,
            })
            initialized = True
            continue
        if method == "shutdown":
            reply(msg, {"type": "ok", "ok": True})
            return

        if MODE == "unresponsive":
            continue
        if MODE == "error_rpc":
            err = json.loads(os.environ["FAKE_ERROR_JSON"])
            send_obj({"jsonrpc": "2.0", "id": msg.get("id"), "error": err})
            continue
        if MODE == "dedup_slow" and method == "run/start":
            params = msg.get("params") or {}
            key = params.get("idempotency_key", "")
            if key not in runs_by_key:
                exec_count += 1
                runs_by_key[key] = "run-for-" + key
                delay = 0.3
            else:
                delay = 0.02
            time.sleep(delay)
            if log_path:
                with open(log_path, "a", encoding="utf-8") as f:
                    f.write(json.dumps({
                        "idempotency_key": key, "run_id": runs_by_key[key], "exec_count": exec_count,
                        "text": params.get("text", ""),
                    }) + "\n")
            sid = params.get("session_id", "s-fake")
            reply(msg, {
                "type": "run_accepted",
                "session_id": sid,
                "run_id": runs_by_key[key],
                "target": {"root_session_id": sid, "run_id": runs_by_key[key], "expected_revision": "1"},
            })
            continue
        if MODE == "unknown_id" and method == "ping":
            send_obj({"jsonrpc": "2.0", "id": "never-issued-id", "result": {"pong": True}})
            continue
        if MODE == "late_response" and method == "ping":
            ping_count += 1
            if ping_count == 1:
                pid = msg.get("id")

                def later():
                    time.sleep(0.45)
                    try:
                        send_obj({"jsonrpc": "2.0", "id": pid, "result": {"pong": True}})
                    except Exception:
                        pass

                threading.Thread(target=later, daemon=True).start()
                continue
        if MODE in ("oversized", "utf8_split") and method == "ping":
            ping_count += 1
            rid = msg.get("id")
            if MODE == "utf8_split":
                payload = (json.dumps(
                    {"jsonrpc": "2.0", "id": rid, "result": {"pong": True, "marker": "中文边界🚀测试"}},
                    ensure_ascii=False,
                ) + "\n").encode("utf-8")
                # 把一个 3 字节汉字切成两段分两次写入，测试多字节跨 chunk 不串帧。
                pos = payload.index("中".encode("utf-8")) + 1
                send_bytes(payload[:pos])
                time.sleep(0.02)
                send_bytes(payload[pos:])
                continue
            if ping_count == 1:
                # 略小于 8 MiB 的合法大帧必须正常接收。
                pad_len = MAX_LINE - 512 - 128
                big = (json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"pong": True, "pad": "x" * pad_len}}) + "\n").encode()
                assert len(big) <= MAX_LINE
                send_bytes(big)
                continue
            huge = (json.dumps({"jsonrpc": "2.0", "id": rid, "result": {"pong": True, "pad": "y" * (MAX_LINE + 1024)}}) + "\n").encode()
            send_bytes(huge)
            continue
        if MODE == "invalid_json" and method == "ping":
            send_bytes(b'{"jsonrpc":"2.0","id":"1", broken\n')
            continue
        if MODE == "half_frame" and method == "ping":
            send_bytes(b'{"jsonrpc":"2.0","id":"1","res')
            os._exit(0)
        if MODE == "crash" and method == "ping":
            sys.stdout.flush()
            if os.name == "posix":
                os.kill(os.getpid(), signal.SIGKILL)
            else:
                os._exit(137)
            continue

        if method == "ping":
            reply(msg, {"pong": True})
        else:
            reply(msg, {"type": "ok"})


if __name__ == "__main__":
    main()
