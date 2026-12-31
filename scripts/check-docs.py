"""Exit 0 for valid docs, 1 for invalid docs, 2 to run the full gate."""
import re
import subprocess
import sys


def git(*args):
    return subprocess.check_output(["git", "--no-replace-objects", *args])


def classify(base, head):
    # Use the PR's actual base, never a possibly stale tracking branch.
    if not all(re.fullmatch(r"[0-9a-f]{40}", sha) for sha in (base, head)):
        return None
    if git("rev-parse", "--is-shallow-repository") != b"false\n":
        return None
    bases = git("merge-base", "--all", base, head).splitlines()
    if len(bases) != 1:
        return None
    start = bases[0].decode()
    raw = git("diff", "--raw", "-z", "--no-renames", "--no-ext-diff",
              "--ignore-submodules=none", start, head, "--")
    if not raw or not raw.endswith(b"\0"):
        return None
    fields = raw[:-1].split(b"\0")
    if len(fields) % 2:
        return None
    paths = []
    for meta, path in zip(fields[::2], fields[1::2]):
        old, new, _, _, status = meta.split()
        if (old, new, status) not in (
            (b":100644", b"100644", b"M"),
            (b":000000", b"100644", b"A"),
        ):
            return None
        if not re.fullmatch(rb"README\.md|docs/[a-zA-Z0-9_-]+\.md", path):
            return None
        paths.append(path.decode())
    return start, paths


def check(base, head):
    try:
        result = classify(base, head)
        if result is None:
            return 2
        start, paths = result
        for path in paths:
            data = git("show", f"{head}:{path}")
            if not data.strip() or b"\0" in data:
                print(f"{path}: empty or binary", file=sys.stderr)
                return 1
            try:
                data.decode("utf-8")
            except UnicodeDecodeError:
                print(f"{path}: invalid UTF-8", file=sys.stderr)
                return 1
        print("Checked nonempty UTF-8 Markdown without NUL:", *paths)
        diff = subprocess.run([
            "git", "--no-replace-objects", "diff", "--check", start, head, "--"
        ])
        if diff.returncode:
            return 1 if diff.returncode == 2 else 2
        print("git diff --check passed")
        return 0
    except (ValueError, subprocess.CalledProcessError, OSError):
        return 2


if __name__ == "__main__":
    sys.exit(check(*sys.argv[1:]))
