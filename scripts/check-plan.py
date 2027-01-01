"""Print the checks a PR diff needs: `check-plan.py BASE HEAD`.

Output is tab separated: one `plan LEVEL REASON` line, then one
`stage NAME COMMAND...` line per check. Exit 0 with a plan, 2 when the caller
must run the full gate. Everything this file doesn't positively recognize is 2.

Changes are compared as Rust tokens, in the version of each file at the merge
base and at the head. See docs/performance.md for the rules.
"""
import importlib.util
import os
import posixpath
import re
import subprocess
import sys

_spec = importlib.util.spec_from_file_location(
    "check_docs", os.path.join(os.path.dirname(os.path.abspath(__file__)), "check-docs.py"))
docs = importlib.util.module_from_spec(_spec)
sys.dont_write_bytecode = True
_spec.loader.exec_module(docs)
git = docs.git

APP, CORE = "agentex-app", "agentex-core"
# What the macOS gate covers, and the crates that link each one.
DEPENDENTS = {
    APP: (),
    CORE: (APP,),
    "agentex-voice-input": (APP,),
    "agentex-voice-output": (APP,),
}
# Top-level app modules that opening saved chats and streaming text into them,
# which is what the stress run does (perf::stress), never calls. The rest run it.
OFF_STRESS = {"publish", "settings"}
DOC = re.compile(r"README\.md|docs/[A-Za-z0-9_-]+\.md|crates/[a-z-]+/README\.md")


class Full(Exception):
    """This diff needs the full gate."""


# ---- Rust tokens ----

TOKEN = re.compile(r"""
    (?P<space>\s+)
  | (?P<doc>//[/!][^\n]*)
  | (?P<comment>//[^\n]*)
  | (?P<raw>[bc]?r(?P<hashes>\#*)".*?"(?P=hashes))
  | (?P<str>"(?:[^"\\]|\\.)*")
  | (?P<bytes>[bc]"(?:[^"\\]|\\.)*")
  | (?P<char>b?'(?:[^'\\\n]|\\u\{[0-9a-fA-F_]+\}|\\x..|\\.)')
  | (?P<life>'[^\W\d]\w*)
  | (?P<num>\d\w*(?:\.\d\w*)?)
  | (?P<ident>(?:r\#)?[^\W\d]\w*)
  | (?P<punct>[^\w\s"'])
""", re.VERBOSE | re.DOTALL)


def tokens(source):
    """(kind, text) pairs. Plain comments are dropped: they can't change the
    build. Doc comments stay, since clippy reads them."""
    out, at = [], 0
    while at < len(source):
        if source.startswith("/*", at):
            end, depth = at + 2, 1
            while depth:
                mark = re.compile(r"/\*|\*/").search(source, end)
                if not mark:
                    raise Full("unterminated comment")
                depth += 1 if mark.group() == "/*" else -1
                end = mark.end()
            if source[at:at + 3] in ("/**", "/*!"):
                out.append(("doc", source[at:end]))
            at = end
            continue
        match = TOKEN.match(source, at)
        if not match:
            raise Full("unrecognized Rust syntax")
        if match.lastgroup not in ("space", "comment"):
            kind = "raw" if match.group("raw") is not None else match.lastgroup
            out.append((kind, match.group()))
        at = match.end()
    return out


def texts(toks):
    return [text for _, text in toks]


CLOSE = {"(": ")", "[": "]", "{": "}"}


def closing(toks, at):
    """Index of the bracket that closes the one at `at`."""
    stack = []
    for i in range(at, len(toks)):
        kind, text = toks[i]
        if kind != "punct":
            continue
        if text in CLOSE:
            stack.append(CLOSE[text])
        elif text in CLOSE.values():
            if not stack or stack.pop() != text:
                raise Full("unbalanced brackets")
            if not stack:
                return i
    raise Full("unbalanced brackets")


CFG_TEST = ["#", "[", "cfg", "(", "test", ")", "]"]


