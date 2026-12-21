"""Stands in for an agent that speaks the Agent Client Protocol, like
`devin acp`, in tests: it speaks ACP (JSON-RPC 2.0, one message per line)
over stdio, and plays the scenario `--scenario` names, a JSON file:

- `log`: where every line the client sends is appended.
- `log_acp_args`: when true, logs `{"acp_args": [...]}` on `acp` startup.
- `session_id`: what session/new answers with.
- `model`, `models`: the model config option's current value and its
  options, as `{"value", "name"}`.
- `model_id`: the session's `models.currentModelId`, for an agent like
  Antigravity that has its models there. session/set_model is answered
  either way.
- `load`: the updates session/load replays before it answers.
- `start_mode`: the mode that session/new and session/load report with a
  `current_mode_update` right after they answer.
- `echo_mode`: when true, session/set_mode sends a `current_mode_update`
  with the new mode before it answers.
- `gate`: session/new waits until this file exists, for up to 10 s.
- `ask_on_new`: a request method that session/new sends before it
  answers; it answers once the client has replied.
- `plan_file`: `{"path", "text"}`, written at the start.
- `prompts`: what a session/prompt does: the first entry whose `mode`
  (if any) is the mode set last and whose `match` (if any) is in the
  prompt's JSON. Its `steps` run in order:
  - `{"update": U}` sends a session/update with U.
  - `{"notify": METHOD, "params": P}` sends a notification.
  - `{"request": METHOD, "params": P}` sends a request and waits for the
    client's reply; with `"wait": false`, the steps go on without it and
    the reply is only logged.
  - `{"end": REASON}` answers the prompt with that stop reason, and with
    `"usage": U` its usage; the steps after it still run.
  - `{"sleep": SECONDS}` waits before the next step.
  - `{"stderr": TEXT}` writes TEXT to stderr.
  - `{"exit": true}` exits without answering.

Steps that run out without an `end` leave the prompt running.

session/cancel answers the running prompt with `cancelled`. In every
string of a step, `{turn}` becomes an ID unique to the prompt.

With `--version`, it prints the scenario's `version`, else 1.5.23, the
way `agy --version` does.

Run with a command other than `acp`, it stands in for `agy`'s other
commands: the command's words are logged as `{"command": [...]}`,
`models` prints the scenario's `models` the way `agy models` does, or
fails with `models_error` if there is one, and anything else, like
`conversations clean`, does nothing.
"""

import argparse
import json
import os
import sys
import time

parser = argparse.ArgumentParser()
parser.add_argument("--scenario", required=True)
parser.add_argument("command", nargs=argparse.REMAINDER)
# argparse takes `--version` for an option, not the start of the command.
args, unknown = parser.parse_known_args()
if unknown not in ([], ["--version"]):
    parser.error(f"unrecognized arguments: {' '.join(unknown)}")
with open(args.scenario) as f:
    scenario = json.load(f)


def log(line):
    with open(scenario["log"], "a") as f:
        f.write(line)


if unknown == ["--version"]:
    print(scenario.get("version", "1.5.23"))
    sys.exit(0)

if args.command[:1] not in ([], ["acp"]):
    log(json.dumps({"command": args.command}) + "\n")
    if args.command == ["models"]:
        if "models_error" in scenario:
            sys.exit(f"Error: {scenario['models_error']}")
        print("Fetching available models...")
        for model in scenario.get("models", []):
            print(f"{model['value']}\t{model['name']}")
    sys.exit(0)

if scenario.get("log_acp_args"):
    log(json.dumps({"acp_args": args.command}) + "\n")


if "plan_file" in scenario:
    # Another fake agent, e.g. the one the server starts to list models,
    # can write the file while the server reads it for a session's plan.
    # Replacing it in one step means it's never read empty.
    path = scenario["plan_file"]["path"]
    tmp = f"{path}.{os.getpid()}"
    with open(tmp, "w") as f:
        f.write(scenario["plan_file"]["text"])
    os.replace(tmp, path)


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def answer(id, result):
    send({"jsonrpc": "2.0", "id": id, "result": result})


def update(u):
    params = {"sessionId": scenario.get("session_id", ""), "update": u}
    send({"jsonrpc": "2.0", "method": "session/update", "params": params})


