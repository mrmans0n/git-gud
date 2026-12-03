#!/usr/bin/env python3
"""Exit 0 to let the git call through; otherwise print the injected stderr and exit non-zero."""
import json, os, sys

fp = os.path.join(os.environ["FAKE_FORGE_STATE"], "fail.json")
a = ["git"] + sys.argv[1:]
line = " ".join(a)
table = json.load(open(fp))
for prefix in sorted(table, key=len, reverse=True):
    if not prefix.startswith("git "):
        continue
    if line == prefix or line.startswith(prefix + " "):
        spec = table[prefix]
        if spec.get("contains") and spec["contains"] not in line:
            continue
        if spec.get("skip", 0) > 0:
            spec["skip"] -= 1
            json.dump(table, open(fp, "w"), indent=1)
            continue
        times = spec.get("times")
        if times is not None:
            if times <= 0:
                continue
            spec["times"] = times - 1
            json.dump(table, open(fp, "w"), indent=1)
        sys.stderr.write(spec.get("stderr", "injected failure") + "\n")
        sys.exit(spec.get("code", 1) or 1)
sys.exit(0)
