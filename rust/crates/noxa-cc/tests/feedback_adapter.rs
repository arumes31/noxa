//! The tests of `internal/mediacc/cc`: `feedback_adapter_test.go`,
//! `feedback_eviction_test.go` and `feedback_padding_test.go`. Where the Go
//! tests call unexported parts (one chunk, the history), these go through
//! the public methods.

use noxa_cc::{
    Acknowledgment, CcFeedbackReport, Error, FEEDBACK_HISTORY_SIZE, FeedbackAdapter, Header,
    MetricBlock, PacketStatusChunk, ReportBlock, Time, TransportLayerCc,
};

const NOT_RECEIVED: u16 = 0;
const SMALL: u16 = 1;
const LARGE: u16 = 2;
const MICROSECOND: i64 = 1_000;
const MILLISECOND: i64 = 1_000_000;
/// The header extension id of the tests.
const EXTENSION_ID: u8 = 1;
/// `MarshalSize` of [`twcc_header`]: 12 bytes and one extension of 8.
const HEADER_SIZE: i64 = 20;

/// `getPacketWithTransportCCExt`: a header with the transport sequence number.
fn twcc_header(sequence_number: u16) -> Header {
    Header {
        extension: true,
        extension_profile: 0xBEDE,
        extensions: vec![(EXTENSION_ID, sequence_number.to_be_bytes().to_vec())],
        ..Header::default()
    }
}

/// An adapter that sent these packets at the zero time.
fn sent(sequence_numbers: impl IntoIterator<Item = u16>, size: i64) -> FeedbackAdapter {
    let mut adapter = FeedbackAdapter::new();
    for sequence_number in sequence_numbers {
        let header = twcc_header(sequence_number);
        adapter
            .on_sent(Time::default(), &header, size, Some(EXTENSION_ID))
            .unwrap();
    }
    adapter
}

/// An adapter with the packets `0..count` in its history, as the Go tests
/// put them there: 1200 bytes, sent at `time.Unix(100, 0)`.
fn history(count: u16) -> FeedbackAdapter {
    let mut adapter = FeedbackAdapter::new();
    for sequence_number in 0..count {
        let header = Header {
            sequence_number,
            ..Header::default()
        };
        adapter
            .on_sent(Time::from_unix(100, 0), &header, 1200, None)
            .unwrap();
    }
    adapter
}

fn run(packet_status_symbol: u16, run_length: u16) -> PacketStatusChunk {
    PacketStatusChunk::RunLength {
        packet_status_symbol,
        run_length,
    }
}

fn vector(symbols: &[u16]) -> PacketStatusChunk {
    PacketStatusChunk::StatusVector {
        symbol_list: symbols.to_vec(),
    }
}

/// A status vector of `received` received packets and `lost` lost ones.
fn vector_of(received: usize, lost: usize) -> PacketStatusChunk {
    vector(&[vec![SMALL; received], vec![NOT_RECEIVED; lost]].concat())
}

fn feedback(
    base_sequence_number: u16,
    packet_status_count: u16,
    packet_chunks: Vec<PacketStatusChunk>,
    deltas: &[i64],
) -> TransportLayerCc {
    TransportLayerCc {
        base_sequence_number,
        packet_status_count,
        reference_time: 0,
        packet_chunks,
        recv_deltas: deltas.iter().copied().map(Some).collect(),
    }
}

/// A packet sent at the zero time; `arrival` in microseconds after it.
fn ack(sequence_number: u16, size: i64, arrival: Option<i64>) -> Acknowledgment {
    Acknowledgment {
        sequence_number,
        size,
        arrival: arrival.map_or(Time::default(), |us| Time::default().add(us * MICROSECOND)),
        ..Acknowledgment::default()
    }
}

/// `TestUnpackRunLengthChunk` and `TestUnpackStatusVectorChunk`: one chunk
/// of six packets, here as a feedback of that chunk.
#[test]
fn unpacks_one_chunk() {
    let wrapped = [65534, 65535, 0, 1, 2, 3];
    let arrivals = [250, 500, 750, 1000, 1250, 1500].map(Some);
    type Case<'a> = (
        &'a [u16],
        u16,
        PacketStatusChunk,
        &'a [i64],
        [Option<i64>; 6],
    );
    let cases: [Case; 5] = [
        (&[0, 1, 2, 3, 4, 5], 0, run(SMALL, 6), &[0; 6], [None; 6]),
        (&wrapped, 65534, run(SMALL, 6), &[250; 6], arrivals),
        (&wrapped, 65534, run(NOT_RECEIVED, 6), &[], [None; 6]),
        (
            &[0, 1, 2, 3, 4, 5],
            0,
            vector(&[SMALL; 6]),
            &[0; 6],
            [None; 6],
        ),
        (
            &wrapped,
            65534,
            vector(&[SMALL, SMALL, SMALL, SMALL, NOT_RECEIVED, SMALL]),
            &[250; 5],
            [
                Some(250),
                Some(500),
                Some(750),
                Some(1000),
                None,
                Some(1250),
            ],
        ),
    ];
    for (sequence_numbers, start, chunk, deltas, arrivals) in cases {
        let adapter = sent(sequence_numbers.iter().copied(), 0);
        let acks = adapter.on_transport_cc_feedback(&feedback(start, 6, vec![chunk], deltas));
        let want: Vec<_> = sequence_numbers
            .iter()
            .zip(arrivals)
            .map(|(&sequence_number, arrival)| ack(sequence_number, HEADER_SIZE, arrival))
            .collect();
        assert_eq!(acks, Ok(want));
    }
    // The empty chunks of both tests.
    for chunk in [run(0, 0), vector(&[])] {
        let adapter = FeedbackAdapter::new();
        assert_eq!(
            adapter.on_transport_cc_feedback(&feedback(0, 0, vec![chunk], &[])),
            Ok(vec![])
        );
    }
}

