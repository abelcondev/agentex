# Session and chat performance

Run `scripts/perf.sh` from the repo root on a Mac with the app build prerequisites.
It uses `cargo test --release --locked` with one ignored test in the app binary.
Build time, GPUI initialization and fixture creation are outside the timers.
There are no timing assertions. Save the lines starting with `PERF` (microseconds).
Run three times on an idle machine with the same power settings and report the
median for each line. Record the commit, CPU, RAM, OS, Rust version, storage
and concurrent work. Repeat any apparent regression with alternating builds.

The script sets both `AGENTEX_CONFIG_DIR` and `AGENTEX_DATA_DIR` under a new
temporary directory and removes it on exit. The mock provider points to loopback,
updates are off and no prompt is submitted. In the default run each session
has 20 user/assistant pairs in one project with a repeated markdown answer.
IDs, timestamps and message content are deterministic.

## What the timers cover

- **Listing** starts a fresh test process per size. Cold is the first
  `session::list(None)` after saving the fixtures. Warm is the median of the
  next 11 calls. The OS may cache the newly written files even on the cold call.
  This measures application cache behavior without purging system caches.
- **Switch request** alternates between two saved chats in the 200-session store.
  After one untimed open, take the median of 11 synchronous `open_from_list`
  calls, including session load, history reconstruction and sidebar refresh.
  On asynchronous builds this is request time only. Verify selection after
  draining GPUI between samples. Background completion and painting are excluded.
- **Layout** groups precomputed item kinds into rows for a running chat.
  Repeat user, thinking, two tools and assistant. Each sample averages 100
  calls to `transcript::layout`, including dropping the rows. Take the median
  of 11 samples. This excludes markdown parsing, text shaping and rendering.
- **Burst** measures synchronous `dispatch` for 1,000 prebuilt one-character
  text deltas round-robin across one open and nine parked chats. Report the
  median of 11 successive bursts as text grows. Check delivery to all ten and
  drain GPUI outside each timer. This excludes transport and frame presentation.

## Release comparison

To run this same test on the original tags without switching branches, use
the following from a checkout containing the harness. Both tags have the same
app sources. Only the test module and script need to be added.

```bash
(
  set -eu
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  export CARGO_TARGET_DIR="$PWD/target"
  for tag in v0.7.0 v0.7.1; do
    mkdir "$tmp/$tag"
    git archive "$tag" | tar -x -C "$tmp/$tag"
    cp scripts/perf.sh "$tmp/$tag/scripts/"
    git show 442ea38:crates/agentex-app/src/perf.rs > "$tmp/$tag/crates/agentex-app/src/perf.rs"
    printf '\n#[cfg(test)]\nmod perf;\n' >> "$tmp/$tag/crates/agentex-app/src/main.rs"
    for run in 1 2 3; do "$tmp/$tag/scripts/perf.sh"; done
  done
)
```

Measured 2026-12-16 on Apple M4, 16 GiB RAM, macOS 27.3 (26C62),
arm64 rustc 1.100.1. The checkout and release builds were on an external
SSD, fixtures under macOS TMPDIR. Other Phase 1 builds shared the Mac.
Values are medians of three alternating runs per version, rounded in the
units shown. Positive deltas mean more time on v0.7.1.

| Operation | v0.7.0 (2f55d34) | v0.7.1 (468e526) | Change |
|---|---:|---:|---:|
| List 50 cold (ms) | 0.879 | 0.964 | +9.7% |
| List 50 warm (ms) | 0.765 | 0.791 | +3.4% |
| List 200 cold (ms) | 3.706 | 3.455 | −6.8% |
| List 200 warm (ms) | 3.147 | 3.185 | +1.2% |
| List 1,000 cold (ms) | 17.266 | 17.308 | +0.2% |
| List 1,000 warm (ms) | 16.556 | 16.770 | +1.3% |
| Switch request (ms) | 5.694 | 5.531 | −2.9% |
| Layout 50 (µs) | 0.184 | 0.200 | +8.7% |
| Layout 200 (µs) | 0.405 | 0.428 | +5.7% |
| Layout 1,000 (µs) | 1.520 | 1.535 | +1.0% |
| Layout 5,000 (µs) | 5.406 | 5.548 | +2.6% |
| Burst across 10 chats (µs) | 165.166 | 178.042 | +7.8% |

