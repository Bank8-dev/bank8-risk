// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Risk
// SPDX-License-Identifier: Apache-2.0

//! Risk embedded measurement worker - the durable Bus tier of the access
//! order (membus → bus → owner API; principles §4.7): an in-process SSE
//! consumer on the `ledger` + `payments` families that updates risk
//! state incrementally from event payloads (no read-back - the events
//! carry the full domain snapshot per the payload-completeness rule),
//! then evaluates limits and emits `bank8:risk:limit:breached` exactly
//! once per (limit, direction) transition. Spawned from `build_state`
//! (the WKR-MERGE embedded-worker precedent - no separate binary).
//! MemBus is the state-refresh tier, not trigger transport.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use rust_decimal::Decimal;
use sqlx::Row;
use uuid::Uuid;

use crate::handlers::{emit_event, set_tenant_context, AppState};

/// Consumer group name - identifies this risk instance to Sentin8:Bus.
const CONSUMER_GROUP: &str = "bank8:risk:measure";

/// Reconnect delay when the Bus SSE connection drops or an error occurs.
const RECONNECT_DELAY: Duration = Duration::from_secs(2);

/// Shared worker state - the service state clone + Bus client.
struct WorkerState {
    state: AppState,
    bus: sentin8::bus::client::BusClient,
    families: Vec<String>,
}

/// Spawn the embedded measurement worker (called once from
/// `server::build_state`). One SSE connection per stream family.
pub async fn spawn(state: &AppState) {
    // Cert-presenting Bus client (CERTFREE-4V): the `risk-worker`
    // workload CERTIFICATE is the identity - no DCR, no token (auth
    // DESIGN §4.3f); the mint retries while the fleet boots.
    let bus = loop {
        match sentin8::bus::client::BusClient::for_workload(
            &state.config.sentin8_bus_url,
            &state.config.sentin8_auth_issuer,
            "risk-worker",
        )
        .await
        {
            Ok(c) => break c,
            Err(e) => {
                tracing::debug!(error = %e, "risk-worker bus client: certificate not ready yet");
                tokio::time::sleep(RECONNECT_DELAY).await;
            }
        }
    };

    let families = state.config.consume_families.clone();
    for family in families {
        let ws = Arc::new(WorkerState {
            state: state.clone(),
            bus: bus.clone(),
            families: vec![family.clone()],
        });
        tokio::spawn(async move {
            sse_consume_loop(ws).await;
        });
    }
}

/// SSE consumer loop for one stream family - connect to Bus, receive
/// pushed messages, process each measurement event (idempotently), ACK
/// on success, nack on failure so Bus tracks retries/DLQ, reconnect
/// with a 2s backoff.
async fn sse_consume_loop(state: Arc<WorkerState>) {
    let family = state.families[0].clone();
    tracing::info!(
        stream_family = %family,
        consumer_group = CONSUMER_GROUP,
        "risk-worker: bus SSE consumer starting"
    );

    loop {
        let resp = match state.bus.sse_consume(&family, CONSUMER_GROUP).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "risk-worker: sse_consume failed; retrying in 2s");
                tokio::time::sleep(RECONNECT_DELAY).await;
                continue;
            }
        };

        tracing::info!(stream_family = %family, "risk-worker: bus SSE connected");

        let mut buffer = String::new();
        let mut stream = resp.bytes_stream();

        while let Some(chunk_result) = stream.next().await {
            let chunk = match chunk_result {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(error = %e, "risk-worker: bus SSE stream error");
                    break;
                }
            };
            buffer.push_str(&String::from_utf8_lossy(&chunk));

            // Process complete events (separated by \n\n).
            while let Some(pos) = buffer.find("\n\n") {
                let event_text = buffer[..pos].to_string();
                buffer = buffer[pos + 2..].to_string();

                let mut data_line = String::new();
                for line in event_text.lines() {
                    if let Some(d) = line.strip_prefix("data:").map(|s| s.trim_start()) {
                        data_line = d.to_string();
                    }
                    // `id:` lines and `:` comments (heartbeats) are skipped.
                }
                if data_line.is_empty() {
                    continue;
                }

                let msg: serde_json::Value = match serde_json::from_str(&data_line) {
                    Ok(v) => v,
                    Err(_) => continue,
                };

                let message_id = msg["message_id"].as_str().unwrap_or("").to_string();
                // The envelope carries the producer's tenant env - the RLS
                // context for this event's guarded writes (the WKR-TX1
                // per-event context pattern).
                let env_id = msg["env_id"].as_str().unwrap_or("").to_string();
                let event_type = msg["event_type"].as_str().unwrap_or("").to_string();
                let payload = msg["payload"].clone();

                match process_measurement_event(&state.state, &env_id, &event_type, &payload).await
                {
                    Ok(()) => {
                        let _ = state.bus.ack(&family, CONSUMER_GROUP, &message_id).await;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, message_id = %message_id, "risk-worker: measurement event failed; nacking for retry/DLQ");
                        // Nack so Bus tracks retries / DLQ (the Option is
                        // the retry delay - None takes the default), then
                        // ACK to move on (the DLQ handles poison
                        // messages).
                        let _ = state
                            .bus
                            .nack(&family, CONSUMER_GROUP, &message_id, None)
                            .await;
                        let _ = state.bus.ack(&family, CONSUMER_GROUP, &message_id).await;
                    }
                }
            }
        }

        tracing::info!(stream_family = %family, "risk-worker: bus SSE disconnected - reconnecting");
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
}

