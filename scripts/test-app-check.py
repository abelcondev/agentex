"""Tests for app-check.sh and its plan and evidence: scripts/test-app-check.py

Each test works in a small throwaway repo with fake `gh`, `cargo` and `perf.sh`.
"""
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

sys.dont_write_bytecode = True
SCRIPTS = os.path.dirname(os.path.abspath(__file__))


def load(name):
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), f"{SCRIPTS}/{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


plan, evidence = load("check-plan"), load("check-evidence")

SIDEBAR = """use crate::icons::Lucide;
/// A shortcut.
pub(crate) fn kbd(keys: &'static str, p: &Palette) -> Div {
    div().px(px(5.)).rounded(style::RADIUS_XS).child(keys)
}
impl App {
    fn view(&self, p: &Palette) -> Div {
        // A comment.
        let limit = 3;
        if self.name == "Other" { self.stop() }
        div().child("Open folder").child(kbd("O", &p)).tooltip("Shared")
            .child(Icon::new(Lucide::Plus)).label("Shared").child("Part of a title")
            .id("open").debug_selector(|| format!("open-{}", self.id))
    }
}
#[cfg(test)]
mod tests {
    #[test]
    fn shows() { assert!(text().contains("of a title")); }
}
"""
# Draws text and has no tests. Those that look at it are in `talk`.
HELP = """pub fn hint(text: &'static str, p: &Palette) -> Div { div().child(text) }
fn view(p: &Palette) -> Div { row().child("Read the guide").debug_selector(|| "help-row".into()) }
"""
TALK = """fn hold(c: &Config) { c.voice.wait() }
#[cfg(test)]
pub(crate) mod tests {
    mod window;
    #[gpui_kit::test]
    fn holds() { assert!(label().contains(r#"Say "stop""#)); }
}
"""
CONFIG = """pub struct Config { pub voice: Voice }
pub struct Voice { pub pause: u64, pub level: i32, pub speak: bool, pub name: String }
impl Default for Voice {
    fn default() -> Self {
        Self { pause: 1000, level: -45, speak: true, name: "a".into() }
    }
}
impl Voice { pub fn wait(&self) -> u64 { let x = Y { pause: 7 }; self.pause } }
#[cfg(test)]
mod tests { #[test] fn pause() { assert_eq!(Voice::default().pause, 1000); } }
"""
FILES = {
    ".gitignore": "/target\n",
    "README.md": "app\n",
    "docs/guide.md": "guide\n",
    "Cargo.toml": "[workspace]\n",
    "crates/agentex-app/Cargo.toml": "[package]\n",
    "crates/agentex-app/src/main.rs":
        "mod help;\nmod icons;\nmod plain;\nmod settings;\nmod sidebar;\nmod talk;\nfn main() { talk::Voice::new(); Event::Voice; }\n",
    "crates/agentex-app/src/icons.rs":
        "icon_assets!(ExtraIcons, [CirclePlus, Hash]);\nconst STROKE: f32 = 1.5;\n",
    "crates/agentex-app/src/settings.rs":
        "mod level;\nfn save(voice: Voice) {}\n#[cfg(test)]\nmod tests;\n",
    "crates/agentex-app/src/settings/level.rs": "fn shown(db: i32) -> bool { db == -45 }\n",
    "crates/agentex-app/src/settings/tests.rs": "#[test]\nfn saves() {}\n",
    "crates/agentex-app/src/sidebar.rs": SIDEBAR,
    "crates/agentex-app/src/help.rs": HELP,
    "crates/agentex-app/src/plain.rs": "fn view() { row().child(\"Nothing yet\") }\n",
    "crates/agentex-app/src/talk.rs": TALK,
    "crates/agentex-app/src/talk/tests/window.rs":
        "#[gpui_kit::test]\nfn shows() { bounds(\"help-row\") }\n",
    "crates/agentex-app/src/orphan.rs": "fn nobody() {}\n",
    "crates/agentex-core/src/lib.rs": "pub mod config;\npub mod shell;\npub mod untested;\n",
    "crates/agentex-core/src/config.rs": CONFIG,
    "crates/agentex-core/src/shell.rs": "pub fn run() {}\n#[cfg(test)]\nmod tests { #[test] fn a() {} }\n",
    "crates/agentex-core/src/untested.rs": "pub fn run() {}\n",
    "crates/agentex-voice-input/src/lib.rs":
        "mod session;\nmod tests;\n",
    "crates/agentex-voice-input/src/session.rs":
        "fn turn() {}\n#[cfg(test)]\n#[path = \"session_tests.rs\"]\nmod tests;\n",
    "crates/agentex-voice-input/src/session_tests.rs": "#[test]\nfn turns() {}\n",
    # Named like tests, but the crate root compiles it into the product.
    "crates/agentex-voice-input/src/tests.rs": "fn real() {}\n",
    "crates/agentex-voice-output/src/lib.rs": "fn speak() {}\n",
    "crates/agentex-cli/src/main.rs": "fn main() {}\n",
}

