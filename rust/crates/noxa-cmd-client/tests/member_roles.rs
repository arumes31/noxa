//! The member list shows the role the server sends for each member.
#![forbid(unsafe_code)]

mod support;

use std::sync::Arc;

use noxa_authorization::{Capability, Role, RoleMember, RolePolicy};
use noxa_server::StaticRoleAuthority;
use support::TestClient;

fn role(id: i64, name: &str, position: i64, color: &str) -> Role {
    Role {
        id,
        name: name.to_owned(),
        position,
        color: color.to_owned(),
        permissions: vec![Capability::CONNECT, Capability::VIEW_CHANNEL],
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_has_the_name_of_the_highest_role_and_its_colour() {
    // Without a colour the next role lends its own, as in the original client.
    for (admin_color, want) in [("#ff8800", "#ff8800"), ("", "#00aaff")] {
        let mut client = TestClient::new("member-roles");
        let (server, _) = client
            .connect(|deps| {
                deps.authority = Some(Arc::new(StaticRoleAuthority::new(RolePolicy {
                    revision: 1,
                    owner_id: 42,
                    everyone_id: 1,
                    roles: vec![
                        role(1, "@everyone", 0, ""),
                        role(2, "Helper", 1, "#00aaff"),
                        role(3, "Admin", 2, admin_color),
                    ],
                    members: vec![RoleMember {
                        user_id: 42,
                        role_ids: vec![2, 3],
                    }],
                    channels: vec![noxa_authorization::ChannelPolicy {
                        channel_id: support::CHANNEL,
                        ..Default::default()
                    }],
                    ..Default::default()
                })));
            })
            .await;
        client
            .until("the own member entry", 10, |b| {
                b.ui_state()
                    .active_server()
                    .is_some_and(|s| s.members.iter().any(|m| m.is_self))
            })
            .await;
        let srv = client.bridge.ui_state().active_server().unwrap();
        let me = srv.members.iter().find(|m| m.is_self).unwrap();
        assert_eq!(me.role_name, "Admin");
        assert_eq!(me.role_color_hex, want);
        client.close().await;
        server.stop().await;
    }
}