/// Process one measurement event: set the per-event tenant context
/// (transaction-local, same connection as the guarded writes), absorb the
/// event idempotently, UPSERT the matching exposure row (bounded single-row
/// update - never a full recompute on the hot path, DESIGN.md §7), then
/// evaluate the limits and emit a breach exactly once per (limit, direction)
/// transition.
///
/// Idempotency is **structural**: the event key is inserted into
/// `risk.processed_events` first, and its unique constraint absorbs a
/// redelivery. That ordering matters because the exposure update is an
/// increment - a read-then-write check would let a concurrent redelivery
/// through and permanently inflate the measured position.
async fn process_measurement_event(
    state: &AppState,
    env_id: &str,
    event_type: &str,
    payload: &serde_json::Value,
) -> Result<(), String> {
    let env_uuid = Uuid::parse_str(env_id).map_err(|_| format!("unparsable env_id: {env_id}"))?;

    // Dedupe on the event idempotency key - re-delivery never
    // double-counts (§8 invariant; at-least-once stream + idempotent
    // consumer = effectively-once).
    let idem = payload["idempotency_key"]
        .as_str()
        .or_else(|| payload["id"].as_str())
        .unwrap_or_default();
    if idem.is_empty() {
        // No dedupe key on the envelope - skip rather than double-count.
        tracing::debug!(event_type = %event_type, "risk-worker: event without idempotency_key skipped");
        return Ok(());
    }

    // The measured movement: what changed, in which currency.
    let Some(measurement) = extract_measurement(event_type, payload) else {
        tracing::debug!(event_type = %event_type, "risk-worker: event carries no measurable amount");
        return Ok(());
    };

    let mut tx = state
        .pool
        .begin()
        .await
        .map_err(|e| format!("begin: {e}"))?;
    set_tenant_context(&mut tx, env_uuid).await;

    // ── 1. Absorb the event, structurally. A conflict means we have already
    // measured it, so there is nothing left to do.
    let fresh = sqlx::query(
        r#"INSERT INTO processed_events (env_id, event_key, event_type)
           VALUES ($1, $2, $3)
           ON CONFLICT (env_id, event_key) DO NOTHING
           RETURNING id"#,
    )
    .bind(env_uuid)
    .bind(idem)
    .bind(event_type)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| format!("dedupe insert: {e}"))?;
    if fresh.is_none() {
        tracing::debug!(event_key = %idem, "risk-worker: event already measured");
        return Ok(());
    }

    // ── 2. Increment the exposure for this dimension and currency.
    let delta = measurement.signed_amount();
    sqlx::query(
        r#"INSERT INTO exposures (env_id, dimension, currency, amount)
           VALUES ($1, $2, $3, $4)
           ON CONFLICT (env_id, dimension, currency)
           DO UPDATE SET amount = exposures.amount + $4, updated_at = now()"#,
    )
    .bind(env_uuid)
    .bind(&measurement.dimension)
    .bind(&measurement.currency)
    .bind(delta)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("exposure upsert: {e}"))?;

    let exposure: Decimal = sqlx::query_scalar(
        "SELECT amount FROM exposures
          WHERE env_id = $1 AND dimension = $2 AND currency = $3",
    )
    .bind(env_uuid)
    .bind(&measurement.dimension)
    .bind(&measurement.currency)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| format!("exposure read-back: {e}"))?;

    // ── 3. Evaluate every configured limit against the measured position.
    // A breach is emitted exactly once per (limit, direction) transition,
    // which the guarded UPDATE below enforces.
    let breaches = evaluate_limits(&mut tx, env_uuid, &measurement, exposure).await?;
    tx.commit().await.map_err(|e| format!("commit: {e}"))?;

    for breach in breaches {
        emit_event(
            state,
            env_uuid,
            "bank8:risk:limit:breached",
            serde_json::json!({
                "limit_id": breach.limit_id,
                "limit_type": breach.limit_type,
                "dimension": breach.dimension,
                "currency": breach.currency,
                "threshold": breach.threshold.to_string(),
                "actual": breach.actual.to_string(),
            }),
        )
        .await;
        tracing::warn!(
            limit_id = %breach.limit_id,
            limit_type = %breach.limit_type,
            actual = %breach.actual,
            threshold = %breach.threshold,
            "risk-worker: limit breached"
        );
    }

    Ok(())
}

