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
updates are off and no prompt is submitted. Each session has 20 user/assistant
pairs in one project with a repeated markdown answer. IDs, timestamps and
message content are deterministic.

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
    cp crates/agentex-app/src/perf.rs "$tmp/$tag/crates/agentex-app/src/"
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
