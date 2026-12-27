#!/usr/bin/env python3
"""A stand-in for ego lite's `ego-browser`, for tests of the live view.

Its folder holds what it does and did:
- `scene`: what the watching script sends, a JSON object per line, also those
  added while it runs: `{"head": {...}, "body": "base64", "times": 1}`, or
  `{"die": true}` to end at once.
- `open`: there while the chat has a page open.
- `hang`: there for a script that never connects nor ends.
- `calls`: a line for each call, and what the watching script was sent.
"""
import base64
import json
import os
import re
import select
import socket
import struct
import sys
import time

here = os.path.dirname(os.path.abspath(__file__))


def log(line):
    with open(os.path.join(here, "calls"), "a") as f:
        f.write(line + "\n")


def there(name):
    return os.path.exists(os.path.join(here, name))


if sys.argv[1:] == ["--version"]:
    print("ego-browser 1.2.3", file=sys.stderr)
    sys.exit(0)

script = sys.argv[3]
found = re.search(r'"socket":("[^"]*")', script)
if not found:
    log("look")
    if there("open"):
        print("agentex: page open")
    sys.exit(0)

log(f"start {os.getpid()}")
if there("hang"):
    time.sleep(60)
out = socket.socket(socket.AF_UNIX)
out.connect(json.loads(found[1]))
log("space " + re.search(r'"space":"([^"]*)"', script)[1])
sent = 0
while True:
    if select.select([out], [], [], 0.01)[0]:
        data = out.recv(65536)
        if not data:
            log("end")
            sys.exit(0)
        for line in data.decode().splitlines():
            log("view " + line)
    lines = []
    if there("scene"):
        with open(os.path.join(here, "scene")) as f:
            lines = [l for l in f.read().split("\n")[:-1] if l]
    for line in lines[sent:]:
        sent += 1
        step = json.loads(line)
        if step.get("die"):
            sys.exit(1)
        head = json.dumps(step["head"]).encode()
        body = base64.b64decode(step.get("body", ""))
        message = struct.pack(">II", len(head), len(body)) + head + body
        try:
            out.sendall(message * step.get("times", 1))
        except OSError:
            log("end")
            sys.exit(0)