def split_tests(toks):
    """The tokens outside and inside items marked `#[cfg(test)]`."""
    words, code, tests, at = texts(toks), [], [], 0
    while at < len(toks):
        if words[at:at + 7] != CFG_TEST:
            code.append(toks[at])
            at += 1
            continue
        end = at + 7
        while words[end:end + 2] == ["#", "["]:
            end = closing(toks, end + 1) + 1
        # The item ends at its `;`, its `{ ... }` or, for a field, its `,`.
        while end < len(toks) and words[end] not in (";", ",", "{", "}"):
            end = closing(toks, end) + 1 if words[end] in ("(", "[") else end + 1
        if words[end:end + 1] == ["{"]:
            end = closing(toks, end)
        elif words[end:end + 1] == ["}"]:
            end -= 1
        tests += toks[at:end + 1]
        at = end + 1
    return code, tests


def blank_lines(source):
    """Where the blank lines are: clippy rejects one after a doc comment."""
    return [not line.strip() for line in source.splitlines()]


def has_tests(toks):
    """Whether an attribute like `#[test]` or `#[gpui_kit::test]` is here."""
    words = texts(toks)
    return any(word == "test" and words[i + 1:i + 2] in (["]"], ["("])
               and (words[i - 2:i] == ["#", "["] or words[i - 1] == ":")
               for i, word in enumerate(words))


def strings(toks):
    """What the string literals say, whichever way they are written."""
    found = []
    for kind, text in toks:
        if kind in ("str", "raw", "bytes"):
            text = re.sub(r'^[bcr]*#*"|"#*$', "", text)
            found.append(text if kind == "raw" else re.sub(r'\\(["\\])', r"\1", text))
    return found


# ---- The tree at one revision ----

# Both revisions share most files, so these are kept by blob.
SOURCES, TOKENS = {}, {}


def load(blobs):
    wanted = sorted(blobs - SOURCES.keys())
    raw = subprocess.run(["git", "--no-replace-objects", "cat-file", "--batch"], check=True,
                         input="".join(f"{b}\n" for b in wanted).encode(),
                         stdout=subprocess.PIPE).stdout
    at = 0
    for blob in wanted:
        line = raw.index(b"\n", at)
        name, kind, size = raw[at:line].decode().split()
        if (name, kind) != (blob, "blob"):
            raise Full("missing history")
        at = line + 1 + int(size)
        SOURCES[blob] = raw[line + 1:at].decode("utf-8")
        at += 1


class Tree:
    def __init__(self, rev):
        self.rev = rev
        listed = git("ls-tree", "-r", "-z", rev, "--", "crates").decode("utf-8")
        entries = (entry.split("\t", 1) for entry in listed.split("\0") if entry)
        self.paths = {path: meta.split()[2] for meta, path in entries}
        load({blob for path, blob in self.paths.items() if path.endswith(".rs")})
        self.modules = {}
        for path in self.paths:
            match = re.fullmatch(r"(crates/[a-z-]+/src/)(lib|main)\.rs", path)
            if match:
                self.walk(path, match[1], (), False)

    def tokens(self, path):
        blob = self.paths[path]
        if blob not in TOKENS:
            TOKENS[blob] = tokens(SOURCES[blob])
        return TOKENS[blob]

    def walk(self, path, folder, name, test):
        """Record the module path of every file and whether only tests see it.
        Follows `mod x;` declarations, so a file's own name proves nothing."""
        known = self.modules.get(path)
        if known:
            # Declared twice: it is test-only when both places are.
            self.modules[path] = (known[0], known[1] and test)
            return
        self.modules[path] = (name, test)
        self.declared(path, self.tokens(path), folder, name, test, posixpath.dirname(path))

    def declared(self, path, toks, folder, name, test, beside):
        words = texts(toks)
        attrs, i = [], 0
        while i < len(words):
            word = words[i]
            if word == "#" and words[i + 1:i + 2] == ["["]:
                end = closing(toks, i + 1)
                attrs.append(words[i:end + 1])
                i = end + 1
                continue
            if word == "mod" and words[i + 2:i + 3] in ([";"], ["{"]):
                child = words[i + 1]
                inner = (f"{folder}{child}/", name + (child,), test or CFG_TEST in attrs)
                if words[i + 2] == "{":
                    end = closing(toks, i + 2)
                    self.declared(path, toks[i + 3:end], *inner, f"{folder}{child}")
                    i, attrs = end + 1, []
                    continue
                given = [a[4] for a in attrs if a[2:4] == ["path", "="]]
                options = ([posixpath.normpath(posixpath.join(beside, given[0].strip('"')))]
                           if given else [f"{folder}{child}.rs", f"{folder}{child}/mod.rs"])
                for option in options:
                    if option in self.paths:
                        self.walk(option, *inner)
            if word in CLOSE:
                # `pub(crate) mod` keeps its attributes, a body has its own.
                i, attrs = closing(toks, i) + 1, attrs if words[i - 1:i] == ["pub"] else []
                continue
            if word != "pub":
                attrs = []
            i += 1


