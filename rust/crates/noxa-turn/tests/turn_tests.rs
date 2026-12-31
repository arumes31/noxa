use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_config::TurnConfig;
use noxa_traffic::Counter;
use noxa_turn::{
    ATTR_DATA, ATTR_ERROR_CODE, ATTR_LIFETIME, ATTR_MESSAGE_INTEGRITY,
    ATTR_MESSAGE_INTEGRITY_SHA256, ATTR_NONCE, ATTR_REALM, ATTR_REQUESTED_ADDRESS_FAMILY,
    ATTR_REQUESTED_TRANSPORT, ATTR_UNKNOWN_ATTRIBUTES, ATTR_USERNAME, ATTR_XOR_MAPPED_ADDRESS,
    ATTR_XOR_PEER_ADDRESS, ATTR_XOR_RELAYED_ADDRESS, AUTHORIZATION_LEASE, CREDENTIAL_LIFETIME,
    Error, Generator, LimitedTcpListener, MAX_PENDING_PER_SOURCE, METHOD_ALLOCATE_ERROR,
    METHOD_ALLOCATE_REQUEST, METHOD_ALLOCATE_SUCCESS, METHOD_CHANNEL_BIND_ERROR,
    METHOD_CHANNEL_BIND_REQUEST, METHOD_CHANNEL_BIND_SUCCESS, METHOD_CREATE_PERMISSION_ERROR,
    METHOD_CREATE_PERMISSION_REQUEST, METHOD_CREATE_PERMISSION_SUCCESS, METHOD_DATA_INDICATION,
    METHOD_REFRESH_ERROR, METHOD_REFRESH_REQUEST, METHOD_REFRESH_SUCCESS, Manager, PortRangeConfig,
    ProxyListener, RawTcpListener, STUN_MAGIC_COOKIE, StunMessage, TurnClient, credentials,
    decode_channel_data, destination_policy, encode_channel_data, generate_auth_key, listen,
    parse_proxy_header_bytes, verify_credentials, verify_message_integrity,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

#[test]
fn rest_credentials_match_openssl_reference_and_verify() {
    let now = UNIX_EPOCH + Duration::from_secs(1_704_067_200);
    let (user, cred) = credentials("s3cr3t", "user1", Duration::from_secs(3600), now);
    assert_eq!(user, "1704070800:user1");
    assert_eq!(cred, "a8d4ALUK1tq6YtNZYtXEnBaqvkg=");
    assert!(verify_credentials("s3cr3t", &user, &cred, 1_704_070_800));
    assert!(!verify_credentials("s3cr3t", &user, &cred, 1_704_070_801));
    assert!(!verify_credentials("wrong", &user, &cred, 1_704_067_200));
    assert!(!verify_credentials("s3cr3t", "no-colon", &cred, 0));
}

#[test]
fn destination_policy_blocks_ssrf_and_special_networks() {
    let check = destination_policy(
        &["10.1.2.3:9999".to_owned(), "9.9.9.9:1234".to_owned()],
        true,
        &[IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9))],
    );
    for (addr, want) in [
        ("10.1.2.3:9999", true),
        ("10.1.2.3:5432", false),
        ("127.0.0.1:80", false),
        ("169.254.169.254:80", false),
        ("100.64.0.1:53", false),
        ("192.168.1.1:80", false),
        ("9.9.9.9:1234", true),
        ("9.9.9.9:12340", false),
        ("8.8.8.8:1234", true),
        ("224.0.0.1:1234", false),
        ("[::ffff:127.0.0.1]:80", false),
        ("8.8.8.8:0", false),
    ] {
        let sa: SocketAddr = addr.parse().unwrap();
        assert_eq!(check(sa), want, "addr={addr}");
    }
}

#[test]
fn manager_lease_rotation_overlap_and_revocation_isolation() {
    let clock = Arc::new(Mutex::new(UNIX_EPOCH + Duration::from_secs(1_750_000_000)));
    let clock_fn = Arc::clone(&clock);
    let m = Manager::with_clock(
        "test",
        32,
        1 << 20,
        Arc::new(move || *clock_fn.lock().unwrap()),
    );

    m.register("device-one", "account");
    m.register("device-two", "account");
    m.authorize("device-one", true);
    m.authorize("device-two", true);

    let first = m.issue("device-one").unwrap();
    assert_eq!(m.issue("device-one").unwrap(), first);
    assert_eq!(
        first.expires_at - first.issued_at,
        CREDENTIAL_LIFETIME.as_millis() as i64
    );

    // Advance 55 minutes -> rotates to generation 2 while gen 1 still overlaps.
    *clock.lock().unwrap() += Duration::from_secs(55 * 60);
    m.authorize("device-one", true);
    m.authorize("device-two", true);
    let second = m.issue("device-one").unwrap();
    let other = m.issue("device-two").unwrap();
    assert_ne!(first.username, second.username);
    assert_eq!(second.generation, first.generation + 1);
    assert!(m.authenticate(&first.username, "test").is_some());
    assert!(m.authenticate(&second.username, "test").is_some());

    // Revoking device-one kills both generations without affecting device-two.
    assert!(m.revoke("device-one"));
    m.authorize("device-one", true);
    assert!(m.authenticate(&first.username, "test").is_none());
    assert!(m.authenticate(&second.username, "test").is_none());
    assert!(m.authenticate(&other.username, "test").is_some());
    assert!(matches!(m.issue("device-one"), Err(Error::Denied)));

    // Advancing past authorization lease expires device-two.
    *clock.lock().unwrap() += AUTHORIZATION_LEASE;
    assert!(m.authenticate(&other.username, "test").is_none());
    m.close();
}

#[test]
fn stun_message_integrity_and_channel_data_roundtrip() {
    let mut msg = StunMessage::new(METHOD_ALLOCATE_REQUEST, [9u8; 12]);
    msg.push_attr(ATTR_USERNAME, b"alice".to_vec());
    msg.push_attr(ATTR_REALM, b"noxa".to_vec());
    msg.push_attr(ATTR_NONCE, b"nonce-1".to_vec());
    let key = generate_auth_key("alice", "noxa", "pw");
    let wire = msg.encode_signed(Some(&key), true).unwrap();

    assert!(verify_message_integrity(&wire, &key));
    let mut tampered = wire.clone();
    tampered[25] ^= 0x01;
    assert!(!verify_message_integrity(&tampered, &key));

    let decoded = StunMessage::decode(&wire).unwrap();
    assert_eq!(decoded.get_str(ATTR_USERNAME), Some("alice"));

    let ch_wire = encode_channel_data(0x4001, b"hello", true).unwrap();
    assert_eq!(ch_wire.len(), 12); // 4 header + 5 payload + 3 padding
    let (ch, payload) = decode_channel_data(&ch_wire).unwrap();
    assert_eq!(ch, 0x4001);
    assert_eq!(payload, b"hello");
    assert!(encode_channel_data(0x3FFF, b"bad", false).is_err());
}

#[test]
fn proxy_protocol_parser_v1_v2_and_malformed() {
    let (h1, n1) =
        parse_proxy_header_bytes(b"PROXY TCP4 192.0.2.7 127.0.0.1 54321 12341\r\npayload").unwrap();
    assert_eq!(h1.version, 1);
    assert_eq!(h1.source, "192.0.2.7:54321".parse::<SocketAddr>().unwrap());
    assert_eq!(
        &b"PROXY TCP4 192.0.2.7 127.0.0.1 54321 12341\r\npayload"[n1..],
        b"payload"
    );

    // Valid PROXY v2 TCP4 header + trailing payload.
    let mut v2 = Vec::new();
    v2.extend_from_slice(&[
        0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A,
    ]);
    v2.push(0x21); // v2 + PROXY
    v2.push(0x11); // AF_INET + STREAM
    v2.extend_from_slice(&12u16.to_be_bytes());
    v2.extend_from_slice(&[192, 0, 2, 7, 127, 0, 0, 1]);
    v2.extend_from_slice(&54321u16.to_be_bytes());
    v2.extend_from_slice(&12341u16.to_be_bytes());
    v2.extend_from_slice(b"after");
    let (h2, n2) = parse_proxy_header_bytes(&v2).unwrap();
    assert_eq!(h2.version, 2);
    assert_eq!(h2.source, "192.0.2.7:54321".parse::<SocketAddr>().unwrap());
    assert_eq!(&v2[n2..], b"after");

    // Rejected inputs: unknown, zero source, zero port, HTTP, v2 LOCAL command.
    for bad in [
        &b"GET / HTTP/1.1\r\n\r\n"[..],
        &b"PROXY UNKNOWN\r\n"[..],
        &b"PROXY TCP4 0.0.0.0 127.0.0.1 1234 12341\r\n"[..],
        &b"PROXY TCP4 192.0.2.7 127.0.0.1 0 12341\r\n"[..],
        &b"PROXY TCP4 224.0.0.1 127.0.0.1 1234 12341\r\n"[..],
    ] {
        assert!(parse_proxy_header_bytes(bad).is_err(), "accepted {bad:?}");
    }
    let mut v2_local = v2.clone();
    v2_local[12] = 0x20; // LOCAL command
    assert!(parse_proxy_header_bytes(&v2_local).is_err());
}