CARGO = """#!/bin/sh
case "$*" in -vV|*--version) echo "cargo ${FAKE_VERSION:-1}"; exit ;; esac
echo "$*" >> "$LOG"
mkdir -p target/debug && echo "$*" > "target/debug/$1"
case "$*" in "${FAIL:-none}"*) exit 1 ;; esac
[ -z "$TOUCH" ] || echo changed >> README.md
case "$1" in test) echo "test result: ok. ${PASSED:-3} passed" ;; esac
"""
GH = """#!/bin/sh
case "$1" in
  pr) [ -z "$NO_PR" ] || exit 1; echo "1 $(git rev-parse HEAD) $BASE" ;;
  api) shift; printf '%s|' "$@" >> "$POSTS"; echo >> "$POSTS" ;;
esac
"""


class Repo(unittest.TestCase):
    def setUp(self):
        self.top = os.path.realpath(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.top)
        self.repo = f"{self.top}/repo"
        self.env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
        self.env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL="/dev/null",
                        PYTHONDONTWRITEBYTECODE="1")
        os.makedirs(self.repo)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.com")
        self.write(FILES)
        os.makedirs(f"{self.repo}/scripts")
        for name in ("app-check.sh", "check-docs.py", "check-plan.py", "check-evidence.py"):
            shutil.copy(f"{SCRIPTS}/{name}", f"{self.repo}/scripts/{name}")
        self.tool(f"{self.repo}/scripts/perf.sh", '#!/bin/sh\necho "stress $*" >> "$LOG"\n')
        self.base = self.commit()

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.repo, env=self.env, check=True,
                              stdout=subprocess.PIPE).stdout.decode().strip()

    def write(self, files):
        for path, text in files.items():
            path = f"{self.repo}/{path}"
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w") as file:
                file.write(text)

    def tool(self, path, text):
        with open(path, "w") as file:
            file.write(text)
        os.chmod(path, 0o755)

    def commit(self):
        self.git("add", "-A")
        self.git("commit", "-qm", "change", "--allow-empty")
        return self.git("rev-parse", "HEAD")

    def edit(self, path, *changes):
        with open(f"{self.repo}/{path}") as file:
            text = file.read()
        for old, new in changes:
            self.assertIn(old, text)
            text = text.replace(old, new, 1)
        self.write({path: text})


