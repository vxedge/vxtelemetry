//! Per-process resource sampling (§12 compute metrics): CPU% and RSS of
//! processes matched by cmdline regex, sampled on an interval and archived
//! alongside the latency data. Built for exp-002b (packaging resource cost);
//! reused by exp-003 (OTA co-location footprint).

use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::TelemetryError;

#[derive(Debug, Clone)]
pub struct Matcher {
    pub label: String,
    pub regex: regex_lite::Regex,
}

impl Matcher {
    /// Parse `label=regex` CLI form.
    pub fn parse(spec: &str) -> Result<Self, TelemetryError> {
        let (label, pattern) = spec.split_once('=').ok_or_else(|| {
            TelemetryError::Manifest(format!("--match needs label=regex: {spec}"))
        })?;
        Ok(Self {
            label: label.to_string(),
            regex: regex_lite::Regex::new(pattern)
                .map_err(|e| TelemetryError::Manifest(format!("bad regex `{pattern}`: {e}")))?,
        })
    }
}

fn clock_ticks() -> Result<u64, TelemetryError> {
    let result = std::process::Command::new("getconf")
        .arg("CLK_TCK")
        .output()?;
    String::from_utf8_lossy(&result.stdout)
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|n| result.status.success() && *n > 0)
        .ok_or_else(|| {
            TelemetryError::Manifest(
                "Cannot determine CLK_TCK. Check getconf on the sampling host.".into(),
            )
        })
}

#[derive(Clone, Copy)]
struct Observation {
    ticks: u64,
    start: u64,
    parent: u32,
    threads: u32,
    rss_kb: u64,
    at: Instant,
    unix_ms: i64,
}

fn stat_fields(stat: &str) -> Option<(u64, u64, u32, u32)> {
    // comm can contain spaces and closing parentheses. Fields resume at state (3).
    let rest = stat.get(stat.rfind(')')? + 1..)?;
    let fields: Vec<_> = rest.split_whitespace().collect();
    let ticks = fields
        .get(11)?
        .parse::<u64>()
        .ok()?
        .checked_add(fields.get(12)?.parse().ok()?)?;
    Some((
        ticks,
        fields.get(19)?.parse().ok()?,
        fields.get(1)?.parse().ok()?,
        fields.get(17)?.parse().ok()?,
    ))
}

fn read_proc(pid: u32) -> Option<Observation> {
    let path = format!("/proc/{pid}/stat");
    let (ticks, start, parent, threads) = stat_fields(&std::fs::read_to_string(&path).ok()?)?;
    let at = Instant::now();
    let unix_ms = now_ms();
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let rss_kb = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    if stat_fields(&std::fs::read_to_string(path).ok()?)?.1 != start {
        return None;
    }
    Some(Observation {
        ticks,
        start,
        parent,
        threads,
        rss_kb,
        at,
        unix_ms,
    })
}

fn cpu_rate(previous: Observation, current: Observation, hz: u64) -> Option<(f64, u128)> {
    if previous.start != current.start {
        return None;
    }
    let delta = current.ticks.checked_sub(previous.ticks)?;
    let elapsed = current.at.checked_duration_since(previous.at)?;
    if elapsed.is_zero() || hz == 0 {
        return None;
    }
    Some((
        100.0 * delta as f64 / hz as f64 / elapsed.as_secs_f64(),
        elapsed.as_nanos(),
    ))
}

fn matching_pids(matchers: &[Matcher]) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return out;
    };
    let me = std::process::id();
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let cmdline = String::from_utf8_lossy(&raw).replace('\0', " ");
        for m in matchers {
            if m.regex.is_match(&cmdline) {
                out.push((m.label.clone(), pid));
                break;
            }
        }
    }
    out
}

#[derive(Serialize)]
struct Sample<'a> {
    ts_unix_ms: i64,
    label: &'a str,
    pid: u32,
    parent_pid: u32,
    start_ticks: u64,
    clock_ticks_per_second: u64,
    threads: u32,
    elapsed_ns: u128,
    cpu_pct: f64,
    rss_kb: u64,
}

#[derive(Default, Serialize)]
pub struct LabelSummary {
    pub samples: u64,
    pub cpu_pct_mean: f64,
    pub cpu_pct_max: f64,
    pub rss_mb_mean: f64,
    pub rss_mb_max: f64,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_millis() as i64
}

