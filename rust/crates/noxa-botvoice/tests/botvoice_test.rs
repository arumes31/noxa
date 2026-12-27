use std::collections::VecDeque;
use std::io::Cursor;
use std::time::{Duration, Instant};

use noxa_botvoice::{
    Error, OggOpusReader, Packet, PacketSource, RtpPacket, RtpWriter, check_server, opus_samples,
    stream,
};
use noxa_netproto::CAPABILITY_MEDIA_E2EE;

fn ogg_page(continued: bool, granule: u64, segments: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(b"OggS");
    b.push(0);
    b.push(if continued { 1 } else { 0 });
    b.extend_from_slice(&granule.to_le_bytes());
    b.extend_from_slice(&7u32.to_le_bytes()); // serial
    b.extend_from_slice(&0u32.to_le_bytes()); // page index
    b.extend_from_slice(&0u32.to_le_bytes()); // checksum
    b.push(segments.len() as u8);
    b.extend_from_slice(segments);
    b.extend_from_slice(payload);
    b
}

fn lacing(mut size: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while size >= 255 {
        out.push(255);
        size -= 255;
    }
    out.push(size as u8);
    out
}

fn opus_head(channels: u8) -> Vec<u8> {
    let mut head = b"OpusHead".to_vec();
    head.extend_from_slice(&[1, channels, 0x38, 0x01]); // version, channels, pre-skip 312
    head.extend_from_slice(&[0x80, 0xbb, 0, 0]); // 48 kHz
    head.extend_from_slice(&[0, 0, 0]); // gain, mapping family
    head
}

fn test_stream() -> Vec<u8> {
    let mut s = Vec::new();
    let head = opus_head(2);
    s.extend_from_slice(&ogg_page(false, 0, &lacing(head.len()), &head));
    let tags = b"OpusTags\x00\x00\x00\x00\x00\x00\x00\x00";
    s.extend_from_slice(&ogg_page(false, 0, &lacing(tags.len()), tags));
    let small = [0xf8u8, 1, 2, 3];
    let mut big = vec![0xf9u8];
    big.extend(std::iter::repeat_n(9u8, 299));
    let mut segs = lacing(small.len());
    segs.push(255);
    let mut pay = small.to_vec();
    pay.extend_from_slice(&big[..255]);
    s.extend_from_slice(&ogg_page(false, 960, &segs, &pay));
    s.extend_from_slice(&ogg_page(true, 2880, &lacing(big.len() - 255), &big[255..]));
    s
}

#[test]
fn ogg_opus_reader_reassembles_packets() {
    let mut r = OggOpusReader::new(Cursor::new(test_stream())).expect("open");
    assert_eq!(r.pre_skip(), 312);
    let first = r.next_packet().expect("first").expect("some");
    assert_eq!(first.samples, 960);
    assert_eq!(first.data.len(), 4);
    let second = r.next_packet().expect("second").expect("some");
    assert_eq!(second.samples, 1920);
    assert_eq!(second.data.len(), 300);
    assert!(r.next_packet().expect("eof").is_none());
}

#[test]
fn ogg_opus_reader_rejects_bad_input() {
    assert!(OggOpusReader::new(Cursor::new(b"not ogg at all, definitely not")).is_err());
    let head = opus_head(6);
    assert!(
        OggOpusReader::new(Cursor::new(ogg_page(false, 0, &lacing(head.len()), &head))).is_err()
    );
    let stream = test_stream();
    let mut r = OggOpusReader::new(Cursor::new(&stream[..stream.len() - 10])).expect("headers ok");
    r.next_packet().expect("first ok");
    assert!(matches!(r.next_packet(), Err(Error::UnexpectedEof)));
}