#[test]
fn twcc_empty() {
    let adapter = FeedbackAdapter::new();
    assert_eq!(
        adapter.on_transport_cc_feedback(&TransportLayerCc::default()),
        Ok(vec![])
    );
}

#[test]
fn twcc_sets_correct_receive_time() {
    let adapter = sent(0..22, 1200);
    let chunks = vec![
        vector(&[SMALL, LARGE, 0, 0, 0, 0, 0]),
        vector_of(1, 13),
        run(SMALL, 1),
    ];
    let results = adapter
        .on_transport_cc_feedback(&feedback(0, 22, chunks, &[4, 100, 12, 4]))
        .unwrap();
    let want: Vec<_> = (0..22)
        .map(|i| {
            let arrival = [(0, 4), (1, 104), (7, 116), (21, 120)]
                .iter()
                .find(|(seq, _)| *seq == i);
            ack(i, HEADER_SIZE + 1200, arrival.map(|(_, us)| *us))
        })
        .collect();
    assert_eq!(results, want);
}

#[test]
fn twcc_does_not_crash_on_too_many_feedback_reports() {
    let adapter = FeedbackAdapter::new();
    let acks = adapter.on_transport_cc_feedback(&feedback(0, 0, vec![vector_of(1, 6)], &[4]));
    assert_eq!(acks, Ok(vec![]));
}

#[test]
fn twcc_works_on_sequence_number_wrap_around() {
    let adapter = sent([65535, 0], 1200);
    let results = adapter
        .on_transport_cc_feedback(&feedback(65535, 2, vec![vector_of(2, 5)], &[4, 4]))
        .unwrap();
    let size = HEADER_SIZE + 1200;
    assert_eq!(results, [ack(65535, size, Some(4)), ack(0, size, Some(8))]);
}

#[test]
fn twcc_ignores_possibly_in_flight_packets() {
    let adapter = sent(0..8, 1200);
    let results = adapter
        .on_transport_cc_feedback(&feedback(0, 3, vec![vector_of(3, 4)], &[4, 4, 4]))
        .unwrap();
    let want: Vec<_> = (0..3)
        .map(|i| ack(i, HEADER_SIZE + 1200, Some((i64::from(i) + 1) * 4)))
        .collect();
    assert_eq!(results, want);
}

#[test]
fn twcc_run_length_and_status_vector_chunks() {
    let adapter = sent(0..20, 1200);
    let count = |count, chunks, deltas: &[i64]| {
        let feedback = feedback(0, count, chunks, deltas);
        adapter.on_transport_cc_feedback(&feedback).unwrap().len()
    };
    assert_eq!(count(3, vec![run(SMALL, 3)], &[4; 3]), 3);
    assert_eq!(count(3, vec![vector_of(3, 11)], &[4; 3]), 3);
    assert_eq!(count(10, vec![vector_of(3, 4), run(SMALL, 3)], &[4; 6]), 10);
}

#[test]
fn twcc_does_not_crash_on_invalid_packet() {
    let adapter = sent(1008..1030, 1200);
    let mut invalid = feedback(
        1008,
        8,
        vec![vector_of(6, 1), run(SMALL, 5632)],
        &[25000, 0, 29500, 16750, 23500, 0],
    );
    invalid.reference_time = 278;
    assert_eq!(
        adapter.on_transport_cc_feedback(&invalid),
        Err(Error::InvalidFeedback)
    );
}

#[test]
fn twcc_eviction_preserves_deltas_and_sequence_numbers() {
    for first in [run(SMALL, 7), vector(&[SMALL; 7])] {
        // Exercise the actual bounded history: sequences zero through six
        // are evicted, covering an entire two-bit status vector.
        let adapter = history(FEEDBACK_HISTORY_SIZE as u16 + 7);
        let mut evicted = feedback(
            0,
            9,
            vec![first, vector(&[NOT_RECEIVED, LARGE])],
            &[1000, 1000, 1000, 1000, 1000, 1000, 1000, -1000],
        );
        evicted.reference_time = 1;
        let acks = adapter.on_transport_cc_feedback(&evicted).unwrap();
        assert_eq!(acks.len(), 2, "eviction is not evidence of network loss");
        assert_eq!(acks[0].sequence_number, 7);
        assert!(acks[0].arrival.is_zero(), "retain explicitly reported loss");
        assert_eq!(acks[1].sequence_number, 8);
        assert_eq!(acks[1].arrival, Time::default().add(70 * MILLISECOND));
    }
}