#[derive(Serialize)]
struct HostPressure {
    ts_unix_ms: i64,
    cpu_some_us: Option<u64>,
    memory_some_us: Option<u64>,
    io_some_us: Option<u64>,
}

fn some_total(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix("some "))?
        .split_whitespace()
        .find_map(|pair| pair.strip_prefix("total="))?
        .parse()
        .ok()
}

fn host_pressure() -> HostPressure {
    let read = |path| some_total(&std::fs::read_to_string(path).ok()?);
    HostPressure {
        ts_unix_ms: now_ms(),
        cpu_some_us: read("/proc/pressure/cpu"),
        memory_some_us: read("/proc/pressure/memory"),
        io_some_us: read("/proc/pressure/io"),
    }
}

/// Sample matched processes every `interval` for `duration`; write
/// `resource-samples.jsonl` + `resource-summary.json` into `out_dir`.
pub async fn run_sample(
    matchers: &[Matcher],
    out_dir: &Path,
    interval: Duration,
    duration: Duration,
) -> Result<HashMap<String, LabelSummary>, TelemetryError> {
    sample_with_pressure(matchers, out_dir, interval, duration, false).await
}

/// Include Linux system-wide PSI only when the operator requested it.
pub async fn sample_with_pressure(
    matchers: &[Matcher],
    out_dir: &Path,
    interval: Duration,
    duration: Duration,
    include_pressure: bool,
) -> Result<HashMap<String, LabelSummary>, TelemetryError> {
    std::fs::create_dir_all(out_dir)?;
    let mut pressure = String::new();
    if interval.is_zero() {
        return Err(TelemetryError::Manifest(
            "Use a positive sampling interval".into(),
        ));
    }
    let tick_hz = tokio::task::spawn_blocking(clock_ticks)
        .await
        .map_err(|e| TelemetryError::Manifest(format!("Clock query failed: {e}")))??;
    let mut previous = HashMap::new();
    let mut lines = String::new();
    let mut agg: HashMap<String, Vec<(f64, u64)>> = HashMap::new();

    let rounds = (duration.as_millis() / interval.as_millis().max(1)).max(1);
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    for _ in 0..=rounds {
        ticker.tick().await;
        let matchers_owned = matchers.to_vec();
        let (observed, psi) = tokio::task::spawn_blocking(move || {
            let rows = matching_pids(&matchers_owned)
                .into_iter()
                .filter_map(|(label, pid)| read_proc(pid).map(|obs| (label, pid, obs)))
                .collect::<Vec<_>>();
            (rows, include_pressure.then(host_pressure))
        })
        .await
        .map_err(|e| TelemetryError::Manifest(format!("Process sampling failed: {e}")))?;
        if let Some(sample) = psi {
            pressure.push_str(&serde_json::to_string(&sample).expect("serializable counters"));
            pressure.push('\n');
        }
        let mut next = HashMap::new();
        for (label, pid, obs) in observed {
            let key = (label.clone(), pid);
            let last = previous.get(&key).copied();
            next.insert(key, obs);
            let Some((cpu_pct, elapsed_ns)) = last.and_then(|old| cpu_rate(old, obs, tick_hz))
            else {
                continue;
            };
            let rss_kb = obs.rss_kb;
            let s = Sample {
                ts_unix_ms: obs.unix_ms,
                label: &label,
                pid,
                parent_pid: obs.parent,
                start_ticks: obs.start,
                clock_ticks_per_second: tick_hz,
                threads: obs.threads,
                elapsed_ns,
                cpu_pct,
                rss_kb,
            };
            lines.push_str(&serde_json::to_string(&s).expect("serializable sample"));
            lines.push('\n');
            agg.entry(label).or_default().push((cpu_pct, rss_kb));
        }
        previous = next;
    }
    if include_pressure {
        std::fs::write(out_dir.join("host-pressure.jsonl"), pressure)?;
    }
    std::fs::write(out_dir.join("resource-samples.jsonl"), &lines)?;

    let mut summary: HashMap<String, LabelSummary> = HashMap::new();
    for (label, vals) in agg {
        let n = vals.len() as f64;
        let cpu: Vec<f64> = vals.iter().map(|v| v.0).collect();
        let rss: Vec<f64> = vals.iter().map(|v| v.1 as f64 / 1024.0).collect();
        summary.insert(
            label,
            LabelSummary {
                samples: vals.len() as u64,
                cpu_pct_mean: cpu.iter().sum::<f64>() / n,
                cpu_pct_max: cpu.iter().cloned().fold(0.0, f64::max),
                rss_mb_mean: rss.iter().sum::<f64>() / n,
                rss_mb_max: rss.iter().cloned().fold(0.0, f64::max),
            },
        );
    }
    std::fs::write(
        out_dir.join("resource-summary.json"),
        serde_json::to_vec_pretty(&summary).expect("serializable summary"),
    )?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matcher_parses_label_and_regex() {
        let m = Matcher::parse("qemu=qemu-system.*vx-node").unwrap();
        assert_eq!(m.label, "qemu");
        assert!(m.regex.is_match("qemu-system-x86_64 -name vx-node-1"));
        assert!(Matcher::parse("noequals").is_err());
    }

    #[test]
    fn reads_own_proc_stat() {
        let obs = read_proc(std::process::id()).expect("self readable");
        assert!(
            obs.rss_kb > 100,
            "own RSS should exceed 100 kB, got {}",
            obs.rss_kb
        );
        assert!(obs.threads > 0);
        assert!(obs.start > 0);
    }

    #[test]
    fn rates_require_continuous_identity_and_use_observed_elapsed_time() {
        let old = Observation {
            ticks: 10,
            start: 1,
            parent: 2,
            threads: 3,
            rss_kb: 4,
            at: Instant::now(),
            unix_ms: 0,
        };
        let new = Observation {
            ticks: 35,
            at: old.at + Duration::from_millis(500),
            ..old
        };
        assert_eq!(cpu_rate(old, new, 100), Some((50.0, 500_000_000)));
        assert_eq!(cpu_rate(old, Observation { start: 2, ..new }, 100), None);
        assert_eq!(cpu_rate(old, Observation { ticks: 1, ..new }, 100), None);
        assert_eq!(cpu_rate(old, old, 100), None);
        assert_eq!(
            stat_fields("7 (a ) b) S 5 0 0 0 0 0 0 0 0 0 11 12 0 0 0 0 8 0 123"),
            Some((23, 123, 5, 8))
        );
        assert_eq!(stat_fields("7 (broken)"), None);
    }

    #[test]
    fn pressure_is_cumulative_and_absence_is_not_zero() {
        assert_eq!(
            some_total("full total=4\nsome avg10=0.02 total=19"),
            Some(19)
        );
        assert_eq!(some_total("full total=0"), None);
        assert_eq!(some_total("some total=?"), None);
    }

    #[tokio::test]
    async fn samples_self_and_summarizes() {
        let tmp = std::env::temp_dir().join(format!("vxtel-sample-{}", std::process::id()));
        // Match this test binary by its own file-name fragment. read_proc
        // skips our own pid, so match the *parent* cargo/test harness too —
        // simplest reliable target: any process containing "cargo" or our exe.
        let exe = std::env::current_exe().unwrap();
        let frag = exe.file_name().unwrap().to_string_lossy().to_string();
        let m = vec![Matcher::parse(&format!("self={frag}|cargo")).unwrap()];
        let summary = sample_with_pressure(
            &m,
            &tmp,
            Duration::from_millis(100),
            Duration::from_millis(400),
            true,
        )
        .await
        .unwrap();
        let s = summary.get("self").expect("matched own test process");
        assert!(s.samples >= 2);
        assert!(s.rss_mb_max > 0.1);
        let lines = std::fs::read_to_string(tmp.join("resource-samples.jsonl")).unwrap();
        for line in lines.lines() {
            let row: serde_json::Value = serde_json::from_str(line).unwrap();
            for key in [
                "start_ticks",
                "threads",
                "elapsed_ns",
                "clock_ticks_per_second",
            ] {
                assert!(row[key].as_u64().unwrap() > 0);
            }
            assert!(row["parent_pid"].is_u64());
            assert!(row.get("cmdline").is_none());
        }
        let pressure = std::fs::read_to_string(tmp.join("host-pressure.jsonl")).unwrap();
        assert_eq!(pressure.lines().count(), 5);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