#[tokio::test]
async fn proxy_listener_preserves_address_payload_and_rejects_untrusted() {
    let raw = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy =
        ProxyListener::with_timeout(raw, &["127.0.0.1".to_owned()], Duration::from_millis(400))
            .unwrap();
    let addr = proxy.local_addr();

    // Slow/incomplete header does not block a valid concurrent client.
    let mut slow = TcpStream::connect(addr).await.unwrap();
    slow.write_all(b"PRO").await.unwrap();

    let mut good = TcpStream::connect(addr).await.unwrap();
    good.write_all(b"PROXY TCP4 192.0.2.8 127.0.0.1 44444 12341\r\npayload")
        .await
        .unwrap();

    let mut accepted = tokio::time::timeout(Duration::from_secs(1), proxy.accept())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        accepted.remote_addr(),
        "192.0.2.8:44444".parse::<SocketAddr>().unwrap()
    );
    let mut buf = [0u8; 7];
    accepted.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"payload");

    // Slow header is closed after timeout.
    let mut b = [0u8; 1];
    let slow_res = tokio::time::timeout(Duration::from_secs(2), slow.read(&mut b)).await;
    assert!(matches!(slow_res, Ok(Ok(0)) | Ok(Err(_))));

    proxy.close();
    assert!(proxy.accept().await.is_err());

    // Untrusted peer IP is dropped immediately.
    let raw2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy2 = ProxyListener::new(raw2, &["127.0.0.2".to_owned()]).unwrap();
    let mut untrusted = TcpStream::connect(proxy2.local_addr()).await.unwrap();
    let _ = untrusted
        .write_all(b"PROXY TCP4 192.0.2.8 127.0.0.1 44444 12341\r\n")
        .await;
    let res = tokio::time::timeout(Duration::from_secs(1), untrusted.read(&mut b)).await;
    assert!(matches!(res, Ok(Ok(0)) | Ok(Err(_))));
    proxy2.close();
}

