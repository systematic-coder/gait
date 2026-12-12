#!/usr/bin/env python3
"""Sealed-call timing smoke for gait (Linux/pop-os only; nothing hardcoded).

Runs a lane-shaped session against a scripted fake model: a scratch HOME, a
copy of the lane's gait.jsonc, N `shell` tool calls (`echo smoke-N`). Per-call
time is toolCall -> toolResult from the stderr event stream. Prints per-call
lines (`call N: <ms> ms, enforcement <ACTIVE|...>`) and a median. Scratch
files go under a temp dir, never the real gait dir.

    sealed-call-timing.py --gait PATH --lane-config gait.jsonc [--calls N]
                          [--budget-ms MS]

Exit 1 when any call's sandbox enforcement is not ACTIVE, or when the median
exceeds --budget-ms (if given).
"""
import argparse
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time

# pop-os / Linux only: the gait Linux sandbox (landlock) and the pop-os lane
# layout. Bail out early on anything else.
if not sys.platform.startswith("linux"):
    sys.exit("sealed-call-timing: Linux only")


def is_executable_file(path):
    try:
        st = os.stat(path)
        return stat.S_ISREG(st.st_mode) and (st.st_mode & (stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH))
    except OSError:
        return False


def wait_for_port(path, timeout=30.0):
    end = time.time() + timeout
    while time.time() < end:
        try:
            txt = open(path).read().strip()
            if txt:
                return int(txt)
        except OSError:
            pass
        time.sleep(0.05)
    raise RuntimeError("fake model did not write its port to " + path)


def run_checked(argv, env, what):
    r = subprocess.run(argv, env=env, capture_output=True, text=True)
    if r.returncode != 0:
        sys.stderr.write("sealed-call-timing: %s failed rc=%d\n%s\n%s\n"
                         % (what, r.returncode, r.stdout, r.stderr))
        sys.exit(1)
    return r