#[test]
fn opus_samples_table() {
    let cases: &[(&[u8], u32)] = &[
        (&[0x08], 960),        // SILK NB 20 ms
        (&[0x18], 2880),       // SILK 60 ms
        (&[0x78], 960),        // Hybrid 20 ms
        (&[0x80], 120),        // CELT 2.5 ms
        (&[0xf9], 1920),       // CELT 20 ms, two frames
        (&[0xfb, 0x03], 2880), // code 3, three 20 ms frames
        (&[], 0),              // DTX
    ];
    for &(pkt, want) in cases {
        assert_eq!(opus_samples(pkt).expect("valid"), want, "{pkt:x?}");
    }
    for bad in [&[0xfbu8][..], &[0xfb, 0x00][..], &[0x1b, 0x03][..]] {
        assert!(opus_samples(bad).is_err(), "{bad:x?} accepted");
    }
}

struct Packets(VecDeque<Packet>);

impl PacketSource for Packets {
    fn next_packet(&mut self) -> Result<Option<Packet>, Error> {
        Ok(self.0.pop_front())
    }
}

#[derive(Default)]
struct Recorder {
    packets: Vec<RtpPacket>,
    at: Vec<Instant>,
}

impl RtpWriter for Recorder {
    fn write_rtp(&mut self, p: &RtpPacket) -> Result<(), Error> {
        self.packets.push(p.clone());
        self.at.push(Instant::now());
        Ok(())
    }
}

#[tokio::test]
async fn stream_paces_rtp() {
    let mut src = Packets(VecDeque::from([
        Packet {
            data: vec![1],
            samples: 960,
        },
        Packet {
            data: vec![2],
            samples: 960,
        },
        Packet {
            data: vec![3],
            samples: 960,
        },
    ]));
    let mut w = Recorder::default();
    stream(std::future::pending(), &mut src, &mut w, 65535, 100, 42)
        .await
        .expect("stream");
    assert_eq!(w.packets.len(), 3);
    assert!(w.packets[0].header.marker);
    assert!(!w.packets[1].header.marker);
    assert_eq!(w.packets[1].header.sequence_number, 0);
    assert_eq!(w.packets[2].header.timestamp, 100 + 1920);
    assert_eq!(w.packets[2].header.ssrc, 42);
    assert!(
        w.at[2].duration_since(w.at[0]) >= Duration::from_millis(35),
        "40 ms of audio sent too fast: {:?}",
        w.at[2].duration_since(w.at[0])
    );
}

#[tokio::test]
async fn stream_stops_on_cancel() {
    let mut src = Packets(VecDeque::from([
        Packet {
            data: vec![1],
            samples: 5760,
        },
        Packet {
            data: vec![2],
            samples: 5760,
        },
    ]));
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let mut w = Recorder::default();
    let handle = tokio::spawn(async move {
        stream(
            async move {
                let _ = rx.await;
            },
            &mut src,
            &mut w,
            0,
            0,
            1,
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let _ = tx.send(());
    let res = handle.await.expect("join");
    assert!(matches!(res, Err(Error::Canceled)));
}

#[test]
fn check_server_capabilities() {
    assert!(check_server(&["x"]).is_ok());
    assert!(matches!(
        check_server(&[CAPABILITY_MEDIA_E2EE]),
        Err(Error::MediaE2eeRequired)
    ));
}

struct StallingWriter {
    inner: Recorder,
    stall_at: usize,
}

impl RtpWriter for StallingWriter {
    fn write_rtp(&mut self, p: &RtpPacket) -> Result<(), Error> {
        if self.inner.packets.len() == self.stall_at {
            std::thread::sleep(Duration::from_millis(250));
        }
        self.inner.write_rtp(p)
    }
}

#[tokio::test]
async fn stream_does_not_burst_after_stall() {
    let mut src = Packets(
        (0u8..5)
            .map(|i| Packet {
                data: vec![i],
                samples: 960,
            })
            .collect(),
    );
    let mut w = StallingWriter {
        inner: Recorder::default(),
        stall_at: 1,
    };
    stream(std::future::pending(), &mut src, &mut w, 0, 0, 1)
        .await
        .expect("stream");
    assert_eq!(w.inner.at.len(), 5);
    for i in 3..5 {
        let gap = w.inner.at[i].duration_since(w.inner.at[i - 1]);
        assert!(
            gap >= Duration::from_millis(12),
            "packet {i} followed after {gap:?}: backlog was burst"
        );
    }
    assert_eq!(w.inner.packets[4].header.timestamp, 4 * 960);
}