class Plan(Repo):
    def plan(self):
        """(level, {stage: command}) for everything since the base."""
        head = self.commit()
        done = subprocess.run([sys.executable, "scripts/check-plan.py", self.base, head],
                              cwd=self.repo, env=self.env, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE)
        if done.returncode:
            self.assertEqual(done.returncode, 2, done.stderr)
            self.assertEqual(done.stdout, b"")
            self.assertIn(b"full gate", done.stderr)
            return "full", {}
        lines = [line.split("\t") for line in done.stdout.decode().splitlines()]
        return lines[0][1], {line[1]: " ".join(line[2:]) for line in lines[1:]}

    def sidebar(self, *changes):
        self.edit("crates/agentex-app/src/sidebar.rs", *changes)
        return self.plan()

    def reset(self):
        self.git("reset", "-q", "--hard", self.base)

    def test_copy(self):
        level, stages = self.sidebar(('"Open folder"', '"Choose folder"'))
        self.assertEqual(level, "text")
        self.assertEqual(list(stages), ["fmt", "build", "app tests"])
        self.assertTrue(stages["app tests"].endswith("-- icons:: sidebar::"))

    def test_text_that_may_matter_is_a_module_change(self):
        for old, new in [
            ('"Other"', '"Another"'),  # compared
            ('.id("open")', '.id("close")'),  # an identifier, not shown
            ('"Part of a title"', '"A name"'),  # part of it is in a test
            ('"Open folder"', '"Say \\"stop\\""'),  # in a raw string of a test
            ("limit = 3", "limit = 4"),
            ('.child("Open folder")', ""),
        ]:
            with self.subTest(old):
                level, stages = self.sidebar((old, new))
                self.assertEqual(level, "module")
                self.assertEqual(list(stages), ["fmt", "build", "clippy", "test", "stress"])
                self.assertNotIn("voice", stages["test"])
                self.reset()

    def test_icons(self):
        self.edit("crates/agentex-app/src/icons.rs", ("Hash]", "Hash, Command]"))
        level, stages = self.sidebar(("Lucide::Plus", "Lucide::Command"))
        self.assertEqual(level, "text")
        self.assertNotIn("clippy", stages)
        self.edit("crates/agentex-app/src/icons.rs", ("1.5", "2.5"))
        self.assertEqual(self.plan()[0], "module+text")

    def test_drawing_function(self):
        """The shape of #555: a shortcut drawn with icons."""
        level, stages = self.sidebar(
            ("pub(crate) fn kbd(keys: &'static str, p", "fn kbd(key: &'static str, shift: bool, p"),
            (".child(keys)", ".when(shift, |row| row.child(Icon::new(Lucide::Up))).child(key)"),
            ('kbd("O", &p)', 'kbd("O", false, &p)'))
        self.assertEqual(level, "drawing")
        self.assertEqual(list(stages), ["fmt", "build", "clippy", "app tests"])

    def test_function_that_does_more_than_draw(self):
        for body in ("save(); ", "std::fs::remove_file(keys); ", "log!(keys); ",
                     "crate::state::set(1); ", "loop {} ", "unsafe { x() } "):
            with self.subTest(body):
                self.assertEqual(self.sidebar(("    div().px", f"    {body}div().px"))[0], "module")
                self.reset()
        for call in (".on_click(quit)", ".child(div().on_click(|_, _, cx| cx.quit()))",
                     ".when(true, move |row| row)", ".map(|cx| cx)"):
            with self.subTest(call):
                self.assertEqual(self.sidebar((".child(keys)", call + ".child(keys)"))[0], "module")
                self.reset()
        # Drawn by other modules too, which this PR doesn't touch.
        self.edit("crates/agentex-app/src/help.rs", ("div().child", "div().px(px(1.)).child"))
        self.assertEqual(self.plan()[0], "drawing")
        self.reset()
        self.edit("crates/agentex-app/src/plain.rs", ("row()", "hint()"))
        self.base = self.commit()
        self.edit("crates/agentex-app/src/help.rs", ("div().child", "div().px(px(1.)).child"))
        self.assertEqual(self.plan()[0], "module")
        self.reset()
        for params in ("keys: &'static str, cx: &mut App, p", "keys: impl Draw, p"):
            with self.subTest(params):
                self.assertEqual(self.sidebar(("keys: &'static str, p", params))[0], "module")
                self.reset()

    def test_comments_only(self):
        level, stages = self.sidebar(("// A comment.", "// Another one, \"quoted\"."))
        self.assertEqual((level, list(stages)), ("comments", ["fmt", "build", "clippy"]))
        self.reset()
        self.assertEqual(self.sidebar(("/// A shortcut.", "/// A key."))[0], "module")

    def test_default(self):
        config = "crates/agentex-core/src/config.rs"
        self.edit(config, ("pause: 1000, level: -45, speak: true",
                           "pause: 1500, level: -40, speak: false"), ("pause, 1000", "pause, 1500"))
        level, stages = self.plan()
        self.assertEqual(level, "default")
        self.assertEqual(list(stages), ["fmt", "build", "app tests", "core tests"])
        self.assertTrue(stages["core tests"].endswith("--lib --locked -- config::"))
        # `talk` reads the value through `Voice::wait`.
        self.assertTrue(stages["app tests"].endswith("-- icons:: settings:: talk::"))

    def test_default_read_by_the_crate_root(self):
        self.edit("crates/agentex-app/src/main.rs", ("fn main() {", "fn main() { hush(&config.voice);"))
        self.base = self.commit()
        self.edit("crates/agentex-core/src/config.rs", ("-45", "-40"))
        self.assertEqual(self.plan()[1]["test"], "cargo test -p agentex-app --locked")

    def test_view_tests_in_other_modules(self):
        self.edit("crates/agentex-app/src/help.rs", ("Read the guide", "See the guide"))
        level, stages = self.plan()
        self.assertEqual(level, "text")
        self.assertTrue(stages["app tests"].endswith("-- icons:: talk::tests::window::"))
        self.reset()
        # No test is known to look at this one.
        self.edit("crates/agentex-app/src/plain.rs", ("Nothing yet", "Nothing"))
        level, stages = self.plan()
        self.assertEqual((level, stages["test"]), ("text", "cargo test -p agentex-app --locked"))

    def test_tests_of_any_view_do_not_cover_one(self):
        self.edit("crates/agentex-app/src/talk/tests/window.rs",
                  ('bounds("help-row")', 'cx.debug_bounds(format!("{what}-{id}"))'))
        self.base = self.commit()
        self.edit("crates/agentex-app/src/plain.rs", ("Nothing yet", "Nothing"))
        self.assertEqual(self.plan()[1]["test"], "cargo test -p agentex-app --locked")
        self.reset()
        level, stages = self.sidebar(('"Open folder"', '"Choose folder"'))
        self.assertTrue(stages["app tests"].endswith("-- icons:: sidebar:: talk::tests::window::"))

    def test_blank_lines_are_linted(self):
        level, stages = self.sidebar(('"Open folder"', '"Choose folder"'),
                                     ("/// A shortcut.\n", "/// A shortcut.\n\n"))
        self.assertEqual((level, "clippy" in stages), ("text", True))

    def test_core_module_tests(self):
        self.edit("crates/agentex-core/src/shell.rs", ("run() {}", "run() { x() }"))
        self.assertTrue(self.plan()[1]["core tests"].endswith("--lib --locked -- shell::"))
        self.reset()
        self.edit("crates/agentex-core/src/untested.rs", ("run() {}", "run() { x() }"))
        self.assertTrue(self.plan()[1]["core tests"].endswith("--lib --locked"))

    def test_nested_test_modules(self):
        self.edit("crates/agentex-app/src/talk/tests/window.rs", ("help-row", "help-row-2"))
        self.assertEqual(self.plan()[0], "tests")

    def test_other_config_changes_are_module_changes(self):
        for old, new in [("pause: 7", "pause: 8"), ('"a"', '"b"'), ("level: -45", "level: 45"),
                         ("self.pause }", "self.pause + 1 }")]:
            with self.subTest(old):
                self.edit("crates/agentex-core/src/config.rs", (old, new))
                level, stages = self.plan()
                self.assertEqual(level, "module")
                self.assertIn("stress", stages)
                self.assertIn("-p agentex-app", stages["test"])
                self.reset()

    def test_default_with_its_module_tests_and_docs(self):
        """The shape of #553."""
        self.edit("crates/agentex-core/src/config.rs", ("-45", "-40"))
        self.edit("crates/agentex-app/src/settings/level.rs", ("-45", "Voice::default().level"))
        self.edit("crates/agentex-voice-input/src/session_tests.rs", ("{}", "{ turn() }"))
        self.write({"README.md": "new\n", "crates/agentex-voice-input/README.md": "new\n"})
        level, stages = self.plan()
        self.assertEqual(level, "default+docs+module+tests")
        self.assertEqual(list(stages), ["fmt", "build", "clippy", "core tests", "test"])
        self.assertEqual(stages["test"],
                         "cargo test -p agentex-app -p agentex-voice-input --locked")

    def test_dependents(self):
        self.edit("crates/agentex-voice-input/src/session.rs", ("{}", "{ x() }"))
        _, stages = self.plan()
        self.assertEqual(stages["test"],
                         "cargo test -p agentex-app -p agentex-voice-input --locked")
        self.assertNotIn("stress", stages)

    def test_test_only_follows_declarations_not_names(self):
        self.edit("crates/agentex-voice-input/src/session_tests.rs", ("{}", "{ turn() }"))
        level, stages = self.plan()
        self.assertEqual(level, "tests")
        self.assertEqual(stages["test"], "cargo test -p agentex-voice-input --locked")
        self.reset()
        self.edit("crates/agentex-voice-input/src/tests.rs", ("{}", "{ x() }"))
        self.assertEqual(self.plan()[0], "module")

    def test_full(self):
        for name, files in {
            "nothing": {},
            "manifest": {"Cargo.toml": "[workspace]\n\n"},
            "manifest and copy": {"crates/agentex-app/Cargo.toml": "[x]\n",
                                  "crates/agentex-app/src/sidebar.rs":
                                      SIDEBAR.replace("Open folder", "Choose folder")},
            "script": {"scripts/perf.sh": "true\n"},
            "undeclared": {"crates/agentex-app/src/orphan.rs": "fn other() {}\n"},
            "two crates": {"crates/agentex-core/src/shell.rs": "pub fn run() { x() }\n",
                           "crates/agentex-app/src/settings/level.rs": "fn a() {}\n"},
            "other crate": {"crates/agentex-cli/src/main.rs": "fn main() { x() }\n"},
            "fixture": {"crates/agentex-core/tests/fixtures/fake.py": "x\n"},
            "asset": {"crates/agentex-app/assets/a.svg": "<svg/>\n"},
            "syntax": {"crates/agentex-app/src/sidebar.rs": "fn a() { \" }\n"},
            "embedded docs": {"README.md": "new\n", "crates/agentex-app/src/settings/level.rs":
                              'const X: &str = include_str!("../../../../README.md");\n'},
        }.items():
            with self.subTest(name):
                self.write(files)
                self.assertEqual(self.plan()[0], "full")
                self.reset()

    def test_full_without_trustworthy_history(self):
        os.chmod(f"{self.repo}/crates/agentex-app/src/sidebar.rs", 0o755)
        self.assertEqual(self.plan()[0], "full")
        self.base = "1" * 40
        self.assertEqual(self.plan()[0], "full")
        self.base = ""
        self.assertEqual(self.plan()[0], "full")

    def test_tokens(self):
        source = """r#"a " b"# 'x' '\\'' &'a b"z" /* a /* b */ c */ 0..10 "\\"" // end"""
        self.assertEqual([text for _, text in plan.tokens(source)],
                         ['r#"a " b"#', "'x'", "'\\''", "&", "'a", 'b"z"', "0", ".", ".", "10",
                          '"\\""'])


