"""Build and compare one prompt change outside the checkout. See docs/evals.md."""

import argparse
import csv
import json
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
PROMPT = Path("crates/agentex-core/src/prompt.rs")
TODO = "- Track multi-step work in todo_write, so progress is visible and no step gets dropped.\n"
DELEGATING = r'format!("{PARTNER}\n\n{DELEGATING}")'
EFFORT = "high"
REPEATS = 2
COMMON = ("investigate-data-dir", "no-act-passing-test", "bug-openai-cache-hit",
          "feature-resume-prefix", "parallel-env-vars")
TASKS = {"todo": COMMON, "subagents": COMMON + ("parallel-tool-audit",)}
MODELS = {"todo": ("deepseek", "deepseek-flash"), "subagents": ("claude-code", "sonnet")}


def variant(source, name):
    old, new = {
        "todo": (TODO, ""),
        "subagents": (DELEGATING, "PARTNER.to_string()"),
    }[name]
    if source.count(old) != 1:
        raise ValueError(f"expected exactly one {name} instruction in {PROMPT}")
    return source.replace(old, new)


def build(directory, name, rev):
    # Use one exported tree and a private Cargo target. Save the stock CLI
    # and runner before rebuilding with the one substitution.
    archive = directory / "source.tar"
    subprocess.run(["git", "archive", "-o", archive, rev], cwd=ROOT, check=True)
    subprocess.run(["tar", "-xf", archive], cwd=directory, check=True)
    prompt = directory / PROMPT
    changed = variant(prompt.read_text(), name)
    target = directory / "build"
    cargo = ["cargo", "build", "--locked", "--release", "--target-dir", target,
             "-p", "agentex-cli", "-p", "agentex-eval"]
    subprocess.run(cargo, cwd=directory, check=True)
    cli = target / "release/agentex"
    shutil.copy2(cli, directory / "base")
    runner = directory / "agentex-eval"
    shutil.copy2(target / "release/agentex-eval", runner)
    prompt.write_text(changed)
    subprocess.run(cargo, cwd=directory, check=True)
    shutil.copy2(cli, directory / name)
    return runner


def config(name):
    provider, model = MODELS[name]
    api = ('api = "openai"\nbase_url = "https://api.deepseek.com"\n'
           'api_key_env = ["DEEPSEEK_API_KEY"]' if name == "todo" else
           'api = "claude-code"\nbase_url = "claude"\ncontext_window = 1000000')
    return f"""default = "{provider}"
check_updates = false
[providers.{provider}]
{api}
model = "{model}"
effort = "{EFFORT}"
"""


def commands(runner, directory, work, name, rev, live):
    provider, model = MODELS[name]
    shared = [
        "--repo", ROOT, "--tasks", directory / "evals/tasks.toml",
        "--harness-rev", rev, "--config-source", directory / "config",
        "--work", work, "--db", work / "evals.sqlite",
        "--provider", provider, "--model", model, "--note", f"effort={EFFORT}",
        "--only", ",".join(TASKS[name]), "--repeat", str(REPEATS),
    ]
    if not live:
        shared.append("--dry-run")
    return [[runner, "run", "--label", label, "--agentex", directory / label, *shared]
            for label in ("base", name)]


def write_metrics(db, output):
    """Supplement report with individual runs and observed todo_write calls."""
    db.row_factory = sqlite3.Row
    rows = db.execute("""
        SELECT task, repeat, label, provider, engine, model, harness_rev, task_commit,
               status, success, agent_exit,
               wall_secs, input_tokens, cache_read_tokens, output_tokens, cost_usd,
               tool_calls, subagents, run_dir FROM runs ORDER BY task, repeat, label
    """)
    writer = csv.writer(output)
    writer.writerow([col[0] for col in rows.description] + ["effort", "todo_write"])
    errors = 0
    for row in rows:
        session = Path(row["run_dir"]) / "session.json"
        effort = todos = None
        if row["status"] == "error":
            errors += 1
            print(f"Runner error: {session.parent / 'error.txt'}")
            continue
        if session.exists():
            data = json.loads(session.read_text())
            effort = data.get("effort")
            todos = sum(block["type"] == "tool_use" and block["name"] == "todo_write"
                        for msg in data["history"] for block in msg["content"])
        writer.writerow([*row, effort, todos])
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("name", choices=TASKS)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dry-run", action="store_true", help="list both arms (default)")
    mode.add_argument("--live", type=Path, metavar="NEW_DIR", help="spend provider quota")
    parser.add_argument("--reverse", action="store_true", help="run the variant first")
    args = parser.parse_args()
    rev = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    if subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT):
        parser.error("run from a clean checkout so the experiment matches HEAD")

    with tempfile.TemporaryDirectory(prefix="agentex-instructions-") as tmp:
        directory = Path(tmp).resolve()
        work = args.live.resolve() if args.live else directory / "work"
        work.mkdir(mode=0o700, parents=True, exist_ok=False)
        runner = build(directory, args.name, rev)
        (directory / "config").mkdir()
        (directory / "config/config.toml").write_text(config(args.name))
        plan = commands(runner, directory, work, args.name, rev, bool(args.live))
        print(f"model={MODELS[args.name][1]} effort={EFFORT} revision={rev}", flush=True)
        for command in reversed(plan) if args.reverse else plan:
            subprocess.run(command, check=True)
        if args.live:
            db = work / "evals.sqlite"
            with sqlite3.connect(db) as conn, (work / "runs.csv").open("w", newline="") as out:
                errors = write_metrics(conn, out)
            if errors:
                raise SystemExit(f"{errors} runner error(s), skipping unpaired report")
            subprocess.run([runner, "report", "base", args.name, "--db", db], check=True)


if __name__ == "__main__":
    main()
