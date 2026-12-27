use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_config::TurnConfig;
use noxa_traffic::Counter;
use noxa_turn::{
    ATTR_NONCE, ATTR_REALM, ATTR_USERNAME, AUTHORIZATION_LEASE, CREDENTIAL_LIFETIME, Error,
    LimitedTcpListener, MAX_PENDING_PER_SOURCE, METHOD_ALLOCATE_REQUEST, Manager, ProxyListener,
    RawTcpListener, StunMessage, TurnClient, credentials, decode_channel_data, destination_policy,
    encode_channel_data, generate_auth_key, listen, parse_proxy_header_bytes, verify_credentials,
    verify_message_integrity,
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
    let wire = msg.encode_signed(Some(&key), true);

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
    let limited = LimitedTcpListener::new(RawTcpListener::Direct(raw), 32, None);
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
