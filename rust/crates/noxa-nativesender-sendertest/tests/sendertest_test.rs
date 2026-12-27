use noxa_framecrypt::Encryptor;
use noxa_nativesender::{H264Payloader, IceCandidate, PEER_NATIVE, Signaling};
use noxa_nativesender_sendertest::{Error, H264Depacketizer, Receiver, decrypt, decrypt_opus};

#[test]
fn decrypt_rejects_missing_slice_and_bad_key() {
    let material = [0x42u8; 32];
    let wrong = [0x99u8; 32];

    assert_eq!(
        decrypt(&material, &[0, 0, 0, 1, 0x67, 1, 2, 3]),
        Err(Error::NoSliceNal)
    );
    assert_eq!(
        decrypt_opus(&material, &[0xfc, 1, 2]),
        Err(Error::NoEncryptedTrailer)
    );

    let mut enc = Encryptor::new();
    enc.set_key(1, 2, &material).unwrap();
    enc.activate(1).unwrap();

    let canonical = [0, 0, 0, 1, 0x41, 0x9a, 1, 2, 3, 4, 5, 6];
    let sealed = enc.encrypt_h264(&canonical, 7, 90_000).unwrap();
    assert_eq!(decrypt(&material, &sealed).unwrap(), canonical);
    assert_eq!(decrypt(&wrong, &sealed), Err(Error::AuthenticationFailed));

    let opus = [0xfc, 10, 20, 30, 40];
    let sealed_opus = enc.encrypt_opus(&opus, 8, 48_000).unwrap();
    assert_eq!(decrypt_opus(&material, &sealed_opus).unwrap(), opus);
    assert_eq!(
        decrypt_opus(&wrong, &sealed_opus),
        Err(Error::AuthenticationFailed)
    );
}

#[test]
fn payloader_depacketizer_roundtrip_stap_a_and_fua() {
    let sps = [0x67, 0x42, 0xc0, 0x1f];
    let pps = [0x68, 0x87, 0xcb, 0x83];
    let mut idr = vec![0x65, 0x88];
    idr.extend((0u16..2500).map(|i| ((i % 251) + 1) as u8));

    let mut au = Vec::new();
    au.extend_from_slice(&[0, 0, 0, 1]);
    au.extend_from_slice(&sps);
    au.extend_from_slice(&[0, 0, 0, 1]);
    au.extend_from_slice(&pps);
    au.extend_from_slice(&[0, 0, 0, 1]);
    au.extend_from_slice(&idr);

    let mut payloader = H264Payloader::default();
    let rtp_payloads = payloader.payload(1200, &au);
    assert!(rtp_payloads.len() >= 4); // STAP-A + >=3 FU-A fragments

    let mut depkt = H264Depacketizer::default();
    let mut rebuilt = Vec::new();
    for p in &rtp_payloads {
        rebuilt.extend_from_slice(&depkt.unmarshal(p).unwrap());
    }
    assert_eq!(rebuilt, au);
}

#[test]
fn receiver_rejects_non_native_candidate_and_tracks_candidate_before_offer() {
    let recv = Receiver::default();
    let err = recv
        .candidate(IceCandidate {
            candidate: "cand1".to_owned(),
            sdp_mid: "0".to_owned(),
            sdp_mline_index: 0,
            peer: String::new(),
        })
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("candidate without native peer tag")
    );

    recv.candidate(IceCandidate {
        candidate: "early".to_owned(),
        sdp_mid: "0".to_owned(),
        sdp_mline_index: 0,
        peer: PEER_NATIVE.to_owned(),
    })
    .unwrap();
    assert_eq!(recv.candidates_before_offer(), vec!["early".to_owned()]);
}