# ---- Changes that can only alter what is drawn ----

# Methods that only draw the text they get.
TEXT_METHODS = {"child", "label", "tooltip", "placeholder"}
# What a drawing function may call by name or path, and its methods: styling only.
DRAWING = {
    "div", "h_flex", "v_flex", "px", "rems", "relative", "svg", "Icon::new",
    "SharedString::from", "crate::fonts::mono",
}
DRAWING_PATH = re.compile(r"(?:Lucide|FontWeight|style)::\w+")
DRAWING_METHOD = re.compile(
    r"(?:child|children|when|to_string|hairline_ring|raised_shadow|type_style|small|medium|truncate)"
    r"|(?:bg|border|flex|font|gap|h|items|justify|line|max|mb|min|ml|mr|mt|mx|my|opacity|overflow"
    r"|p|pb|pl|pr|pt|px|py|rounded|shadow|size|text|w|whitespace)(?:_\w+)?")
PLAIN_TYPES = {
    "&", "'static", "str", "bool", "Palette", "Pixels", "Lucide", "SharedString",
    "String", "usize", "u32", "f32",
}
FORBIDDEN = {"unsafe", "loop", "while", "for", "static", "extern", "self", "fn", "return", "move", "!"}


def drawing_functions(toks):
    """Free functions that build a `Div` from plain values and do nothing else:
    {name: (start, end)}, attributes and doc comments left outside."""
    words, found, depth = texts(toks), {}, 0
    for i, word in enumerate(words):
        if toks[i][0] != "punct":
            if word != "fn" or depth or words[i + 2:i + 3] != ["("]:
                continue
            close = closing(toks, i + 2)
            if words[close + 1:close + 5] != ["-", ">", "Div", "{"]:
                continue
            end = closing(toks, close + 4)
            params = words[i + 3:close]
            types = [w for j, w in enumerate(params)
                     if w not in (",", ":") and params[j + 1:j + 2] != [":"]]
            if set(types) <= PLAIN_TYPES and only_draws(toks[close + 5:end]):
                start = i
                if words[i - 4:i] == ["pub", "(", "crate", ")"]:
                    start = i - 4
                elif words[i - 1:i] == ["pub"]:
                    start = i - 1
                name = words[i + 1]
                # Two with one name (behind a cfg) can't be told apart.
                found[name] = None if name in found else (start, end + 1)
        elif word in CLOSE:
            depth += 1
        elif word in CLOSE.values():
            depth -= 1
    return {name: span for name, span in found.items() if span}


def only_draws(body):
    words = texts(body)
    if FORBIDDEN & set(words):
        return False
    calls, i = [], 0
    while i < len(body):
        kind, word = body[i]
        if kind == "punct":
            if word in CLOSE:
                calls.append(words[i - 2:i] if i > 1 else [])
            elif word in CLOSE.values():
                calls.pop()
            elif word == "|":
                # Only `.when(condition, |element| ...)`. Any other closure could
                # be an event handler, which gets a context.
                if (calls[-1:] != [[".", "when"]] or words[i - 1] != ","
                        or body[i + 1][0] != "ident" or words[i + 2] != "|"):
                    return False
                i += 3
                continue
            i += 1
            continue
        if kind != "ident":
            i += 1
            continue
        if words[i - 1:i] == ["."]:
            if words[i + 1:i + 2] in (["("], [":"]) and not DRAWING_METHOD.fullmatch(word):
                return False
            i += 1
            continue
        path, j = word, i + 1
        while words[j:j + 2] == [":", ":"]:
            if j + 2 >= len(body) or body[j + 2][0] != "ident":
                return False
            path += "::" + words[j + 2]
            j += 3
        called = words[j:j + 1] == ["("]
        if ("::" in path or called) and path not in DRAWING and not DRAWING_PATH.fullmatch(path):
            return False
        i = j
    return True


