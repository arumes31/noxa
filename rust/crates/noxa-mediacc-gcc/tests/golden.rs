// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

//! Repeats every line of `rust/golden/mediacc-gcc/golden.txt`, which the Go
//! original printed (see `gen.go` there for the format). A line this test does
//! not know fails it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use noxa_mediacc_gcc::{
    CcFeedbackReport, Header, MILLISECOND, MetricBlock, Pacer, PacerError, PacketStatusChunk,
    ReportBlock, RtcpPacket, RtpHeaderExtension, RtpWriter, RtpWriterFn, SendSideBwe,
    SendSideBweConfig, StreamInfo, TRANSPORT_CC_URI, Time, Timer, TransportLayerCc,
    header_marshal_size,
};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/mediacc-gcc/golden.txt"
);

struct TimerEntry {
    id: u64,
    deadline: Time,
    cb: Option<Box<dyn FnOnce() + Send + 'static>>,
    stopped: bool,
    fired: bool,
}

struct VirtualClockInner {
    cur: Time,
    next_id: u64,
    timers: Vec<TimerEntry>,
}

#[derive(Clone)]
struct VirtualClock {
    inner: Arc<Mutex<VirtualClockInner>>,
}

struct VirtualTimer {
    clock: VirtualClock,
    id: u64,
}

impl Timer for VirtualTimer {
    fn stop(&self) -> bool {
        let mut inner = self.clock.inner.lock().unwrap();
        if let Some(entry) = inner.timers.iter_mut().find(|t| t.id == self.id) {
            if entry.stopped || entry.fired {
                return false;
            }
            entry.stopped = true;
            entry.cb = None;
            return true;
        }
        false
    }
}

impl VirtualClock {
    fn new(start: Time) -> Self {
        Self {
            inner: Arc::new(Mutex::new(VirtualClockInner {
                cur: start,
                next_id: 1,
                timers: Vec::new(),
            })),
        }
    }

    fn now(&self) -> Time {
        self.inner.lock().unwrap().cur
    }

    fn after_func(&self, d: i64, f: Box<dyn FnOnce() + Send + 'static>) -> Box<dyn Timer> {
        let mut inner = self.inner.lock().unwrap();
        let id = inner.next_id;
        inner.next_id += 1;
        let deadline = inner.cur.add(d);
        inner.timers.push(TimerEntry {
            id,
            deadline,
            cb: Some(f),
            stopped: false,
            fired: false,
        });
        Box::new(VirtualTimer {
            clock: self.clone(),
            id,
        })
    }

    fn advance(&self, d: i64) -> usize {
        let target = {
            let inner = self.inner.lock().unwrap();
            inner.cur.add(d)
        };
        let mut fired = 0;
        loop {
            let cb = {
                let mut inner = self.inner.lock().unwrap();
                let mut next_idx: Option<usize> = None;
                for (i, t) in inner.timers.iter().enumerate() {
                    if t.stopped || t.fired {
                        continue;
                    }
                    if t.deadline <= target {
                        let earlier = match next_idx {
                            None => true,
                            Some(idx) => t.deadline < inner.timers[idx].deadline,
                        };
                        if earlier {
                            next_idx = Some(i);
                        }
                    }
                }
                match next_idx {
                    None => {
                        inner.cur = target;
                        None
                    }
                    Some(idx) => {
                        let mut entry = inner.timers.remove(idx);
                        inner.cur = entry.deadline;
                        entry.fired = true;
                        entry.cb.take()
                    }
                }
            };
            match cb {
                Some(f) => {
                    f();
                    fired += 1;
                }
                None => return fired,
            }
        }
    }
}

struct RecordingPacer {
    writers: Mutex<HashMap<u32, Arc<dyn RtpWriter>>>,
    last_rate: Mutex<i64>,
}

impl RecordingPacer {
    fn new(initial: i64) -> Self {
        Self {
            writers: Mutex::new(HashMap::new()),
            last_rate: Mutex::new(initial),
        }
    }

    fn rate(&self) -> i64 {
        *self.last_rate.lock().unwrap()
    }
}

impl RtpWriter for RecordingPacer {
    fn write(&self, header: &Header, payload: &[u8]) -> Result<usize, PacerError> {
        let w = self
            .writers
            .lock()
            .unwrap()
            .get(&header.ssrc)
            .cloned()
            .ok_or(PacerError::UnknownStream(header.ssrc))?;
        w.write(header, payload)
    }
}

impl Pacer for RecordingPacer {
    fn add_stream(&self, ssrc: u32, writer: Arc<dyn RtpWriter>) {
        self.writers.lock().unwrap().insert(ssrc, writer);
    }

    fn set_target_bitrate(&self, rate: i64) {
        *self.last_rate.lock().unwrap() = rate;
    }

