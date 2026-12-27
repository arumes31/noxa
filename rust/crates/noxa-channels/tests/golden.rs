use std::sync::Arc;

use noxa_authorization::{Error as AuthError, RolePolicy};
use noxa_channels::{
    CHANNEL_TYPE_PERMANENT, CHANNEL_TYPE_SEMI_PERMANENT, CHANNEL_TYPE_TEMPORARY, ChannelManager,
    DEFAULT_CLEANUP_DELAY, DeleteResult, Error, parse_channel_type,
};
use noxa_state::{Channel, Client, Manager as StateManager};

#[test]
fn golden() {
    let text = include_str!("../../../golden/channels/golden.txt");

    let sm = Arc::new(StateManager::new());
    let mgr = ChannelManager::new(None, Arc::clone(&sm));
    sm.add_channel(Channel {
        channel_id: 1,
        name: "Lobby".into(),
        channel_type: i64::from(CHANNEL_TYPE_PERMANENT),
        system_kind: "home".into(),
        ..Channel::default()
    });
    sm.add_channel(Channel {
        channel_id: 2,
        parent_id: 1,
        name: "Public1".into(),
        channel_type: i64::from(CHANNEL_TYPE_PERMANENT),
        max_clients: 1,
        system_kind: "public".into(),
        ..Channel::default()
    });
    sm.add_channel(Channel {
        channel_id: 3,
        name: "Notes".into(),
        channel_type: i64::from(CHANNEL_TYPE_PERMANENT),
        text_only: true,
        ..Channel::default()
    });
    sm.add_channel(Channel {
        channel_id: 4,
        name: "Temp".into(),
        channel_type: i64::from(CHANNEL_TYPE_TEMPORARY),
        ..Channel::default()
    });
    sm.add_client(Client {
        client_id: "c1".into(),
        ..Client::default()
    });
    sm.add_client(Client {
        client_id: "c2".into(),
        ..Client::default()
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let mut count = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "const" => match fields[1] {
                "ChannelTypeTemporary" => {
                    format!("const\tChannelTypeTemporary\t{CHANNEL_TYPE_TEMPORARY}")
                }
                "ChannelTypeSemiPermanent" => {
                    format!("const\tChannelTypeSemiPermanent\t{CHANNEL_TYPE_SEMI_PERMANENT}")
                }
                "ChannelTypePermanent" => {
                    format!("const\tChannelTypePermanent\t{CHANNEL_TYPE_PERMANENT}")
                }
                "DefaultCleanupDelaySecs" => format!(
                    "const\tDefaultCleanupDelaySecs\t{}",
                    DEFAULT_CLEANUP_DELAY.as_secs()
                ),
                other => panic!("line {}: unknown const {other}", idx + 1),
            },
            "sentinel" => match fields[1] {
                "ErrChannelNotFound" => {
                    format!("sentinel\tErrChannelNotFound\t{}", Error::ChannelNotFound)
                }
                "ErrInvalidSpec" => {
                    format!("sentinel\tErrInvalidSpec\t{}", Error::InvalidSpec(None))
                }
                other => panic!("line {}: unknown sentinel {other}", idx + 1),
            },
            "parse_type" => {
                let v: i64 = fields[1].parse().unwrap();
                match parse_channel_type(v) {
                    Ok(t) => format!("parse_type\t{v}\tok\t{}", t.as_i64()),
                    Err(e) => format!("parse_type\t{v}\terr\t{e}"),
                }
            }
            "move" => match fields[1] {
                "missing_client" => {
                    let e = rt
                        .block_on(mgr.move_client_within_capacity("missing", 2, None))
                        .unwrap_err();
                    format!("move\tmissing_client\t{e}")
                }
                "missing_channel" => {
                    let e = rt
                        .block_on(mgr.move_client_within_capacity("c1", 999, None))
                        .unwrap_err();
                    format!("move\tmissing_channel\t{e}")
                }
                "home_channel" => {
                    let e = rt
                        .block_on(mgr.move_client_within_capacity("c1", 1, None))
                        .unwrap_err();
                    format!("move\thome_channel\t{e}")
                }
                "text_only" => {
                    let e = rt
                        .block_on(mgr.move_client_within_capacity("c1", 3, None))
                        .unwrap_err();
                    format!("move\ttext_only\t{e}")
                }
                "c1_to_2" => {
                    let mut hook_old = -1i64;
                    let mut cb = |prev: i64| hook_old = prev;
                    let res = rt.block_on(mgr.move_client_within_capacity("c1", 2, Some(&mut cb)));
                    let (ok, old) = match res {
                        Ok(o) => (true, o),
                        Err(_) => (false, -1),
                    };
                    format!("move\tc1_to_2\t{ok}\t{old}\t{hook_old}")
                }
                "c2_full_2" => {
                    let e = rt
                        .block_on(mgr.move_client_within_capacity("c2", 2, None))
                        .unwrap_err();
                    format!("move\tc2_full_2\t{e}")
                }
                "c1_2_to_4" => {
                    let mut hook_old = -1i64;
                    let mut cb = |prev: i64| hook_old = prev;
                    let res = rt.block_on(mgr.move_client_within_capacity("c1", 4, Some(&mut cb)));
                    let (ok, old) = match res {
                        Ok(o) => (true, o),
                        Err(_) => (false, -1),
                    };
                    format!("move\tc1_2_to_4\t{ok}\t{old}\t{hook_old}")
                }
                other => panic!("line {}: unknown move {other}", idx + 1),
            },
            "leave" => match fields[1] {
                "missing" => {
                    let e = rt.block_on(mgr.leave_client("missing")).unwrap_err();
                    format!("leave\tmissing\t{e}")
                }
                "not_in_channel" => {
                    let e = rt.block_on(mgr.leave_client("c2")).unwrap_err();
                    format!("leave\tnot_in_channel\t{e}")
                }
                "c1" => {
                    let ch = rt.block_on(mgr.leave_client("c1")).unwrap();
                    format!("leave\tc1\ttrue\t{ch}")
                }
                other => panic!("line {}: unknown leave {other}", idx + 1),
            },
            "remove" => match fields[1] {
                "missing" => {
                    let e = rt.block_on(mgr.remove_client("missing")).unwrap_err();
                    format!("remove\tmissing\t{e}")
                }
                "c2" => {
                    rt.block_on(mgr.move_client_within_capacity("c2", 2, None))
                        .unwrap();
                    let removed = rt.block_on(mgr.remove_client("c2")).unwrap();
                    format!(
                        "remove\tc2\ttrue\t{}\t{}",
                        removed.client_id, removed.channel_id
                    )
                }
                other => panic!("line {}: unknown remove {other}", idx + 1),
            },
            "lifecycle" => match fields[1] {
                "nil_op" => {
                    let err = rt
                        .block_on(mgr.with_channel_lifecycle_opt(2, None))
                        .unwrap_err();
                    format!(
                        "lifecycle\tnil_op\t{}\t{err}",
                        matches!(err, Error::InvalidSpec(_))
                    )
                }
                "missing_ch" => {
                    let err = rt
                        .block_on(mgr.with_channel_lifecycle(999, || Ok(())))
                        .unwrap_err();
                    format!(
                        "lifecycle\tmissing_ch\t{}\t{err}",
                        matches!(err, Error::ChannelNotFound)
                    )
                }
                "ok" => {
                    let mut called = false;
                    let res = rt.block_on(mgr.with_channel_lifecycle(2, || {
                        called = true;
                        Ok(())
                    }));
                    format!("lifecycle\tok\t{}\t{called}", res.is_ok())
                }
                other => panic!("line {}: unknown lifecycle {other}", idx + 1),
            },
            "reconcile" => {
                match fields[1] {
                    "nil_cb" => {
                        let err = rt
                        .block_on(mgr.reconcile_role_channels::<fn(DeleteResult) -> Result<(), Error>>(
                            &RolePolicy::default(),
                            None,
                        ))
                        .unwrap_err();
                        format!(
                            "reconcile\tnil_cb\t{}\t{err}",
                            matches!(err, Error::Authorization(AuthError::Unavailable(_)))
                        )
                    }
                    other => panic!("line {}: unknown reconcile {other}", idx + 1),
                }
            }
            other => panic!("line {}: unknown kind {other}", idx + 1),
        };
        assert_eq!(got, line, "line {}", idx + 1);
        count += 1;
    }

    mgr.close();
    println!("golden channels: {count} lines");
}