def without_drawing(toks, functions):
    """`toks` with these functions, their doc comments and the arguments of
    calls to them removed, and the strings that went with them."""
    words, spans = texts(toks), sorted(functions.values())
    out, removed, i = [], [], 0
    while i < len(toks):
        if spans and spans[0][0] == i:
            while out and out[-1][0] == "doc":
                out.pop()
            start, i = spans.pop(0)
            removed += strings(toks[start:i])
            continue
        out.append(toks[i])
        # A call whose arguments are plain values: `name("x", true, &p)`.
        if (words[i] in functions and words[i - 1:i] != ["."] and words[i - 1:i] != [":"]
                and words[i + 1:i + 2] == ["("]):
            end = closing(toks, i + 1)
            args = toks[i + 2:end]
            if all(k in ("str", "num", "ident") or t in ("&", ",") for k, t in args):
                out += [("punct", "("), ("punct", ")")]
                removed += strings(args)
                i = end + 1
                continue
        i += 1
    return out, removed


def without_bundled_icons(toks):
    """`toks` with the names listed in `icon_assets!(ExtraIcons, [...])` removed."""
    words = texts(toks)
    head = ["icon_assets", "!", "(", "ExtraIcons", ",", "["]
    for i in range(len(words)):
        if words[i:i + 6] == head:
            end = closing(toks, i + 5)
            if any(k != "ident" and t != "," for k, t in toks[i + 6:end]):
                raise Full("unexpected icon list")
            return toks[:i + 6] + toks[end:]
    return toks


def swapped_icon(old, new, i):
    words = texts(new)
    return (old[i][0] == new[i][0] == "ident" and words[i - 3:i] == ["Lucide", ":", ":"]
            and words[i + 1:i + 2] == [")"]
            and (words[i - 8:i - 3] == ["Icon", ":", ":", "new", "("]
                 or words[i - 6:i - 3] == [".", "icon", "("]))


def swapped_text(old, new, i):
    words = texts(new)
    after = words[i + 1:i + 3]
    return (old[i][0] == new[i][0] == "str" and words[i - 3:i - 2] == ["."]
            and words[i - 2] in TEXT_METHODS and words[i - 1] == "("
            and (after[:1] == [")"] or after == [",", ")"]))


def presentation(old, new):
    """None unless old -> new only changes what is drawn. Otherwise the drawing
    functions that changed, and (old, new) texts."""
    old, new = without_bundled_icons(old), without_bundled_icons(new)
    functions = [drawing_functions(old), drawing_functions(new)]
    both = functions[0].keys() & functions[1].keys()
    changed = {name for name in both
               if texts(old[slice(*functions[0][name])]) != texts(new[slice(*functions[1][name])])}
    (old, before), (new, after) = (without_drawing(toks, {n: f[n] for n in changed})
                                   for toks, f in zip((old, new), functions))
    if len(old) != len(new):
        return None
    swaps = [(text, "") for text in set(before) ^ set(after)]
    for i, (a, b) in enumerate(zip(old, new)):
        if a == b or swapped_icon(old, new, i):
            continue
        if not swapped_text(old, new, i):
            return None
        swaps.append((*strings([a]), *strings([b])))
    return changed, swaps


# ---- Changes to a setting's default value ----

def changed_defaults(old, new):
    """The struct and field names whose literal changed in an `impl Default`, or
    None when anything else did. Only whole numbers and booleans count."""
    if len(old) != len(new):
        return None
    words, names = texts(new), set()
    regions = []
    for i in range(len(words)):
        if words[i:i + 3] == ["impl", "Default", "for"] and words[i + 4:i + 5] == ["{"]:
            regions.append((i, closing(new, i + 4), words[i + 3]))
    for i, (a, b) in enumerate(zip(old, new)):
        if a == b:
            continue
        plain = all(re.fullmatch(r"[0-9][0-9_]*", t) if k == "num" else t in ("true", "false")
                    for k, t in (a, b)) and a[0] == b[0]
        field = i - 2 if words[i - 1] == "-" else i - 1
        owner = [name for start, end, name in regions if start < i < end]
        if (not plain or not owner or words[field] != ":" or words[field - 1] == ":"
                or new[field - 1][0] != "ident" or words[field - 2] not in ("{", ",")
                or words[i + 1] not in (",", "}")):
            return None
        names |= {owner[0], words[field - 1]}
    return names


