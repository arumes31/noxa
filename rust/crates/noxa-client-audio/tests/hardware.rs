//! Checks with the real `opus.dll` and real devices. Build the DLL with
//! `tools/libopus/build.sh` first, then on Windows:
//!   cargo test -p noxa-client-audio --test hardware -- --ignored --nocapture
#![cfg(target_os = "windows")]

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use noxa_client_audio::*;
use noxa_client_win32::opus_voice::{VoiceDecoder, VoiceEncoder, VoiceEncoderConfig};
use noxa_client_win32::wasapi::CaptureStream;

fn opus() -> Arc<OpusLibrary> {
    OpusLibrary::load_default().expect("build opus.dll first")
}

fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt()
}

fn tone(frame: usize, channels: usize, level: f32) -> Vec<f32> {
    (0..960)
        .flat_map(|i| {
            let t = (frame * 960 + i) as f32 / 48_000.0;
            vec![(t * 440.0 * std::f32::consts::TAU).sin() * level; channels]
        })
        .collect()
}

#[test]
#[ignore = "needs opus.dll"]
fn opus_round_trip_with_fec_concealment_and_dtx() {
    let lib = opus();
    for stereo in [false, true] {
        let mut encoder = VoiceEncoder::new(
            Arc::clone(&lib),
            VoiceEncoderConfig {
                bitrate: if stereo { 128_000 } else { 32_000 },
                packet_loss: 20,
                fec: true,
                dtx: !stereo,
                stereo,
            },
        )
        .unwrap();
        let mut decoder = VoiceDecoder::new(Arc::clone(&lib)).unwrap();
        let channels = if stereo { 2 } else { 1 };
        let packets: Vec<Vec<u8>> = (0..50)
            .map(|n| encoder.encode(&tone(n, channels, 0.3)).unwrap())
            .collect();
        let mut out = Vec::new();
        for (n, packet) in packets.iter().enumerate() {
            match n {
                20 => decoder.decode_fec(&packets[21], 960, &mut out).unwrap(),
                30 => decoder.conceal(960, &mut out).unwrap(),
                _ => decoder.decode(packet, &mut out).unwrap(),
            }
        }
        assert_eq!(out.len(), 50 * 1920);
        for (n, frame) in out.chunks(1920).enumerate().skip(2) {
            let level = rms(frame);
            // The decoder fades back in after a frame it had to invent.
            let least = if (30..33).contains(&n) { 0.03 } else { 0.1 };
            assert!(
                (least..0.3).contains(&level),
                "stereo {stereo}, frame {n}: {level}"
            );
        }
        assert!(decoder.decode(&[0xFF; 3], &mut out).is_err());
        assert!(encoder.encode(&[0.0; 100]).is_err());
        if !stereo {
            let silent = (0..50)
                .filter(|_| encoder.encode(&[0.0; 960]).unwrap().len() <= 2)
                .count();
            assert!(silent > 20, "DTX: {silent}");
        }
    }
}

#[test]
#[ignore = "opens the real microphone and speakers"]
fn real_devices() {
    for flow in [AudioFlow::Capture, AudioFlow::Render] {
        println!("{flow:?}: {:#?}", list_audio_devices(flow));
    }
    for channels in [1u16, 2] {
        // What the device itself delivers, to compare the engine with.
        let mut stream = CaptureStream::open("", channels).unwrap();
        let (mut samples, mut gaps) = (Vec::new(), 0);
        let start = std::time::Instant::now();
        while samples.is_empty() {
            stream.read(50, &mut samples).unwrap();
        }
        let first = start.elapsed();
        while start.elapsed() < first + Duration::from_secs(4) {
            gaps += u32::from(stream.read(50, &mut samples).unwrap());
        }
        println!(
            "raw microphone, {channels} ch: first after {first:?}, {} ms of audio in 4000 ms, {gaps} gaps",
            samples.len() / usize::from(channels) / 48
        );
    }
    let lib = opus();
    let (packet_out, packets) = mpsc::channel();
    let events = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&events);
    let opened = std::time::Instant::now();
    let engine = AudioEngine::start(
        Arc::clone(&lib),
        CaptureSettings {
            mode: ActivationMode::Continuous,
            ..CaptureSettings::default()
        },
        PlaybackSettings {
            volume: 0.2,
            ..PlaybackSettings::default()
        },
        move |packet| {
            let _ = packet_out.send((opened.elapsed(), packet));
        },
        move |event| log.lock().unwrap().push(event),
    )
    .unwrap();
    let info = SourceInfo {
        kind: SourceKind::Voice,
        client_id: "1".into(),
        user_id: "tone".into(),
    };
    engine.set_source("1", info).unwrap();
    let config = VoiceEncoderConfig {
        packet_loss: 5,
        bitrate: 32_000,
        fec: true,
        dtx: false,
        stereo: false,
    };
    let mut encoder = VoiceEncoder::new(lib, config).unwrap();
    while engine.mic_status().state == MicState::Starting {
        std::thread::sleep(Duration::from_millis(5));
    }
    let start = std::time::Instant::now();
    for n in 0..150u32 {
        let packet = encoder.encode(&tone(n as usize, 1, 0.2)).unwrap();
        engine.push_packet("1", n as u16, n * 960, &packet);
        std::thread::sleep(
            (start + Duration::from_millis(20) * (n + 1))
                .saturating_duration_since(std::time::Instant::now()),
        );
    }
    println!("microphone: {:?}", engine.mic_status());
    println!("tone level: {:?}", engine.source_levels());
    println!("tone stream: {:?}", engine.source_stats("1"));
    drop(engine);
    let sent: Vec<(Duration, EncodedPacket)> = packets.try_iter().collect();
    println!("microphone packets: {}", sent.len());
    println!("first at {:?}", sent.first().map(|(at, _)| at));
    println!("events: {:?}", events.lock().unwrap());
    if let Some((at, packet)) = sent.last() {
        println!("last at {at:?}: {packet:?}");
    }

    let (send, results) = mpsc::channel();
    let mut check = MicCheck::new(move |event| {
        let _ = send.send(event);
    });
    check
        .start(MicCheckMode::Record, CaptureSettings::default(), "")
        .unwrap();
    while let Ok(event) = results.recv_timeout(Duration::from_secs(8)) {
        match event {
            MicCheckEvent::Level(_) => {}
            MicCheckEvent::Recorded => {
                println!("mic check: recorded");
                check.play_recording("").unwrap();
            }
            MicCheckEvent::Stopped if !check.has_recording() => break,
            MicCheckEvent::PlaybackFinished | MicCheckEvent::OutputFailed(_) => {
                println!("mic check: {event:?}");
                break;
            }
            other => println!("mic check: {other:?}"),
        }
    }
}

