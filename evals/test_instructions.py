"""Offline checks for the instruction experiment. No agent processes."""

import csv
import io
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import patch

import instructions as experiment


class Instructions(unittest.TestCase):
    def test_only_the_selected_instruction_changes(self):
        base = (experiment.ROOT / experiment.PROMPT).read_text()
        todo = experiment.variant(base, "todo")
        self.assertEqual(todo, "".join(line for line in base.splitlines(True)
                                       if "Track multi-step work in todo_write" not in line))
        subagents = experiment.variant(base, "subagents")
        self.assertEqual(subagents.replace(
            "fn claude_code_prompt() -> String {\n    PARTNER.to_string()",
            'fn claude_code_prompt() -> String {\n    ' + experiment.DELEGATING), base)
        for source, name in [(todo, "todo"), (subagents, "subagents"), (base * 2, "todo")]:
            with self.assertRaises(ValueError):
                experiment.variant(source, name)

    @patch("sys.stdout", new_callable=io.StringIO)
    def test_dry_by_default_with_identical_inputs(self, output):
        for name in experiment.TASKS:
            with patch("sys.argv", ["instructions.py", name]), \
                    patch("instructions.build", return_value="runner"), \
                    patch("instructions.subprocess.check_output", side_effect=["rev", ""]), \
                    patch("instructions.subprocess.run") as run:
                experiment.main()
            base, variant = [call.args[0] for call in run.call_args_list]
            self.assertIn("--dry-run", base)
            self.assertEqual(base[2:5], ["--label", "base", "--agentex"])
            self.assertEqual(variant[2:5], ["--label", name, "--agentex"])
            self.assertEqual(variant[5], base[5].with_name(name))
            self.assertEqual(base[6:], variant[6:])
            self.assertIn('effort = "high"', experiment.config(name))
            self.assertIn(experiment.MODELS[name][1], base)
            self.assertIn("effort=high revision=rev", output.getvalue())
            self.assertNotIn("--data-source", base)

    @patch("sys.stdout", new_callable=io.StringIO)
    def test_metrics_distinguish_missing_history_timeout_and_runner_error(self, log):
        with tempfile.TemporaryDirectory() as tmp, sqlite3.connect(":memory:") as db:
            db.execute("""CREATE TABLE runs (task, repeat, label, provider, engine, model,
                       harness_rev, task_commit, status, success, agent_exit, wall_secs,
                       input_tokens, cache_read_tokens, output_tokens, cost_usd, tool_calls,
                       subagents, run_dir)""")
            for i, status in enumerate(("ok", "failed", "timeout", "error")):
                db.execute("INSERT INTO runs (repeat,status,run_dir) VALUES (?,?,?)",
                           (i, status, tmp if i < 2 else str(Path(tmp) / "missing")))
            blocks = [{"type": "text", "text": "todo_write"},
                      {"type": "tool_use", "name": "todo_write"},
                      {"type": "tool_use", "name": "bash"}]
            (Path(tmp) / "session.json").write_text(json.dumps({
                "effort": "high", "history": [{"content": blocks}]}))
            output = io.StringIO()
            self.assertEqual(experiment.write_metrics(db, output), 1)
            self.assertIn("missing/error.txt", log.getvalue())
            rows = list(csv.DictReader(io.StringIO(output.getvalue())))
            self.assertEqual([r["status"] for r in rows], ["ok", "failed", "timeout"])
            self.assertEqual([r["todo_write"] for r in rows], ["1", "1", ""])
            self.assertEqual(rows[0]["effort"], "high")


if __name__ == "__main__":
    unittest.main()