def readers(toks, names):
    """`names` plus every function here that uses one of them, directly or not:
    other files may only see the value through those."""
    words, bodies = texts(toks), []
    for i, word in enumerate(words):
        # `default` is how the value is made, and every type has one.
        if word == "fn" and words[i + 1] != "default":
            start = next(j for j in range(i, len(words)) if words[j] in ("{", ";"))
            if words[start] == "{":
                bodies.append((words[i + 1], set(words[i + 2:closing(toks, start)])))
    names, size = set(names), 0
    while len(names) != size:
        size = len(names)
        names |= {name for name, body in bodies if body & names}
    return names


def holders(toks, struct):
    """The fields of this file's structs that hold a `struct`."""
    words = texts(toks)
    return {words[i - 2] for i, word in enumerate(words)
            if word == struct and words[i - 1] == ":" and words[i - 2] != ":"
            and toks[i - 2][0] == "ident" and words[i + 1] in (",", "}")}


def files_using(tree, crate, names, fields):
    """The files of `crate` that mention any of `names` or read any of `fields`."""
    inside = {path: name for path, (name, _) in tree.modules.items()
              if path.startswith(f"crates/{crate}/src/")}
    # `voice::Voice` and `Event::Voice` name this crate's own items, not config's.
    own = {part for name in inside.values() for part in name} - {"config"}
    # The app's views have fields of their own with the same names. A view that
    # keeps a setting in one names the setting's type, so it is found by that.
    views = {"self", "this", "app"} if crate == APP else set()
    for path in inside:
        toks = tree.tokens(path)
        words = texts(toks)
        for i, (kind, text) in enumerate(toks):
            if (kind == "ident" and text in fields and words[i - 1] == "."
                    and words[i - 2] not in views):
                yield path
                break
            if kind != "ident" or text not in names:
                continue
            if text[0].isupper() and i > 2 and words[i - 2:i] == [":", ":"] \
                    and (words[i - 3] in own or words[i - 3][0].isupper()):
                continue
            yield path
            break


# ---- The plan ----

def changed_files(start, head):
    raw = git("diff", "--raw", "-z", "--no-renames", "--no-ext-diff",
              "--ignore-submodules=none", start, head, "--")
    if not raw.endswith(b"\0"):
        raise Full("empty diff")
    fields = raw[:-1].split(b"\0")
    for meta, path in zip(fields[::2], fields[1::2]):
        old, new, _, _, status = meta.decode().split()
        if (old, new, status) not in ((":100644", "100644", "M"), (":000000", "100644", "A"),
                                      (":100644", "000000", "D")):
            raise Full("file mode change")
        try:
            yield status, path.decode("ascii")
        except UnicodeDecodeError:
            raise Full("unusual path")


def test_tokens(tree, path):
    toks = tree.tokens(path)
    test_only = tree.modules.get(path, ((), True))[1]
    return toks if test_only else split_tests(toks)[1]


def app_files(tree):
    # No other crate can see what the app draws.
    return [path for path in tree.paths if re.fullmatch(f"crates/{APP}/.*\\.rs", path)]


def tests_read(trees, swaps):
    """Whether a test may look for a text: one that is, or is part of, only the
    old or only the new one."""
    for tree in trees:
        for path in app_files(tree):
            for part in strings(test_tokens(tree, path)):
                if any((part in old) != (part in new) for old, new in swaps):
                    return True
    return False


def module_tests(tree, crate, module):
    """The filter for a top-level module's own tests, or None without any."""
    if module and any(name[:1] == module[:1] and has_tests(tree.tokens(path))
                      for path, (name, _) in tree.modules.items()
                      if path.startswith(f"crates/{crate}/src/")):
        return module[0]
    return None


def pieces(text):
    """The fixed parts of a text completed at run time, like "task-{id}"."""
    return re.split(r"\{[^{}]*\}", text)


def same_selector(a, b):
    """Whether a text in a test can be this selector, either one completed at
    run time. A test's text with no fixed part says nothing ("{}")."""
    one, other = pieces(a), pieces(b)
    if len(one) > 1 and max(map(len, one)) < 3:
        return False
    if len(one) > 1 and len(other) > 1:
        return any(len(part) > 2 and part in text
                   for parts, text in ((one, b), (other, a)) for part in parts)
    return any(re.fullmatch(".*".join(map(re.escape, parts)), text, re.DOTALL)
               for parts, text in ((one, b), (other, a)))


