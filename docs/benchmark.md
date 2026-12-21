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
- **Peak RSS** is the plugin's own high-water mark, read from `wait4` when
  the process is reaped, so the harness is never counted. A fresh process
  per sample keeps the 100k peak out of the 500-row figures.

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
write it to a file. Connection settings come from `PGHOST`, `PGPORT`,
`PGUSER`, `PGPASSWORD` and `PGDATABASE`. The report records the binary
path, PostgreSQL version and platform, never credentials.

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

On Windows, the binary is `postgresql-plugin.exe` and the same command works
from PowerShell with `$env:POSTGRES_PLUGIN_BIN = "..."`. Latency, bytes and
row checks are reported there, but peak RSS shows `n/a` because the harness
only reads it through `wait4` on Unix. Until Windows support lands, read the
peak with `Get-Process postgresql-plugin | Select PeakWorkingSet64` while a
sample is running, or with Process Explorer.

## Baseline

Revision `0b4d7e2` (1.0.0-rc.17), Apple M-series laptop (macOS, aarch64, 15
logical CPUs), PostgreSQL 16.14 in a local Podman container, plain TCP on
localhost, no TLS, no pooler:

| Mode | OK | Rows | Response bytes | Startup ms | Latency ms | Peak RSS MiB |
| --- | --- | --- | --- | --- | --- | --- |
| 5k-page500-session | 5/5 | 500 | 51268 | 12.2 (10.2–12.5) | 2.2 (1.9–2.3) | 12.9 (12.9–13.0) |
| 5k-page500-sessionless | 5/5 | 500 | 51234 | 14.1 (11.3–15.3) | 1.9 (1.7–2.1) | 11.8 (11.7–11.8) |
| 100k-unlimited-session | 5/5 | 100000 | 11670899 | 14.4 (11.3–19.1) | 295.3 (279.2–337.1) | 626.2 (595.6–629.3) |
| 100k-unlimited-sessionless | 5/5 | 100000 | 11670865 | 12.6 (11.9–13.4) | 206.8 (186.4–224.1) | 412.9 (410.2–413.0) |

Times and memory are median (min–max). The roughly 210 MiB gap between the
session and sessionless 100k peaks is the extra result copies on the
session path, tracked in #252.
