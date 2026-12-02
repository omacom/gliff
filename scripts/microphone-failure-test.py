#!/usr/bin/env python3
"""Exercise receiver failures with fake audio tools; no real audio session."""
import json
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parent.parent
RECEIVER = [str(ROOT / "target/debug/gliff-server"), "--microphone-stdio"]
PACTL = """#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
state = Path(os.environ["MOCK_STATE"])
data = json.loads(state.read_text())
args = sys.argv[1:]
data["commands"].append(args)
if args == ["get-default-source"]:
    if os.environ.get("MOCK_FAIL_DEFAULT"):
        state.write_text(json.dumps(data))
        sys.exit(1)
    print(data["default"])
elif args[0] == "load-module":
    print(11 if args[1] == "module-null-sink" else 12)
elif args[0] == "set-default-source":
    data["default"] = args[1]
state.write_text(json.dumps(data))
"""


def main():
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        state = tmp / "state.json"
        for name, body in [("pactl", PACTL), ("pacat", "#!/bin/sh\nexit 1\n")]:
            path = tmp / name
            path.write_text(body)
            path.chmod(0o700)
        env = dict(os.environ, PATH=f"{tmp}:{os.environ['PATH']}",
                   XDG_RUNTIME_DIR=directory, MOCK_STATE=str(state))

        def reset():
            state.write_text(json.dumps({"default": "physical_input", "commands": []}))

        reset()
        failed = subprocess.run(RECEIVER, input=b"", capture_output=True,
                                env=dict(env, MOCK_FAIL_DEFAULT="1"), timeout=5)
        data = json.loads(state.read_text())
        assert failed.returncode != 0 and failed.stdout == b""
        assert data["commands"] == [["get-default-source"]]
        print("PASS: default query failure does not create or select a virtual source")

        reset()
        receiver = subprocess.Popen(RECEIVER, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                    stderr=subprocess.PIPE, env=env)
        try:
            assert receiver.stdout.readline() == b"READY\n"
            receiver.stdin.write(bytes(28_800))
            receiver.stdin.flush()
            # Leave the input open: playback failure must terminate independently.
            assert receiver.wait(timeout=5) != 0
            data = json.loads(state.read_text())
            assert data["default"] == "physical_input"
            assert ["unload-module", "12"] in data["commands"]
            assert ["unload-module", "11"] in data["commands"]
            print("PASS: failed playback restores default and unloads both modules")
        finally:
            if receiver.poll() is None:
                receiver.stdin.close()
                receiver.kill()
                receiver.wait(timeout=5)


if __name__ == "__main__":
    main()