def view_tests(tree, path):
    """Filters for the tests that may look at what this app file draws or does:
    its module's own, and those that name the module or look for an element by a
    selector it gives. {None}, every test, when that finds none or can't tell."""
    module = tree.modules[path][0]
    if not module:
        return {None}
    found, maybe = {module_tests(tree, APP, module)} - {None}, set()
    toks = split_tests(tree.tokens(path))[0]
    selectors = set()
    for i, word in enumerate(texts(toks)):
        if word == "debug_selector" and i + 1 < len(toks) and toks[i + 1][1] == "(":
            given = strings(toks[i + 1:closing(toks, i + 1)])
            if not given or not all(any(pieces(text)) for text in given):
                return {None}
            selectors.update(given)
    for other in app_files(tree):
        name = tree.modules.get(other, ((), True))[0]
        toks = test_tokens(tree, other)
        words = texts(toks)
        if name[:1] == module[:1] or not has_tests(toks):
            continue
        names_it = any(word == module[0] and words[i + 1:i + 3] == [":", ":"]
                       for i, word in enumerate(words))
        # A selector made only of values, "{what}-{id}", can be any.
        any_selector = any(
            len(pieces(text)) > 1 and max(map(len, pieces(text))) < 3
            for i, word in enumerate(words[:-1]) if word == "debug_bounds" and words[i + 1] == "("
            for text in strings(toks[i + 1:closing(toks, i + 1)]))
        looked_for = set(strings(toks))
        # `tests::` would match every module's tests, so name the root's.
        filters = {"::".join(name)} if name else \
            {f"tests::{words[i + 1]}" for i, word in enumerate(words) if word == "fn"}
        if names_it or any(
                same_selector(text, selector) for text in looked_for for selector in selectors):
            found |= filters
        elif any_selector:
            maybe |= filters
    # Tests that could look at any view don't show that this one is covered.
    return found | maybe if found else {None}


def used_elsewhere(trees, path, functions):
    return bool(functions) and any(
        functions & set(texts(tree.tokens(other)))
        for tree in trees for other in app_files(tree) if other != path)


def embeds_markdown(tree):
    for path in tree.paths:
        if path.endswith(".rs"):
            words = texts(tree.tokens(path))
            if any(w.startswith("include") and words[i + 1:i + 2] == ["!"]
                   and ".md" in "".join(words[i + 2:i + 12]) for i, w in enumerate(words)):
                return True
    return False


