// SPDX-FileCopyrightText: Copyright Logically Magic Inc. <hello@logicallymagic.com>
// SPDX-FileCopyrightText: Copyright Hamid Jahanzad <Hamid@Jahanzad.com>
// SPDX-FileCopyrightText: Copyright Contributors to the Bank8:Risk
// SPDX-License-Identifier: Apache-2.0

//! Behavioural tests for the risk measurement pipeline.
//!
//! `worker.rs` unit tests cover the happy path of one event. These assert the
//! properties that keep an exposure figure trustworthy when the stream is
//! messy - which is the normal state of an event bus:
//!
//! * an event with no usable amount contributes nothing (never a zero-amount
//!   exposure row, never a negative one),
//! * money as a JSON string and money as a JSON number parse the same,
//! * currency is normalised so `usd` and `USD` cannot split one position into
//!   two,
//! * an untyped event still lands in a bucket rather than vanishing,
//! * direction is applied as a sign, and symmetric flows cancel exactly.

use bank8_risk_server::worker::{extract_measurement, Measurement};
use rust_decimal::Decimal;
use serde_json::json;

fn d(s: &str) -> Decimal {
    s.parse().expect("decimal literal")
}

fn measure(event_type: &str, payload: serde_json::Value) -> Option<Measurement> {
    extract_measurement(event_type, &payload)
}

#[test]
fn an_amount_parses_from_a_string_or_a_number() {
    let from_string = measure(
        "bank8:ledger:posting",
        json!({ "amount": "1234.56", "denomination": "USD" }),
    )
    .expect("string amount");
    let from_number = measure(
        "bank8:ledger:posting",
        json!({ "amount": 1234.56, "denomination": "USD" }),
    )
    .expect("numeric amount");

    assert_eq!(from_string.amount, d("1234.56"));
    assert_eq!(
        from_string.amount, from_number.amount,
        "a string and a number carrying the same value must agree"
    );
}

#[test]
fn a_missing_or_unusable_amount_yields_no_measurement() {
    for payload in [
        json!({}),
        json!({ "amount": null }),
        json!({ "amount": "" }),
        json!({ "amount": "not-a-number" }),
        json!({ "amount": 0 }),
        json!({ "amount": "0" }),
        json!({ "amount": -50 }),
        json!({ "amount": "-1.00" }),
    ] {
        assert!(
            measure("bank8:ledger:posting", payload.clone()).is_none(),
            "payload {payload} must not produce an exposure"
        );
    }
}

#[test]
fn currency_is_normalised_to_uppercase() {
    for raw in ["usd", "Usd", "USD"] {
        let m = measure(
            "bank8:ledger:posting",
            json!({ "amount": "10", "denomination": raw }),
        )
        .expect("measurement");
        assert_eq!(
            m.currency, "USD",
            "currency {raw:?} must normalise so one position cannot split in two"
        );
    }
}

#[test]
fn the_currency_field_accepts_either_key_name() {
    let via_denomination = measure(
        "bank8:ledger:posting",
        json!({ "amount": "10", "denomination": "EUR" }),
    )
    .expect("denomination");
    let via_currency = measure(
        "bank8:ledger:posting",
        json!({ "amount": "10", "currency": "EUR" }),
    )
    .expect("currency");

    assert_eq!(via_denomination.currency, via_currency.currency);
}

#[test]
fn an_untyped_event_still_lands_in_a_bucket() {
    // No product_type, no dimension: the event must still contribute to a
    // total rather than silently disappearing from exposure.
    let posting = measure("bank8:ledger:posting", json!({ "amount": "10" }))
        .expect("posting measurement");
    assert_eq!(posting.dimension, "posting");

    let payment = measure("bank8:payments:instruction", json!({ "amount": "10" }))
        .expect("payment measurement");
    assert_eq!(payment.dimension, "payment");
}

#[test]
fn a_producer_supplied_dimension_wins_and_is_lowercased() {
    let m = measure(
        "bank8:ledger:posting",
        json!({ "amount": "10", "product_type": "Mortgage" }),
    )
    .expect("measurement");
    assert_eq!(
        m.dimension, "mortgage",
        "the producer's product type names the bucket, lowercased"
    );
}

#[test]
fn direction_is_applied_as_a_sign() {
    let debit = measure(
        "bank8:ledger:posting",
        json!({ "amount": "100", "direction": "debit" }),
    )
    .expect("debit");
    let credit = measure(
        "bank8:ledger:posting",
        json!({ "amount": "100", "direction": "credit" }),
    )
    .expect("credit");

    assert_eq!(debit.signed_amount(), d("100"));
    assert_eq!(credit.signed_amount(), d("-100"));
    assert_eq!(
        debit.signed_amount() + credit.signed_amount(),
        Decimal::ZERO,
        "a symmetric round trip nets to zero exposure"
    );
}

#[test]
fn a_payment_instruction_is_an_outflow_by_default() {
    // Payments carry no direction; a payment is money leaving, so it must be
    // counted positively rather than dropped for lacking a direction.
    let m = measure(
        "bank8:payments:instruction",
        json!({ "amount": "250", "currency": "USD" }),
    )
    .expect("measurement");
    assert_eq!(m.signed_amount(), d("250"));
}

#[test]
fn exposure_accumulates_additively_across_events() {
    // The worker increments exposure per dimension; the arithmetic contract is
    // that N events of the same dimension sum exactly.
    let events = [
        json!({ "amount": "10.10", "currency": "USD", "product_type": "dda" }),
        json!({ "amount": "20.20", "currency": "USD", "product_type": "dda" }),
        json!({ "amount": "0.70", "currency": "USD", "product_type": "dda" }),
    ];
    let total: Decimal = events
        .iter()
        .map(|p| {
            measure("bank8:ledger:posting", p.clone())
                .expect("measurement")
                .signed_amount()
        })
        .sum();
    assert_eq!(total, d("31.00"), "decimal addition must not drift");
}

#[test]
fn a_high_precision_amount_is_not_truncated() {
    let m = measure(
        "bank8:ledger:posting",
        json!({ "amount": "0.0000000001", "currency": "USD" }),
    )
    .expect("measurement");
    assert_eq!(
        m.amount,
        d("0.0000000001"),
        "the smallest representable unit must survive parsing"
    );
}
