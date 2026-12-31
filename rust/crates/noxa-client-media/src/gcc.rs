//! The wire-most RTP interceptor: feeds the send-side bandwidth estimator and
//! collects the keyframe requests for our own tracks.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use noxa_mediacc_gcc::{RtcpPacket, SendSideBwe, TRANSPORT_CC_URI, wall_now};
use noxa_nativesender::rtc_transport::{convert_twcc, to_cc_header};
use rtc::interceptor::{Interceptor, Packet, StreamInfo, TaggedPacket};
use rtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtcp::payload_feedbacks::receiver_estimated_maximum_bitrate::ReceiverEstimatedMaximumBitrate;
use rtc::rtcp::transport_feedbacks::transport_layer_cc::TransportLayerCc;
use rtc::sansio::Protocol;
use rtc::shared::error::Error;

/// What the receivers of our media asked for since the last look.
#[derive(Default)]
pub(crate) struct Feedback {
    /// Media SSRCs that need a keyframe.
    pub(crate) keyframes: Vec<u32>,
    /// The last REMB limit and when it came.
    pub(crate) remb: Option<(i64, Instant)>,
    /// The repair payload type of each media payload type we send.
    pub(crate) rtx_types: HashMap<u8, u8>,
}

pub(crate) struct Gcc {
    bwe: Arc<SendSideBwe>,
    feedback: Arc<Mutex<Feedback>>,
    twcc_ids: HashMap<u32, u8>,
    /// Repair stream to its media stream, and each media stream's payload type.
    repairs: HashMap<u32, u32>,
    sending: HashMap<u32, u8>,
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
}

impl Gcc {
    pub(crate) fn new(bwe: Arc<SendSideBwe>, feedback: Arc<Mutex<Feedback>>) -> Self {
        Self {
            bwe,
            feedback,
            twcc_ids: HashMap::new(),
            repairs: HashMap::new(),
            sending: HashMap::new(),
            read: VecDeque::new(),
            write: VecDeque::new(),
        }
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for Gcc {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        if let Packet::Rtcp(packets) = &msg.message.packet {
            let mut feedback = self.feedback.lock().unwrap_or_else(PoisonError::into_inner);
            for packet in packets {
                let any = packet.as_any();
                if let Some(twcc) = any.downcast_ref::<TransportLayerCc>() {
                    let _ = self
                        .bwe
                        .write_rtcp(&[RtcpPacket::TransportLayerCc(convert_twcc(twcc))]);
                } else if let Some(remb) = any.downcast_ref::<ReceiverEstimatedMaximumBitrate>() {
                    if remb.bitrate.is_finite() && remb.bitrate > 0.0 {
                        feedback.remb = Some((remb.bitrate as i64, msg.now));
                    }
                } else if let Some(pli) = any.downcast_ref::<PictureLossIndication>() {
                    feedback.keyframes.push(pli.media_ssrc);
                } else if let Some(fir) = any.downcast_ref::<FullIntraRequest>() {
                    feedback.keyframes.extend(fir.fir.iter().map(|e| e.ssrc));
                }
            }
        }
        self.read.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.read.pop_front()
    }

    fn handle_write(&mut self, mut msg: TaggedPacket) -> Result<(), Error> {
        if let Packet::Rtp(packet) = &mut msg.message.packet {
            let header = &mut packet.header;
            // The responder keeps the negotiated codec's repair type, but a
            // call changes the codec of a share without negotiating.
            if let Some(media) = self.repairs.get(&header.ssrc) {
                let feedback = self.feedback.lock().unwrap_or_else(PoisonError::into_inner);
                let sent = self.sending.get(media);
                if let Some(&rtx) = sent.and_then(|sent| feedback.rtx_types.get(sent)) {
                    header.payload_type = rtx;
                }
            } else {
                self.sending.insert(header.ssrc, header.payload_type);
            }
            let id = self.twcc_ids.get(&packet.header.ssrc).copied();
            let size = packet.payload.len() as i64;
            let _ = self
                .bwe
                .on_sent(wall_now(), &to_cc_header(&packet.header), size, id);
        }
        self.write.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.write.pop_front()
    }

    fn handle_timeout(&mut self, _now: Instant) -> Result<(), Error> {
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        None
    }
}

impl Interceptor for Gcc {
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        if let Some(rtx) = info.ssrc_rtx {
            self.repairs.insert(rtx, info.ssrc);
        }
        let id = info
            .rtp_header_extensions
            .iter()
            .find(|e| e.uri == TRANSPORT_CC_URI)
            .and_then(|e| u8::try_from(e.id).ok())
            .filter(|&id| id != 0);
        if let Some(id) = id {
            self.twcc_ids.insert(info.ssrc, id);
            if let Some(rtx) = info.ssrc_rtx {
                self.twcc_ids.insert(rtx, id);
            }
        }
    }

    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.sending.remove(&info.ssrc);
        if let Some(rtx) = info.ssrc_rtx {
            self.repairs.remove(&rtx);
        }
        self.twcc_ids.remove(&info.ssrc);
        if let Some(rtx) = info.ssrc_rtx {
            self.twcc_ids.remove(&rtx);
        }
    }

    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

#[cfg(test)]
mod tests {
    use rtc::interceptor::AttributedPacket;
    use rtc::shared::TransportContext;

    use super::*;

    #[test]
    fn repairs_follow_the_codec_that_is_sent() {
        let feedback = Arc::new(Mutex::new(Feedback::default()));
        feedback.lock().unwrap().rtx_types = HashMap::from([(96, 97), (102, 103)]);
        let bwe = Arc::new(SendSideBwe::new(Default::default()));
        let mut gcc = Gcc::new(bwe, feedback);
        gcc.bind_local_stream(&StreamInfo {
            ssrc: 1,
            ssrc_rtx: Some(2),
            payload_type: 96,
            payload_type_rtx: Some(97),
            ..Default::default()
        });
        let mut sent = |ssrc, payload_type| {
            let mut packet = rtc::rtp::Packet::default();
            packet.header.ssrc = ssrc;
            packet.header.payload_type = payload_type;
            let message = TaggedPacket {
                now: Instant::now(),
                transport: TransportContext::default(),
                message: AttributedPacket::new(Packet::Rtp(packet)),
            };
            gcc.handle_write(message).unwrap();
            match gcc.poll_write().unwrap().message.packet {
                Packet::Rtp(packet) => packet.header.payload_type,
                _ => unreachable!(),
            }
        };
        assert_eq!((sent(1, 96), sent(2, 97)), (96, 97));
        // The share went on with H.264; the responder does not know.
        assert_eq!((sent(1, 102), sent(2, 97)), (102, 103));
    }
}