Warm listing grew roughly in proportion to session count on both tags.
All run ranges overlapped. For example, cold listing at 50 ranged from
0.874–1.180 ms on v0.7.0 and 0.878–1.093 ms on v0.7.1. The release changed
Codex MCP permission handling outside these paths. With three runs under
shared load, the differences do not establish a regression.

## Local → worktree A → worktree B → local (#437)

Run from the repo root with Git and the release build prerequisites above.
Save the `NAV` lines and take the median of each field across runs.

```bash
(
  set -e
  git rev-parse HEAD
  for run in 1 2 3; do scripts/perf.sh --navigation; done
)
```

Each run starts two separate release test processes with fresh temporary
config and data directories. Each builds eight local Git repositories
without remotes, with two linked worktrees per project. Of 1,000 saved
sessions, 997 have 20 pairs distributed across 23 folders. One project
has sessions only in its worktrees. The newest three chats belong to the
first project's main checkout, A and B, each with 500 user/assistant pairs
(1,000 transcript items). The app resolves them through the sidebar model.

- **disk** leaves the saved chats idle. Each switch loads the destination
  from its session file and reconstructs the transcript. OS caches can be warm.
- **memory** dispatches a synthetic `TurnStarted` on each chat before
  leaving it during warm-up. All three stay active without streaming or
  calling a provider.

In both cases the test checks residency before each switch, then verifies
the selected ID, folder, item count and running state.

After startup and one untimed lap, repeat the route 21 times. Report
nearest-rank p50 and p95 wall time per leg from calling `open_from_list`
through GPUI's `run_until_parked` in a 900 × 720 test window. This includes
runnable background work such as the Git header and sidebar scan. It excludes
input handling, future timers and physical display presentation. The test
executor's schedule can differ from the native app.

Across the 63 measured switches, test-only counters record history loads
in `request_history`, calls to `SessionIndex::refresh` in `Scanner::scan`
and calls to `WorktreeMap::refresh`. A scan can reuse cached metadata while
still enumerating files. The counters do not measure bytes read. Keep them
at the actual operations when changing the scanner in #438. Compare the
same fixture and timing boundaries on both revisions. No timing or scan
count thresholds gate CI.

`handles` counts retained conversations at the end. RSS before and after
the measured laps comes from `ps`. Peak RSS covers the whole test process,
including initialization and warm-up. All three values are in KiB and
include GPUI and allocator overhead.

### Reference before #438

Measured 2026-12-26 at `648413e` (test harness on production revision
`5d108f6`), Apple M4, 16 GiB, macOS 27.3 (26C62), arm64 rustc 1.100.1,
Git 2.56.1. Builds were on an external SSD and fixtures in macOS TMPDIR.
The table uses the median of three consecutive release runs. Other builds
were winding down on the same Mac. For example, the disk B → local p95
ranged from 182.2 to 243.3 ms. Repeat on the same host under comparable load
before attributing timing changes to an optimization.

| Leg | Disk p50 (ms) | Disk p95 (ms) | Memory p50 (ms) | Memory p95 (ms) |
|---|---:|---:|---:|---:|
| Local → A | 133.2 | 192.4 | 40.8 | 41.4 |
| A → B | 136.8 | 149.9 | 40.9 | 41.3 |
| B → local | 173.8 | 235.6 | 79.8 | 80.5 |

| Per process | History reads | Index scans | Map rebuilds | Handles | RSS before (KiB) | RSS after (KiB) | Peak (KiB) |
|---|---:|---:|---:|---:|---:|---:|---:|
| Disk | 63 | 63 | 126 | 1 | 180,624 | 188,112 | 188,144 |
| Memory | 0 | 63 | 126 | 3 | 299,440 | 305,392 | 305,392 |

All runs showed one full index scan and two map rebuilds per switch, even
when the destination was already in memory. The second pass adds the main
checkout of the project with only worktree sessions. These counts identify
repeated work. The end-to-end timings do not isolate its cost.

### After #438

Switching now compares file stamps and lists the sessions or rebuilds the map
only when one changed. Measured 2026-12-26 at `575fa24` against its base
`bfe53c9` on the host above: three release runs of each, in the order base,
new, new, base, base, new. Load averages fell from 6 to 3 meanwhile. Values
are medians, before → after. The ranges of the two revisions don't overlap
in any timing.

