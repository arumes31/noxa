use noxa_state::{Channel, ChannelUpdate, Client, Manager};

fn fmt_err<T>(res: Result<T, noxa_state::Error>) -> String {
    match res {
        Ok(_) => "ok".into(),
        Err(e) => e.to_string(),
    }
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/state/golden.txt");
    let m = Manager::new();
    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "add_channel" => {
                let id: i64 = fields[1].parse().unwrap();
                let parent: i64 = fields[2].parse().unwrap();
                let order: i64 = fields[3].parse().unwrap();
                let max_clients: i64 = fields[4].parse().unwrap();
                let text_only: bool = fields[5].parse().unwrap();
                let system_kind = fields[6].to_owned();
                let name = fields[7].to_owned();
                m.add_channel(Channel {
                    channel_id: id,
                    parent_id: parent,
                    order_index: order,
                    max_clients,
                    text_only,
                    system_kind: system_kind.clone(),
                    name: name.clone(),
                    ..Channel::default()
                });
                format!(
                    "add_channel\t{id}\t{parent}\t{order}\t{max_clients}\t{text_only}\t{system_kind}\t{name}"
                )
            }
            "add_client" => {
                let id = fields[1].to_owned();
                let uid = fields[2].to_owned();
                let nick = fields[3].to_owned();
                m.add_client(Client {
                    client_id: id.clone(),
                    unique_id: uid.clone(),
                    nickname: nick.clone(),
                    ..Client::default()
                });
                format!("add_client\t{id}\t{uid}\t{nick}")
            }
            "enroll" => {
                let id = fields[1];
                let uid = fields[2];
                let user_id: i64 = fields[3].parse().unwrap();
                m.enroll_client(id, uid, user_id);
                let got_uid = m.get_client(id).map_or(-1, |c| c.user_id);
                format!("enroll\t{id}\t{uid}\t{user_id}\t{got_uid}")
            }
            "move" => {
                let id = fields[1];
                let ch: i64 = fields[2].parse().unwrap();
                let cap: bool = fields[3].parse().unwrap();
                let res = if cap {
                    m.move_client_within_capacity(id, ch)
                } else {
                    m.move_client(id, ch)
                };
                let epoch = m.get_client(id).map_or(0, |c| c.channel_epoch);
                let tok_len = m.get_client(id).map_or(0, |c| c.presence_token.len());
                format!(
                    "move\t{id}\t{ch}\t{cap}\t{}\t{epoch}\t{tok_len}",
                    fmt_err(res)
                )
            }
            "leave" => {
                let id = fields[1];
                let res = m.leave_channel(id);
                let epoch = m.get_client(id).map_or(0, |c| c.channel_epoch);
                format!("leave\t{id}\t{}\t{epoch}", fmt_err(res))
            }
            "audio" => {
                let id = fields[1];
                let muted: bool = fields[2].parse().unwrap();
                let deafened: bool = fields[3].parse().unwrap();
                let (changed, ok) = m.set_audio_state(id, muted, deafened);
                let (sm, sd, spk) = m.get_client(id).map_or((false, false, false), |c| {
                    (c.self_muted, c.self_deafened, c.is_speaking)
                });
                format!("audio\t{id}\t{muted}\t{deafened}\t{changed}\t{ok}\t{sm}\t{sd}\t{spk}")
            }
            "server_voice" => {
                let id = fields[1];
                let muted = match fields[2] {
                    "-" => None,
                    "true" => Some(true),
                    "false" => Some(false),
                    x => panic!("bad bool {x}"),
                };
                let deafened = match fields[3] {
                    "-" => None,
                    "true" => Some(true),
                    "false" => Some(false),
                    x => panic!("bad bool {x}"),
                };
                let out = match m.set_server_voice_state(id, muted, deafened) {
                    Ok(c) => format!(
                        "ok:{}:{}:{}:{}",
                        c.server_muted, c.server_deafened, c.voice_revision, c.is_speaking
                    ),
                    Err(e) => e.to_string(),
                };
                format!("server_voice\t{id}\t{}\t{}\t{out}", fields[2], fields[3])
            }
            "speaking" => {
                let id = fields[1];
                let on: bool = fields[2].parse().unwrap();
                m.set_speaking(id, on);
                let is_spk = m.get_client(id).is_some_and(|c| c.is_speaking);
                let has_last = m.get_client(id).is_some_and(|c| c.last_spoke_at.is_some());
                format!("speaking\t{id}\t{on}\t{is_spk}\t{has_last}")
            }
            "privacy" => {
                let id = fields[1];
                let status = fields[2];
                let hide: bool = fields[3].parse().unwrap();
                m.set_status(id, status, "msg");
                m.set_lobby_privacy(id, hide);
                let ms = m.media_state(id).unwrap();
                let ph = m.presence_hidden(&m.get_client(id).unwrap());
                format!(
                    "privacy\t{id}\t{status}\t{hide}\t{}\t{}\t{}\t{}",
                    ms.channel_id, ms.server_muted, ms.hidden, ph
                )
            }
            "sub" => {
                let id = fields[1];
                let chs: Vec<i64> = fields[2]
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.parse().unwrap())
                    .collect();
                m.subscribe(id, &chs);
                let subs: Vec<String> = m
                    .subscriptions(id)
                    .into_iter()
                    .map(|x| x.to_string())
                    .collect();
                format!("sub\t{id}\t{}\t{}", fields[2], subs.join(","))
            }
            "unsub" => {
                let id = fields[1];
                let chs: Vec<i64> = fields[2]
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.parse().unwrap())
                    .collect();
                m.unsubscribe(id, &chs);
                let subs: Vec<String> = m
                    .subscriptions(id)
                    .into_iter()
                    .map(|x| x.to_string())
                    .collect();
                format!("unsub\t{id}\t{}\t{}", fields[2], subs.join(","))
            }
            "queue" => {
                let ch: i64 = fields[1].parse().unwrap();
                let id = fields[2];
                let act = fields[3];
                let out = match m.update_voice_queue(ch, id, act) {
                    Ok(who) => format!("ok:{who}"),
                    Err(e) => format!("err:{e}"),
                };
                format!("queue\t{ch}\t{id}\t{act}\t{out}")
            }
            "tree" => {
                let ids: Vec<String> = m
                    .channel_tree_ordered()
                    .into_iter()
                    .map(|c| format!("{}:{}:{}", c.channel_id, c.name, c.client_count))
                    .collect();
                format!("tree\t{}", ids.join(","))
            }
            "update_ch" => {
                let ch: i64 = fields[1].parse().unwrap();
                let name = fields[2].to_owned();
                let ok = m.update_channel(
                    ch,
                    ChannelUpdate {
                        name: Some(name.clone()),
                        has_password: Some(true),
                        password_hash: Some("secret-hash".into()),
                        ..ChannelUpdate::default()
                    },
                );
                let json = m
                    .get_channel(ch)
                    .map(|c| serde_json::to_string(&c).unwrap())
                    .unwrap_or_default();
                let safe =
                    !json.contains("secret-hash") && (!ok || json.contains("\"HasPassword\":true"));
                format!("update_ch\t{ch}\t{name}\t{ok}\t{safe}")
            }
            "remove_channels" => {
                let chs: Vec<i64> = fields[1]
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.parse().unwrap())
                    .collect();
                let res = m.remove_channels(&chs);
                let mems: Vec<String> = res
                    .members
                    .iter()
                    .map(|x| format!("{}:{}", x.channel_id, x.client_id))
                    .collect();
                format!(
                    "remove_channels\t{}\t{}\t{}",
                    fields[1],
                    mems.join(","),
                    res.subscriber_ids.join(",")
                )
            }
            "remove_client" => {
                let id = fields[1];
                let res = match m.remove_client(id) {
                    Some(c) => format!("ok:{}", c.channel_id),
                    None => "none".into(),
                };
                format!("remove_client\t{id}\t{res}")
            }
            "stats" => {
                let s = m.stats();
                let counts: Vec<String> = s
                    .channel_client_counts
                    .iter()
                    .map(|(k, v)| format!("{k}:{v}"))
                    .collect();
                format!(
                    "stats\t{}\t{}\t{}\t{}",
                    s.client_count,
                    s.channel_count,
                    s.speaking_count,
                    counts.join(",")
                )
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }
    println!("golden state: {count} lines");
}