#[test]
fn twcc_history_retains_high_bitrate_feedback() {
    let adapter = history(1000);
    let mut high_bitrate = feedback(0, 400, vec![run(SMALL, 400)], &[250; 400]);
    high_bitrate.reference_time = 1;
    let acks = adapter.on_transport_cc_feedback(&high_bitrate).unwrap();
    assert_eq!(
        acks.len(),
        400,
        "normal feedback delay must not erase a high-bitrate sample"
    );
}

#[test]
fn twcc_unknown_packet_still_requires_receive_delta() {
    for chunk in [run(SMALL, 1), vector(&[SMALL])] {
        let adapter = FeedbackAdapter::new();
        let acks = adapter.on_transport_cc_feedback(&feedback(0, 1, vec![chunk], &[]));
        assert_eq!(acks, Err(Error::InvalidFeedback));
    }
}

#[test]
fn twcc_ignores_statuses_beyond_reported_count() {
    for chunk in [run(NOT_RECEIVED, 5), vector(&[NOT_RECEIVED; 7])] {
        let adapter = history(7);
        let acks = adapter
            .on_transport_cc_feedback(&feedback(0, 2, vec![chunk], &[]))
            .unwrap();
        assert_eq!(
            acks.len(),
            2,
            "padding/in-flight packets must not count as lost"
        );
    }
}

#[test]
fn twcc_rejects_excessive_packet_status_count() {
    let adapter = FeedbackAdapter::new();
    let excessive = feedback(0, 20000, vec![run(NOT_RECEIVED, 20000)], &[]);
    assert_eq!(
        adapter.on_transport_cc_feedback(&excessive),
        Err(Error::InvalidFeedback)
    );
}

#[test]
fn transport_feedback_accounts_rtp_padding() {
    let mut adapter = FeedbackAdapter::new();
    let header = Header {
        padding_size: 200,
        ..twcc_header(7)
    };
    adapter
        .on_sent(
            Time::from_unix(1_766_707_200, 0),
            &header,
            0,
            Some(EXTENSION_ID),
        )
        .unwrap();
    let acks = adapter
        .on_transport_cc_feedback(&feedback(7, 1, vec![run(SMALL, 1)], &[250]))
        .unwrap();
    assert_eq!(acks.len(), 1);
    // What `rtp.Packet.MarshalSize` gives for this header without a payload.
    assert_eq!(acks[0].size, HEADER_SIZE + 200);
}

// Not in the Go tests: the two error texts, what `String` prints, and an
// RFC 8888 report. The expected values are what Go answered in
// `rust/cc-rs/cases.jsonl`.
#[test]
fn errors_and_display() {
    let mut adapter = FeedbackAdapter::new();
    let missing = adapter.on_sent(Time::default(), &Header::default(), 0, Some(EXTENSION_ID));
    assert_eq!(missing, Err(Error::MissingTwccExtension));
    assert_eq!(
        Error::MissingTwccExtension.to_string(),
        "missing transport layer cc header extension"
    );
    assert_eq!(Error::InvalidFeedback.to_string(), "invalid feedback");
    // The failed call left nothing behind.
    assert_eq!(
        adapter.on_transport_cc_feedback(&feedback(0, 1, vec![run(0, 1)], &[])),
        Ok(vec![])
    );
}

#[test]
fn rfc8888_report_and_display() {
    let mut adapter = FeedbackAdapter::new();
    let header = Header {
        sequence_number: 65535,
        ssrc: 0x1234_5678,
        ..Header::default()
    };
    adapter
        .on_sent(Time::from_unix(1_766_707_203, 0), &header, 300, None)
        .unwrap();
    // Received half a second before the report, whose timestamp is 1 January 1900.
    let metric = MetricBlock {
        received: true,
        ecn: 3,
        arrival_time_offset: 512,
    };
    let block = ReportBlock {
        media_ssrc: 0x1234_5678,
        begin_sequence: 65535,
        metric_blocks: vec![metric],
    };
    let report = CcFeedbackReport {
        report_timestamp: 0,
        report_blocks: vec![block],
    };
    let acks = adapter.on_rfc8888_feedback(&report);
    assert_eq!(acks.len(), 1);
    let arrival = acks[0].arrival;
    assert_eq!(
        (arrival.unix(), arrival.nanosecond(), acks[0].ecn),
        (-2_208_988_801, 500_000_000, 3)
    );
    assert_eq!(
        acks[0].to_string(),
        "ACK:\n\tTWCC:\t65535\n\tSIZE:\t300\n\tDEPARTURE:\t1766707203000\n\tARRIVAL:\t-2208988800500\n"
    );
}
