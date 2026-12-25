//! Ingestion loop: scrape every workspace target on an interval, append the records it gives
//! to the ingest dir's `records.jsonl`, track completeness (ingestion rate and completeness are
//! themselves reported metrics — §12).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

use crate::workspace_view::ScrapeTarget;
use crate::{TelemetryError, promtext, scrape};

#[derive(Debug, Default, Serialize, Deserialize, Clone)]
pub struct IngestStats {
    pub rounds: u64,
    pub scrapes_ok: u64,
    pub scrapes_failed: u64,
    pub samples_total: u64,
    /// Scrapes against `optional_scrape_targets` (§6) — tracked separately
    /// so a target that's legitimately absent under some experiment arms
    /// never drags down `completeness_pct()`.
    #[serde(default)]
    pub optional_scrapes_ok: u64,
    #[serde(default)]
    pub optional_scrapes_failed: u64,
    /// Lines read from the log files `entities.json` names (`crate::logs`).
    #[serde(default)]
    pub log_lines_total: u64,
}

impl IngestStats {
    /// Completeness over *required* targets only — see `optional_scrapes_*`
    /// for the (uncounted) optional-target attempts.
    pub fn completeness_pct(&self) -> f64 {
        let attempts = self.scrapes_ok + self.scrapes_failed;
        if attempts == 0 {
            return 100.0;
        }
        self.scrapes_ok as f64 * 100.0 / attempts as f64
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before unix epoch")
        .as_millis() as i64
}

/// One scrape round across all targets. Failures are counted, not fatal.
///
/// Each round appends records to `records.jsonl` (`ARCHITECTURE.md` §12): a `sample` per value,
/// named by the entity `entities.json` binds the target to, and a `gap` for a required target
/// that did not answer, spanning the round. The round also reads what the entities' log files
/// gained into `logs.jsonl`.
pub async fn scrape_round(
    targets: &[ScrapeTarget],
    ingest_dir: &Path,
    stats: &mut IngestStats,
) -> Result<(), TelemetryError> {
    let entities = crate::records::Entities::load(ingest_dir);
    let mut logs = crate::logs::Tailer::load(ingest_dir, entities.logs().to_vec());
    scrape_round_into(
        targets,
        ingest_dir,
        stats,
        &entities,
        &mut logs,
        Duration::from_secs(1),
    )
    .await
}

async fn scrape_round_into(
    targets: &[ScrapeTarget],
    ingest_dir: &Path,
    stats: &mut IngestStats,
    entities: &crate::records::Entities,
    logs: &mut crate::logs::Tailer,
    interval: Duration,
) -> Result<(), TelemetryError> {
    let ts_ns = now_ms() * 1_000_000;
    let mut records = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(ingest_dir.join("records.jsonl"))
        .await?;
    let mut lines = String::new();

    for target in targets {
        match scrape::fetch_metrics(entities.dial(&target.address)).await {
            Ok(body) => {
                if target.optional {
                    stats.optional_scrapes_ok += 1;
                } else {
                    stats.scrapes_ok += 1;
                }
                let entity = entities.of(&target.address);
                for s in promtext::parse(&body) {
                    stats.samples_total += 1;
                    // A target serving many entities (vxedged's own exporter) names each
                    // sample's entity in an `entity` label, which wins over the target's.
                    let mut labels = crate::records::parse_labels(&s.labels);
                    let entity = labels
                        .remove("entity")
                        .unwrap_or_else(|| entity.to_string());
                    let rec = crate::records::Record::Sample {
                        ts_ns,
                        entity,
                        metric: s.metric.clone(),
                        labels,
                        value: s.value,
                    };
                    lines.push_str(&serde_json::to_string(&rec).expect("serializable record"));
                    lines.push('\n');
                }
            }
            Err(e) => {
                if target.optional {
                    stats.optional_scrapes_failed += 1;
                } else {
                    stats.scrapes_failed += 1;
                    let rec = crate::records::Record::Gap {
                        entity: entities.of(&target.address).to_string(),
                        metric: None,
                        from_ns: ts_ns,
                        to_ns: ts_ns + interval.as_nanos() as i64,
                        reason: format!("scrape of {} failed: {e}", target.address),
                    };
                    lines.push_str(&serde_json::to_string(&rec).expect("serializable record"));
                    lines.push('\n');
                }
                tracing::warn!(target = %target.address, error = %e, optional = target.optional, "scrape failed");
            }
        }
    }
    records.write_all(lines.as_bytes()).await?;
    // A tokio file finishes writes on a background thread: without a flush the round can return,
    // and a reader see the file, before its records are written.
    records.flush().await?;
    // After this round's own records: the campaign runner's phase markers, in the order it wrote
    // them (`crate::phases`).
    crate::phases::drain(ingest_dir)?;
    // Bounded by `logs::ROUND_CAP` per file, so a plain read does not hold the round up.
    stats.log_lines_total += logs.round(ts_ns)?;
    stats.rounds += 1;
    Ok(())
}

/// Scrape all targets every `interval` for `duration`; returns final stats
/// (also written to `<ingest_dir>/ingest-stats.json` for the archive).
pub async fn run_ingest(
    targets: &[ScrapeTarget],
    ingest_dir: PathBuf,
    interval: Duration,
    duration: Duration,
) -> Result<IngestStats, TelemetryError> {
    tokio::fs::create_dir_all(&ingest_dir).await?;
    let mut stats = IngestStats::default();
    // Inclusive range so the last tick lands at rounds*interval == duration
    // (tokio::time::interval's first tick fires immediately) — matches
    // sample.rs's loop so ingest and sample cover the same window instead of
    // ingest finishing early and silently missing scrapes near the end.
    let rounds = (duration.as_secs() / interval.as_secs().max(1)).max(1);
    let entities = crate::records::Entities::load(&ingest_dir);
    let mut logs = crate::logs::Tailer::load(&ingest_dir, entities.logs().to_vec());
    let mut ticker = tokio::time::interval(interval);
    for _ in 0..=rounds {
        ticker.tick().await;
        scrape_round_into(
            targets,
            &ingest_dir,
            &mut stats,
            &entities,
            &mut logs,
            interval,
        )
        .await?;
    }
    tokio::fs::write(
        ingest_dir.join("ingest-stats.json"),
        serde_json::to_vec_pretty(&stats).expect("serializable stats"),
    )
    .await?;
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Answer every connection with `body`. Every one, not the first: a connection from another
    /// test must not use up the answer this test's scrape is waiting for.
    async fn serve(listener: TcpListener, body: &'static str) {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    }

    /// An address where nothing listens, held for as long as the socket lives: bound but not
    /// listening, so a connection is refused and no other test is handed the port meanwhile.
    async fn dead_addr() -> (tokio::net::TcpSocket, String) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = socket.local_addr().unwrap().to_string();
        (socket, addr)
    }

    async fn tmp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vxtel-ingest-test-{label}-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        dir
    }

