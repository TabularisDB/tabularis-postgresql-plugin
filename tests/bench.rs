//! Opt-in benchmark of the release plugin over its JSON-RPC stdio interface
//! (#251), measured apart from Tabularis, the WebView and the grid.
//!
//! Seeds a disposable `plugin_bench` schema, checks the pagination
//! boundary, then times `SELECT * FROM rows_5k;` (page size 500) and
//! `SELECT * FROM rows_100k;` (no limit), each with and without a tab
//! session. Every sample runs in a fresh plugin process, so the peak RSS
//! read from `wait4` belongs to that sample alone and never includes this
//! harness. See `docs/benchmark.md` for the run commands and how to compare
//! two binaries.
//!
//! ```bash
//! cargo build --release
//! POSTGRES_PLUGIN_BIN=target/release/postgresql-plugin \
//!   cargo test --release --test bench -- --ignored --nocapture
//! ```

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const SCHEMA: &str = "plugin_bench";
const PAGE_SIZE: u64 = 500;
const COLUMNS: [&str; 9] = [
    "id",
    "big",
    "label",
    "amount",
    "flag",
    "note",
    "payload",
    "created_at",
    "ratio",
];

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn conn_params() -> Value {
    json!({
        "host": env_or("PGHOST", "127.0.0.1"),
        "port": env_or("PGPORT", "54320").parse::<u16>().expect("PGPORT must be a valid port"),
        "username": env_or("PGUSER", "postgres"),
        "password": env_or("PGPASSWORD", "password"),
        "database": env_or("PGDATABASE", "testdb"),
        // Pinned, not left to `prefer`, so the report's "no TLS" holds.
        "ssl_mode": "disable",
    })
}

/// The fixture: `n` rows fully determined by `g`, so a result can be checked
/// against `expected_row` instead of a stored copy. Covers ints, text,
/// numeric, bool, NULLs, jsonb, timestamps and floats.
fn fixture_sql(table: &str, n: u64) -> String {
    format!(
        "CREATE TABLE {SCHEMA}.{table} AS SELECT \
           g::int4 AS id, \
           g::int8 * 1000003 AS big, \
           'row-' || g AS label, \
           (g * 1.25)::numeric(12,2) AS amount, \
           (g % 2 = 0) AS flag, \
           CASE WHEN g % 7 = 0 THEN NULL ELSE 'note ' || g END AS note, \
           jsonb_build_object('n', g, 'tags', jsonb_build_array('a', g % 3)) AS payload, \
           timestamp '2024-01-01 00:00:00' + g * interval '1 second' AS created_at, \
           (g * 0.5)::float8 AS ratio \
         FROM generate_series(1, {n}) g"
    )
}

fn expected_row(g: u64) -> Value {
    let cents = g * 125;
    let note = if g.is_multiple_of(7) {
        Value::Null
    } else {
        json!(format!("note {g}"))
    };
    json!([
        g,
        g * 1000003,
        format!("row-{g}"),
        format!("{}.{:02}", cents / 100, cents % 100),
        g.is_multiple_of(2),
        note,
        { "n": g, "tags": ["a", g % 3] },
        format!(
            "2024-01-{:02} {:02}:{:02}:{:02}",
            1 + g / 86400,
            g / 3600 % 24,
            g / 60 % 60,
            g % 60
        ),
        g as f64 * 0.5,
    ])
}

/// A plugin process. A reader thread drains stdout as it arrives, so a
/// large response never blocks the plugin on a full pipe.
struct Plugin {
    child: Option<Child>,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
    timeout: Duration,
}

impl Plugin {
    fn spawn(bin: &str, timeout: Duration) -> Self {
        let mut child = Command::new(bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to spawn plugin binary");
        let stdin = child.stdin.take().expect("no stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("no stdout"));
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || loop {
            let mut line = String::new();
            match stdout.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            child: Some(child),
            stdin,
            lines,
            next_id: 1,
            timeout,
        }
    }

    fn send(&mut self, method: &str, params: Value) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({ "jsonrpc": "2.0", "method": method, "params": params, "id": id });
        let mut line = serde_json::to_string(&request).expect("serialize request");
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|()| self.stdin.flush())
            .map_err(|e| format!("write to plugin stdin: {e}"))?;
        Ok(id)
    }