def plan(base, head):
    start = merge_base(base, head)
    trees = Tree(start), Tree(head)
    new_tree = trees[1]
    # Crates to build and test whole, crates to lint, and test filters.
    whole, lint, filters = set(), set(), {APP: set(), CORE: set()}
    owners, kinds, stress = set(), set(), False

    for status, path in changed_files(start, head):
        if DOC.fullmatch(path):
            if status == "D":
                raise Full(f"{path} deleted")
            kinds.add("docs")
            continue
        match = re.fullmatch(r"crates/([a-z-]+)/(src|examples)/[A-Za-z0-9_/]+\.rs", path)
        if not match or match[1] not in DEPENDENTS:
            raise Full(f"{path} is not in a recognized module")
        crate = match[1]
        if match[2] == "examples":
            if crate == CORE:
                raise Full(f"{path} is not in a recognized module")
            kinds.add("tests")
            whole.add(crate)
            lint.add(crate)
            continue
        sides = [t.modules.get(path) for t in trees if path in t.paths]
        if None in sides:
            raise Full(f"{path} is not declared as a module")
        module = sides[-1][0]
        test_only = all(test for _, test in sides)
        if not test_only and status == "M":
            (old, old_tests), (new, new_tests) = (split_tests(t.tokens(path)) for t in trees)
            test_only = old == new and old_tests != new_tests
            if old == new and not test_only:
                # Plain comments or line breaks: nothing to run, but it has to
                # build, and clippy reads where they are.
                kinds.add("comments")
                if crate != CORE:
                    lint.add(crate)
                if crate not in (APP, CORE):
                    whole.add(crate)
                continue
            if crate == APP and not test_only:
                shown = presentation(old, new)
                if shown and old_tests == new_tests and module \
                        and not used_elsewhere(trees, path, shown[0]) \
                        and not tests_read(trees, shown[1]):
                    if shown[0]:
                        kinds.add("drawing")
                        lint.add(APP)
                    else:
                        kinds.add("text")
                        if len({str(blank_lines(SOURCES[t.paths[path]])) for t in trees}) > 1:
                            lint.add(APP)
                    filters[APP] |= view_tests(new_tree, path)
                    continue
            if crate == CORE and path == "crates/agentex-core/src/config.rs":
                names = changed_defaults(old, new)
                if names:
                    kinds.add("default")
                    # The struct's name and the field's.
                    fields = set()
                    for struct in names:
                        fields |= holders(new, struct)
                    names = readers(new, names)
                    for user in files_using(new_tree, CORE, names, fields):
                        filters[CORE].add(module_tests(new_tree, CORE, new_tree.modules[user][0]))
                    for user in files_using(new_tree, APP, names, fields):
                        filters[APP] |= ({new_tree.modules[user][0][0]}
                                         if new_tree.modules[user][1] else
                                         view_tests(new_tree, user))
                    continue
        if test_only:
            kinds.add("tests")
            if crate == CORE:
                filters[CORE].add(module_tests(new_tree, CORE, module))
            else:
                whole.add(crate)
                lint.add(crate)
            continue
        kinds.add("module")
        owners.add(crate)
        if len(owners) > 1:
            raise Full("production code changed in several crates")
        for affected in (crate, *DEPENDENTS[crate]):
            if affected == CORE:
                filters[CORE].add(module_tests(new_tree, CORE, module))
            else:
                whole.add(affected)
                lint.add(affected)
        if crate == CORE or crate == APP and (not module or module[0] not in OFF_STRESS):
            stress = True

    if not kinds - {"docs"}:
        raise Full("documentation outside the docs-only rule")
    if "docs" in kinds and embeds_markdown(new_tree):
        raise Full("Markdown is a build input")
    return "+".join(sorted(kinds)), stages(whole, lint, filters, stress)


def merge_base(base, head):
    if not all(re.fullmatch(r"[0-9a-f]{40}", sha) for sha in (base, head)):
        raise Full("missing PR commits")
    if git("rev-parse", "--is-shallow-repository") != b"false\n":
        raise Full("shallow history")
    bases = git("merge-base", "--all", base, head).split()
    if len(bases) != 1:
        raise Full("no single merge base")
    return bases[0].decode()


def stages(whole, lint, filters, stress):
    """Every plan formats and compiles the app, which links all the others."""
    def packages(names):
        return [arg for name in sorted(names) for arg in ("-p", name)]

    yield "fmt", ["cargo", "fmt", "--all", "--check"]
    build = {APP} | (whole - {CORE})
    yield "build", ["cargo", "build", *packages(build), "--all-targets", "--locked"]
    if lint:
        yield "clippy", ["cargo", "clippy", *packages(lint), "--all-targets", "--locked",
                         "--", "-D", "warnings"]
    for crate, names in sorted(filters.items()):
        if crate in whole or not names:
            continue
        if None in names:
            whole.add(crate)
            continue
        # The icon tests also check that every icon used is bundled.
        names = names | {"icons"} if crate == APP else names
        target = ["--bin", APP] if crate == APP else ["--lib"]
        yield f"{crate[8:]} tests", ["cargo", "test", "-p", crate, *target, "--locked", "--",
                                     *(name if name.startswith("tests::") else f"{name}::"
                                       for name in sorted(names))]
    if CORE in whole:
        yield "core tests", ["cargo", "test", "-p", CORE, "--lib", "--locked"]
    tested = whole - {CORE}
    if tested:
        yield "test", ["cargo", "test", *packages(tested), "--locked"]
    if stress:
        yield "stress", ["scripts/perf.sh", "--smoke"]


def main(base, head):
    try:
        level, steps = plan(base, head)
        steps = list(steps)
    except Full as why:
        print(f"app-check: full gate: {why}", file=sys.stderr)
        return 2
    except (ValueError, IndexError, RecursionError, subprocess.CalledProcessError, OSError) as error:
        print(f"app-check: full gate: cannot classify ({type(error).__name__})", file=sys.stderr)
        return 2
    print("plan", level, sep="\t")
    for name, command in steps:
        print("stage", name, *command, sep="\t")
    return 0


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
