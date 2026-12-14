//! Open disputes: a check about the network, reporting each pending dispute and its deadline.
//!
//! A dispute stays open until the arbitrator accepts, rejects or draws it. Its deadline is
//! `cancellableAt`, when the fisherman may also cancel it — after that, a dispute nobody acted
//! on can go away unresolved. The network-monitoring subgraph keeps each dispute's status and
//! deadline, so this check is one query against the network's subgraph source.
//!
//! The check reports timestamps, not time left: how close is too close is for alert rules to
//! decide. A dispute's series disappear once it is resolved.

use std::str::FromStr;
use std::time::{Duration, Instant};

use alloy::primitives::Address;
use alloy::transports::http::reqwest;
use serde_json::Value;

use crate::check::{CheckId, Measurement, Observation, Reading, Subject, Unit, Unreadable};
use crate::subgraph::Endpoint;

pub const KIND: &str = "disputes";
/// When the dispute was created, unix seconds.
pub const M_DISPUTE_CREATED: &str = "dispute_created_timestamp";
/// When the fisherman may cancel it, unix seconds.
pub const M_DISPUTE_DEADLINE: &str = "dispute_deadline_timestamp";

/// Pending disputes. A handful at a time is normal; a thousand would itself be the incident.
const QUERY: &str = "{ disputes(first: 1000, orderBy: createdAt, where: { status: Pending }) \
     { id type indexer fisherman createdAt cancellableAt } }";

/// One pending dispute.
#[derive(Debug, Clone, PartialEq)]
pub struct Dispute {
    /// bytes32 dispute id, as 0x hex.
    pub id: String,
    /// `Query`, `Indexing` or `IndexingFee`.
    pub kind: String,
    pub indexer: Address,
    pub fisherman: Address,
    pub created_at: u64,
    pub deadline: u64,
}

/// Run the check. `source` is the network's verified subgraph source, or `None` when it has
/// none or it failed verification; then the check is unreadable, never "no disputes".
pub async fn run(
    network: &str,
    http: &reqwest::Client,
    source: Option<&Endpoint>,
    source_name: String,
    now: u64,
) -> Reading {
    let started = Instant::now();
    let observation = match source {
        None => Err(Unreadable::new(
            "source_unavailable",
            format!("source {source_name} is unavailable"),
        )),
        Some(endpoint) => {
            match crate::subgraph::query_data(
                http,
                endpoint,
                &serde_json::json!({ "query": QUERY }),
            )
            .await
            .and_then(|data| parse(&data))
            {
                Ok(rows) => Ok(observe(&rows, now)),
                Err(reason) if reason.contains("no field `disputes`") => {
                    Err(Unreadable::read_failed(format!(
                        "{source_name} does not track disputes yet ({reason})"
                    )))
                }
                Err(reason) => Err(Unreadable::read_failed(reason)),
            }
        }
    };
    reading(network, observation, started.elapsed())
}

pub fn reading(
    network: &str,
    observation: Result<Observation, Unreadable>,
    duration: Duration,
) -> Reading {
    Reading {
        id: CheckId::new(KIND, network),
        network: network.to_string(),
        subject: Subject::Network,
        observation,
        remediation: None,
        duration,
    }
}

/// Measurements and a sentence. Pure: `now` only shapes the sentence, never a value.
pub fn observe(rows: &[Dispute], now: u64) -> Observation {
    let summary = match rows.iter().map(|d| d.deadline).min() {
        None => "no open disputes".to_string(),
        Some(next) if next <= now => format!(
            "{} open, a deadline passed {} ago",
            rows.len(),
            days(now - next)
        ),
        Some(next) => format!("{} open, next deadline in {}", rows.len(), days(next - now)),
    };
    let mut observation = Observation::new(summary);
    for d in rows {
        let subject = Subject::Dispute {
            dispute: d.id.clone(),
            kind: d.kind.clone(),
            indexer: d.indexer,
            fisherman: d.fisherman,
        };
        observation = observation
            .with(Measurement {
                name: M_DISPUTE_CREATED,
                value: d.created_at as f64,
                unit: Unit::Timestamp,
                subject: subject.clone(),
            })
            .with(Measurement {
                name: M_DISPUTE_DEADLINE,
                value: d.deadline as f64,
                unit: Unit::Timestamp,
                subject,
            });
    }
    observation
}