def main():
    ap = argparse.ArgumentParser(description="time sealed gait tool calls")
    ap.add_argument("--gait", required=True, help="path to the gait binary to time")
    ap.add_argument("--lane-config", required=True, help="path to the lane's gait.jsonc")
    ap.add_argument("--calls", type=int, default=5, help="number of shell tool calls to script (default 5)")
    ap.add_argument("--budget-ms", type=int, default=None, help="fail if the median call time exceeds this")
    ap.add_argument("--keep", action="store_true",
                    help="keep the scratch dir (stderr events, request log) and print its path")
    args = ap.parse_args()

    if not is_executable_file(args.gait):
        sys.exit("sealed-call-timing: --gait is not an executable file: " + args.gait)
    if not os.path.isfile(args.lane_config):
        sys.exit("sealed-call-timing: --lane-config is not a file: " + args.lane_config)
    # the fake model server: searched, not hardcoded. Candidates: next to this
    # script, its fake-model subdir, next to the lane config, and the standard
    # lane-trial checkout in the home dir.
    here = os.path.dirname(os.path.abspath(__file__))
    candidates = [
        os.path.join(here, "fake_model.py"),
        os.path.join(here, "fake-model", "fake_model.py"),
        os.path.join(here, os.pardir, "fake-model", "fake_model.py"),
        os.path.join(os.path.dirname(os.path.abspath(args.lane_config)), "fake_model.py"),
        os.path.expanduser("~/scratch/gait-lane-trial/fake-model/fake_model.py"),
    ]
    fake = next((c for c in candidates if os.path.isfile(c)), None)
    if fake is None:
        sys.exit("sealed-call-timing: cannot find fake_model.py next to the script")

    work = tempfile.mkdtemp(prefix="gait-sealed-timing-")
    gd, repo = os.path.join(work, "gd"), os.path.join(work, "repo")
    os.makedirs(repo)
    env = dict(os.environ)
    env.update({"GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t",
                "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t"})
    # a restricted (or hostile) ~/.gitconfig breaks both git and gait's own
    # git2-based boot; the scratch session needs no global config, so run
    # everything under a scratch HOME with an empty .gitconfig.
    home = os.path.join(work, "home")
    os.makedirs(home)
    open(os.path.join(home, ".gitconfig"), "w").close()
    env["HOME"] = home
    subprocess.run("git init -q && git -c core.hooksPath=/dev/null commit -q --allow-empty -m init",
                   shell=True, cwd=repo, env=env, check=True)
    run_checked([args.gait, "init", "--gait-dir", gd], env, "gait init")
    shutil.copy(args.lane_config, os.path.join(gd, "gait.jsonc"))
    run_checked([args.gait, "inference", "add", "--id", "fake",
                 "--model", "lmstudio/fake-model",
                 "--compaction-threshold-tokens", "100000",
                 "--gait-dir", gd], env, "gait inference add")

    script = [{"tool_call": {"name": "shell",
                             "arguments": {"cmd": "echo smoke-%d" % i, "reason": "smoke"}}}
              for i in range(args.calls)] + [{"done": "done"}]
    script_path = os.path.join(work, "script.json")
    with open(script_path, "w") as f:
        json.dump(script, f)

    srv = subprocess.Popen([sys.executable, fake, "--script", script_path,
                            "--log", os.path.join(work, "req.jsonl"),
                            "--ready-file", os.path.join(work, "port")])
    try:
        port = wait_for_port(os.path.join(work, "port"))
        env["LMSTUDIO_BASE_URL"] = "http://127.0.0.1:%d/v1" % port
        cfg_path = os.path.join(gd, "gait.jsonc")
        cfg = open(cfg_path).read()
        cfg = re.sub(r'"base_url":\s*"[^"]*"', '"base_url": "http://127.0.0.1:%d/v1"' % port, cfg)
        with open(cfg_path, "w") as f:
            f.write(cfg)

        t0 = time.time()
        r = subprocess.run([args.gait, "--gait-dir", gd, "--codebase", repo,
                            "--inference", "fake", "--auto-approve", "say hi"],
                           env=env, capture_output=True, text=True, timeout=300)
        wall = time.time() - t0
        with open(os.path.join(work, "stderr.txt"), "w") as f:
            f.write(r.stderr)
        with open(os.path.join(work, "stdout.txt"), "w") as f:
            f.write(r.stdout)

        calls, enforcement, last_ts = [], None, None
        for line in open(os.path.join(work, "stderr.txt")):
            try:
                e = json.loads(line)["event"]
            except Exception:
                continue
            pl = e["payload"]
            k = list(pl.keys())[0]
            if k == "toolCall":
                last_ts = int(e["ts"])
            elif k == "toolResult" and last_ts is not None:
                calls.append(int(e["ts"]) - last_ts)
                last_ts = None
            elif k == "sandboxApplied":
                enforcement = str(pl[k].get("enforcement", "?"))
                if enforcement.startswith("SANDBOX_ENFORCEMENT_"):
                    enforcement = enforcement[len("SANDBOX_ENFORCEMENT_"):]

        median = sorted(calls)[len(calls) // 2] if calls else None
        for i, ms in enumerate(calls):
            print("call %d: %d ms, enforcement %s" % (i, ms, enforcement or "?"))
        print("median: %s ms over %d calls, wall %.2fs, rc=%d"
              % (median, len(calls), wall, r.returncode))
        if len(calls) != args.calls:
            print("FAIL: expected %d calls, saw %d" % (args.calls, len(calls)))
            return 1
        if enforcement != "ACTIVE":
            print("FAIL: enforcement is %s, not ACTIVE" % enforcement)
            return 1
        if args.budget_ms is not None and median > args.budget_ms:
            print("FAIL: median %s ms exceeds budget %d ms" % (median, args.budget_ms))
            return 1
        return 0
    finally:
        srv.terminate()
        if args.keep:
            print("scratch dir kept: " + work)
        else:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main() or 0)