def report_start_mode():
    if "start_mode" in scenario:
        update(
            {
                "sessionUpdate": "current_mode_update",
                "currentModeId": scenario["start_mode"],
            }
        )


def config_options(listed):
    model = {"id": "model", "currentValue": scenario.get("model", "swe-2")}
    if listed:
        model["options"] = scenario.get("models", [])
    return [model]


def session(result):
    """`result` with the session's `models`, if the scenario has them."""
    if "model_id" in scenario:
        result["models"] = {"currentModelId": scenario["model_id"]}
    return result


def substitute(value, turn):
    if isinstance(value, str):
        return value.replace("{turn}", turn)
    if isinstance(value, list):
        return [substitute(v, turn) for v in value]
    if isinstance(value, dict):
        return {k: substitute(v, turn) for k, v in value.items()}
    return value


mode = None
prompts = 0
requests = 0
# The running prompt's id, the steps it has left, and the id of the
# request whose reply they wait for.
prompt = None
steps = []
waiting = None


def run_steps():
    global prompt, waiting, requests
    while steps and waiting is None:
        step = steps.pop(0)
        if "update" in step:
            update(step["update"])
        elif "notify" in step:
            params = step.get("params", {})
            send({"jsonrpc": "2.0", "method": step["notify"], "params": params})
        elif "request" in step:
            requests += 1
            id = f"{step['request']}-{requests}"
            request = {"jsonrpc": "2.0", "id": id, "method": step["request"]}
            send(dict(request, params=step.get("params", {})))
            if step.get("wait", True):
                waiting = id
        elif "end" in step:
            result = {"stopReason": step["end"]}
            if "usage" in step:
                result["usage"] = step["usage"]
            answer(prompt, result)
            prompt = None
        elif "sleep" in step:
            time.sleep(step["sleep"])
        elif "stderr" in step:
            sys.stderr.write(step["stderr"] + "\n")
            sys.stderr.flush()
        elif step.get("exit"):
            sys.exit(0)


def pick(params):
    text = json.dumps(params.get("prompt", []))
    for p in scenario.get("prompts", []):
        if p.get("mode", mode) == mode and p.get("match", "") in text:
            return p["steps"]
    return [{"end": "end_turn"}]


for line in sys.stdin:
    log(line)
    m = json.loads(line)
    id = m.get("id")
    method = m.get("method")
    params = m.get("params", {})
    if method is None:
        if id is not None and id == waiting:
            waiting = None
            run_steps()
    elif method == "initialize":
        answer(id, {"protocolVersion": 1})
    elif method == "session/new":
        # A gate that never opens ends the fake rather than leave it
        # behind.
        deadline = time.monotonic() + 10
        while "gate" in scenario and not os.path.exists(scenario["gate"]):
            if time.monotonic() > deadline:
                sys.exit(1)
            time.sleep(0.01)
        if "ask_on_new" in scenario:
            send({"jsonrpc": "2.0", "id": "new-1", "method": scenario["ask_on_new"]})
            for reply in sys.stdin:
                log(reply)
                if json.loads(reply).get("id") == "new-1":
                    break
        answer(
            id,
            session(
                {
                    "sessionId": scenario.get("session_id", "fake-session"),
                    "configOptions": config_options(True),
                }
            ),
        )
        report_start_mode()
    elif method == "session/load":
        for u in scenario.get("load", []):
            update(u)
        answer(id, session({"configOptions": config_options(False)}))
        report_start_mode()
    elif method == "session/set_mode":
        mode = params.get("modeId")
        if scenario.get("echo_mode"):
            update({"sessionUpdate": "current_mode_update", "currentModeId": mode})
        answer(id, {})
    elif method == "session/set_config_option":
        answer(id, {"configOptions": config_options(False)})
    elif method in ("session/delete", "session/set_model"):
        answer(id, {})
    elif method == "session/prompt":
        prompts += 1
        prompt = id
        steps = substitute(pick(params), f"{os.getpid()}-{prompts}")
        run_steps()
    elif method == "session/cancel":
        if prompt is not None:
            answer(prompt, {"stopReason": "cancelled"})
        prompt, steps, waiting = None, [], None
    elif id is not None:
        send(
            {
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "unknown method"},
            }
        )
