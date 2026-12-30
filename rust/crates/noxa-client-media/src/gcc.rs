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
}

pub(crate) struct Gcc {
    bwe: Arc<SendSideBwe>,
    feedback: Arc<Mutex<Feedback>>,
    twcc_ids: HashMap<u32, u8>,
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
}

impl Gcc {
    pub(crate) fn new(bwe: Arc<SendSideBwe>, feedback: Arc<Mutex<Feedback>>) -> Self {
        Self {
            bwe,
            feedback,
            twcc_ids: HashMap::new(),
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

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        if let Packet::Rtp(packet) = &msg.message.packet {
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
        self.twcc_ids.remove(&info.ssrc);
        if let Some(rtx) = info.ssrc_rtx {
            self.twcc_ids.remove(&rtx);
        }
    }

    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}