| Leg | Disk p50 (ms) | Disk p95 (ms) | Memory p50 (ms) | Memory p95 (ms) |
|---|---:|---:|---:|---:|
| Local → A | 139.9 → 133.7 | 141.3 → 134.4 | 53.7 → 48.2 | 54.4 → 48.8 |
| A → B | 139.6 → 133.6 | 141.1 → 134.7 | 53.6 → 47.9 | 54.4 → 48.5 |
| B → local | 165.8 → 159.5 | 168.2 → 160.6 | 79.6 → 74.0 | 80.3 → 74.7 |

| Per process | History reads | Index scans | Map rebuilds | Handles | Peak (KiB) |
|---|---:|---:|---:|---:|---:|
| Disk | 63 → 63 | 63 → 0 | 126 → 0 | 1 → 1 | 186,608 → 187,312 |
| Memory | 0 → 0 | 63 → 0 | 126 → 0 | 3 → 3 | 305,488 → 305,024 |

Each switch takes about 6 ms less. Where the remaining time goes was not
measured.

Give each revision its own `CARGO_TARGET_DIR` when both have the same version:
sharing one gives both test binaries the same name, and Cargo can run the
last one built for either.

## Manual macOS measurements

1. Run `scripts/perf.sh --manual` once to build and launch the release app
   with the same 200-session project. Quit with Cmd-Q. Repeat for each trace.
   Leave the script running during measurement so the fixture stays available.
   Do not send prompts.
2. Record the display refresh rate, scaling, window size and power mode.
   Start Instruments System Trace before launch. For startup, measure from
   the **agentex-app process start** to its first presented frame with the
   sidebar populated. Correlate with a screen recording if needed. Exclude
   Cargo and the preceding test. Report the median of five launches.
3. Use Instruments Metal System Trace to inspect intervals between presented
   frames while continuously scrolling a saved chat for 10 seconds. Then
   alternate between the top two chats once a second for 20 seconds. Record
   median and p95 frame intervals during motion and any stalls on switches.
   Exclude intentional idle gaps. These are the visible rendering measurements.
4. In another terminal, find the matching PID with
   `ps -Ao pid,command | grep '[a]gentex-app .*agentex-perf'`.
   Sample with `while ps -p PID -o %cpu=,rss=; do sleep 1; done` (replace
   PID). Record 30 seconds idle, then repeat the scroll and switch sequence.
   Report mean CPU (100% per core) and peak RSS (KiB divided by 1024 for MiB)
   separately for idle and activity. Quit the app to clean up.

## Multi-agent regression checks

Run `scripts/perf.sh --smoke` for the same isolated debug test as
the full `app (local)` gate on PRs and the macOS job on main. Run
`scripts/perf.sh --soak | tee soak.log` for the release workload.
Both start with 1,000 saved sessions. Each cycle opens ten distinct sessions,
leaves nine running in the background and installs the mixed-height 5,000-item
transcript in the visible chat. Ten fake senders feed the production event
forwarder round-robin. Each burst sends 300 single-byte deltas per chat.
Ending the turns and switching sessions exercises normal idle eviction.
Smoke runs two cycles of two bursts. Soak runs 100 cycles of 20 bursts
(6 million deltas), then samples idle CPU for 30 seconds.

Read the `STRESS` lines as follows.

- `pending_max` is the cycle maximum across bursts of total submitted
  but unapplied deltas after runnable work settles, including partial batches.
  With 128-event batches expect 10 × 44 = 440. A full batch left in any
  chat fails the test. After advancing GPUI's clock by one flush interval,
  every chat must match its expected text exactly, with zero backlog.
- `handles` counts retained conversations with session handles after turn end.
  All must have stopped and at most one active plus two idle may remain.
  These checks and correct session selection gate CI regardless of host speed.
- `switch_p95_ms` and `burst_p95_ms` measure nearest-rank wall time through
  GPUI settling after a switch or a preloaded burst, including the simulated
  flush for bursts. They exclude physical display presentation and real timer
  waits. Use the manual procedure above for native frame times.
- `rss_kib` samples process RSS after each cycle. `peak_rss_kib` is the
  process high-water mark through the workload. `idle_cpu_pct` measures
  user plus system CPU time divided by elapsed wall time (100% per core)
  while pumping the idle test window every 100 ms. This includes the test
  driver and Tokio workers and excludes the native macOS event loop.