#[test]
#[ignore = "opens the real microphone and speakers"]
fn switching_devices_and_settings_keeps_running() {
    let lib = opus();
    for round in 0..10 {
        let (packet_out, packets) = mpsc::channel();
        let (event_out, events) = mpsc::channel();
        let engine = AudioEngine::start(
            Arc::clone(&lib),
            CaptureSettings::default(),
            PlaybackSettings::default(),
            move |packet: EncodedPacket| {
                let _ = packet_out.send(packet);
            },
            move |event| {
                let _ = event_out.send(event);
            },
        )
        .unwrap();
        let wait = Duration::from_secs(5);
        let expect = |wanted: fn(&AudioEvent) -> bool| {
            while !wanted(&events.recv_timeout(wait).expect("event")) {}
        };
        let speaking_packet = |wanted: bool| {
            while packets.recv_timeout(wait).expect("packet").speaking != wanted {}
        };
        expect(|e| matches!(e, AudioEvent::Microphone(MicState::Ready { .. })));
        speaking_packet(false);
        engine.set_ptt(true);
        speaking_packet(true);
        engine.set_muted(true);
        speaking_packet(false);
        engine.set_muted(false);
        speaking_packet(true);
        engine.set_ptt(false);
        speaking_packet(false);
        // A device that is not there: the running microphone stays.
        engine.set_capture(CaptureSettings {
            device_id: "gone".into(),
            ..CaptureSettings::default()
        });
        expect(|e| matches!(e, AudioEvent::MicrophoneSwitchFailed(AudioError::NotFound)));
        while packets.try_recv().is_ok() {}
        speaking_packet(false);
        // A music channel reopens it in stereo.
        engine.set_capture(CaptureSettings {
            channel: ChannelAudio::new(128_000, true, false, true),
            ..CaptureSettings::default()
        });
        expect(|e| matches!(e, AudioEvent::Microphone(MicState::Ready { .. })));
        while packets.recv_timeout(wait).expect("packet").payload[0] & 4 == 0 {}
        engine.set_playback(PlaybackSettings {
            device_id: "gone".into(),
            ..PlaybackSettings::default()
        });
        expect(|e| matches!(e, AudioEvent::OutputUnavailable(AudioError::NotFound)));
        println!("round {round} ok");
    }
}

/// Like in the original, a voice message can be recorded during a call: both
/// open the microphone in shared mode and neither stops the other.
#[test]
#[ignore = "opens the real microphone and speakers"]
fn a_call_and_a_voice_message_share_the_microphone() {
    let (packet_out, packets) = mpsc::channel();
    let engine = AudioEngine::start(
        opus(),
        CaptureSettings {
            mode: ActivationMode::Continuous,
            ..CaptureSettings::default()
        },
        PlaybackSettings::default(),
        move |packet: EncodedPacket| {
            let _ = packet_out.send(packet);
        },
        |event| println!("call: {event:?}"),
    )
    .unwrap();
    let wait = Duration::from_secs(5);
    packets.recv_timeout(wait).expect("the call has sound");
    let (event_out, events) = mpsc::channel();
    let mut notes = VoiceNotes::new();
    notes
        .record(CaptureSettings::default(), move |event| {
            let _ = event_out.send(event);
        })
        .unwrap();
    let recording = loop {
        match events.recv_timeout(wait).expect("a recording event") {
            VoiceNoteEvent::Level { elapsed_ms, .. } if elapsed_ms > 1000 => {
                notes.finish_recording();
            }
            VoiceNoteEvent::Recorded(recording) => break recording,
            VoiceNoteEvent::RecordingFailed(error) => panic!("{error}"),
            _ => {}
        }
    };
    assert!(recording.duration_ms >= 1000);
    let during = packets.try_iter().count();
    assert!(during > 40, "the call went on: {during} packets");
    packets.recv_timeout(wait).expect("the call goes on after");
    assert!(matches!(engine.mic_status().state, MicState::Ready { .. }));
}
