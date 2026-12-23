"""Design 18 T3: interrupt a turn while its input is on the way to the store, then send another turn.

usage: cancel_e2e.py <codex debug binary> <work dir> <mock port>
The debug binary stops an append whose lines contain GATE-MARK until <work>/gate/open exists.
PASS: the turn after the interruption completes and its request carries the interrupted input.
"""
import json
import os
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

B, W, PORT = sys.argv[1], Path(sys.argv[2]), int(sys.argv[3])
MOCK = Path(__file__).resolve().parent.parent / "release1/mock_responses.py"
if W.exists():
    shutil.rmtree(W)
for d in ("home", "cwd", "gate", "req"):
    (W / d).mkdir(parents=True)
(W / "home/config.toml").write_text(
    'model="gpt-5.5"\nmodel_provider="d"\n[model_providers.d]\nname="d"\n'
    f'base_url="http://127.0.0.1:{PORT}/v1"\nwire_api="responses"\n'
    "request_max_retries=0\nstream_max_retries=0\nsupports_websockets=false\n", encoding="utf-8")
mock = subprocess.Popen([sys.executable, str(MOCK), str(W / "req"), str(PORT)])
time.sleep(0.5)
env = dict(os.environ, CODEX_HOME=str(W / "home"), CODEX_VRS_LOG=str(W / "vrs.log"),
           CODEX_FCC_TEST_APPEND_GATE=str(W / "gate"))
env.pop("OPENAI_API_KEY", None)
p = subprocess.Popen([B, "app-server"], stdin=subprocess.PIPE,
                     stdout=subprocess.PIPE, stderr=open(W / "err", "wb"), env=env,
                     text=True, encoding="utf-8")
got, done, cv = {}, [], threading.Condition()

def rd():
    for l in p.stdout:
        m = json.loads(l)
        with cv:
            if "id" in m and ("result" in m or "error" in m):
                got[m["id"]] = m
            if m.get("method") == "turn/completed":
                t = m["params"]["turn"]
                done.append((t.get("status"), t.get("error")))
            cv.notify_all()
    with cv:
        done.append(("EOF", None))
        cv.notify_all()

threading.Thread(target=rd, daemon=True).start()
n = 0

def call(me, pa, wait=30):
    global n
    n += 1
    i = n
    p.stdin.write(json.dumps({"id": i, "method": me, "params": pa}) + "\n")
    p.stdin.flush()
    with cv:
        cv.wait_for(lambda: i in got or ("EOF", None) in done, wait)
    return got.get(i)

def turn(tid, text):
    return call("turn/start", {"threadId": tid, "input": [{"type": "text", "text": text}]})

def wait_done(k, wait=40):
    with cv:
        cv.wait_for(lambda: len(done) >= k, wait)
    return done[k - 1] if len(done) >= k else ("timeout", None)

ok = False
try:
    call("initialize", {"clientInfo": {"name": "probe", "title": "p", "version": "0"},
                        "capabilities": {"experimentalApi": True}})
    p.stdin.write('{"method":"initialized"}\n')
    p.stdin.flush()
    r = call("thread/start", {"cwd": str(W / "cwd")})
    tid = r["result"]["thread"]["id"]
    turn(tid, "first turn")
    print("turn 1:", wait_done(1))
    r = turn(tid, "GATE-MARK remember the word tangerine")
    t2 = r["result"]["turn"]["id"]
    end = time.time() + 30
    while not (W / "gate/entered").exists() and time.time() < end:
        time.sleep(0.01)
    print("append stopped at the gate:", (W / "gate/entered").exists())
    reply = {}
    ask = threading.Thread(target=lambda: reply.update(call("turn/interrupt", {"threadId": tid, "turnId": t2}) or {}))
    ask.start()
    time.sleep(1)
    print("interrupt answered while stopped:", "result" in reply)
    opened = time.time()
    (W / "gate/open").touch()
    ask.join()
    print("interrupt answered:", "result" in reply)
    print("turn 2:", wait_done(2), "ms after open: %d" % ((time.time() - opened) * 1000))
    before = len(list((W / "req").glob("*.json")))
    turn(tid, "third turn")
    t3 = wait_done(3)
    print("turn 3:", str(t3)[:260])
    new = sorted((W / "req").glob("*.json"))[before:]
    carried = any("tangerine" in f.read_text(encoding="utf-8") for f in new)
    print("requests after interrupt:", len(new), "| carries the interrupted input:", carried)
    ro = list((W / "home/sessions").rglob("*.jsonl"))
    lines = ro[0].read_text(encoding="utf-8").splitlines()
    ords = [json.loads(l).get("ordinal") for l in lines]
    whole = ords == list(range(ords[0], ords[0] + len(ords)))
    print("rollout lines", len(lines), "ordinals contiguous:", whole,
          "| input in rollout:", any("tangerine" in l for l in lines))
    ok = t3[0] == "completed" and not t3[1] and carried and whole
finally:
    p.terminate()
    mock.terminate()
print("PASS" if ok else "FAIL")