/// A measurement's timestamp as a UTC date, for display.
pub fn utc(timestamp: f64) -> String {
    match chrono::DateTime::from_timestamp(timestamp as i64, 0) {
        Some(dt) => dt.format("%Y-%m-%d %H:%M UTC").to_string(),
        None => format!("timestamp {timestamp}"),
    }
}

/// `3.5d`, or hours under a day.
fn days(secs: u64) -> String {
    if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{:.1}d", secs as f64 / 86_400.0)
    }
}

/// Parse the `disputes` response. BigInt fields arrive as strings.
fn parse(data: &Value) -> Result<Vec<Dispute>, String> {
    let rows = data
        .get("disputes")
        .and_then(Value::as_array)
        .ok_or_else(|| "response has no disputes".to_string())?;
    rows.iter()
        .map(|row| {
            let text = |field: &str| {
                row.get(field)
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("dispute {field} is missing"))
            };
            let address = |field: &str| {
                let s = text(field)?;
                Address::from_str(s).map_err(|_| format!("dispute {field} {s} is not an address"))
            };
            let seconds = |field: &str| {
                row.get(field)
                    .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()))
                    .ok_or_else(|| format!("dispute {field} is missing or not a number"))
            };
            Ok(Dispute {
                id: text("id")?.to_lowercase(),
                kind: text("type")?.to_string(),
                indexer: address("indexer")?,
                fisherman: address("fisherman")?,
                created_at: seconds("createdAt")?,
                deadline: seconds("cancellableAt")?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";

    fn dispute(id: &str, deadline: u64) -> Dispute {
        Dispute {
            id: id.to_string(),
            kind: "Query".into(),
            indexer: Address::repeat_byte(1),
            fisherman: Address::repeat_byte(2),
            created_at: 1_000,
            deadline,
        }
    }

    #[test]
    fn parses_disputes_with_string_bigints() {
        let data = serde_json::json!({ "disputes": [{
            "id": ID.to_uppercase().replace("0X", "0x"),
            "type": "IndexingFee",
            "indexer": "0x0a015d9e17d3978164486473a2ddbb654418db07",
            "fisherman": "0x00000000000000000000000000000000000000f1",
            "createdAt": "1765000000",
            "cancellableAt": "1767419200",
        }]});
        let rows = parse(&data).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, ID, "ids are lowercased so labels are stable");
        assert_eq!(rows[0].kind, "IndexingFee");
        assert_eq!(rows[0].created_at, 1_765_000_000);
        assert_eq!(rows[0].deadline, 1_767_419_200);
    }

    #[test]
    fn each_dispute_is_its_own_subject_with_both_timestamps() {
        let obs = observe(&[dispute(ID, 5_000)], 1_000);
        assert_eq!(obs.measurements.len(), 2);
        assert!(obs.measurements.iter().all(|m| m.subject.name() == ID));
        let deadline = obs.measurement(M_DISPUTE_DEADLINE).unwrap();
        assert_eq!(deadline.value, 5_000.0);
        assert_eq!(deadline.subject.kind(), "dispute");
    }

    #[test]
    fn the_summary_names_the_nearest_deadline() {
        let day = 86_400;
        let rows = [dispute(ID, 10 * day), dispute("0x22", 3 * day)];
        assert_eq!(observe(&rows, 0).summary, "2 open, next deadline in 3.0d");
        assert_eq!(
            observe(&rows, 3 * day + 7200).summary,
            "2 open, a deadline passed 2h ago"
        );
        assert_eq!(observe(&[], 0).summary, "no open disputes");
    }

    #[test]
    fn a_schema_without_disputes_is_an_error_not_none_open() {
        assert!(parse(&serde_json::json!({})).is_err());
    }
}
