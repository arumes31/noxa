use std::sync::{Arc, Mutex};

use noxa_client_internal_wintoast::{
    AppData, ERR_UNSUPPORTED, Error, MAX_GROUP_LEN, MAX_TAG_LEN, MAX_USER_INPUTS, Toast, UserData,
    clamp_user_inputs, clear, dispatch_activation, parse_windows_guid, plan_registration, register,
    remove, set_callback, show,
};

#[test]
fn unsupported_stubs_match_go_error_text() {
    assert_eq!(Error::Unsupported.to_string(), ERR_UNSUPPORTED);
    let data = AppData {
        app_id: "noXa.Desktop".into(),
        display_name: "noXa".into(),
        clsid: "{13143946-1C65-46E6-A846-858A8077F17A}".into(),
        executable: r"C:\Program Files\noXa\noxa.exe".into(),
        icon_path: r"C:\Program Files\noXa\icon.png".into(),
    };
    let toast = Toast {
        xml: "<toast/>".into(),
        tag: "t1".into(),
        group: "noxa".into(),
    };
    assert_eq!(register(&data), Err(Error::Unsupported));
    assert_eq!(show("noXa.Desktop", &toast), Err(Error::Unsupported));
    assert_eq!(
        remove("noXa.Desktop", "noxa", "t1"),
        Err(Error::Unsupported)
    );
    assert_eq!(clear("noXa.Desktop"), Err(Error::Unsupported));
}

#[test]
fn registration_plan_validates_fields_and_builds_hkcu_layout() {
    assert_eq!(
        plan_registration(&AppData::default()),
        Err(Error::MissingRegistrationFields)
    );
    assert_eq!(
        plan_registration(&AppData {
            app_id: "noXa.Desktop".into(),
            clsid: "{13143946-1C65-46E6-A846-858A8077F17A}".into(),
            ..AppData::default()
        }),
        Err(Error::MissingRegistrationFields)
    );
    assert!(matches!(
        plan_registration(&AppData {
            app_id: "noXa.Desktop".into(),
            clsid: "not-a-guid".into(),
            executable: "noxa.exe".into(),
            ..AppData::default()
        }),
        Err(Error::InvalidClsid(_))
    ));

    // DisplayName defaults to AppID; IconUri omitted when IconPath is empty.
    let plan = plan_registration(&AppData {
        app_id: "noXa.Desktop".into(),
        display_name: String::new(),
        clsid: "{5b0c2e52-6f7a-4e2b-9a44-2d7c0b9e1a11}".into(),
        executable: r"C:\noxa.exe".into(),
        icon_path: String::new(),
    })
    .expect("valid plan");
    assert_eq!(
        plan.app_key,
        r"Software\Classes\AppUserModelId\noXa.Desktop"
    );
    assert_eq!(
        plan.app_values,
        vec![
            ("DisplayName".into(), "noXa.Desktop".into()),
            (
                "CustomActivator".into(),
                "{5b0c2e52-6f7a-4e2b-9a44-2d7c0b9e1a11}".into()
            ),
        ]
    );
    assert_eq!(
        plan.server_key,
        r"Software\Classes\CLSID\{5b0c2e52-6f7a-4e2b-9a44-2d7c0b9e1a11}\LocalServer32"
    );
    assert_eq!(plan.server_value, r#""C:\noxa.exe""#);
    assert_eq!(
        plan.clsid_normalized,
        "{5B0C2E52-6F7A-4E2B-9A44-2D7C0B9E1A11}"
    );

    // Explicit DisplayName and IconPath.
    let with_icon = plan_registration(&AppData {
        app_id: "noXa.Desktop".into(),
        display_name: "noXa".into(),
        clsid: "{13143946-1C65-46E6-A846-858A8077F17A}".into(),
        executable: r"C:\noxa.exe".into(),
        icon_path: r"C:\noxa.ico".into(),
    })
    .expect("valid plan with icon");
    assert_eq!(
        with_icon.app_values,
        vec![
            ("DisplayName".into(), "noXa".into()),
            (
                "CustomActivator".into(),
                "{13143946-1C65-46E6-A846-858A8077F17A}".into()
            ),
            ("IconUri".into(), r"C:\noxa.ico".into()),
        ]
    );
}

#[test]
fn guid_parser_rejects_malformed_values() {
    assert_eq!(
        parse_windows_guid("{5b0c2e52-6f7a-4e2b-9a44-2d7c0b9e1a11}").unwrap(),
        "{5B0C2E52-6F7A-4E2B-9A44-2D7C0B9E1A11}"
    );
    for bad in [
        "",
        "5b0c2e52-6f7a-4e2b-9a44-2d7c0b9e1a11",
        "{5b0c2e52-6f7a-4e2b-9a44-2d7c0b9e1a1}",
        "{5b0c2e52-6f7a-4e2b-9a44-2d7c0b9e1a111}",
        "{5b0c2e52-6f7a-4e2b-9a44-2d7c0b9e1a1g}",
        "{5b0c2e52_6f7a-4e2b-9a44-2d7c0b9e1a11}",
    ] {
        assert!(parse_windows_guid(bad).is_err(), "expected error for {bad}");
    }
}

#[test]
fn callback_and_user_input_cap() {
    assert_eq!(MAX_TAG_LEN, 64);
    assert_eq!(MAX_GROUP_LEN, 64);
    assert_eq!(MAX_USER_INPUTS, 16);

    let many: Vec<UserData> = (0..25)
        .map(|i| UserData {
            key: format!("k{i}"),
            value: format!("v{i}"),
        })
        .collect();
    let clamped = clamp_user_inputs(&many);
    assert_eq!(clamped.len(), 16);
    assert_eq!(clamped[0].key, "k0");
    assert_eq!(clamped[15].key, "k15");

    let seen: Arc<Mutex<Vec<(String, String, usize)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    set_callback(Some(Arc::new(move |app_id, args, inputs| {
        sink.lock()
            .expect("lock")
            .push((app_id.to_string(), args.to_string(), inputs.len()));
    })));
    dispatch_activation("noXa.Desktop", "noxa-toast:v1:reply:abc", &many);
    set_callback(None);
    dispatch_activation("noXa.Desktop", "ignored", &many);

    let calls = seen.lock().expect("lock");
    assert_eq!(
        *calls,
        vec![(
            "noXa.Desktop".to_string(),
            "noxa-toast:v1:reply:abc".to_string(),
            16
        )]
    );
}
