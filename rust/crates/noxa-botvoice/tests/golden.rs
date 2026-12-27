use std::collections::VecDeque;
use std::io::Cursor;

use noxa_botvoice::{
    Error, OggOpusReader, Packet, PacketSource, RtpPacket, RtpWriter, check_server, opus_samples,
    stream,
};

fn decode_hex(s: &str) -> Vec<u8> {
    assert_eq!(s.len() % 2, 0);
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn err_text<T>(res: Result<T, Error>) -> String {
    match res {
        Ok(_) => "ok".to_owned(),
        Err(err) => format!("err:{err}"),
    }
}

struct SliceSrc(VecDeque<Packet>);

impl PacketSource for SliceSrc {
    fn next_packet(&mut self) -> Result<Option<Packet>, Error> {
        Ok(self.0.pop_front())
    }
}

#[derive(Default)]
struct CaptureWriter(Vec<RtpPacket>);

impl RtpWriter for CaptureWriter {
    fn write_rtp(&mut self, p: &RtpPacket) -> Result<(), Error> {
        self.0.push(p.clone());
        Ok(())
    }
}

#[tokio::test]
async fn golden() {
    let text = include_str!("../../../golden/botvoice/golden.txt");
    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "check_server" => {
                let caps: Vec<&str> = if fields[1].is_empty() {
                    Vec::new()
                } else {
                    fields[1].split(',').collect()
                };
                format!(
                    "check_server\t{}\t{}",
                    fields[1],
                    err_text(check_server(&caps))
                )
            }
            "opus_samples" => {
                let raw = decode_hex(fields[1]);
                let (n, status) = match opus_samples(&raw) {
                    Ok(n) => (n, "ok".to_owned()),
                    Err(e) => (0, format!("err:{e}")),
                };
                format!("opus_samples\t{}\t{n}\t{status}", fields[1])
            }
            "ogg" => {
                let name = fields[1];
                let raw = decode_hex(fields[2]);
                match OggOpusReader::new(Cursor::new(raw)) {
                    Err(err) => format!("ogg\t{name}\t{}\topen_err\t{err}", fields[2]),
                    Ok(mut reader) => {
                        let mut pkts = Vec::new();
                        let mut end_status = "eof".to_owned();
                        loop {
                            match reader.next_packet() {
                                Ok(None) => break,
                                Ok(Some(p)) => {
                                    let prefix_len = p.data.len().min(4);
                                    pkts.push(format!(
                                        "{}:{}:{}",
                                        p.samples,
                                        p.data.len(),
                                        encode_hex(&p.data[..prefix_len])
                                    ));
                                }
                                Err(err) => {
                                    end_status = format!("err:{err}");
                                    break;
                                }
                            }
                        }
                        format!(
                            "ogg\t{name}\t{}\tok\t{}\t{}\t{end_status}",
                            fields[2],
                            reader.pre_skip(),
                            pkts.join(",")
                        )
                    }
                }
            }
            "stream" => {
                let mut src = SliceSrc(VecDeque::from([
                    Packet {
                        data: vec![0xf8, 1],
                        samples: 120,
                    },
                    Packet {
                        data: vec![0xf8, 2],
                        samples: 120,
                    },
                    Packet {
                        data: vec![0xf8, 3],
                        samples: 120,
                    },
                ]));
                let mut w = CaptureWriter::default();
                stream(
                    std::future::pending(),
                    &mut src,
                    &mut w,
                    65535,
                    0xffff_ff88,
                    42,
                )
                .await
                .unwrap();
                let hdrs =
                    w.0.iter()
                        .map(|p| {
                            format!(
                                "v={},m={},pt={},seq={},ts={},ssrc={},pay={}",
                                p.header.version,
                                p.header.marker,
                                p.header.payload_type,
                                p.header.sequence_number,
                                p.header.timestamp,
                                p.header.ssrc,
                                encode_hex(&p.payload)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(";");
                format!("stream\tok\t{hdrs}")
            }
            "stream_canceled" => {
                let mut src = SliceSrc(VecDeque::from([Packet {
                    data: vec![0xf8],
                    samples: 960,
                }]));
                let mut w = CaptureWriter::default();
                let res = stream(std::future::ready(()), &mut src, &mut w, 0, 0, 1).await;
                format!("stream_canceled\t{}\t{}", w.0.len(), err_text(res))
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }
    println!("golden botvoice: {count} lines");
}
