# Plugin Benchmark

`tests/bench.rs` measures the release plugin on its own, over the same
JSON-RPC stdio interface the host uses, with no Tabularis, WebView or grid
involved (#251). Pair it with the desktop benchmark in
TabularisDB/tabularis#1985 to see how much of an end-to-end figure belongs to
the plugin.

It is an `#[ignore]`d test, so `cargo test` and CI never run it, and it
asserts correctness only, never timing.

## What it does

1. Recreates a disposable `plugin_bench` schema with four tables
   (`rows_500`, `rows_501`, `rows_5k`, `rows_100k`). Each row is computed
   from `generate_series`, with nine columns covering int4, int8, text,
   numeric, bool, NULLs, jsonb, timestamp and float8.
2. Checks the page boundary with a page size of 500: `rows_500` ends on
   page one with `has_more=false`, and in `rows_501` the lookahead row
   PostgreSQL fetches sets `has_more=true` and is then returned exactly
   once, on page two.
3. Runs four modes, each `BENCH_SAMPLES` times (default 5):

   | Mode | Query | Limit | Session |
   | --- | --- | --- | --- |
   | `5k-page500-session` | `SELECT * FROM rows_5k;` | 500 | yes |
   | `5k-page500-sessionless` | `SELECT * FROM rows_5k;` | 500 | no |
   | `100k-unlimited-session` | `SELECT * FROM rows_100k;` | none | yes |
   | `100k-unlimited-sessionless` | `SELECT * FROM rows_100k;` | none | no |

4. Drops the schema, unless `BENCH_KEEP_FIXTURE` is set.

Every sample runs in a fresh plugin process:

- **Startup** is the time from spawn to the first `ping` response.
- An untimed `SELECT 1` on the same path then warms the connection pool.
- **Latency** is from writing the request to receiving the complete
  response line. A reader thread drains stdout throughout.
- **Response bytes** is the length of that line.
- **Peak RSS** is the plugin's own high-water mark, so the harness is never
  counted:
  - **macOS:** `ru_maxrss` from `wait4` when the process is reaped.
  - **Linux:** `VmHWM` from `/proc/<pid>/status`, read just before the kill.
    Not `ru_maxrss`: on Linux a child's `ru_maxrss` starts at its parent's
    RSS at `fork`, so it would report the harness once that grows past the
    plugin.
  - **Windows:** `PeakWorkingSetSize` from `GetProcessMemoryInfo`, read just
    before the kill.

  A fresh process per sample keeps the 100k peak out of the 500-row figures.

After the clock stops, every returned row is compared against the formula
for its id, along with the column list, the row count and `has_more`. An
error, a mismatch or a timeout (`BENCH_TIMEOUT_SECS`, default 120) marks
the sample as failed and fails the test.

## Running it

Start a disposable PostgreSQL. The defaults match the CI service:

```bash
podman run -d --name bench-pg -p 54320:5432 \
  -e POSTGRES_USER=postgres -e POSTGRES_PASSWORD=password \
  -e POSTGRES_DB=testdb postgres:16
```

Build the release binary, then run:

```bash
cargo build --release
POSTGRES_PLUGIN_BIN=target/release/postgresql-plugin \
  cargo test --release --test bench -- --ignored --nocapture
```

The Markdown report goes to stderr. Set `BENCH_REPORT=path.md` to also
write it to a file. The source revision is the commit of the git checkout
the binary was built in, with `-dirty` added when that checkout has
uncommitted changes. Set `BENCH_REVISION` to override it, for example for a
binary copied out of its checkout. Connection settings come from `PGHOST`,
`PGPORT`, `PGUSER`, `PGPASSWORD` and `PGDATABASE`, with `ssl_mode` pinned to
`disable`. The report records the binary path and a SHA-256 prefix of the
binary, the PostgreSQL version and endpoint, the OS, CPU model, logical CPU
count and RAM, never credentials.

## Comparing two binaries

Build each revision into its own directory, then run the benchmark once per
binary against the same server, with nothing else running:

```bash
git worktree add ../plugin-before main
cargo build --release --manifest-path ../plugin-before/Cargo.toml
cargo build --release

POSTGRES_PLUGIN_BIN=../plugin-before/target/release/postgresql-plugin \
  BENCH_SAMPLES=9 BENCH_REPORT=bench-before.md \
  cargo test --release --test bench -- --ignored --nocapture
POSTGRES_PLUGIN_BIN=target/release/postgresql-plugin \
  BENCH_SAMPLES=9 BENCH_REPORT=bench-after.md \
  cargo test --release --test bench -- --ignored --nocapture
```

Treat a difference as real only when the two ranges don't overlap. Swap the
run order once to rule out a warm-cache effect.

### On Windows

The steps are the same from PowerShell. Use Docker Desktop or a native
PostgreSQL install for the server:

```powershell
git worktree add ..\plugin-before main
cargo build --release --manifest-path ..\plugin-before\Cargo.toml
cargo build --release

$env:BENCH_SAMPLES = "9"
$env:POSTGRES_PLUGIN_BIN = "..\plugin-before\target\release\postgresql-plugin.exe"
$env:BENCH_REPORT = "bench-before.md"
cargo test --release --test bench -- --ignored --nocapture
$env:POSTGRES_PLUGIN_BIN = "target\release\postgresql-plugin.exe"
$env:BENCH_REPORT = "bench-after.md"
cargo test --release --test bench -- --ignored --nocapture
```

Peak RSS there is the peak working set, which matches what Task Manager and
the SQLly benchmark report. Close Tabularis and other heavy processes first,
and keep the machine on mains power with the same power plan for both runs.

### On GitHub runners

The **Benchmark** workflow (`.github/workflows/benchmark.yml`) does the same
comparison on GitHub-hosted runners, without a local machine: Linux
(x86-64), Windows (x86-64) and macOS (arm64). It runs in two cases:

- **On demand,** from the Actions tab or with:

  ```bash
  gh workflow run benchmark.yml --ref my-branch -f before=main
  ```

  This compares `before` against `after`, which defaults to the branch the
  workflow runs from. If `before` is left empty, it uses the latest release
  tag. The `linux`, `windows` and `macos` checkboxes pick the OSes (all on by
  default), for example `-f windows=false -f macos=false` for Linux only.
- **On every release PR:** a branch named `chore/release-*` or `release/*`,
  or a title starting `chore: release`. That runs on all three OSes and
  compares the PR with the latest release tag, so each release has a record
  of how it moved against the one before it.

Details:

- **How it compares:** both revisions run on the same runner, interleaved
  before, after, before, after, measured by the `after` revision's harness.
- **Servers:** each report header records the server version.
  - **Linux:** the `postgres:16` image the live CI job uses.
  - **Windows:** the PostgreSQL the runner image ships (currently 17), since
    Windows runners can't run Linux containers.
  - **macOS:** PostgreSQL 16 from Homebrew, since macOS runners have neither
    Docker nor PostgreSQL.
- **Results:** in the run's summary and as `benchmark-<os>` artifacts
  (`linux-x64`, `win-x64`, `macos-arm64`). The check reports; it doesn't fail on a
  slower or bigger result, only when a sample errors or returns wrong rows.
- **macOS doesn't decide the result.** GitHub's macOS arm64 runners are often
  busy, and a job that never gets one is cancelled after about 15 minutes.
  So a macOS failure shows on its own job but leaves the run green, and Linux
  and Windows decide whether the check passes. Re-run the macOS job if you
  need its numbers.

Shared runners vary from run to run, so treat latency as rough. Peak memory
is much steadier, and is what the workflow is mainly for.

## Baseline

Plugin source at `0b4d7e2` (1.0.0-rc.17), Apple M5 Pro (macOS, aarch64, 15
logical CPUs, 24 GiB RAM), PostgreSQL 16.14 in a local Podman container,
plain TCP on localhost, no TLS, no pooler, 5 samples per mode:

| Mode | OK | Rows | Response bytes | Startup ms | Latency ms | Peak RSS MiB |
| --- | --- | --- | --- | --- | --- | --- |
| 5k-page500-session | 5/5 | 500 | 51268 | 12.3 (11.5–15.2) | 2.4 (2.2–2.4) | 12.6 (12.5–12.7) |
| 5k-page500-sessionless | 5/5 | 500 | 51234 | 12.9 (11.8–14.1) | 1.8 (1.7–1.9) | 11.3 (11.1–11.6) |
| 100k-unlimited-session | 5/5 | 100000 | 11670899 | 14.6 (11.7–15.9) | 275.5 (266.4–309.3) | 626.0 (595.3–629.3) |
| 100k-unlimited-sessionless | 5/5 | 100000 | 11670865 | 12.8 (12.4–16.3) | 195.5 (177.6–218.0) | 411.2 (382.0–413.8) |

Times and memory are median (min–max). The roughly 215 MiB and 80 ms gap
between the session and sessionless 100k runs comes from the extra result
copies on the session path, tracked in #252. Three earlier runs of the same
binary agreed within these ranges.