Compare like workloads on the same Mac using three alternating runs per
revision and the environment notes above. Run plain `scripts/perf.sh` for
the historical medians, since the table's single-event burst and synchronous
switch request have different boundaries from the new p95s. For future
changes use the same soak on the base and candidate. Investigate a median
increase over 20% for any latency or peak RSS, over one percentage point
for idle CPU, or RSS growth over 32 MiB between the medians of cycles 10–19
and 90–99. Repeat on an idle host before treating a breach as a regression.
These are review thresholds, not timing assertions in CI.

### Phase 3 comparison

On 2026-12-16 with the same M4, OS, Rust and storage as the release table,
three release runs on the #359 branch based on 58d4260 gave these medians.
The soak shared the machine, so use these for orientation and repeat
breaches under controlled load.

| Operation | v0.7.1 | Phase 3 | Change |
|---|---:|---:|---:|
| List 1,000 cold (ms) | 17.308 | 18.608 | +7.5% |
| List 1,000 warm (ms) | 16.770 | 18.032 | +7.5% |
| Layout 5,000 (µs) | 5.548 | 5.550 | +0.04% |
| Burst across 10 chats (µs) | 178.042 | 195.583 | +9.9% |

Switch requests now return asynchronously (2.208 µs median), so comparing
them directly with the old 5.531 ms synchronous load would overstate gains.
The incremental layout update took 0.027 µs and the 5,000-item streaming
frame took 1.138 ms. Neither has a matching v0.7.1 measurement.

One initial release soak on this machine recorded 34.5 ms switch p95,
38.8 ms burst p95, 479.8 MiB peak RSS and 0.42% idle CPU. All 100 cycles
retained three handles and drained 440 pending deltas to zero after each
flush. **Memory warrants investigation.** The early-to-late RSS increase
(`rss_growth_mib`) was 298.7 MiB, above the 32 MiB review threshold.
The headless process includes GPUI test infrastructure. Profile allocations
and repeat in the native app before attributing this to retained chat state.

## Local Cargo checks across worktrees

Keep Cargo's default per-worktree `target/`. Never point different revisions
at the same target or build directory, even for a quick comparison (see the
same-version example above). Only compiler cache entries should be shared.

For an optional repo-only setup on macOS, verify the sccache release archive
against its published SHA-256 and put the extracted executable in the shared
Git directory once per clone. From the repo root, with a verified binary
at `/path/to/sccache`, run

```sh
tools="$(git rev-parse --path-format=absolute --git-common-dir)/agentex-sccache"
mkdir -p -m 700 "$tools"
install -m 755 /path/to/sccache "$tools/sccache"
```

Cargo and the local gate discover it automatically in every linked worktree
containing this wrapper. The server socket and disk cache live next to the
binary, separate from the default sccache server. No PATH or global Cargo
changes are needed. After building, inspect the shared server from any
worktree with

```sh
tools="$(git rev-parse --path-format=absolute --git-common-dir)/agentex-sccache"
SCCACHE_SERVER_UDS="$tools/server.sock" "$tools/sccache" --show-stats
```

Without the repo executable, the wrapper tries `sccache` on PATH with its
normal settings, then runs rustc directly if absent. Set `RUSTC_WRAPPER=`
to bypass the wrapper for a command (also useful if an installed server is
broken). An existing wrapper override takes precedence. Only eligible
dependency libraries use the cache. Cargo incremental compilation stays
enabled. Test binaries, build scripts and their output stay local.

During iteration, run the narrowest relevant check, for example

```sh
cargo check --locked -p agentex-core
cargo test --locked -p agentex-core --lib shell::tests
cargo test --locked -p agentex-core --test e2e -- worktree
cargo test --locked -p agentex-app --bin agentex-app -- update::tests
```

After pushing the final head run `scripts/app-check.sh`. It posts
`app (local)`. Hosted CI and the required statuses are unchanged.

### What the local gate runs

`scripts/check-plan.py` compares the PR's head with the unique merge base of
its base SHA and prints the checks the diff needs. It compares the Rust tokens
of both versions and follows `mod` declarations. Line counts and filenames
don't make a change small. Each file adds its own needs, so a PR runs the
union of the rows below.

