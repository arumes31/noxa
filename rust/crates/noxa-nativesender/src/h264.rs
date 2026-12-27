//! RFC 6184 H.264 RTP packetizer matching `pion/rtp/codecs.H264Payloader`.

const FUA_NALU_TYPE: u8 = 28;
const SPS_NALU_TYPE: u8 = 7;
const PPS_NALU_TYPE: u8 = 8;
const AUD_NALU_TYPE: u8 = 9;
const FILLER_NALU_TYPE: u8 = 12;

const FUA_HEADER_SIZE: usize = 2;
const NALU_TYPE_BITMASK: u8 = 0x1F;
const NALU_REF_IDC_BITMASK: u8 = 0x60;
const FU_START_BITMASK: u8 = 0x80;
const FU_END_BITMASK: u8 = 0x40;
const OUTPUT_STAP_A_HEADER: u8 = 0x78;

const NALU_START_CODE: [u8; 3] = [0x00, 0x00, 0x01];

/// Stateful RFC 6184 H.264 RTP payloader matching `pion/rtp/codecs.H264Payloader`.
#[derive(Debug, Default, Clone)]
pub struct H264Payloader {
    sps_nalu: Option<Vec<u8>>,
    pps_nalu: Option<Vec<u8>>,
    pub disable_stap_a: bool,
}

impl H264Payloader {
    /// Fragments an Annex-B H.264 access unit across one or more RTP payloads
    /// bounded by `mtu`.
    pub fn payload(&mut self, mtu: u16, payload: &[u8]) -> Vec<Vec<u8>> {
        let mut payloads = Vec::new();
        if payload.is_empty() {
            return payloads;
        }

        emit_nalus(payload, |nalu| {
            if nalu.is_empty() {
                return;
            }
            let nalu_type = nalu[0] & NALU_TYPE_BITMASK;
            let nalu_ref_idc = nalu[0] & NALU_REF_IDC_BITMASK;

            match nalu_type {
                AUD_NALU_TYPE | FILLER_NALU_TYPE => return,
                SPS_NALU_TYPE if !self.disable_stap_a => {
                    self.sps_nalu = Some(nalu.to_vec());
                    return;
                }
                PPS_NALU_TYPE if !self.disable_stap_a => {
                    self.pps_nalu = Some(nalu.to_vec());
                    return;
                }
                _ => {
                    if !self.disable_stap_a
                        && let (Some(sps), Some(pps)) =
                            (self.sps_nalu.as_ref(), self.pps_nalu.as_ref())
                    {
                        let mut stap_a = Vec::with_capacity(1 + 2 + sps.len() + 2 + pps.len());
                        stap_a.push(OUTPUT_STAP_A_HEADER);
                        stap_a.extend_from_slice(&(sps.len() as u16).to_be_bytes());
                        stap_a.extend_from_slice(sps);
                        stap_a.extend_from_slice(&(pps.len() as u16).to_be_bytes());
                        stap_a.extend_from_slice(pps);
                        if stap_a.len() <= usize::from(mtu) {
                            payloads.push(stap_a);
                        }
                        self.sps_nalu = None;
                        self.pps_nalu = None;
                    }
                }
            }

            // Single NALU
            if nalu.len() <= usize::from(mtu) {
                payloads.push(nalu.to_vec());
                return;
            }

            // FU-A fragmentation
            let max_fragment_size = usize::from(mtu).saturating_sub(FUA_HEADER_SIZE);
            let mut nalu_index = 1usize;
            let nalu_length = nalu.len() - nalu_index;
            let mut nalu_remaining = nalu_length;

            if max_fragment_size == 0 || nalu_remaining == 0 {
                return;
            }

            while nalu_remaining > 0 {
                let current_fragment_size = max_fragment_size.min(nalu_remaining);
                let mut out = Vec::with_capacity(FUA_HEADER_SIZE + current_fragment_size);
                out.push(FUA_NALU_TYPE | nalu_ref_idc);
                let mut fu_header = nalu_type;
                if nalu_remaining == nalu_length {
                    fu_header |= FU_START_BITMASK;
                } else if nalu_remaining - current_fragment_size == 0 {
                    fu_header |= FU_END_BITMASK;
                }
                out.push(fu_header);
                out.extend_from_slice(&nalu[nalu_index..nalu_index + current_fragment_size]);
                payloads.push(out);

                nalu_remaining -= current_fragment_size;
                nalu_index += current_fragment_size;
            }
        });

        payloads
    }
}

fn find_start_code(haystack: &[u8]) -> Option<usize> {
    haystack
        .windows(NALU_START_CODE.len())
        .position(|w| w == NALU_START_CODE)
}

fn emit_nalus(nals: &[u8], mut emit: impl FnMut(&[u8])) {
    let Some(mut start) = find_start_code(nals) else {
        emit(nals);
        return;
    };
    let mut offset = 3usize;
    let length = nals.len();

    while start < length {
        let Some(end) = find_start_code(&nals[start + offset..]) else {
            emit(&nals[start + offset..]);
            break;
        };
        let mut next_start = start + offset + end;
        let end_is_4_byte = nals[next_start - 1] == 0;
        if end_is_4_byte {
            next_start -= 1;
        }
        emit(&nals[start + offset..next_start]);
        start = next_start;
        offset = if end_is_4_byte { 4 } else { 3 };
    }
}