    #[tokio::test]
    async fn optional_target_failure_does_not_affect_completeness() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ok_addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(serve(listener, "vxtest_metric 1\n"));
        let (_held, dead) = dead_addr().await;
        let targets = vec![
            ScrapeTarget {
                address: ok_addr,
                optional: false,
            },
            ScrapeTarget {
                address: dead,
                optional: true,
            },
        ];
        let dir = tmp_dir("optional").await;
        let mut stats = IngestStats::default();
        scrape_round(&targets, &dir, &mut stats).await.unwrap();

        assert_eq!(stats.scrapes_ok, 1);
        assert_eq!(stats.scrapes_failed, 0);
        assert_eq!(stats.optional_scrapes_ok, 0);
        assert_eq!(stats.optional_scrapes_failed, 1);
        assert_eq!(
            stats.completeness_pct(),
            100.0,
            "optional failure must not count"
        );
        // Nothing names a log file, yet a reader following logs sees an open, empty file.
        assert_eq!(
            std::fs::read_to_string(dir.join(crate::logs::FILE)).unwrap(),
            ""
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn required_target_failure_reduces_completeness() {
        let (_held, dead) = dead_addr().await;
        let targets = vec![ScrapeTarget {
            address: dead,
            optional: false,
        }];
        let dir = tmp_dir("required").await;
        let mut stats = IngestStats::default();
        scrape_round(&targets, &dir, &mut stats).await.unwrap();

        assert_eq!(stats.scrapes_failed, 1);
        assert_eq!(stats.completeness_pct(), 0.0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Each round writes records: samples named by the entity `entities.json` binds the
    /// target to, and a gap for a required target that did not answer.
    #[tokio::test]
    async fn a_round_writes_entity_samples_and_gaps() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ok_addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(serve(
            listener,
            "vxtest_rtt_seconds{quantile=\"0.99\"} 0.5\nvxedge_node_cpu_seconds_total{entity=\"car/_/hpc1\"} 3\n",
        ));
        let (_held, dead) = dead_addr().await;
        let dir = tmp_dir("records").await;
        std::fs::write(
            dir.join("entities.json"),
            format!(
                r#"[{{"path":"car/front/ecu1","kind":"node","scrape_targets":["{ok_addr}"],
                     "logs":[{{"stream":"serial","path":"ecu1.serial.log"}}]}}]"#
            ),
        )
        .unwrap();
        std::fs::write(dir.join("ecu1.serial.log"), "login: \nbooting\n").unwrap();
        let targets = vec![
            ScrapeTarget {
                address: ok_addr,
                optional: false,
            },
            ScrapeTarget {
                address: dead,
                optional: false,
            },
        ];
        let mut stats = IngestStats::default();
        scrape_round(&targets, &dir, &mut stats).await.unwrap();
        assert_eq!(stats.log_lines_total, 2);
        let log = std::fs::read_to_string(dir.join(crate::logs::FILE)).unwrap();
        assert!(
            matches!(serde_json::from_str(log.lines().nth(1).unwrap()).unwrap(),
            crate::records::Record::Log { entity, stream, line, .. }
            if entity == "car/front/ecu1" && stream == "serial" && line == "booting"),
            "{log}"
        );
        let text = std::fs::read_to_string(dir.join("records.jsonl")).unwrap();
        let recs: Vec<crate::records::Record> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            matches!(&recs[0], crate::records::Record::Sample { entity, labels, .. }
            if entity == "car/front/ecu1" && labels["quantile"] == "0.99"),
            "{recs:?}"
        );
        assert!(
            matches!(&recs[1], crate::records::Record::Sample { entity, labels, .. }
            if entity == "car/_/hpc1" && !labels.contains_key("entity")),
            "{recs:?}"
        );
        assert!(
            matches!(&recs[2], crate::records::Record::Gap { entity, .. } if entity == "host"),
            "{recs:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
    /// A target `scrape_via` maps elsewhere is dialed there, and stays itself: its samples and
    /// its gap name the entity the target is bound to, and the gap names the target.
    #[tokio::test]
    async fn a_target_is_read_through_its_scrape_via_page() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let page = format!(
            "{}/runs/0/targets/10.9.0.2:9470",
            listener.local_addr().unwrap()
        );
        tokio::spawn(serve(listener, "vxtest_frames_total 7\n"));
        let (_held, dead) = dead_addr().await;
        let dir = tmp_dir("via").await;
        std::fs::write(
            dir.join("entities.json"),
            format!(
                r#"[{{"path":"car/_/hpc","kind":"node",
                     "scrape_targets":["10.9.0.2:9470","10.9.0.3:9470"],
                     "scrape_via":{{"10.9.0.2:9470":"{page}","10.9.0.3:9470":"{dead}"}}}}]"#
            ),
        )
        .unwrap();
        let targets = vec![
            ScrapeTarget {
                address: "10.9.0.2:9470".into(),
                optional: false,
            },
            ScrapeTarget {
                address: "10.9.0.3:9470".into(),
                optional: false,
            },
        ];
        let mut stats = IngestStats::default();
        scrape_round(&targets, &dir, &mut stats).await.unwrap();
        assert_eq!((stats.scrapes_ok, stats.scrapes_failed), (1, 1));
        let text = std::fs::read_to_string(dir.join("records.jsonl")).unwrap();
        let recs: Vec<crate::records::Record> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            matches!(&recs[0], crate::records::Record::Sample { entity, metric, value, .. }
            if entity == "car/_/hpc" && metric == "vxtest_frames_total" && *value == 7.0),
            "{recs:?}"
        );
        assert!(
            matches!(&recs[1], crate::records::Record::Gap { entity, reason, .. }
            if entity == "car/_/hpc" && reason.contains("10.9.0.3:9470")),
            "{recs:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
