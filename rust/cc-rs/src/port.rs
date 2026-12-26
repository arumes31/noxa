//! Adapter between the rust-anything bridge and `noxa_cc`.
//! The port itself lives in `rust/crates/noxa-cc`.
//!
//! The Go side of the bridge is `testdata/cc`. The bridge carries no
//! methods, so one call is one life of a `FeedbackAdapter`: a list of steps,
//! each the `OnSent` calls, then the `OnTransportCCFeedback` calls, then the
//! `OnRFC8888Feedback` calls, and it returns what the feedback calls
//! answered. The first error of a call ends the life and is its error. The
//! structs here repeat the ones of `testdata/cc/adapter.go`. The exported
//! constants cross as functions.

#![forbid(unsafe_code)]

use noxa_cc::{
    Acknowledgment, CcFeedbackReport, FeedbackAdapter, MetricBlock, PacketStatusChunk, ReportBlock,
    Time, TransportLayerCc,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Go's `encoding/json` leaves a field at its zero value for `null`, and the
/// generated inputs hold such fields. They are taken out before decoding.
fn without_nulls(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let kept = fields.into_iter().filter(|(_, v)| !v.is_null());
            Value::Object(kept.map(|(k, v)| (k, without_nulls(v))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(without_nulls).collect()),
        other => other,
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Extension {
    #[serde(rename = "ID")]
    id: u8,
    payload: Vec<u8>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Header {
    sequence_number: u16,
    #[serde(rename = "SSRC")]
    ssrc: u32,
    #[serde(rename = "CSRC")]
    csrc: Vec<u32>,
    extension: bool,
    extension_profile: u16,
    extensions: Vec<Extension>,
    padding_size: u8,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Sent {
    at_sec: i64,
    at_nsec: i64,
    header: Header,
    size: i64,
    attribute_kind: u8,
    #[serde(rename = "AttributeID")]
    attribute_id: u8,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Chunk {
    kind: u8,
    symbol: u16,
    run_length: u16,
    symbols: Vec<u16>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Delta {
    nil: bool,
    delta: i64,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct TransportCc {
    base_sequence_number: u16,
    packet_status_count: u16,
    reference_time: u32,
    packet_chunks: Vec<Chunk>,
    recv_deltas: Vec<Delta>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Metric {
    received: bool,
    #[serde(rename = "ECN")]
    ecn: u8,
    arrival_time_offset: u16,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Block {
    #[serde(rename = "MediaSSRC")]
    media_ssrc: u32,
    begin_sequence: u16,
    metric_blocks: Vec<Metric>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Report {
    report_timestamp: u32,
    report_blocks: Vec<Block>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Step {
    sent: Vec<Sent>,
    #[serde(rename = "TWCC")]
    twcc: Vec<TransportCc>,
    #[serde(rename = "RFC8888")]
    rfc8888: Vec<Report>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Ack {
    sequence_number: u16,
    #[serde(rename = "SSRC")]
    ssrc: u32,
    size: i64,
    departure_sec: i64,
    departure_nsec: i32,
    departure_zero: bool,
    arrival_sec: i64,
    arrival_nsec: i32,
    arrival_zero: bool,
    #[serde(rename = "ECN")]
    ecn: u8,
    string: String,
}

#[derive(Serialize)]
struct StepResult {
    #[serde(rename = "TWCC")]
    twcc: Vec<Vec<Ack>>,
    #[serde(rename = "RFC8888")]
    rfc8888: Vec<Vec<Ack>>,
}

fn header(h: Header) -> noxa_cc::Header {
    noxa_cc::Header {
        sequence_number: h.sequence_number,
        ssrc: h.ssrc,
        csrc: h.csrc,
        extension: h.extension,
        extension_profile: h.extension_profile,
        extensions: h
            .extensions
            .into_iter()
            .map(|e| (e.id, e.payload))
            .collect(),
        padding_size: h.padding_size,
    }
}

fn transport_cc(f: TransportCc) -> TransportLayerCc {
    let chunk = |c: Chunk| match c.kind {
        0 => PacketStatusChunk::RunLength {
            packet_status_symbol: c.symbol,
            run_length: c.run_length,
        },
        1 => PacketStatusChunk::StatusVector {
            symbol_list: c.symbols,
        },
        _ => PacketStatusChunk::Unknown,
    };
    TransportLayerCc {
        base_sequence_number: f.base_sequence_number,
        packet_status_count: f.packet_status_count,
        reference_time: f.reference_time,
        packet_chunks: f.packet_chunks.into_iter().map(chunk).collect(),
        recv_deltas: f
            .recv_deltas
            .iter()
            .map(|d| (!d.nil).then_some(d.delta))
            .collect(),
    }
}

fn report(r: Report) -> CcFeedbackReport {
    let metric = |m: Metric| MetricBlock {
        received: m.received,
        ecn: m.ecn,
        arrival_time_offset: m.arrival_time_offset,
    };
    let block = |b: Block| ReportBlock {
        media_ssrc: b.media_ssrc,
        begin_sequence: b.begin_sequence,
        metric_blocks: b.metric_blocks.into_iter().map(metric).collect(),
    };
    CcFeedbackReport {
        report_timestamp: r.report_timestamp,
        report_blocks: r.report_blocks.into_iter().map(block).collect(),
    }
}

fn acks(acks: Vec<Acknowledgment>) -> Vec<Ack> {
    let ack = |a: Acknowledgment| Ack {
        sequence_number: a.sequence_number,
        ssrc: a.ssrc,
        size: a.size,
        departure_sec: a.departure.unix(),
        departure_nsec: a.departure.nanosecond(),
        departure_zero: a.departure.is_zero(),
        arrival_sec: a.arrival.unix(),
        arrival_nsec: a.arrival.nanosecond(),
        arrival_zero: a.arrival.is_zero(),
        ecn: a.ecn,
        string: a.to_string(),
    };
    acks.into_iter().map(ack).collect()
}

/// Port of `FeedbackAdapter` (`cc/adapter.go:223`).
///
/// `steps` is `None` for Go's nil slice, which is a life without calls.
pub fn feedback_adapter(
    steps: Option<Vec<serde_json::Value>>,
) -> Result<Vec<serde_json::Value>, String> {
    let mut adapter = FeedbackAdapter::new();
    let mut results = Vec::new();
    for step in steps.unwrap_or_default() {
        let step: Step =
            serde_json::from_value(without_nulls(step)).map_err(|e| format!("bridge: {e}"))?;
        let mut result = StepResult {
            twcc: Vec::new(),
            rfc8888: Vec::new(),
        };
        for s in step.sent {
            // An attribute that is not a `uint8` is none to the Go unit.
            let id = (s.attribute_kind == 1).then_some(s.attribute_id);
            let at = Time::from_unix(s.at_sec, s.at_nsec);
            adapter
                .on_sent(at, &header(s.header), s.size, id)
                .map_err(|e| e.to_string())?;
        }
        for f in step.twcc {
            let feedback = adapter.on_transport_cc_feedback(&transport_cc(f));
            result.twcc.push(acks(feedback.map_err(|e| e.to_string())?));
        }
        for r in step.rfc8888 {
            result
                .rfc8888
                .push(acks(adapter.on_rfc8888_feedback(&report(r))));
        }
        results.push(serde_json::to_value(result).map_err(|e| e.to_string())?);
    }
    Ok(results)
}

/// Port of `TwccExtensionAttributesKey` (`cc/adapter.go:250`).
pub fn twcc_extension_attributes_key() -> Result<i64, String> {
    Ok(noxa_cc::TWCC_EXTENSION_ATTRIBUTES_KEY)
}

/// Port of `FeedbackHistorySize` (`cc/adapter.go:253`).
pub fn feedback_history_size() -> Result<i64, String> {
    Ok(noxa_cc::FEEDBACK_HISTORY_SIZE as i64)
}
