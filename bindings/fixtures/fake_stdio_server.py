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
    "approval/resolve", "question/resolve",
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


def load_contract():
    path = os.environ.get("FAKE_CONTRACT_FIXTURE")
    if not path:
        raise RuntimeError("FAKE_CONTRACT_FIXTURE required for contract mode")
    with open(path, "r", encoding="utf-8") as f:
        return json.load(f)


def without_none(obj):
    return {k: v for k, v in obj.items() if v is not None}


def contract_history_page(contract, params):
    history = contract["history"]
    after = int(params.get("after_seq") or 0)
    until = int(params["replay_until_seq"])
    limit = int(params.get("replay_limit") or 1000)
    limit = max(1, min(limit, 1000))
    run_id = params.get("run_id")
    matching = [
        ev for ev in history
        if after < int(ev["seq"]) <= until and (run_id is None or ev.get("run_id") == run_id)
    ]
    has_more = len(matching) > limit
    page = matching[:limit]
    max_seq = max(int(ev["seq"]) for ev in history)
    window = without_none({
        "count": len(page),
        "truncated": False,
        "first_seq": str(page[0]["seq"]) if page else None,
        "next_after_seq": str(page[-1]["seq"]) if has_more and page else None,
    })
    return page, max_seq, window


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
            if MODE == "init_exit":
                sys.stderr.buffer.write(b"fatal boot failure marker-456\n")
                sys.stderr.buffer.flush()
                sys.stdout.flush()
                os._exit(7)
            if MODE == "stderr_flood":
                # 超过 OS stderr 管道缓冲（64 KiB）数倍；客户端必须并发排空 stderr 才不会卡死。
                line = b"fake stderr boot flood: booting stdio server plugins and configuration\n"
                remaining = 2 * 1024 * 1024
                while remaining > 0:
                    chunk = (line * (65536 // len(line) + 1))[:min(65536, remaining)]
                    sys.stderr.buffer.write(chunk)
                    sys.stderr.buffer.flush()
                    remaining -= len(chunk)
            if MODE == "slow_init_ok":
                # 慢于普通请求预算（如 0.25s）但快于独立 initialize 预算：用于验证预算解耦。
                time.sleep(0.8)
            if MODE == "init_hang":
                sys.stderr.buffer.write(b"child booting slowly marker-123\n")
                sys.stderr.buffer.flush()
                continue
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

        if MODE in ("contract", "contract_burst"):
            contract = load_contract()
            sid = contract["session_id"]
            if method == "session/create":
                reply(msg, {"type": "session", "session_id": sid, "title": "contract", "last_seq": contract["watermark_seq"]})
                continue
            if method == "session/resume":
                reply(msg, {"type": "session", "session_id": sid, "title": "contract", "last_seq": contract["watermark_seq"]})
                continue
            if method == "session/list":
                reply(msg, {"type": "sessions", "sessions": [{"session_id": sid, "title": "contract", "last_seq": contract["watermark_seq"]}]})
                continue
            if method == "run/cancel":
                reply(msg, {"type": "control", "result": contract["cancel_result"]})
                continue
            if method in ("run/status", "run/result"):
                params = msg.get("params") or {}
                rid = params.get("run_id")
                result = contract["terminals"].get(rid)
                if result is None:
                    send_obj({"jsonrpc": "2.0", "id": msg.get("id"), "error": {"code": -32010, "message": "run not found", "data": {"client_code": "run_not_found"}}})
                else:
                    reply(msg, result)
                continue
            if method == "event/subscribe":
                params = msg.get("params") or {}
                sub_id = params.get("subscription_id") or "sub-contract-auto"
                if "replay_until_seq" in params:
                    page, max_seq, window = contract_history_page(contract, params)
                    reply(msg, without_none({
                        "type": "subscribed", "session_id": params.get("session_id", sid),
                        "watermark_seq": str(max_seq), "subscription_id": sub_id, "replay": window,
                    }))
                    for ev in page:
                        payload = dict(ev, subscription_id=sub_id)
                        send_obj({"jsonrpc": "2.0", "method": "session/event", "params": payload})
                    continue
                wm = "0" if MODE == "contract_burst" else contract["watermark_seq"]
                if MODE == "contract_burst":
                    # 在订阅应答前发送整批帧，保证订阅返回调用方之前订阅缓冲已溢出。
                    burst = contract["burst"]
                    for i in range(1, int(burst["count"]) + 1):
                        send_obj({"jsonrpc": "2.0", "method": "session/event", "params": {
                            "event": "committed_event", "category": "tool", "kind": "tool_end",
                            "session_id": sid, "run_id": "run-a", "seq": str(i), "subscription_id": sub_id,
                            "call_id": "c-%d" % i,
                        }})
                reply(msg, {
                    "type": "subscribed", "session_id": params.get("session_id", sid),
                    "watermark_seq": wm, "subscription_id": sub_id,
                })
                if MODE == "contract":
                    for item in contract["live_sequence"]:
                        if item["type"] == "gap":
                            send_obj({"jsonrpc": "2.0", "method": "event/gap", "params": item["params"]})
                        else:
                            payload = dict(item["params"], subscription_id=sub_id)
                            send_obj({"jsonrpc": "2.0", "method": "session/event", "params": payload})
                    sys.stdout.flush()
                    if os.environ.get("FAKE_EXIT_AFTER_LIVE") == "1":
                        os._exit(0)
                continue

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