/// What an event moves, and in which dimension/currency.
#[derive(Debug, Clone)]
pub struct Measurement {
    pub dimension: String,
    pub currency: String,
    pub amount: Decimal,
    /// +1 when the movement grows the position, -1 when it shrinks it.
    pub direction: i8,
}

impl Measurement {
    pub fn signed_amount(&self) -> Decimal {
        self.amount * Decimal::from(self.direction)
    }
}

/// Extract a measurement from an event payload.
///
/// Two event families feed risk: ledger postings (two legs, so one side is
/// debited and the other credited) and payment instructions (a single
/// outgoing amount). The dimension is the product type where the producer
/// supplied one, otherwise the generic `posting`/`payment` bucket, so an
/// untyped event still contributes to the total rather than vanishing.
pub fn extract_measurement(event_type: &str, payload: &serde_json::Value) -> Option<Measurement> {
    let currency = payload["denomination"]
        .as_str()
        .or_else(|| payload["currency"].as_str())
        .unwrap_or("CAD")
        .to_ascii_uppercase();

    let amount = payload["amount"]
        .as_str()
        .and_then(|s| s.parse::<Decimal>().ok())
        // Never go through f64: a JSON number converted to a binary float and
        // back gains artefacts (1234.56 becomes 1234.559999999999945...),
        // which would corrupt every exposure figure that arrives as a number.
        // Parse the number's own decimal text instead, which is exact.
        .or_else(|| {
            payload["amount"]
                .as_number()
                .and_then(|n| n.to_string().parse::<Decimal>().ok())
        })?;
    if amount <= Decimal::ZERO {
        return None;
    }

    let dimension = payload["product_type"]
        .as_str()
        .or_else(|| payload["dimension"].as_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| {
            if event_type.starts_with("bank8:payments") {
                "payment".into()
            } else {
                "posting".into()
            }
        });

    // An instruction moves money out (a liability falls / an outflow grows);
    // a posting's direction is carried when the producer provides it.
    let direction = match payload["direction"].as_str() {
        Some("credit") => -1,
        Some("debit") => 1,
        _ if event_type.starts_with("bank8:payments") => 1,
        _ => 1,
    };

    Some(Measurement {
        dimension,
        currency,
        amount,
        direction,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(s: &str) -> Decimal {
        s.parse().expect("valid decimal")
    }

    #[test]
    fn posting_event_measures_its_amount_and_currency() {
        let payload = serde_json::json!({
            "idempotency_key": "k1",
            "amount": "250.00",
            "denomination": "cad",
            "product_type": "mortgage",
        });
        let m = extract_measurement("bank8:ledger:posting:created", &payload)
            .expect("a posting with an amount is measurable");
        assert_eq!(m.amount, dec("250.00"));
        assert_eq!(m.currency, "CAD", "currency is normalised to upper case");
        assert_eq!(m.dimension, "mortgage");
        assert_eq!(m.signed_amount(), dec("250.00"));
    }

    #[test]
    fn numeric_amounts_are_accepted() {
        let payload = serde_json::json!({ "amount": 12.5, "currency": "USD" });
        let m =
            extract_measurement("bank8:ledger:posting:created", &payload).expect("numeric amount");
        assert_eq!(m.amount, dec("12.5"));
    }

    #[test]
    fn direction_shrinks_the_position() {
        let payload = serde_json::json!({
            "amount": "100.00",
            "denomination": "CAD",
            "direction": "credit",
        });
        let m = extract_measurement("bank8:ledger:posting:created", &payload).unwrap();
        assert_eq!(m.direction, -1);
        assert_eq!(m.signed_amount(), dec("-100.00"));
    }

    #[test]
    fn untyped_events_still_land_in_a_bucket() {
        // An event with no product_type must not vanish from the total.
        let ledger = serde_json::json!({ "amount": "1.00", "denomination": "CAD" });
        assert_eq!(
            extract_measurement("bank8:ledger:posting:created", &ledger)
                .unwrap()
                .dimension,
            "posting"
        );
        let payment = serde_json::json!({ "amount": "1.00", "denomination": "CAD" });
        assert_eq!(
            extract_measurement("bank8:payments:instruction:completed", &payment)
                .unwrap()
                .dimension,
            "payment"
        );
    }

    #[test]
    fn events_without_a_positive_amount_are_not_measured() {
        for payload in [
            serde_json::json!({}),
            serde_json::json!({ "amount": "0" }),
            serde_json::json!({ "amount": "-5.00" }),
            serde_json::json!({ "amount": "not-a-number" }),
        ] {
            assert!(
                extract_measurement("bank8:ledger:posting:created", &payload).is_none(),
                "payload {payload} must not measure"
            );
        }
    }

    #[test]
    fn currency_defaults_rather_than_failing() {
        let payload = serde_json::json!({ "amount": "10.00" });
        let m = extract_measurement("bank8:ledger:posting:created", &payload).unwrap();
        assert_eq!(m.currency, "CAD");
    }
}

/// A limit that crossed its threshold on this event.
#[derive(Debug, Clone)]
pub(crate) struct Breach {
    pub limit_id: Uuid,
    pub limit_type: String,
    pub dimension: String,
    pub currency: String,
    pub threshold: Decimal,
    pub actual: Decimal,
}

/// Evaluate the configured limits against a measured position.
///
/// The breach is emitted **once per transition**: the limit row flips to
/// `breached` in a guarded UPDATE, and only the caller whose UPDATE actually
/// changed the row emits the event. A position that stays above the
/// threshold emits nothing further; dropping back below flips it to `ok` so
/// a later crossing notifies again.
pub(crate) async fn evaluate_limits(
    conn: &mut sqlx::PgConnection,
    env_id: Uuid,
    measurement: &Measurement,
    actual: Decimal,
) -> Result<Vec<Breach>, String> {
    let limits =
        sqlx::query("SELECT id, limit_type, threshold, status FROM risk_limits WHERE env_id = $1")
            .bind(env_id)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| format!("load limits: {e}"))?;

    let mut breaches = Vec::new();
    for row in &limits {
        let threshold: Decimal = row.get("threshold");
        // A measured position breaches when it exceeds the threshold. The
        // absolute value keeps a negative (overdrawn) position meaningful.
        let breached = actual.abs() > threshold;

        let changed = sqlx::query(
            r#"UPDATE risk_limits
                  SET status = $2, updated_at = now()
                WHERE id = $1 AND env_id = $3 AND status <> $2
                RETURNING id"#,
        )
        .bind(row.get::<Uuid, _>("id"))
        .bind(if breached { "breached" } else { "ok" })
        .bind(env_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| format!("limit transition: {e}"))?;

        // Only the transition emits; an unchanged status is silent.
        if breached && changed.is_some() {
            breaches.push(Breach {
                limit_id: row.get("id"),
                limit_type: row.get("limit_type"),
                dimension: measurement.dimension.clone(),
                currency: measurement.currency.clone(),
                threshold,
                actual,
            });
        }
    }
    Ok(breaches)
}