| Level | What qualifies | Checks |
|---|---|---|
| docs only | Additions and edits to `README.md` at the root or simple Markdown names directly under `docs/`, regular and not executable | Nonempty UTF-8, no NUL, `git diff --check` |
| `comments` | Plain comments and line breaks. Doc comments don't count, since clippy reads them | fmt, build and clippy, which checks blank lines after doc comments |
| `text` | In the app, only the text given to `.child`, `.label`, `.tooltip` or `.placeholder`, the icon given to `Icon::new` or `.icon`, or the names in `icon_assets!` | fmt, build of the app, and the tests that look at the view (below). Clippy when blank lines moved |
| `drawing` | A free function, used only in its file, that returns a `Div` from plain values with element builders and styling methods, and the calls to it. An event handler or a context disqualifies it | The same plus clippy on the app |
| `default` | Whole numbers and booleans in an `impl Default` of the core `config.rs` | fmt, build of the app, and the tests of the core and app modules that read the value: by name, through a function of `config.rs` or by passing on the struct |
| `tests` | `#[cfg(test)]` code, and the voice crates' examples | fmt, build, and clippy and tests of that crate. For the core crate, that module's tests |
| `module` | Any other edit to declared modules of one of the four crates | fmt, build, clippy and every test of that crate and of the app if it links it. For the core crate, that module's tests, and the hosted `core` job runs the rest |
| `full` | Everything else | fmt, build, clippy and tests of the three macOS crates, and stress |

The tests that look at a view are its own module's, those that name the module,
those that find an element by a `debug_selector` of the file, and the `icons`
tests, which also check that every icon the app names is bundled (a missing one
compiles and draws nothing). When none is found or a selector can't be read, the
whole app suite runs. So it does for a default that `main.rs` reads.

`module` also runs the stress smoke when the core crate changes or when an app
module outside `OFF_STRESS` does. Markdown next to code adds no checks.

These always get the full gate: manifests, `Cargo.lock`, scripts, assets,
fixtures, the CLI and eval crates, undeclared modules, mode changes, production
code in several crates (apart from defaults), Markdown embedded in the build,
syntax the tokenizer doesn't know, and missing or ambiguous history. A text that
a test may look for, whole or in part, is a `module` change.
To support a new kind of small change, add what proves it is safe and a test
for what must not pass. Use `scripts/app-check.sh --dry-run` for full
validation without posting. It neither reads nor leaves evidence.

Checks that already passed are not repeated, for example when a retry follows a
failed test. `scripts/check-evidence.py` keeps the evidence in the worktree's
own Git directory (`app-check/`) for 24 hours, so other worktrees never see it.
It is keyed by head, base, command, every environment variable, tool and SDK
versions, and Cargo and Git configuration outside the repo. Ignored files other
than `target/`, hidden index flags, unreadable evidence or any doubt mean
running the check again. To force that, delete the `app-check/` folder in
`git rev-parse --absolute-git-dir`.

The log and the status name the level, what ran and what was reused, for example
`text: ran app tests; reused fmt, build`. Run `scripts/test-app-check.py` and
`scripts/test-check-docs.sh` after changing any of these scripts.

### Local gate timings (#557)

Measured 2027-01-01 on an Apple M4 with macOS 27.3 and rustc 1.100.1, with a warm
`target/`, one run each. Another worktree's gate ran at the same time, with load
averages of 4 to 15, so read these as sizes and not as benchmarks. "Before" is the
previous script with `--dry-run` on the copy edit. It ran the same checks for
any code change.

| Edit | Level | First run (s) | Repeated (s) |
|---|---|---:|---:|
| Before, any code change | all | 354 | the same checks again |
| One text in `empty.rs` | `text` | 15 | 2 |
| One icon in `sidebar.rs` | `text` | 15 | 2 |
| One default in `config.rs` | `default` | 25 | 3 |
| #555, icons in a shortcut | `drawing+text` | 29 | 3 |
| #553, defaults with a settings edit and tests | `default+docs+module+tests` | 319 | 3 |

The app's tests took 327 of the 354 seconds, so a change that needs them all,
like #553, gains little. Skipping stress saved about 7 seconds there. In a new
worktree, building took 235 seconds and clippy 104 more on a busier machine, and
`text` and `default` normally skip clippy.
