"""Stands in for `codex app-server` in tests: it speaks the app-server's
JSON-RPC (one message per line, without `jsonrpc`) over stdio, and plays the
scenario `--scenario` names, a JSON file:

- `log`: where every line the client sends is appended.
- `thread`: the id of the thread that thread/start starts.
- `model`, `effort`: what thread/start and thread/resume say the thread runs
  on.
- `models`: what model/list lists, as `{"model", "displayName", "efforts"}`.
- `signed_out`: when true, account/read has no account.
- `skills`: the skills skills/list lists, as `{"name", "path"}`.
- `resumed_tokens`: what a resumed thread has used before; it's reported
  right after thread/resume is answered.
- `refuse_steer`: when true, turn/steer fails, as it does once a turn is
  over.
- `ignore_steer`: when true, turn/steer is never answered.
- `turns`: what a turn/start does: the first entry whose `mode` (if any) is
  the turn's collaboration mode and whose `match` (if any) is in its input's
  JSON. Its `steps` run in order:
  - `{"item": ITEM}` starts and completes a thread item, `{"started": ITEM}`
    and `{"completed": ITEM}` do one of the two.
  - `{"notify": METHOD, "params": P}` sends a notification.
  - `{"request": METHOD, "params": P}` sends a request and waits for the
    client's reply.
  - `{"tokens": N}` reports a request that took N tokens.
  - `{"wait_steer": true}` waits for a turn/steer.
  - `{"end": STATUS}` completes the turn with that status, and with
    `"error": E` with that error.
  - `{"sleep": SECONDS}` waits before the next step.
  - `{"stderr": TEXT}` writes TEXT to stderr.
  - `{"exit": true}` exits without completing the turn.

Notifications and requests get the running turn's `threadId` and `turnId`
unless their params have their own. Steps that run out without an `end` leave
the turn running. turn/interrupt completes it as `interrupted`. In every
string of a step, `{turn}` becomes an ID unique to the turn.
"""

import argparse
import json
import os
import sys
import time

parser = argparse.ArgumentParser()
parser.add_argument("--scenario", required=True)
parser.add_argument("command", choices=["app-server"])
args = parser.parse_args()
with open(args.scenario) as f:
    scenario = json.load(f)

thread = scenario.get("thread", "fake-thread")
turns = 0
requests = 0
# What the thread has used.
tokens = scenario.get("resumed_tokens", 0)
# The running turn's id, the steps it has left, and what they wait for: the
# id of a request, or "steer".
turn = None
steps = []
waiting = None


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def answer(id, result):
    send({"id": id, "result": result})


def fail(id, message):
    send({"id": id, "error": {"code": -32600, "message": message}})


def notify(method, params):
    send({"method": method, "params": {"threadId": thread, "turnId": turn, **params}})


def report_tokens(last):
    usage = {
        "total": {"totalTokens": tokens},
        "last": {"totalTokens": last},
        "modelContextWindow": 258400,
    }
    notify("thread/tokenUsage/updated", {"tokenUsage": usage})


def end(status, error=None):
    global turn, steps, waiting
    result = {"id": turn, "status": status, "error": error, "items": []}
    notify("turn/completed", {"turn": result})
    turn, steps, waiting = None, [], None


def substitute(value, name):
    if isinstance(value, str):
        return value.replace("{turn}", name)
    if isinstance(value, list):
        return [substitute(v, name) for v in value]
    if isinstance(value, dict):
        return {k: substitute(v, name) for k, v in value.items()}
    return value


def run_steps():
    global waiting, requests, tokens
    while steps and waiting is None:
        step = steps.pop(0)
        if "item" in step or "started" in step:
            notify("item/started", {"item": step.get("item") or step["started"]})
        if "item" in step or "completed" in step:
            notify("item/completed", {"item": step.get("item") or step["completed"]})
        if "notify" in step:
            notify(step["notify"], step.get("params", {}))
        elif "request" in step:
            # The app-server counts its requests on its own, from 0, so
            # their ids are the same numbers as the client's.
            waiting = requests
            requests += 1
            params = {"threadId": thread, "turnId": turn, **step.get("params", {})}
            send({"id": waiting, "method": step["request"], "params": params})
        elif "tokens" in step:
            tokens += step["tokens"]
            report_tokens(step["tokens"])
        elif "wait_steer" in step:
            waiting = "steer"
        elif "end" in step:
            end(step["end"], step.get("error"))
        elif "sleep" in step:
            time.sleep(step["sleep"])
        elif "stderr" in step:
            sys.stderr.write(step["stderr"] + "\n")
            sys.stderr.flush()
        elif step.get("exit"):
            sys.exit(0)


def pick(params):
    text = json.dumps(params.get("input", []))
    mode = params.get("collaborationMode", {}).get("mode", "default")
    for t in scenario.get("turns", []):
        if t.get("mode", mode) == mode and t.get("match", "") in text:
            return t["steps"]
    return [{"end": "completed"}]


def opened():
    return {
        "thread": {"id": thread},
        "model": scenario.get("model", "sol"),
        "reasoningEffort": scenario.get("effort"),
    }


def listed_model(model):
    efforts = [{"reasoningEffort": e} for e in model.get("efforts", [])]
    return {
        "id": model["model"],
        "model": model["model"],
        "displayName": model["displayName"],
        "description": "",
        "supportedReasoningEfforts": efforts,
    }


for line in sys.stdin:
    with open(scenario["log"], "a") as f:
        f.write(line)
    m = json.loads(line)
    id = m.get("id")
    method = m.get("method")
    params = m.get("params", {})
    if method is None:
        if id is not None and id == waiting:
            waiting = None
            run_steps()
    elif method == "initialize":
        answer(id, {"userAgent": "fake"})
    elif method == "account/read":
        account = None if scenario.get("signed_out") else {"type": "chatgpt"}
        answer(id, {"account": account, "requiresOpenaiAuth": True})
    elif method == "model/list":
        models = [listed_model(m) for m in scenario.get("models", [])]
        answer(id, {"data": models, "nextCursor": None})
    elif method == "skills/list":
        skills = [{"enabled": True, **s} for s in scenario.get("skills", [])]
        answer(id, {"data": [{"cwd": "", "skills": skills, "errors": []}]})
    elif method == "thread/start":
        answer(id, opened())
    elif method == "thread/resume":
        thread = params["threadId"]
        answer(id, opened())
        if tokens:
            report_tokens(tokens)
    elif method == "turn/start":
        turns += 1
        turn = f"turn-{os.getpid()}-{turns}"
        steps = substitute(pick(params), f"{os.getpid()}-{turns}")
        answer(id, {"turn": {"id": turn, "status": "inProgress"}})
        run_steps()
    elif method == "turn/steer":
        if scenario.get("ignore_steer"):
            continue
        if turn is None or scenario.get("refuse_steer"):
            fail(id, "no active turn to steer")
            continue
        answer(id, {"turnId": turn})
        item = {
            "type": "userMessage",
            "id": f"user-{id}",
            "clientId": params.get("clientUserMessageId"),
            "content": params["input"],
        }
        notify("item/started", {"item": item})
        notify("item/completed", {"item": item})
        if waiting == "steer":
            waiting = None
            run_steps()
    elif method == "turn/interrupt":
        answer(id, {})
        if turn is not None:
            end("interrupted")
    elif id is not None:
        fail(id, f"unknown method {method}")