    /// The next response line (newline included) and when it arrived.
    fn recv(&self) -> Result<(String, Instant), String> {
        match self.lines.recv_timeout(self.timeout) {
            Ok(line) => Ok((line, Instant::now())),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err(format!("timed out after {:?}", self.timeout))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("plugin closed stdout".into()),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.send(method, params)?;
        let (line, _) = self.recv()?;
        result_of(&line, id)
    }

    /// Kill the process and return its peak resident memory in bytes.
    fn finish(mut self) -> Option<u64> {
        kill_and_peak_rss(self.child.take()?)
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// `ru_maxrss` from `wait4` covers only this child, unlike
/// `RUSAGE_CHILDREN`, which keeps the maximum of every child reaped so far.
/// macOS only: on Linux a child's `ru_maxrss` starts at its parent's RSS at
/// `fork` (see `getrusage(2)`), so it would report this harness, not the
/// plugin.
#[cfg(target_os = "macos")]
fn kill_and_peak_rss(mut child: Child) -> Option<u64> {
    let _ = child.kill();
    let pid = child.id() as libc::pid_t;
    let mut status = 0;
    // SAFETY: `rusage` is plain data; `wait4` fills it for our own child.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::wait4(pid, &mut status, 0, &mut usage) } != pid {
        return None;
    }
    // Bytes on macOS.
    Some(usage.ru_maxrss as u64)
}

/// `VmHWM` from `/proc/<pid>/status`, the plugin's own resident high-water
/// mark. Read before the kill, once the response is in, so it covers the
/// request and is gone with the process.
#[cfg(target_os = "linux")]
fn kill_and_peak_rss(mut child: Child) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{}/status", child.id())).ok();
    let _ = child.kill();
    let _ = child.wait();
    let kib = status?
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))?
        .trim()
        .trim_end_matches(" kB")
        .parse::<u64>()
        .ok()?;
    Some(kib * 1024)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn kill_and_peak_rss(mut child: Child) -> Option<u64> {
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// `PeakWorkingSetSize`, read before the kill (a killed process's counters
/// are not guaranteed), once the response is in, so it covers the request.
#[cfg(windows)]
fn kill_and_peak_rss(mut child: Child) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };

    let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: the counters are plain data, `cb` is their size, and the
    // handle is our own child's, open until `child` drops.
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    counters.cb = cb;
    let ok = unsafe { GetProcessMemoryInfo(child.as_raw_handle(), &mut counters, cb) };
    let _ = child.kill();
    let _ = child.wait();
    (ok != 0).then_some(counters.PeakWorkingSetSize as u64)
}

fn result_of(line: &str, id: u64) -> Result<Value, String> {
    let response: Value =
        serde_json::from_str(line.trim_end()).map_err(|e| format!("unparseable response: {e}"))?;
    if response.get("id").and_then(Value::as_u64) != Some(id) {
        return Err(format!("response id {:?} != {id}", response.get("id")));
    }
    if let Some(error) = response.get("error") {
        return Err(format!("RPC error: {error}"));
    }
    response
        .get("result")
        .cloned()
        .ok_or_else(|| "response has neither result nor error".into())
}

fn query_params(query: &str, limit: Option<u64>, page: u64, session: Option<&str>) -> Value {
    let mut params = json!({ "params": conn_params(), "query": query, "page": page });
    if let Some(limit) = limit {
        params["limit"] = json!(limit);
    }
    if let Some(session) = session {
        params["session_id"] = json!(session);
    }
    params
}

/// The query result itself: a session reply nests it beside `in_transaction`.
fn query_result(reply: Value, session: bool) -> Result<Value, String> {
    if !session {
        return Ok(reply);
    }
    if let Some(error) = reply.get("error") {
        return Err(format!("statement error: {error}"));
    }
    reply
        .get("result")
        .cloned()
        .ok_or_else(|| format!("session reply without result: {reply}"))
}

fn rows_of(result: &Value) -> Result<&Vec<Value>, String> {
    result
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| "result has no rows array".into())
}

fn has_more(result: &Value) -> Option<bool> {
    result
        .get("pagination")
        .and_then(|p| p.get("has_more"))
        .and_then(Value::as_bool)
}

