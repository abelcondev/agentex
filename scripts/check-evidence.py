"""Remember which checks already passed, in this worktree's own Git directory.

  key BASE HEAD COMMAND...   print a key for the check's inputs, exit 2 if unsure
  passed KEY                 exit 0 when that check passed recently
  record KEY NAME            remember that it did

A key covers the commits, the command, the environment variables, the tools and
the configuration outside the repo. Anything unexpected means no reuse.
"""
import hashlib
import json
import os
import re
import subprocess
import sys
import time

MAX_AGE = 24 * 60 * 60
# Shell bookkeeping that differs between two runs typed one after the other.
IGNORED_ENV = {"_", "SHLVL", "PWD", "OLDPWD", "COLUMNS", "LINES"}
TOOLS = (
    ["rustc", "-vV"], ["cargo", "-vV"], ["cargo", "fmt", "--version"],
    ["cargo", "clippy", "--version"], ["cmake", "--version"], ["cc", "--version"],
    ["git", "--version"], ["python3", "--version"], ["uname", "-mrsv"],
)


def output(*command):
    return subprocess.run(command, check=True, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL).stdout


def clean_at(head):
    """Whether the worktree is exactly `head`, apart from `target/`."""
    git = ("git", "-c", "core.fsmonitor=false")
    if output(*git, "rev-parse", "HEAD").decode().strip() != head:
        return False
    status = output(*git, "status", "--porcelain", "-z", "--ignored", "--untracked-files=all")
    # Git lists an ignored folder's files one by one here.
    if any(entry and not entry.startswith(b"!! target/") for entry in status.split(b"\0")):
        return False
    # Files marked assume-unchanged or skip-worktree hide their edits.
    return all(line.startswith(b"H ") for line in output(*git, "ls-files", "-v").splitlines())


def configuration(root):
    """Settings outside the commit that Cargo and the tests' Git read."""
    home = os.environ.get("CARGO_HOME") or os.path.expanduser("~/.cargo")
    folders, folder = [home], os.path.dirname(root)
    while True:
        folders.append(os.path.join(folder, ".cargo"))
        if folder == os.path.dirname(folder):
            break
        folder = os.path.dirname(folder)
    for folder in folders:
        for name in ("config", "config.toml"):
            path = os.path.join(folder, name)
            if os.path.lexists(path):
                with open(path, "rb") as file:
                    yield path, hashlib.sha256(file.read()).hexdigest()
    for scope in ("--system", "--global"):
        found = subprocess.run(["git", "config", scope, "--list"], stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL)
        yield scope, hashlib.sha256(found.stdout).hexdigest()


def key(base, head, *command):
    if not command or not all(re.fullmatch(r"[0-9a-f]{40}", sha) for sha in (base, head)):
        return None
    if not clean_at(head):
        return None
    root = output("git", "rev-parse", "--show-toplevel").decode().rstrip("\n")
    tools = [output(*tool).decode() for tool in TOOLS]
    if sys.platform == "darwin":
        tools += [output("sw_vers").decode(), output("xcrun", "--show-sdk-version").decode(),
                  output("xcrun", "--show-sdk-path").decode()]
    env = sorted((k, v) for k, v in os.environ.items() if k not in IGNORED_ENV)
    inputs = [root, base, head, command, env, tools, list(configuration(root))]
    return hashlib.sha256(json.dumps(inputs).encode()).hexdigest()


def folder():
    # A linked worktree has its own, so evidence never crosses worktrees.
    return os.path.join(output("git", "rev-parse", "--absolute-git-dir").decode().rstrip("\n"),
                        "app-check")


def passed(key):
    if not re.fullmatch(r"[0-9a-f]{64}", key):
        return False
    with open(os.path.join(folder(), key + ".json")) as file:
        saved = json.load(file)
    return saved["key"] == key and 0 <= time.time() - saved["finished"] < MAX_AGE


def record(key, name):
    if not re.fullmatch(r"[0-9a-f]{64}", key):
        return
    store = folder()
    os.makedirs(store, mode=0o700, exist_ok=True)
    for old in os.listdir(store):
        path = os.path.join(store, old)
        if time.time() - os.path.getmtime(path) >= MAX_AGE:
            os.unlink(path)
    path = os.path.join(store, key + ".json")
    with open(f"{path}.{os.getpid()}", "w") as file:
        json.dump({"key": key, "name": name, "finished": time.time()}, file)
    os.replace(file.name, path)


def main(action, *args):
    try:
        if action == "key":
            found = key(*args)
            if found:
                print(found)
            return 0 if found else 2
        if action == "passed":
            return 0 if passed(*args) else 2
        if action == "record":
            record(*args)
            return 0
    except (ValueError, KeyError, TypeError, subprocess.CalledProcessError, OSError):
        pass
    return 2


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
