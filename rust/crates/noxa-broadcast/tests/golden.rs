use std::sync::Arc;

use noxa_broadcast::{
    Broadcaster, CLIENT_BUFFER_SIZE, ChannelNode, Error, Observers, build_snapshot,
};
use noxa_state::{Channel, Client, Manager};

fn fmt_tree(nodes: &[ChannelNode]) -> String {
    nodes
        .iter()
        .map(|n| {
            let clients: Vec<String> = n
                .clients
                .iter()
                .map(|c| format!("{}:{}:{}", c.client_id, c.is_guest, c.hand_raised_order))
                .collect();
            format!(
                "{}({};pw={};c=[{}];ch=[{}])",
                n.channel.channel_id,
                n.channel.name,
                n.channel.has_password,
                clients.join(","),
                fmt_tree(&n.children)
            )
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// Go's queue had 16 entries. Filling the rest first leaves that many free, so
/// the recorded lines still apply.
const FILLER: usize = CLIENT_BUFFER_SIZE - 16;

#[tokio::test]
async fn golden() {
    let text = include_str!("../../../golden/broadcast/golden.txt");
    let sm = Arc::new(Manager::new());
    let b = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());
    let mut receivers = std::collections::BTreeMap::new();
    let mut fillers = 0;
    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "add_ch" => {
                let id: i64 = fields[1].parse().unwrap();
                let parent: i64 = fields[2].parse().unwrap();
                let order: i64 = fields[3].parse().unwrap();
                let has_pw: bool = fields[4].parse().unwrap();
                let name = fields[5].to_owned();
                sm.add_channel(Channel {
                    channel_id: id,
                    parent_id: parent,
                    order_index: order,
                    password_hash: if has_pw { "hash".into() } else { String::new() },
                    name: name.clone(),
                    ..Channel::default()
                });
                format!("add_ch\t{id}\t{parent}\t{order}\t{has_pw}\t{name}")
            }
            "add_cl" => {
                let id = fields[1].to_owned();
                let uid = fields[2].to_owned();
                let user_id: i64 = fields[3].parse().unwrap();
                let status = fields[4].to_owned();
                let hide: bool = fields[5].parse().unwrap();
                let ch: i64 = fields[6].parse().unwrap();
                sm.add_client(Client {
                    client_id: id.clone(),
                    unique_id: uid.clone(),
                    user_id,
                    nickname: id.clone(),
                    status: status.clone(),
                    hide_lobby_presence: hide,
                    ..Client::default()
                });
                if ch != 0 {
                    sm.move_client(&id, ch).unwrap();
                }
                format!("add_cl\t{id}\t{uid}\t{user_id}\t{status}\t{hide}\t{ch}")
            }
            "raise" => {
                let ch: i64 = fields[1].parse().unwrap();
                let id = fields[2];
                sm.update_voice_queue(ch, id, "raise").unwrap();
                format!("raise\t{ch}\t{id}")
            }
            "snap" => {
                let for_admin: bool = fields[1].parse().unwrap();
                let viewer = fields[2];
                let s = build_snapshot(Some(&sm), for_admin, viewer);
                let unass: Vec<String> = s
                    .unassigned_clients
                    .iter()
                    .map(|c| format!("{}:{}", c.client_id, c.is_guest))
                    .collect();
                format!(
                    "snap\t{for_admin}\t{viewer}\t{}\t{}\t{}\t{}",
                    s.total_channels,
                    s.total_clients,
                    unass.join(","),
                    fmt_tree(&s.root_channels)
                )
            }
            "reg" => {
                let id = fields[1];
                let res = match b.register(id) {
                    Ok(rx) => {
                        for _ in 0..FILLER {
                            b.broadcast_to_client(id, b"filler").unwrap();
                            fillers += 1;
                        }
                        receivers.insert(id.to_owned(), rx);
                        "ok".to_owned()
                    }
                    Err(e) => e.to_string(),
                };
                format!("reg\t{id}\t{res}")
            }
            "unreg" => {
                let id = fields[1];
                b.unregister(id);
                receivers.remove(id);
                format!("unreg\t{id}")
            }
            "send_client" => {
                let id = fields[1];
                let payload = fields[2];
                let res = match b.broadcast_to_client(id, payload.as_bytes()) {
                    Ok(()) => "ok".to_owned(),
                    Err(e) => e.to_string(),
                };
                format!("send_client\t{id}\t{payload}\t{res}")
            }
            "send_event" => {
                let ev = fields[1];
                let payload = fields[2];
                b.broadcast_event(ev, payload.as_bytes());
                let st = b.stats();
                format!(
                    "send_event\t{ev}\t{payload}\t{}\t{}\t{}",
                    st.clients,
                    st.delivered - fillers,
                    st.dropped
                )
            }
            "drain" => {
                let id = fields[1];
                let rx = receivers.get_mut(id).unwrap();
                let mut msgs = Vec::new();
                while let Ok(msg) = rx.try_recv() {
                    if *msg != *b"filler" {
                        msgs.push(String::from_utf8(msg.to_vec()).unwrap());
                    }
                }
                format!("drain\t{id}\t{}", msgs.join("|"))
            }
            "close" => {
                b.close();
                let r_err = b.register("after").unwrap_err();
                let s_err = b.broadcast_to_client("c1", b"x").unwrap_err();
                assert_eq!(r_err, Error::Closed);
                assert_eq!(s_err, Error::Closed);
                format!("close\t{r_err}\t{s_err}")
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }
    println!("golden broadcast: {count} lines");
}