    fn close(&self) -> Result<(), PacerError> {
        Ok(())
    }
}

struct Harness {
    clock: VirtualClock,
    pacer: Arc<RecordingPacer>,
    bwe: SendSideBwe,
    writer: Arc<dyn Pacer>,
    use_twcc: bool,
}

fn format_stats(bwe: &SendSideBwe) -> String {
    let st = bwe.get_stats();
    let mut avg_loss = st.average_loss;
    if avg_loss.abs() < 1e-12 {
        avg_loss = 0.0;
    }
    format!(
        "{}|{:.9}|{}|{:.3}|{:.3}|{:.3}|{}|{}",
        st.loss_target_bitrate,
        avg_loss,
        st.delay_target_bitrate,
        st.delay_measurement_ms,
        st.delay_estimate_ms,
        st.delay_threshold_ms,
        st.usage,
        st.state,
    )
}

#[test]
fn every_line_of_the_golden_file() {
    let golden = std::fs::read_to_string(GOLDEN).expect("golden file");
    let mut harness: Option<Harness> = None;
    let mut read = 0usize;

    for (at, line) in golden.lines().enumerate() {
        let line_no = at + 1;
        let (call, want) = line
            .split_once("\t=>\t")
            .unwrap_or_else(|| panic!("line {line_no}: missing => separator"));
        let fields: Vec<&str> = call.split('\t').collect();

        let got = match fields[..] {
            ["new", initial, min_rate, max_rate, start_sec, twcc_flag] => {
                let initial: i64 = initial.parse().expect("initial");
                let min_bitrate: i64 = min_rate.parse().expect("min");
                let max_bitrate: i64 = max_rate.parse().expect("max");
                let start_sec: i64 = start_sec.parse().expect("start_sec");
                let use_twcc = twcc_flag == "1";

                let clock = VirtualClock::new(Time::from_unix(start_sec, 0));
                let pacer = Arc::new(RecordingPacer::new(initial));
                let now_clock = clock.clone();
                let after_clock = clock.clone();
                let bwe = SendSideBwe::new(SendSideBweConfig {
                    initial_bitrate: initial,
                    min_bitrate,
                    max_bitrate,
                    pacer: Some(Arc::clone(&pacer) as Arc<dyn Pacer>),
                    now: Some(Arc::new(move || now_clock.now())),
                    after_func: Some(Arc::new(move |d, f| after_clock.after_func(d, f))),
                });
                let mut info = StreamInfo {
                    ssrc: 1,
                    rtp_header_extensions: vec![],
                };
                if use_twcc {
                    info.rtp_header_extensions.push(RtpHeaderExtension {
                        uri: TRANSPORT_CC_URI.to_string(),
                        id: 1,
                    });
                }
                let writer = bwe.add_stream(
                    &info,
                    Arc::new(RtpWriterFn(|h: &Header, p: &[u8]| {
                        Ok(header_marshal_size(h) + p.len())
                    })),
                );
                let out = format!("{}\t{}", bwe.get_target_bitrate(), format_stats(&bwe));
                harness = Some(Harness {
                    clock,
                    pacer,
                    bwe,
                    writer,
                    use_twcc,
                });
                out
            }
            ["advance", ms] => {
                let h = harness.as_ref().expect("harness");
                let ms: i64 = ms.parse().expect("ms");
                let fired = h.clock.advance(ms * MILLISECOND);
                format!(
                    "{}\t{}\t{}",
                    h.bwe.get_target_bitrate(),
                    h.pacer.rate(),
                    fired
                )
            }
            ["send_train", start_seq, count, size, step_ms] => {
                let h = harness.as_ref().expect("harness");
                let start_seq: u16 = start_seq.parse().expect("start_seq");
                let count: usize = count.parse().expect("count");
                let size: usize = size.parse().expect("size");
                let step_ms: i64 = step_ms.parse().expect("step_ms");
                let payload = vec![0u8; size];
                for i in 0..count {
                    if i > 0 && step_ms != 0 {
                        h.clock.advance(step_ms * MILLISECOND);
                    }
                    let seq = start_seq.wrapping_add(i as u16);
                    let mut hdr = Header {
                        sequence_number: seq,
                        ssrc: 1,
                        ..Header::default()
                    };
                    if h.use_twcc {
                        hdr.extension = true;
                        hdr.extension_profile = 0xBEDE;
                        hdr.extensions = vec![(1, seq.to_be_bytes().to_vec())];
                    }
                    h.writer.write(&hdr, &payload).expect("send packet");
                }
                "ok".to_string()
            }
            ["twcc", base_seq, ref_time, spec_str] => {
                let h = harness.as_ref().expect("harness");
                let base_seq: u16 = base_seq.parse().expect("base_seq");
                let ref_time: u32 = ref_time.parse().expect("ref_time");
                let specs: Vec<&str> = if spec_str.is_empty() {
                    vec![]
                } else {
                    spec_str.split(',').collect()
                };
                let mut symbols = Vec::with_capacity(specs.len());
                let mut deltas = Vec::new();
                for s in &specs {
                    if *s == "L" {
                        symbols.push(0);
                    } else {
                        let us: i64 = s.parse().expect("delta us");
                        symbols.push(1);
                        deltas.push(Some(us));
                    }
                }
                let fb = RtcpPacket::TransportLayerCc(TransportLayerCc {
                    base_sequence_number: base_seq,
                    packet_status_count: specs.len() as u16,
                    reference_time: ref_time,
                    packet_chunks: vec![PacketStatusChunk::StatusVector {
                        symbol_list: symbols,
                    }],
                    recv_deltas: deltas,
                });
                match h.bwe.write_rtcp(&[fb]) {
                    Ok(()) => format!(
                        "ok\t{}\t{}\t{}",
                        h.bwe.get_target_bitrate(),
                        h.pacer.rate(),
                        format_stats(&h.bwe)
                    ),
                    Err(err) => format!("error\t{err}"),
                }
            }
            ["twcc_invalid", base_seq, count] => {
                let h = harness.as_ref().expect("harness");
                let base_seq: u16 = base_seq.parse().expect("base_seq");
                let count: u16 = count.parse().expect("count");
                let fb = RtcpPacket::TransportLayerCc(TransportLayerCc {
                    base_sequence_number: base_seq,
                    packet_status_count: count,
                    reference_time: 1,
                    packet_chunks: vec![],
                    recv_deltas: vec![],
                });
                let err = h.bwe.write_rtcp(&[fb]).expect_err("expected error");
                format!("error\t{err}")
            }
            ["rfc8888", report_ts, begin_seq, spec_str] => {
                let h = harness.as_ref().expect("harness");
                let report_timestamp: u32 = report_ts.parse().expect("report_ts");
                let begin_sequence: u16 = begin_seq.parse().expect("begin_seq");
                let metrics: Vec<MetricBlock> = spec_str
                    .split(',')
                    .map(|s| {
                        if s == "L" {
                            MetricBlock::default()
                        } else {
                            let (off, ecn) = s.split_once(':').expect("off:ecn");
                            MetricBlock {
                                received: true,
                                arrival_time_offset: off.parse().expect("offset"),
                                ecn: ecn.parse().expect("ecn"),
                            }
                        }
                    })
                    .collect();
                let fb = RtcpPacket::CcFeedbackReport(CcFeedbackReport {
                    report_timestamp,
                    report_blocks: vec![ReportBlock {
                        media_ssrc: 1,
                        begin_sequence,
                        metric_blocks: metrics,
                    }],
                });
                match h.bwe.write_rtcp(&[fb]) {
                    Ok(()) => format!(
                        "ok\t{}\t{}\t{}",
                        h.bwe.get_target_bitrate(),
                        h.pacer.rate(),
                        format_stats(&h.bwe)
                    ),
                    Err(err) => format!("error\t{err}"),
                }
            }
            ["other_rtcp"] => {
                let h = harness.as_ref().expect("harness");
                h.bwe.write_rtcp(&[RtcpPacket::Other]).expect("other_rtcp");
                format!(
                    "ok\t{}\t{}",
                    h.bwe.get_target_bitrate(),
                    format_stats(&h.bwe)
                )
            }
            ["probe", demand] => {
                let h = harness.as_ref().expect("harness");
                let demand: i64 = demand.parse().expect("demand");
                let ok = h.bwe.start_video_probe(demand);
                format!("{}\t{}\t{}", ok, h.bwe.get_target_bitrate(), h.pacer.rate())
            }
            ["close"] => {
                let h = harness.as_ref().expect("harness");
                h.bwe.close().expect("close 1");
                h.bwe.close().expect("close 2");
                format!("ok\t{}\t{}", h.bwe.get_target_bitrate(), h.pacer.rate())
            }
            ["close_twcc"] => {
                let h = harness.as_ref().expect("harness");
                let err = h
                    .bwe
                    .write_rtcp(&[RtcpPacket::TransportLayerCc(TransportLayerCc::default())])
                    .expect_err("expected closed error");
                format!("error\t{err}")
            }
            ["close_probe", demand] => {
                let h = harness.as_ref().expect("harness");
                let demand: i64 = demand.parse().expect("demand");
                h.bwe.start_video_probe(demand).to_string()
            }
            _ => panic!("line {line_no}: not a line this test knows: {call}"),
        };

        assert_eq!(got, want, "line {line_no}: {call}");
        read += 1;
    }

    assert_eq!(read, golden.bytes().filter(|&b| b == b'\n').count());
    assert!(read > 0);
    println!("golden mediacc-gcc: {read} lines");
}