/// Every row matches the fixture for its id, and no id repeats.
fn verify_rows(result: &Value, table_rows: u64) -> Result<Vec<u64>, String> {
    let columns = result.get("columns").cloned().unwrap_or(Value::Null);
    if columns != json!(COLUMNS) {
        return Err(format!("columns {columns} != {COLUMNS:?}"));
    }
    let mut seen = vec![false; table_rows as usize + 1];
    let mut ids = Vec::new();
    for row in rows_of(result)? {
        let id = row
            .get(0)
            .and_then(Value::as_u64)
            .filter(|id| (1..=table_rows).contains(id))
            .ok_or_else(|| format!("row with a bad id: {row}"))?;
        if std::mem::replace(&mut seen[id as usize], true) {
            return Err(format!("id {id} returned twice"));
        }
        if *row != expected_row(id) {
            return Err(format!("row {id} is {row}, expected {}", expected_row(id)));
        }
        ids.push(id);
    }
    Ok(ids)
}

fn seed(bin: &str, timeout: Duration) {
    let mut plugin = Plugin::spawn(bin, timeout);
    let mut run = |sql: &str| {
        plugin
            .call("execute_query", query_params(sql, None, 1, None))
            .unwrap_or_else(|e| panic!("fixture setup `{sql}` failed: {e}"));
    };
    run(&format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE"));
    run(&format!("CREATE SCHEMA {SCHEMA}"));
    for (table, n) in [
        ("rows_500", 500),
        ("rows_501", 501),
        ("rows_5k", 5_000),
        ("rows_100k", 100_000),
    ] {
        run(&fixture_sql(table, n));
    }
}

fn teardown(bin: &str, timeout: Duration) {
    let mut plugin = Plugin::spawn(bin, timeout);
    let sql = format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE");
    if let Err(e) = plugin.call("execute_query", query_params(&sql, None, 1, None)) {
        eprintln!("warning: fixture teardown failed: {e}");
    }
}

/// The lookahead row PostgreSQL fetches past the page must surface as
/// `has_more`, and then exactly once, on the next page.
fn check_page_boundary(bin: &str, timeout: Duration) {
    let mut plugin = Plugin::spawn(bin, timeout);
    for (table, n) in [("rows_500", 500u64), ("rows_501", 501)] {
        let query = format!("SELECT * FROM {SCHEMA}.{table} ORDER BY id;");
        let mut returned = Vec::new();
        for page in 1..=2 {
            let result = plugin
                .call(
                    "execute_query",
                    query_params(&query, Some(PAGE_SIZE), page, None),
                )
                .unwrap_or_else(|e| panic!("{table} page {page}: {e}"));
            let ids =
                verify_rows(&result, n).unwrap_or_else(|e| panic!("{table} page {page}: {e}"));
            let expected_more = page == 1 && n > PAGE_SIZE;
            assert_eq!(
                has_more(&result),
                Some(expected_more),
                "{table} page {page} has_more"
            );
            if page == 1 {
                assert_eq!(
                    ids,
                    (1..=PAGE_SIZE).collect::<Vec<_>>(),
                    "{table} page 1 ids"
                );
            }
            returned.extend(ids);
        }
        assert_eq!(
            returned,
            (1..=n).collect::<Vec<_>>(),
            "{table}: every row exactly once across both pages"
        );
    }
}

struct Mode {
    name: &'static str,
    table: &'static str,
    table_rows: u64,
    limit: Option<u64>,
    session: bool,
}

impl Mode {
    fn expected_rows(&self) -> u64 {
        self.limit
            .map_or(self.table_rows, |l| l.min(self.table_rows))
    }
}

struct Sample {
    startup: Duration,
    latency: Duration,
    bytes: usize,
    rows: usize,
    peak_rss: Option<u64>,
}

/// One fresh process: spawn → first ping (startup), an untimed warm-up on
/// the same path, then the timed request. Verification runs after the clock
/// stops.
fn run_sample(bin: &str, timeout: Duration, mode: &Mode, n: usize) -> Result<Sample, String> {
    let session_id = format!("bench-{}-{n}", mode.name);
    let session = mode.session.then_some(session_id.as_str());
    let query = format!("SELECT * FROM {SCHEMA}.{};", mode.table);

    let started = Instant::now();
    let mut plugin = Plugin::spawn(bin, timeout);
    plugin.call("ping", json!({ "params": conn_params() }))?;
    let startup = started.elapsed();

    plugin.call(
        "execute_query",
        query_params("SELECT 1", mode.limit, 1, session),
    )?;

    let sent = Instant::now();
    let id = plugin.send(
        "execute_query",
        query_params(&query, mode.limit, 1, session),
    )?;
    let (line, arrived) = plugin.recv()?;
    let latency = arrived - sent;
    let bytes = line.len();

    let result = query_result(result_of(&line, id)?, mode.session)?;
    drop(line);
    let ids = verify_rows(&result, mode.table_rows)?;
    if ids.len() as u64 != mode.expected_rows() {
        return Err(format!(
            "{} rows, expected {}",
            ids.len(),
            mode.expected_rows()
        ));
    }
    let expected_more = mode.limit.map(|l| mode.table_rows > l);
    if has_more(&result) != expected_more {
        return Err(format!(
            "has_more {:?}, expected {expected_more:?}",
            has_more(&result)
        ));
    }
    drop(result);

    Ok(Sample {
        startup,
        latency,
        bytes,
        rows: ids.len(),
        peak_rss: plugin.finish(),
    })
}

/// Median and range.
fn spread<T: Copy + Ord>(mut values: Vec<T>) -> Option<(T, T, T)> {
    values.sort();
    let mid = *values.get(values.len() / 2)?;
    Some((mid, values[0], values[values.len() - 1]))
}

fn fmt_ms(values: Vec<Duration>) -> String {
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    spread(values).map_or("-".into(), |(mid, lo, hi)| {
        format!("{:.1} ({:.1}–{:.1})", ms(mid), ms(lo), ms(hi))
    })
}

fn fmt_mib(values: Vec<u64>) -> String {
    let mib = |b: u64| b as f64 / (1024.0 * 1024.0);
    spread(values).map_or("n/a".into(), |(mid, lo, hi)| {
        format!("{:.1} ({:.1}–{:.1})", mib(mid), mib(lo), mib(hi))
    })
}

fn server_version(bin: &str, timeout: Duration) -> String {
    let mut plugin = Plugin::spawn(bin, timeout);
    plugin
        .call(
            "execute_query",
            query_params("SHOW server_version", None, 1, None),
        )
        .ok()
        .and_then(|r| r["rows"][0][0].as_str().map(String::from))
        .unwrap_or_else(|| "unknown".into())
}

/// CPU model and physical RAM, best effort, for the report header.
fn hardware() -> String {
    let gib = |bytes: u64| format!("{:.0} GiB RAM", bytes as f64 / (1u64 << 30) as f64);
    let (cpu, ram) = hardware_details();
    format!(
        "{}, {} logical CPUs, {}",
        cpu.unwrap_or_else(|| "unknown CPU".into()),
        std::thread::available_parallelism().map_or(0, |n| n.get()),
        ram.map_or("unknown RAM".into(), gib),
    )
}

#[cfg(target_os = "macos")]
fn hardware_details() -> (Option<String>, Option<u64>) {
    let sysctl = |key: &str| {
        let out = Command::new("sysctl").args(["-n", key]).output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    (
        sysctl("machdep.cpu.brand_string"),
        sysctl("hw.memsize").and_then(|s| s.parse().ok()),
    )
}

#[cfg(target_os = "linux")]
fn hardware_details() -> (Option<String>, Option<u64>) {
    let field = |path: &str, key: &str| {
        let text = std::fs::read_to_string(path).ok()?;
        text.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_once(':'))
            .map(|(_, v)| v.trim().to_string())
    };
    let kib = field("/proc/meminfo", "MemTotal")
        .and_then(|v| v.trim_end_matches(" kB").parse::<u64>().ok());
    (field("/proc/cpuinfo", "model name"), kib.map(|k| k * 1024))
}

#[cfg(windows)]
fn hardware_details() -> (Option<String>, Option<u64>) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    // SAFETY: plain data with `dwLength` set, as the API requires.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    let ram = (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullTotalPhys);
    (std::env::var("PROCESSOR_IDENTIFIER").ok(), ram)
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn hardware_details() -> (Option<String>, Option<u64>) {
    (None, None)
}

/// A short hash of the binary, so a report names exactly what it measured.
fn binary_digest(bin: &str) -> String {
    use sha2::{Digest, Sha256};
    std::fs::read(bin).map_or("unreadable".into(), |bytes| {
        Sha256::digest(&bytes)
            .iter()
            .take(6)
            .map(|b| format!("{b:02x}"))
            .collect()
    })
}

/// `BENCH_REVISION`, else the commit of the checkout the binary sits in
/// (which, when comparing, is not this harness's), marked `-dirty` when
/// that checkout has uncommitted changes.
fn revision(bin: &str) -> String {
    if let Ok(revision) = std::env::var("BENCH_REVISION") {
        return revision;
    }
    let dir = std::path::Path::new(bin)
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    match git(&["rev-parse", "--short", "HEAD"]) {
        Some(head) if git(&["status", "--porcelain"]).is_some_and(|s| !s.is_empty()) => {
            format!("{head}-dirty")
        }
        Some(head) => head,
        None => "unknown".into(),
    }
}

#[test]
#[ignore = "benchmark: needs a live PostgreSQL and POSTGRES_PLUGIN_BIN (see docs/benchmark.md)"]
fn benchmark_paged_and_unlimited_queries() {
    let bin = std::env::var("POSTGRES_PLUGIN_BIN").expect("POSTGRES_PLUGIN_BIN must be set");
    let samples: usize = env_or("BENCH_SAMPLES", "5")
        .parse()
        .expect("BENCH_SAMPLES must be a number");
    assert!(samples >= 1, "BENCH_SAMPLES must be at least 1");
    let timeout = Duration::from_secs(
        env_or("BENCH_TIMEOUT_SECS", "120")
            .parse()
            .expect("BENCH_TIMEOUT_SECS must be a number"),
    );

    seed(&bin, timeout);
    check_page_boundary(&bin, timeout);

    let modes = [
        Mode {
            name: "5k-page500-session",
            table: "rows_5k",
            table_rows: 5_000,
            limit: Some(PAGE_SIZE),
            session: true,
        },
        Mode {
            name: "5k-page500-sessionless",
            table: "rows_5k",
            table_rows: 5_000,
            limit: Some(PAGE_SIZE),
            session: false,
        },
        Mode {
            name: "100k-unlimited-session",
            table: "rows_100k",
            table_rows: 100_000,
            limit: None,
            session: true,
        },
        Mode {
            name: "100k-unlimited-sessionless",
            table: "rows_100k",
            table_rows: 100_000,
            limit: None,
            session: false,
        },
    ];

    let mut report = format!(
        "## Plugin benchmark\n\n\
         - Binary: `{bin}`, sha256 `{}`, revision {}\n\
         - PostgreSQL: {}, `{}:{}/{}`, plain TCP, no TLS, no pooler\n\
         - Platform: {} {}, {}\n\
         - Samples per mode: {samples} (fresh process each)\n\n\
         | Mode | OK | Rows | Response bytes | Startup ms | Latency ms | Peak RSS MiB |\n\
         | --- | --- | --- | --- | --- | --- | --- |\n",
        binary_digest(&bin),
        revision(&bin),
        server_version(&bin, timeout),
        env_or("PGHOST", "127.0.0.1"),
        env_or("PGPORT", "54320"),
        env_or("PGDATABASE", "testdb"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        hardware(),
    );
    let mut failures = Vec::new();
    for mode in &modes {
        let mut ok = Vec::new();
        for n in 0..samples {
            match run_sample(&bin, timeout, mode, n) {
                Ok(sample) => ok.push(sample),
                Err(e) => failures.push(format!("{} sample {n}: {e}", mode.name)),
            }
        }
        let median = |v: Vec<usize>| spread(v).map_or("-".into(), |(m, _, _)| m.to_string());
        report.push_str(&format!(
            "| {} | {}/{samples} | {} | {} | {} | {} | {} |\n",
            mode.name,
            ok.len(),
            median(ok.iter().map(|s| s.rows).collect()),
            median(ok.iter().map(|s| s.bytes).collect()),
            fmt_ms(ok.iter().map(|s| s.startup).collect()),
            fmt_ms(ok.iter().map(|s| s.latency).collect()),
            fmt_mib(ok.iter().filter_map(|s| s.peak_rss).collect()),
        ));
    }
    report.push_str("\nTimes and memory are median (min–max).\n");
    if !failures.is_empty() {
        report.push_str("\nFailed samples:\n\n");
        for failure in &failures {
            report.push_str(&format!("- {failure}\n"));
        }
    }

    eprintln!("\n{report}");
    if let Ok(path) = std::env::var("BENCH_REPORT") {
        std::fs::write(&path, &report).unwrap_or_else(|e| panic!("write {path}: {e}"));
    }
    if std::env::var_os("BENCH_KEEP_FIXTURE").is_none() {
        teardown(&bin, timeout);
    }
    assert!(failures.is_empty(), "{} failed samples", failures.len());
}