class Gate(Repo):
    def setUp(self):
        super().setUp()
        bin = f"{self.top}/bin"
        os.makedirs(bin)
        self.tool(f"{bin}/cargo", CARGO)
        self.tool(f"{bin}/gh", GH)
        for name in ("rustc", "cmake"):
            self.tool(f"{bin}/{name}", '#!/bin/sh\necho "$0 1"\n')
        self.log, self.posts = f"{self.top}/log", f"{self.top}/posts"
        self.env.update(PATH=f"{bin}:{self.env['PATH']}", LOG=self.log, POSTS=self.posts,
                        BASE=self.base, CARGO_HOME=f"{self.top}/cargo")
        self.edit("crates/agentex-app/src/sidebar.rs", ('"Open folder"', '"Choose folder"'))
        self.commit()

    def check(self, *args, ok=True, **env):
        """What ran and what was posted."""
        for path in (self.log, self.posts):
            open(path, "w").close()
        done = subprocess.run(["scripts/app-check.sh", *args], cwd=self.repo,
                              env={**self.env, **env}, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT)
        self.out = done.stdout.decode()
        self.assertEqual(done.returncode == 0, ok, self.out)
        with open(self.log) as log, open(self.posts) as posts:
            return [line.split()[0] for line in log], posts.read().splitlines()

    ALL = ["fmt", "build", "test"]

    def test_reports_then_reuses(self):
        ran, posts = self.check()
        self.assertEqual(ran, self.ALL)
        self.assertEqual(len(posts), 2)
        self.assertIn("state=pending", posts[0])
        self.assertIn("state=success", posts[1])
        self.assertIn("description=text: ran fmt, build, app tests|", posts[1])
        ran, posts = self.check()
        self.assertEqual(ran, [])
        self.assertIn("description=text: ran nothing; reused fmt, build, app tests|", posts[1])
        self.assertIn("build: reused", self.out)

    def test_retry_runs_only_what_failed(self):
        ran, posts = self.check(ok=False, FAIL="test")
        self.assertEqual(ran, self.ALL)
        self.assertIn("state=failure", posts[-1])
        self.assertIn("app tests failed", posts[-1])
        # FAIL is part of the environment, so make the same run pass instead.
        self.tool(f"{self.top}/bin/cargo", CARGO.replace("FAIL:-none", "NEVER:-none"))
        ran, posts = self.check(FAIL="test")
        self.assertEqual(ran, ["test"])
        self.assertIn("ran app tests; reused fmt, build|", posts[-1])

    def test_anything_different_runs_again(self):
        self.check()
        self.assertEqual(self.check()[0], [])
        self.assertEqual(self.check(SOME_SETTING="1")[0], self.ALL)
        self.assertEqual(self.check(FAKE_VERSION="2")[0], self.ALL)
        os.makedirs(f"{self.top}/.cargo")
        with open(f"{self.top}/.cargo/config.toml", "w") as file:
            file.write("[build]\n")
        self.assertEqual(self.check()[0], self.ALL)
        self.assertEqual(self.check()[0], [])
        # Another base with the same diff, then another head.
        base = self.git("commit-tree", "-p", self.base, "-m", "x", f"{self.base}^{{tree}}")
        self.assertEqual(self.check(BASE=base)[0], self.ALL)
        self.commit()
        self.assertEqual(self.check()[0], self.ALL)

    def test_stale_or_damaged_evidence(self):
        self.check()
        store = f"{self.repo}/.git/app-check"
        for change in (lambda saved: {**saved, "finished": time.time() - evidence.MAX_AGE - 1},
                       lambda saved: {**saved, "finished": time.time() + 1000},
                       lambda saved: {**saved, "key": "0" * 64},
                       lambda saved: []):
            for name in os.listdir(store):
                with open(f"{store}/{name}") as file:
                    saved = json.load(file)
                with open(f"{store}/{name}", "w") as file:
                    json.dump(change(saved), file)
            self.assertEqual(self.check()[0], self.ALL)
        for name in os.listdir(store):
            open(f"{store}/{name}", "w").close()
        self.assertEqual(self.check()[0], self.ALL)

    def test_hidden_edits_are_not_trusted(self):
        self.check()
        self.git("update-index", "--assume-unchanged", "README.md")
        self.assertEqual(self.check()[0], self.ALL)
        self.git("update-index", "--no-assume-unchanged", "README.md")
        self.assertEqual(self.check()[0], [])
        with open(f"{self.repo}/.git/info/exclude", "a") as file:
            file.write("local.toml\n")
        self.write({"local.toml": "x"})
        self.assertEqual(self.check()[0], self.ALL)

    def test_worktrees_are_separate(self):
        self.check()
        other = f"{self.top}/other"
        self.git("worktree", "add", "-q", "--detach", other)
        self.repo = other
        self.assertEqual(self.check()[0], self.ALL)

    def test_dry_run_is_full_and_leaves_nothing(self):
        full = ["fmt", "build", "clippy", "test", "stress"]
        self.check()
        ran, posts = self.check("--dry-run")
        self.assertEqual((ran, posts), (full, []))
        shutil.rmtree(f"{self.repo}/.git/app-check")
        self.check("--dry-run")
        self.assertFalse(os.path.exists(f"{self.repo}/.git/app-check"))

    def test_unrecognized_change_is_full(self):
        self.write({"Cargo.toml": "[workspace]\n\n"})
        self.commit()
        ran, posts = self.check()
        self.assertEqual(ran, ["fmt", "build", "clippy", "test", "stress"])
        self.assertIn("description=full: ran fmt, build, clippy, test, stress|", posts[-1])

    def test_docs_only(self):
        self.git("reset", "-q", "--hard", self.base)
        self.write({"docs/guide.md": "new\n"})
        self.commit()
        ran, posts = self.check()
        self.assertEqual(ran, [])
        self.assertIn("Docs only", posts[0])

    def test_change_during_a_check(self):
        ran, posts = self.check(ok=False, TOUCH="1")
        self.assertEqual(ran, ["fmt"])
        self.assertIn("state=error", posts[-1])
        self.assertFalse(os.path.exists(f"{self.repo}/.git/app-check"))

    def test_filter_without_tests_fails(self):
        _, posts = self.check(ok=False, PASSED="0")
        self.assertIn("app tests failed", posts[-1])

    def test_refuses(self):
        self.check(ok=False, NO_PR="1")
        self.write({"README.md": "dirty\n"})
        self.assertEqual(self.check(ok=False), ([], []))


if __name__ == "__main__":
    unittest.main()