#[tokio::test]
async fn limited_tcp_listener_enforces_pre_auth_deadline_and_per_source_quota() {
    let raw = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = raw.local_addr().unwrap();
    let limited = LimitedTcpListener::new(RawTcpListener::direct(raw).unwrap(), 32, None);
    limited.set_pre_auth_lifetime(Duration::from_millis(150));

    // Trickle bytes must NOT extend fixed pre-auth deadline.
    let mut client = TcpStream::connect(addr).await.unwrap();
    let mut accepted = limited.accept().await.unwrap();
    let reader = tokio::spawn(async move {
        let mut buf = [0u8; 1];
        while accepted.read_bounded(&mut buf).await.is_ok() {}
    });
    for _ in 0..30 {
        let _ = client.write_all(&[0u8]).await;
        if reader.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    tokio::time::timeout(Duration::from_secs(1), reader)
        .await
        .expect("trickle survived deadline")
        .unwrap();
    assert_eq!(limited.counts(), (0, 0));

    // Per-source pending quota = MAX_PENDING_PER_SOURCE (4).
    limited.set_pre_auth_lifetime(Duration::from_secs(10));
    let mut clients = Vec::new();
    let mut accepted_list = Vec::new();
    for _ in 0..MAX_PENDING_PER_SOURCE {
        clients.push(TcpStream::connect(addr).await.unwrap());
        accepted_list.push(limited.accept().await.unwrap());
    }
    let mut rejected = TcpStream::connect(addr).await.unwrap();
    let lim_bg = Arc::clone(&limited);
    let accept_task = tokio::spawn(async move { lim_bg.accept().await });
    let mut b = [0u8; 1];
    let rej_res = tokio::time::timeout(Duration::from_secs(1), rejected.read(&mut b)).await;
    assert!(matches!(rej_res, Ok(Ok(0)) | Ok(Err(_))));

    // Closing one admitted stream frees the source slot.
    accepted_list.remove(0).close();
    let _fresh = TcpStream::connect(addr).await.unwrap();
    let next = tokio::time::timeout(Duration::from_secs(1), accept_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(next);
    limited.close();
}

#[tokio::test]
async fn live_turn_udp_tcp_proxy_allocate_refresh_permission_channel_relay_and_revocation() {
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = peer.local_addr().unwrap();

    let counter = Arc::new(Counter::new());
    let mgr = Manager::new("test", 32, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "127.0.0.1".to_owned(),
        relay_min_port: 30000,
        relay_max_port: 39999,
        allowed_peers: vec![peer_addr.to_string()],
        allow_public_peers: false,
        max_allocations: 32,
        bytes_per_second: 1 << 20,
        realm: "test".to_owned(),
        tls_proxy_listen_addr: "127.0.0.1:0".to_owned(),
        tls_proxy_trusted_ips: vec!["127.0.0.1".to_owned()],
        ..TurnConfig::default()
    };

    let srv = listen(cfg, Arc::clone(&mgr), Some(Arc::clone(&counter)))
        .await
        .unwrap();
    let proxy_addr = srv.proxy_addr().expect("proxy listener enabled");

    for (mode, server_addr, proxy_prefix) in [
        ("udp", srv.udp_addr(), None),
        ("tcp", srv.tcp_addr(), None),
        (
            "proxy",
            proxy_addr,
            Some(&b"PROXY TCP4 192.0.2.55 127.0.0.1 51234 12341\r\n"[..]),
        ),
    ] {
        let sess_id = format!("sess-{mode}");
        mgr.register(&sess_id, "acct-1");
        mgr.authorize(&sess_id, true);
        let lease = mgr.issue(&sess_id).unwrap();

        let mut client = if mode == "udp" {
            TurnClient::connect_udp(server_addr, &lease.username, &lease.password, "test")
                .await
                .unwrap()
        } else {
            TurnClient::connect_tcp(
                server_addr,
                &lease.username,
                &lease.password,
                "test",
                proxy_prefix,
            )
            .await
            .unwrap()
        };

        let relayed = client.allocate().await.unwrap();
        assert!((30000..=39999).contains(&relayed.port()));

        // Refresh extends lifetime.
        let refreshed = client.refresh(300).await.unwrap();
        assert_eq!(refreshed, 300);

        // CreatePermission + Send/Data indication roundtrip.
        client.create_permission(peer_addr).await.unwrap();
        client
            .send_indication(peer_addr, b"outbound-ind")
            .await
            .unwrap();
        let mut pbuf = [0u8; 64];
        let (pn, from) = tokio::time::timeout(Duration::from_secs(1), peer.recv_from(&mut pbuf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&pbuf[..pn], b"outbound-ind");
        assert_eq!(from.port(), relayed.port());

        peer.send_to(b"inbound-ind", from).await.unwrap();
        let (from_peer, data) = client.recv_data(Duration::from_secs(1)).await.unwrap();
        assert_eq!(from_peer, Some(peer_addr));
        assert_eq!(data, b"inbound-ind");

        // ChannelBind + ChannelData roundtrip.
        client.channel_bind(0x4001, peer_addr).await.unwrap();
        client
            .send_channel_data(0x4001, b"outbound-ch")
            .await
            .unwrap();
        let (pn2, from2) = tokio::time::timeout(Duration::from_secs(1), peer.recv_from(&mut pbuf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&pbuf[..pn2], b"outbound-ch");

        peer.send_to(b"inbound-ch", from2).await.unwrap();
        let (ch_peer, ch_data) = client.recv_data(Duration::from_secs(1)).await.unwrap();
        assert_eq!(ch_peer, None);
        assert_eq!(ch_data, b"inbound-ch");

        // SSRF check: sending to unallowed loopback port is silently dropped.
        let forbidden_peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let forbidden_addr = forbidden_peer.local_addr().unwrap();
        client.create_permission(forbidden_addr).await.unwrap();
        client
            .send_indication(forbidden_addr, b"ssrf-blocked")
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(120),
                forbidden_peer.recv_from(&mut pbuf)
            )
            .await
            .is_err()
        );

        // Revocation stops forwarding immediately in both directions.
        mgr.revoke(&sess_id);
        let _ = client.send_channel_data(0x4001, b"after-revoke").await;
        assert!(
            tokio::time::timeout(Duration::from_millis(150), peer.recv_from(&mut pbuf))
                .await
                .is_err()
        );
        let _ = peer.send_to(b"inbound-after-revoke", from).await;
        assert!(client.recv_data(Duration::from_millis(150)).await.is_err());

        // Re-allocating with revoked credential fails.
        let mut retry =
            TurnClient::connect_udp(srv.udp_addr(), &lease.username, &lease.password, "test")
                .await
                .unwrap();
        assert!(retry.allocate().await.is_err());
    }

    let snap = counter.snapshot();
    assert!(snap.in_bytes > 0 && snap.out_bytes > 0);
    srv.close();
}

#[tokio::test]
async fn live_turn_local_pair_bypasses_nat_hairpin_and_enforces_expiry() {
    // Public documentation IP 203.0.113.77 is unroutable locally; both relays
    // must communicate via Manager's local_endpoints translation.
    let counter = Arc::new(Counter::new());
    let mgr = Manager::new("pair", 8, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "203.0.113.77".to_owned(),
        relay_min_port: 40000,
        relay_max_port: 49999,
        allowed_peers: Vec::new(),
        allow_public_peers: false,
        max_allocations: 8,
        bytes_per_second: 1 << 20,
        realm: "pair".to_owned(),
        ..TurnConfig::default()
    };
    let srv = listen(cfg, Arc::clone(&mgr), Some(Arc::clone(&counter)))
        .await
        .unwrap();

    mgr.register("a", "a");
    mgr.register("b", "b");
    mgr.authorize("a", true);
    mgr.authorize("b", true);
    let la = mgr.issue("a").unwrap();
    let lb = mgr.issue("b").unwrap();

    let mut ca = TurnClient::connect_udp(srv.udp_addr(), &la.username, &la.password, "pair")
        .await
        .unwrap();
    let mut cb = TurnClient::connect_udp(srv.udp_addr(), &lb.username, &lb.password, "pair")
        .await
        .unwrap();
    let ra = ca.allocate().await.unwrap();
    let rb = cb.allocate().await.unwrap();
    assert_eq!(ra.ip(), IpAddr::V4(Ipv4Addr::new(203, 0, 113, 77)));
    assert_eq!(rb.ip(), IpAddr::V4(Ipv4Addr::new(203, 0, 113, 77)));

    ca.create_permission(rb).await.unwrap();
    cb.create_permission(ra).await.unwrap();

    ca.send_indication(rb, b"hello-from-a").await.unwrap();
    let (from_a, data_a) = cb.recv_data(Duration::from_secs(1)).await.unwrap();
    assert_eq!(from_a, Some(ra));
    assert_eq!(data_a, b"hello-from-a");

    cb.send_indication(ra, b"hello-from-b").await.unwrap();
    let (from_b, data_b) = ca.recv_data(Duration::from_secs(1)).await.unwrap();
    assert_eq!(from_b, Some(rb));
    assert_eq!(data_b, b"hello-from-b");

    // Force grant b expiry without waiting for sweeper.
    mgr.set_grant_expires_for_test(&lb.username, SystemTime::now() - Duration::from_secs(1));
    cb.send_indication(ra, b"expired-packet").await.unwrap();
    assert!(ca.recv_data(Duration::from_millis(150)).await.is_err());

    mgr.sweep();
    srv.close();
}

fn append_raw_stun_attr(buf: &mut Vec<u8>, kind: u16, value: &[u8]) {
    buf.extend_from_slice(&kind.to_be_bytes());
    buf.extend_from_slice(&(value.len() as u16).to_be_bytes());
    buf.extend_from_slice(value);
    let pad = (4 - (value.len() % 4)) % 4;
    buf.extend(std::iter::repeat_n(0u8, pad));
    let new_body_len = (buf.len() - 20) as u16;
    buf[2..4].copy_from_slice(&new_body_len.to_be_bytes());
}

fn encode_test_xor_v4(ip: Ipv4Addr, port: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    out.push(0);
    out.push(0x01);
    let xport = port ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    out.extend_from_slice(&xport.to_be_bytes());
    let xip = u32::from(ip) ^ STUN_MAGIC_COOKIE;
    out.extend_from_slice(&xip.to_be_bytes());
    out
}

#[test]
fn critical_1_rejects_post_message_integrity_attributes_duplicates_and_bad_fingerprint() {
    let key = generate_auth_key("alice", "noxa", "pw");

    // 1. Valid signed CreatePermission + appended unauthenticated XOR-PEER-ADDRESS.
    let mut cp = StunMessage::new(METHOD_CREATE_PERMISSION_REQUEST, [3u8; 12]);
    cp.push_attr(
        ATTR_XOR_PEER_ADDRESS,
        encode_test_xor_v4(Ipv4Addr::new(198, 51, 100, 1), 5000),
    );
    cp.push_attr(ATTR_USERNAME, b"alice".to_vec());
    cp.push_attr(ATTR_REALM, b"noxa".to_vec());
    cp.push_attr(ATTR_NONCE, b"nonce".to_vec());
    let mut smuggled_cp = cp.encode_signed(Some(&key), false).unwrap();
    append_raw_stun_attr(
        &mut smuggled_cp,
        ATTR_XOR_PEER_ADDRESS,
        &encode_test_xor_v4(Ipv4Addr::new(198, 51, 100, 2), 6000),
    );
    assert!(!verify_message_integrity(&smuggled_cp, &key));
    assert!(StunMessage::decode(&smuggled_cp).is_err());

    // 2. Valid signed Refresh + appended unauthenticated LIFETIME = 0.
    let mut refresh = StunMessage::new(METHOD_REFRESH_REQUEST, [4u8; 12]);
    refresh.push_attr(ATTR_USERNAME, b"alice".to_vec());
    refresh.push_attr(ATTR_REALM, b"noxa".to_vec());
    refresh.push_attr(ATTR_NONCE, b"nonce".to_vec());
    let mut smuggled_refresh = refresh.encode_signed(Some(&key), false).unwrap();
    append_raw_stun_attr(&mut smuggled_refresh, ATTR_LIFETIME, &0u32.to_be_bytes());
    assert!(!verify_message_integrity(&smuggled_refresh, &key));
    assert!(StunMessage::decode(&smuggled_refresh).is_err());

    // 3. Duplicate MESSAGE-INTEGRITY rejected.
    let mut dup_mi = refresh.encode_signed(Some(&key), false).unwrap();
    append_raw_stun_attr(&mut dup_mi, ATTR_MESSAGE_INTEGRITY, &[0u8; 20]);
    assert!(!verify_message_integrity(&dup_mi, &key));
    assert!(StunMessage::decode(&dup_mi).is_err());

    // 4. Invalid FINGERPRINT CRC-32 rejected.
    let mut bad_fp = refresh.encode_signed(Some(&key), true).unwrap();
    let last = bad_fp.len() - 1;
    bad_fp[last] ^= 0xFF;
    assert!(!verify_message_integrity(&bad_fp, &key));
    assert!(StunMessage::decode(&bad_fp).is_err());

    // 5. Non-zero top 2 bits and bad magic cookie rejected by verify_message_integrity.
    let mut bad_top = refresh.encode_signed(Some(&key), false).unwrap();
    bad_top[0] |= 0x40;
    assert!(!verify_message_integrity(&bad_top, &key));
    let mut bad_cookie = refresh.encode_signed(Some(&key), false).unwrap();
    bad_cookie[4] ^= 0x01;
    assert!(!verify_message_integrity(&bad_cookie, &key));
}

#[test]
fn a_request_with_both_integrity_tags_is_accepted() {
    let key = generate_auth_key("alice", "noxa", "pw");
    let mut refresh = StunMessage::new(METHOD_REFRESH_REQUEST, [5u8; 12]);
    refresh.push_attr(ATTR_USERNAME, b"alice".to_vec());
    let mut both = refresh.encode_signed(Some(&key), false).unwrap();
    append_raw_stun_attr(&mut both, ATTR_MESSAGE_INTEGRITY_SHA256, &[7u8; 32]);
    assert!(verify_message_integrity(&both, &key));
    let decoded = StunMessage::decode(&both).unwrap();
    assert!(decoded.get_attr(ATTR_MESSAGE_INTEGRITY_SHA256).is_none());

    // Nothing else may follow, before or after it.
    append_raw_stun_attr(&mut both, ATTR_LIFETIME, &0u32.to_be_bytes());
    assert!(!verify_message_integrity(&both, &key));
    assert!(StunMessage::decode(&both).is_err());
}

#[tokio::test]
async fn critical_1_live_server_rejects_smuggled_post_mi_create_permission_and_refresh() {
    let allowed_peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let allowed_addr = allowed_peer.local_addr().unwrap();
    let smuggled_peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let smuggled_addr = smuggled_peer.local_addr().unwrap();

    let mgr = Manager::new("c1live", 8, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "127.0.0.1".to_owned(),
        relay_min_port: 34000,
        relay_max_port: 34999,
        allowed_peers: vec![allowed_addr.to_string(), smuggled_addr.to_string()],
        allow_public_peers: false,
        max_allocations: 8,
        bytes_per_second: 1 << 20,
        realm: "c1live".to_owned(),
        ..TurnConfig::default()
    };
    let srv = listen(cfg, Arc::clone(&mgr), None).await.unwrap();
    mgr.register("u", "a");
    mgr.authorize("u", true);
    let lease = mgr.issue("u").unwrap();
    let key = generate_auth_key(&lease.username, "c1live", &lease.password);

    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    // 1. Unauthenticated Allocate to obtain a valid server nonce.
    let mut req1 = StunMessage::new(METHOD_ALLOCATE_REQUEST, [10u8; 12]);
    req1.push_attr(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
    sock.send_to(&req1.encode().unwrap(), srv.udp_addr())
        .await
        .unwrap();
    let mut rbuf = [0u8; 2048];
    let (n1, _) = tokio::time::timeout(Duration::from_secs(1), sock.recv_from(&mut rbuf))
        .await
        .unwrap()
        .unwrap();
    let nonce = StunMessage::decode(&rbuf[..n1])
        .unwrap()
        .get_str(ATTR_NONCE)
        .unwrap()
        .to_owned();

    // 2. Authenticated Allocate.
    let mut req2 = StunMessage::new(METHOD_ALLOCATE_REQUEST, [11u8; 12]);
    req2.push_attr(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
    req2.push_attr(ATTR_USERNAME, lease.username.as_bytes().to_vec());
    req2.push_attr(ATTR_REALM, b"c1live".to_vec());
    req2.push_attr(ATTR_NONCE, nonce.as_bytes().to_vec());
    sock.send_to(
        &req2.encode_signed(Some(&key), false).unwrap(),
        srv.udp_addr(),
    )
    .await
    .unwrap();
    let (n2, _) = tokio::time::timeout(Duration::from_secs(1), sock.recv_from(&mut rbuf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(StunMessage::decode(&rbuf[..n2]).unwrap().msg_type, 0x0103);

    // 3. Smuggled CreatePermission: valid MI covers allowed_addr, then smuggled_addr appended after MI.
    let mut cp = StunMessage::new(METHOD_CREATE_PERMISSION_REQUEST, [12u8; 12]);
    cp.push_attr(
        ATTR_XOR_PEER_ADDRESS,
        encode_test_xor_v4(Ipv4Addr::LOCALHOST, allowed_addr.port()),
    );
    cp.push_attr(ATTR_USERNAME, lease.username.as_bytes().to_vec());
    cp.push_attr(ATTR_REALM, b"c1live".to_vec());
    cp.push_attr(ATTR_NONCE, nonce.as_bytes().to_vec());
    let mut smuggled_cp = cp.encode_signed(Some(&key), false).unwrap();
    append_raw_stun_attr(
        &mut smuggled_cp,
        ATTR_XOR_PEER_ADDRESS,
        &encode_test_xor_v4(Ipv4Addr::LOCALHOST, smuggled_addr.port()),
    );
    sock.send_to(&smuggled_cp, srv.udp_addr()).await.unwrap();
    // Server must drop/reject the malformed STUN packet (no success response).
    assert!(
        tokio::time::timeout(Duration::from_millis(120), sock.recv_from(&mut rbuf))
            .await
            .is_err()
    );

    // 4. Smuggled Refresh: valid MI covers no LIFETIME, then LIFETIME=0 appended after MI.
    let mut rf = StunMessage::new(METHOD_REFRESH_REQUEST, [13u8; 12]);
    rf.push_attr(ATTR_USERNAME, lease.username.as_bytes().to_vec());
    rf.push_attr(ATTR_REALM, b"c1live".to_vec());
    rf.push_attr(ATTR_NONCE, nonce.as_bytes().to_vec());
    let mut smuggled_rf = rf.encode_signed(Some(&key), false).unwrap();
    append_raw_stun_attr(&mut smuggled_rf, ATTR_LIFETIME, &0u32.to_be_bytes());
    sock.send_to(&smuggled_rf, srv.udp_addr()).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(120), sock.recv_from(&mut rbuf))
            .await
            .is_err()
    );

    // Allocation must still be alive (a legitimate Refresh succeeds).
    let mut valid_rf = StunMessage::new(METHOD_REFRESH_REQUEST, [14u8; 12]);
    valid_rf.push_attr(ATTR_LIFETIME, 120u32.to_be_bytes().to_vec());
    valid_rf.push_attr(ATTR_USERNAME, lease.username.as_bytes().to_vec());
    valid_rf.push_attr(ATTR_REALM, b"c1live".to_vec());
    valid_rf.push_attr(ATTR_NONCE, nonce.as_bytes().to_vec());
    sock.send_to(
        &valid_rf.encode_signed(Some(&key), false).unwrap(),
        srv.udp_addr(),
    )
    .await
    .unwrap();
    let (n3, _) = tokio::time::timeout(Duration::from_secs(1), sock.recv_from(&mut rbuf))
        .await
        .unwrap()
        .unwrap();
    let rf_resp = StunMessage::decode(&rbuf[..n3]).unwrap();
    assert_eq!(rf_resp.msg_type, 0x0104);
    assert_eq!(rf_resp.get_u32(ATTR_LIFETIME), Some(120));

    srv.close();
}

#[test]
fn high_2_and_low_2_proxy_rejects_ipv4_mapped_special_sources_and_bad_v2_tlvs() {
    for bad in [
        &b"PROXY TCP6 ::ffff:0.0.0.0 ::1 1234 12341\r\n"[..],
        &b"PROXY TCP6 ::ffff:224.0.0.1 ::1 1234 12341\r\n"[..],
        &b"PROXY TCP6 :: ::1 1234 12341\r\n"[..],
    ] {
        assert!(parse_proxy_header_bytes(bad).is_err(), "accepted {bad:?}");
    }

    // Valid PROXY v2 IPv4 with well-formed NOOP TLV (type=0x04, len=2, val=0x0000).
    let mut v2_tlv = Vec::new();
    v2_tlv.extend_from_slice(&[
        0x0D, 0x0A, 0x0D, 0x0A, 0x00, 0x0D, 0x0A, 0x51, 0x55, 0x49, 0x54, 0x0A,
    ]);
    v2_tlv.push(0x21);
    v2_tlv.push(0x11);
    v2_tlv.extend_from_slice(&17u16.to_be_bytes()); // 12 addr + 5 TLV
    v2_tlv.extend_from_slice(&[192, 0, 2, 7, 127, 0, 0, 1]);
    v2_tlv.extend_from_slice(&54321u16.to_be_bytes());
    v2_tlv.extend_from_slice(&12341u16.to_be_bytes());
    v2_tlv.extend_from_slice(&[0x04, 0x00, 0x02, 0xAA, 0xBB]);
    assert!(parse_proxy_header_bytes(&v2_tlv).is_ok());

    // Truncated trailing TLV header (only 2 trailing bytes).
    let mut v2_bad_hdr = v2_tlv[..28].to_vec();
    v2_bad_hdr[14..16].copy_from_slice(&14u16.to_be_bytes());
    v2_bad_hdr.extend_from_slice(&[0x04, 0x00]);
    assert!(parse_proxy_header_bytes(&v2_bad_hdr).is_err());

    // TLV declared length exceeds remaining payload.
    let mut v2_bad_len = v2_tlv[..28].to_vec();
    v2_bad_len[14..16].copy_from_slice(&16u16.to_be_bytes());
    v2_bad_len.extend_from_slice(&[0x04, 0x00, 0x05, 0xAA]);
    assert!(parse_proxy_header_bytes(&v2_bad_len).is_err());
}

#[test]
fn high_4_stun_encode_rejects_oversized_payload_without_u16_truncation() {
    let mut ind = StunMessage::new(METHOD_DATA_INDICATION, [7u8; 12]);
    ind.push_attr(
        ATTR_XOR_PEER_ADDRESS,
        encode_test_xor_v4(Ipv4Addr::LOCALHOST, 9000),
    );
    // 65520-byte DATA payload + 4-byte attr header + 12-byte XOR-PEER-ADDRESS = 65536 > u16::MAX.
    ind.push_attr(ATTR_DATA, vec![0x42u8; 65520]);
    assert!(ind.encode().is_err());

    // Single attribute > 65535 bytes also errors cleanly.
    let mut huge_attr = StunMessage::new(METHOD_DATA_INDICATION, [8u8; 12]);
    huge_attr.push_attr(ATTR_DATA, vec![0x42u8; 65536]);
    assert!(huge_attr.encode().is_err());
}

#[tokio::test]
async fn high_3_idle_expiry_reallocation_and_expired_refresh_rejection() {
    let mgr = Manager::new("exp", 1, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "127.0.0.1".to_owned(),
        relay_min_port: 35000,
        relay_max_port: 35999,
        allowed_peers: Vec::new(),
        allow_public_peers: false,
        max_allocations: 1,
        bytes_per_second: 1 << 20,
        realm: "exp".to_owned(),
        ..TurnConfig::default()
    };
    let srv = listen(cfg, Arc::clone(&mgr), None).await.unwrap();

    mgr.register("u1", "acct-1");
    mgr.authorize("u1", true);
    let lease = mgr.issue("u1").unwrap();

    let mut client =
        TurnClient::connect_udp(srv.udp_addr(), &lease.username, &lease.password, "exp")
            .await
            .unwrap();
    let _relayed1 = client.allocate_with_lifetime(Some(1)).await.unwrap();

    // Wait past the 1-second idle lifetime -> relay task must expire and free quota.
    tokio::time::sleep(Duration::from_millis(1250)).await;

    // Refresh on the expired allocation must be rejected (never resurrected).
    assert!(client.refresh(300).await.is_err());

    // Re-allocating from the SAME UDP client socket must succeed (max_allocations == 1 proves
    // the expired allocation's relay socket and quota slot were cleaned up).
    let relayed2 = client.allocate_with_lifetime(Some(60)).await.unwrap();
    assert!((35000..=35999).contains(&relayed2.port()));

    srv.close();
}

#[tokio::test]
async fn medium_1_invalid_tcp_framing_closes_connection() {
    let mgr = Manager::new("tcpf", 8, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "127.0.0.1".to_owned(),
        relay_min_port: 36000,
        relay_max_port: 36999,
        max_allocations: 8,
        bytes_per_second: 1 << 20,
        realm: "tcpf".to_owned(),
        ..TurnConfig::default()
    };
    let srv = listen(cfg, Arc::clone(&mgr), None).await.unwrap();

    // Case 1: top 2 bits = 0xC0 (neither STUN 0x00 nor ChannelData 0x40).
    let mut s1 = TcpStream::connect(srv.tcp_addr()).await.unwrap();
    s1.write_all(&[0xC0, 0x01, 0x00, 0x00]).await.unwrap();
    let mut b = [0u8; 1];
    let r1 = tokio::time::timeout(Duration::from_secs(1), s1.read(&mut b)).await;
    assert!(matches!(r1, Ok(Ok(0)) | Ok(Err(_))));

    // Case 2: STUN header with invalid magic cookie.
    let mut s2 = TcpStream::connect(srv.tcp_addr()).await.unwrap();
    let mut bad_cookie = [0u8; 20];
    bad_cookie[0..2].copy_from_slice(&METHOD_ALLOCATE_REQUEST.to_be_bytes());
    bad_cookie[4..8].copy_from_slice(&0xDEADBEEFu32.to_be_bytes());
    s2.write_all(&bad_cookie).await.unwrap();
    let r2 = tokio::time::timeout(Duration::from_secs(1), s2.read(&mut b)).await;
    assert!(matches!(r2, Ok(Ok(0)) | Ok(Err(_))));

    // Case 3: STUN header with unaligned length (len = 3).
    let mut s3 = TcpStream::connect(srv.tcp_addr()).await.unwrap();
    let mut bad_len = [0u8; 20];
    bad_len[0..2].copy_from_slice(&METHOD_ALLOCATE_REQUEST.to_be_bytes());
    bad_len[2..4].copy_from_slice(&3u16.to_be_bytes());
    bad_len[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    s3.write_all(&bad_len).await.unwrap();
    let r3 = tokio::time::timeout(Duration::from_secs(1), s3.read(&mut b)).await;
    assert!(matches!(r3, Ok(Ok(0)) | Ok(Err(_))));

    srv.close();
}

#[tokio::test]
async fn medium_2_stale_and_tampered_nonce_returns_438() {
    let mgr = Manager::new("n438", 8, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "127.0.0.1".to_owned(),
        relay_min_port: 37000,
        relay_max_port: 37999,
        max_allocations: 8,
        bytes_per_second: 1 << 20,
        realm: "n438".to_owned(),
        ..TurnConfig::default()
    };
    let srv = listen(cfg, Arc::clone(&mgr), None).await.unwrap();
    mgr.register("u", "a");
    mgr.authorize("u", true);
    let lease = mgr.issue("u").unwrap();
    let key = generate_auth_key(&lease.username, "n438", &lease.password);

    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut req = StunMessage::new(METHOD_ALLOCATE_REQUEST, [5u8; 12]);
    req.push_attr(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
    req.push_attr(ATTR_USERNAME, lease.username.as_bytes().to_vec());
    req.push_attr(ATTR_REALM, b"n438".to_vec());
    req.push_attr(ATTR_NONCE, b"tampered-forged-nonce".to_vec());
    let wire = req.encode_signed(Some(&key), false).unwrap();
    sock.send_to(&wire, srv.udp_addr()).await.unwrap();

    let mut rbuf = [0u8; 1024];
    let (n, _) = tokio::time::timeout(Duration::from_secs(1), sock.recv_from(&mut rbuf))
        .await
        .unwrap()
        .unwrap();
    let resp = StunMessage::decode(&rbuf[..n]).unwrap();
    assert_eq!(resp.get_error_code().map(|(c, _)| c), Some(438));
    assert!(resp.get_str(ATTR_NONCE).is_some_and(|n| n.len() == 48));

    srv.close();
}

#[test]
fn medium_3_manager_high_water_clock_prevents_backwards_jump_resurrection() {
    let clock = Arc::new(Mutex::new(UNIX_EPOCH + Duration::from_secs(1_750_000_000)));
    let clock_fn = Arc::clone(&clock);
    let m = Manager::with_clock(
        "clk",
        8,
        1 << 20,
        Arc::new(move || *clock_fn.lock().unwrap()),
    );
    m.register("s1", "a1");
    m.authorize("s1", true);
    let lease = m.issue("s1").unwrap();
    assert!(m.authenticate(&lease.username, "clk").is_some());

    // Advance past authorization lease -> expires.
    *clock.lock().unwrap() += AUTHORIZATION_LEASE + Duration::from_secs(1);
    assert!(m.authenticate(&lease.username, "clk").is_none());

    // Step wall clock backwards by 1 hour -> high-water clamp keeps it expired.
    *clock.lock().unwrap() -= Duration::from_secs(3600);
    assert!(m.authenticate(&lease.username, "clk").is_none());
    m.close();
}

#[tokio::test]
async fn medium_4_reservation_guard_releases_quota_on_error_and_cancellation() {
    let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let busy_port = occupied.local_addr().unwrap().port();
    let free_port = if busy_port < 65000 {
        busy_port + 1
    } else {
        busy_port - 1
    };

    let mgr = Manager::new("resv", 1, 1 << 20);
    mgr.register("s1", "a1");
    mgr.authorize("s1", true);
    let lease = mgr.issue("s1").unwrap();
    let generator = Generator {
        traffic: None,
        manager: Arc::clone(&mgr),
        port_range: PortRangeConfig {
            relay_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            bind_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            min_port: busy_port.min(free_port),
            max_port: busy_port.max(free_port),
        },
        allowed_peer: destination_policy(&[], false, &[]),
    };

    // Binding the already-occupied port fails -> ReservationGuard releases the single quota slot.
    assert!(
        generator
            .allocate_udp(&lease.username, "resv", busy_port)
            .await
            .is_err()
    );

    // Creating and immediately dropping an allocation future must not leak quota either.
    let dropped_fut = generator.allocate_udp(&lease.username, "resv", free_port);
    drop(dropped_fut);

    // Quota slot (max_allocations = 1) must still be available.
    let (sock, _) = generator
        .allocate_udp(&lease.username, "resv", 0)
        .await
        .unwrap();
    sock.close();
    mgr.close();
}

#[tokio::test]
async fn medium_7_permissions_capped_at_1024_and_ipv4_mapped_peer_normalized() {
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = peer.local_addr().unwrap();

    let mgr = Manager::new("cap", 8, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "127.0.0.1".to_owned(),
        relay_min_port: 38000,
        relay_max_port: 38999,
        allowed_peers: vec![peer_addr.to_string()],
        allow_public_peers: false,
        max_allocations: 8,
        bytes_per_second: 1 << 20,
        realm: "cap".to_owned(),
        ..TurnConfig::default()
    };
    let srv = listen(cfg, Arc::clone(&mgr), None).await.unwrap();
    mgr.register("u", "a");
    mgr.authorize("u", true);
    let lease = mgr.issue("u").unwrap();

    let mut client =
        TurnClient::connect_udp(srv.udp_addr(), &lease.username, &lease.password, "cap")
            .await
            .unwrap();
    let _relayed = client.allocate().await.unwrap();

    // Install permission using IPv4-mapped IPv6 form [::ffff:127.0.0.1]:port,
    // then send indication using canonical IPv4 127.0.0.1:port -> must match!
    let mapped_peer = SocketAddr::new(
        IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
        peer_addr.port(),
    );
    client.create_permission(mapped_peer).await.unwrap();
    client
        .send_indication(peer_addr, b"mapped-ok")
        .await
        .unwrap();
    let mut pbuf = [0u8; 32];
    let (pn, _) = tokio::time::timeout(Duration::from_secs(1), peer.recv_from(&mut pbuf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&pbuf[..pn], b"mapped-ok");

    // Fill remaining 1023 distinct permission IPs (total = 1024).
    for i in 1u32..1024 {
        let ip = Ipv4Addr::new(198, 51, ((i >> 8) & 0xFF) as u8, (i & 0xFF) as u8);
        client
            .create_permission(SocketAddr::new(IpAddr::V4(ip), 4000))
            .await
            .unwrap();
    }

    // Refreshing an existing IP still succeeds.
    client.create_permission(peer_addr).await.unwrap();

    // 1025th distinct IP must be rejected with 508 Insufficient Capacity.
    let overflow_ip = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 99)), 4000);
    assert!(client.create_permission(overflow_ip).await.is_err());

    srv.close();
}

#[tokio::test]
async fn low_3_invalid_tls_proxy_addr_fails_before_binding_sockets() {
    let mgr = Manager::new("badp", 4, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "127.0.0.1".to_owned(),
        relay_min_port: 39000,
        relay_max_port: 39010,
        max_allocations: 4,
        bytes_per_second: 1 << 20,
        realm: "badp".to_owned(),
        tls_proxy_listen_addr: "not-an-address".to_owned(),
        ..TurnConfig::default()
    };
    assert!(listen(cfg, mgr, None).await.is_err());
}

#[tokio::test]
async fn close_releases_direct_tcp_port_while_handle_retained() {
    // 1. Direct LimitedTcpListener frees the OS port synchronously on close().
    let raw = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let raw_addr = raw.local_addr().unwrap();
    let limited = LimitedTcpListener::new(RawTcpListener::direct(raw).unwrap(), 16, None);
    limited.close();
    let rebound_limited = TcpListener::bind(raw_addr)
        .await
        .expect("LimitedTcpListener::close must release TCP port while retained");
    drop(rebound_limited);
    drop(limited);

    // 2. TurnServerHandle::close releases the TCP port while TurnServerHandle stays in scope.
    let mgr = Manager::new("rebind", 4, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "127.0.0.1".to_owned(),
        relay_min_port: 39100,
        relay_max_port: 39120,
        max_allocations: 4,
        bytes_per_second: 1 << 20,
        realm: "rebind".to_owned(),
        ..TurnConfig::default()
    };
    let srv = listen(cfg, mgr, None).await.unwrap();
    let tcp_addr = srv.tcp_addr();

    srv.close();
    // Let the aborted accept task drop its temporary Arc<TcpListener> on the runtime.
    let mut rebound = None;
    for _ in 0..20 {
        match TcpListener::bind(tcp_addr).await {
            Ok(l) => {
                rebound = Some(l);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
    assert!(
        rebound.is_some(),
        "TurnServerHandle::close left TCP port {tcp_addr} bound while handle was retained"
    );
    drop(rebound);
    // Keep srv alive until after rebind succeeded.
    drop(srv);
}

#[tokio::test]
async fn udp_allocate_retransmission_is_idempotent_while_new_tx_returns_437() {
    let mgr = Manager::new("idem", 1, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "127.0.0.1".to_owned(),
        relay_min_port: 39200,
        relay_max_port: 39220,
        max_allocations: 1,
        bytes_per_second: 1 << 20,
        realm: "idem".to_owned(),
        ..TurnConfig::default()
    };
    let srv = listen(cfg, Arc::clone(&mgr), None).await.unwrap();
    mgr.register("u", "a");
    mgr.authorize("u", true);
    let lease = mgr.issue("u").unwrap();
    let key = generate_auth_key(&lease.username, "idem", &lease.password);

    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut rbuf = [0u8; 2048];

    // 1. Obtain nonce via unauthenticated Allocate.
    let mut req1 = StunMessage::new(METHOD_ALLOCATE_REQUEST, [21u8; 12]);
    req1.push_attr(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
    sock.send_to(&req1.encode().unwrap(), srv.udp_addr())
        .await
        .unwrap();
    let (n1, _) = tokio::time::timeout(Duration::from_secs(1), sock.recv_from(&mut rbuf))
        .await
        .unwrap()
        .unwrap();
    let nonce = StunMessage::decode(&rbuf[..n1])
        .unwrap()
        .get_str(ATTR_NONCE)
        .unwrap()
        .to_owned();

    // 2. First authenticated Allocate with tx_id = [22; 12].
    let create_tx = [22u8; 12];
    let mut alloc_req = StunMessage::new(METHOD_ALLOCATE_REQUEST, create_tx);
    alloc_req.push_attr(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
    alloc_req.push_attr(ATTR_LIFETIME, 300u32.to_be_bytes().to_vec());
    alloc_req.push_attr(ATTR_USERNAME, lease.username.as_bytes().to_vec());
    alloc_req.push_attr(ATTR_REALM, b"idem".to_vec());
    alloc_req.push_attr(ATTR_NONCE, nonce.as_bytes().to_vec());
    let wire = alloc_req.encode_signed(Some(&key), false).unwrap();
    sock.send_to(&wire, srv.udp_addr()).await.unwrap();

    let (n2, _) = tokio::time::timeout(Duration::from_secs(1), sock.recv_from(&mut rbuf))
        .await
        .unwrap()
        .unwrap();
    assert!(verify_message_integrity(&rbuf[..n2], &key));
    let resp1 = StunMessage::decode(&rbuf[..n2]).unwrap();
    assert_eq!(resp1.msg_type, METHOD_ALLOCATE_SUCCESS);
    let relayed1 = resp1.get_xor_addr(ATTR_XOR_RELAYED_ADDRESS).unwrap();

    // 3. Exact UDP retransmission (same tx_id) must succeed with the exact same relayed addr.
    sock.send_to(&wire, srv.udp_addr()).await.unwrap();
    let (n3, _) = tokio::time::timeout(Duration::from_secs(1), sock.recv_from(&mut rbuf))
        .await
        .unwrap()
        .unwrap();
    assert!(verify_message_integrity(&rbuf[..n3], &key));
    let resp2 = StunMessage::decode(&rbuf[..n3]).unwrap();
    assert_eq!(resp2.msg_type, METHOD_ALLOCATE_SUCCESS);
    assert_eq!(resp2.tx_id, create_tx);
    assert_eq!(resp2.get_xor_addr(ATTR_XOR_RELAYED_ADDRESS), Some(relayed1));
    assert!(
        resp2
            .get_u32(ATTR_LIFETIME)
            .is_some_and(|lt| lt > 0 && lt <= 300)
    );

    // 4. Different tx_id on the same 5-tuple must still fail with 437 Allocation Mismatch.
    let mut dup_req = StunMessage::new(METHOD_ALLOCATE_REQUEST, [23u8; 12]);
    dup_req.push_attr(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
    dup_req.push_attr(ATTR_USERNAME, lease.username.as_bytes().to_vec());
    dup_req.push_attr(ATTR_REALM, b"idem".to_vec());
    dup_req.push_attr(ATTR_NONCE, nonce.as_bytes().to_vec());
    sock.send_to(
        &dup_req.encode_signed(Some(&key), false).unwrap(),
        srv.udp_addr(),
    )
    .await
    .unwrap();
    let (n4, _) = tokio::time::timeout(Duration::from_secs(1), sock.recv_from(&mut rbuf))
        .await
        .unwrap()
        .unwrap();
    let resp3 = StunMessage::decode(&rbuf[..n4]).unwrap();
    assert_eq!(resp3.msg_type, METHOD_ALLOCATE_ERROR);
    assert_eq!(resp3.get_error_code().map(|(c, _)| c), Some(437));

    srv.close();
}

fn test_error_code_attr(code: u16, reason: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + reason.len());
    out.extend_from_slice(&[0, 0, (code / 100) as u8, (code % 100) as u8]);
    out.extend_from_slice(reason.as_bytes());
    out
}

#[tokio::test]
async fn turn_client_rejects_unsigned_and_forged_allocate_success() {
    for tamper_mode in ["unsigned", "wrong_key"] {
        let fake_server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = fake_server.local_addr().unwrap();
        let wrong_key = generate_auth_key("alice", "realm", "wrong-password");

        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            // Step 1: respond to initial Allocate with 401 + NONCE.
            let (n1, client_addr) = fake_server.recv_from(&mut buf).await.unwrap();
            let req1 = StunMessage::decode(&buf[..n1]).unwrap();
            let mut challenge = StunMessage::new(METHOD_ALLOCATE_ERROR, req1.tx_id);
            challenge.push_attr(ATTR_ERROR_CODE, test_error_code_attr(401, "Unauthorized"));
            challenge.push_attr(ATTR_REALM, b"realm".to_vec());
            challenge.push_attr(ATTR_NONCE, b"nonce-1".to_vec());
            fake_server
                .send_to(&challenge.encode().unwrap(), client_addr)
                .await
                .unwrap();

            // Step 2: respond to authenticated Allocate with unsigned or wrong-MAC Success.
            let (n2, client_addr) = fake_server.recv_from(&mut buf).await.unwrap();
            let req2 = StunMessage::decode(&buf[..n2]).unwrap();
            let mut forged = StunMessage::new(METHOD_ALLOCATE_SUCCESS, req2.tx_id);
            forged.push_attr(
                ATTR_XOR_RELAYED_ADDRESS,
                encode_test_xor_v4(Ipv4Addr::LOCALHOST, 40000),
            );
            forged.push_attr(ATTR_LIFETIME, 600u32.to_be_bytes().to_vec());
            forged.push_attr(
                ATTR_XOR_MAPPED_ADDRESS,
                encode_test_xor_v4(Ipv4Addr::LOCALHOST, client_addr.port()),
            );
            let wire = if tamper_mode == "unsigned" {
                forged.encode().unwrap()
            } else {
                forged.encode_signed(Some(&wrong_key), false).unwrap()
            };
            fake_server.send_to(&wire, client_addr).await.unwrap();
        });

        let mut client = TurnClient::connect_udp(server_addr, "alice", "secret", "realm")
            .await
            .unwrap();
        let res = client.allocate().await;
        assert!(
            matches!(res, Err(Error::Denied)),
            "expected forged ({tamper_mode}) Allocate success to be rejected, got {res:?}"
        );
        server_task.await.unwrap();
    }
}

#[tokio::test]
async fn turn_client_retries_refresh_permission_and_channel_bind_on_438_stale_nonce() {
    let fake_server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = fake_server.local_addr().unwrap();
    let key = generate_auth_key("alice", "realm", "secret");

    let server_task = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut current_nonce = "nonce-0".to_owned();

        // 1. Initial unauthenticated Allocate -> 401.
        let (n, caddr) = fake_server.recv_from(&mut buf).await.unwrap();
        let req = StunMessage::decode(&buf[..n]).unwrap();
        assert_eq!(req.msg_type, METHOD_ALLOCATE_REQUEST);
        let mut chal = StunMessage::new(METHOD_ALLOCATE_ERROR, req.tx_id);
        chal.push_attr(ATTR_ERROR_CODE, test_error_code_attr(401, "Unauthorized"));
        chal.push_attr(ATTR_REALM, b"realm".to_vec());
        chal.push_attr(ATTR_NONCE, current_nonce.as_bytes().to_vec());
        fake_server
            .send_to(&chal.encode().unwrap(), caddr)
            .await
            .unwrap();

        // 2. Authenticated Allocate -> signed Success.
        let (n, caddr) = fake_server.recv_from(&mut buf).await.unwrap();
        assert!(verify_message_integrity(&buf[..n], &key));
        let req = StunMessage::decode(&buf[..n]).unwrap();
        assert_eq!(req.get_str(ATTR_NONCE), Some(current_nonce.as_str()));
        let mut ok = StunMessage::new(METHOD_ALLOCATE_SUCCESS, req.tx_id);
        ok.push_attr(
            ATTR_XOR_RELAYED_ADDRESS,
            encode_test_xor_v4(Ipv4Addr::LOCALHOST, 41234),
        );
        ok.push_attr(ATTR_LIFETIME, 600u32.to_be_bytes().to_vec());
        fake_server
            .send_to(&ok.encode_signed(Some(&key), false).unwrap(), caddr)
            .await
            .unwrap();

        // 3. For each of Refresh, CreatePermission, ChannelBind:
        //    First attempt returns 438 Stale Nonce with rotated nonce;
        //    Second attempt MUST have a fresh tx_id, the new nonce, and valid MI.
        for (idx, (req_m, err_m, ok_m)) in [
            (
                METHOD_REFRESH_REQUEST,
                METHOD_REFRESH_ERROR,
                METHOD_REFRESH_SUCCESS,
            ),
            (
                METHOD_CREATE_PERMISSION_REQUEST,
                METHOD_CREATE_PERMISSION_ERROR,
                METHOD_CREATE_PERMISSION_SUCCESS,
            ),
            (
                METHOD_CHANNEL_BIND_REQUEST,
                METHOD_CHANNEL_BIND_ERROR,
                METHOD_CHANNEL_BIND_SUCCESS,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let (n1, caddr) = fake_server.recv_from(&mut buf).await.unwrap();
            assert!(verify_message_integrity(&buf[..n1], &key));
            let r1 = StunMessage::decode(&buf[..n1]).unwrap();
            assert_eq!(r1.msg_type, req_m);
            assert_eq!(r1.get_str(ATTR_NONCE), Some(current_nonce.as_str()));

            current_nonce = format!("nonce-rotated-{}", idx + 1);
            let mut stale = StunMessage::new(err_m, r1.tx_id);
            stale.push_attr(ATTR_ERROR_CODE, test_error_code_attr(438, "Stale Nonce"));
            stale.push_attr(ATTR_REALM, b"realm".to_vec());
            stale.push_attr(ATTR_NONCE, current_nonce.as_bytes().to_vec());
            fake_server
                .send_to(&stale.encode().unwrap(), caddr)
                .await
                .unwrap();

            let (n2, caddr) = fake_server.recv_from(&mut buf).await.unwrap();
            assert!(verify_message_integrity(&buf[..n2], &key));
            let r2 = StunMessage::decode(&buf[..n2]).unwrap();
            assert_eq!(r2.msg_type, req_m);
            assert_ne!(r2.tx_id, r1.tx_id, "438 retry must use a fresh tx_id");
            assert_eq!(r2.get_str(ATTR_NONCE), Some(current_nonce.as_str()));

            let mut resp = StunMessage::new(ok_m, r2.tx_id);
            if ok_m == METHOD_REFRESH_SUCCESS {
                resp.push_attr(ATTR_LIFETIME, 300u32.to_be_bytes().to_vec());
            }
            fake_server
                .send_to(&resp.encode_signed(Some(&key), false).unwrap(), caddr)
                .await
                .unwrap();
        }
    });

    let mut client = TurnClient::connect_udp(server_addr, "alice", "secret", "realm")
        .await
        .unwrap();
    let relayed = client.allocate().await.unwrap();
    assert_eq!(relayed.port(), 41234);

    assert_eq!(client.refresh(300).await.unwrap(), 300);
    let peer: SocketAddr = "198.51.100.42:5555".parse().unwrap();
    client.create_permission(peer).await.unwrap();
    client.channel_bind(0x4001, peer).await.unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn turn_client_buffers_relayed_data_and_channel_data_received_during_refresh() {
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = peer.local_addr().unwrap();

    let mgr = Manager::new("interleave", 8, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "127.0.0.1".to_owned(),
        relay_min_port: 39300,
        relay_max_port: 39320,
        allowed_peers: vec![peer_addr.to_string()],
        allow_public_peers: false,
        max_allocations: 8,
        bytes_per_second: 1 << 20,
        realm: "interleave".to_owned(),
        ..TurnConfig::default()
    };
    let srv = listen(cfg, Arc::clone(&mgr), None).await.unwrap();
    mgr.register("u", "a");
    mgr.authorize("u", true);
    let lease = mgr.issue("u").unwrap();

    let mut client = TurnClient::connect_udp(
        srv.udp_addr(),
        &lease.username,
        &lease.password,
        "interleave",
    )
    .await
    .unwrap();
    let relayed = client.allocate().await.unwrap();
    client.create_permission(peer_addr).await.unwrap();

    // 1. Peer sends Data indication payload BEFORE client calls refresh().
    peer.send_to(b"queued-data-indication", relayed)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // refresh() must buffer the Data indication and return Refresh success.
    assert_eq!(client.refresh(240).await.unwrap(), 240);
    let (from_peer, data) = client.recv_data(Duration::from_secs(1)).await.unwrap();
    assert_eq!(from_peer, Some(peer_addr));
    assert_eq!(data, b"queued-data-indication");

    // 2. Bind channel and send ChannelData payload BEFORE client calls refresh().
    client.channel_bind(0x4005, peer_addr).await.unwrap();
    peer.send_to(b"queued-channel-data", relayed).await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;

    assert_eq!(client.refresh(180).await.unwrap(), 180);
    let (ch_peer, ch_data) = client.recv_data(Duration::from_secs(1)).await.unwrap();
    assert_eq!(ch_peer, None);
    assert_eq!(ch_data, b"queued-channel-data");

    srv.close();
}

/// On Windows the relay sees a vanished client as an error of its own socket.
#[tokio::test]
async fn a_vanished_client_does_not_end_the_udp_relay() {
    let mgr = Manager::new("gone", 8, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "127.0.0.1".to_owned(),
        relay_min_port: 40000,
        relay_max_port: 49999,
        max_allocations: 8,
        bytes_per_second: 1 << 20,
        realm: "gone".to_owned(),
        ..TurnConfig::default()
    };
    let srv = listen(cfg, Arc::clone(&mgr), None).await.unwrap();
    let mut relayed = Vec::new();
    let mut clients = Vec::new();
    for name in ["a", "b", "c"] {
        mgr.register(name, name);
        mgr.authorize(name, true);
        let lease = mgr.issue(name).unwrap();
        let mut client =
            TurnClient::connect_udp(srv.udp_addr(), &lease.username, &lease.password, "gone")
                .await
                .unwrap();
        relayed.push(client.allocate().await.unwrap());
        clients.push(client);
    }
    for (i, client) in clients.iter_mut().enumerate() {
        for (_, to) in relayed.iter().enumerate().filter(|(j, _)| *j != i) {
            client.create_permission(*to).await.unwrap();
        }
    }
    // c is gone, and what is still sent to it bounces.
    clients.pop();
    for _ in 0..3 {
        clients[0]
            .send_indication(relayed[2], b"bounce")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    clients[0]
        .send_indication(relayed[1], b"still here")
        .await
        .unwrap();
    let (from, data) = clients[1].recv_data(Duration::from_secs(2)).await.unwrap();
    assert_eq!((from, &data[..]), (Some(relayed[0]), &b"still here"[..]));
    srv.close();
}

#[tokio::test]
async fn an_allocation_the_server_cannot_give_is_refused_with_the_reason() {
    let mgr = Manager::new("why", 8, 1 << 20);
    let cfg = TurnConfig {
        managed: true,
        listen_addr: "127.0.0.1:0".to_owned(),
        public_ip: "127.0.0.1".to_owned(),
        relay_min_port: 38000,
        relay_max_port: 38999,
        max_allocations: 8,
        bytes_per_second: 1 << 20,
        realm: "why".to_owned(),
        ..TurnConfig::default()
    };
    let srv = listen(cfg, Arc::clone(&mgr), None).await.unwrap();
    mgr.register("u", "a");
    mgr.authorize("u", true);
    let lease = mgr.issue("u").unwrap();
    let key = generate_auth_key(&lease.username, "why", &lease.password);
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let ask = async |tx: u8, nonce: &str, extra: &[(u16, Vec<u8>)]| {
        let mut req = StunMessage::new(METHOD_ALLOCATE_REQUEST, [tx; 12]);
        req.push_attr(ATTR_REQUESTED_TRANSPORT, vec![17, 0, 0, 0]);
        for (kind, value) in extra {
            req.push_attr(*kind, value.clone());
        }
        req.push_attr(ATTR_USERNAME, lease.username.as_bytes().to_vec());
        req.push_attr(ATTR_REALM, b"why".to_vec());
        req.push_attr(ATTR_NONCE, nonce.as_bytes().to_vec());
        let wire = req.encode_signed(Some(&key), false).unwrap();
        sock.send_to(&wire, srv.udp_addr()).await.unwrap();
        let mut buf = [0u8; 1024];
        let read = tokio::time::timeout(Duration::from_secs(1), sock.recv_from(&mut buf));
        let (n, _) = read.await.unwrap().unwrap();
        StunMessage::decode(&buf[..n]).unwrap()
    };
    let code = |resp: &StunMessage| resp.get_error_code().map(|(code, _)| code);

    let nonce = ask(1, "", &[])
        .await
        .get_str(ATTR_NONCE)
        .unwrap()
        .to_owned();
    // DONT-FRAGMENT is not offered, 0x7ff0 does not exist, 0x8000 is optional.
    let unknown = [
        (0x001A, vec![]),
        (0x7FF0, vec![1, 2, 3, 4]),
        (0x8000, vec![2, 0, 0, 0]),
    ];
    let resp = ask(2, &nonce, &unknown).await;
    assert_eq!(code(&resp), Some(420));
    assert_eq!(
        resp.get_attr(ATTR_UNKNOWN_ATTRIBUTES),
        Some(&[0x00, 0x1A, 0x7F, 0xF0][..])
    );
    let family = |f: u8| [(ATTR_REQUESTED_ADDRESS_FAMILY, vec![f, 0, 0, 0])];
    assert_eq!(code(&ask(3, &nonce, &family(2)).await), Some(440));
    let resp = ask(4, &nonce, &family(1)).await;
    assert_eq!(resp.msg_type, METHOD_ALLOCATE_SUCCESS);
    srv.close();
}
