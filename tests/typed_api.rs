use rex_native_client::{
    BlockId, ClientKind, Field, Gid, Pid, PrincipalKind, SessionId, TerminalFormat, Uid, api,
};

#[test]
fn empty_requests_are_constructed_without_json() {
    let _version = api::ServerVersionRequest::new();
    let _sessions = api::SessionListRequest::default();
}

#[test]
fn required_fields_are_constructor_arguments() {
    let id = SessionId::parse("session:test").unwrap();
    let request = api::SessionAttachRequest::new(&id);
    assert_eq!(request.session_id, id);
}

#[test]
fn optional_fields_have_typed_setters() {
    let request = api::SessionCreateRequest::new().with_label("agent-run");
    assert_eq!(request.label, Field::Present("agent-run".to_owned()));
    assert_eq!(request.initial_windows, Field::Missing);

    let request = request.without_label().with_initial_windows(None);
    assert_eq!(request.label, Field::Missing);
    assert_eq!(request.initial_windows, Field::Present(None));
}

#[test]
fn port_request_has_typed_args_not_json() {
    let request = api::RexPortsRequest {
        session_id: SessionId::parse("session:test").unwrap(),
        block_id: BlockId::parse("block:test").unwrap(),
        args: api::RexPortsRequestArgs::new(),
    };
    assert_eq!(request.session_id.as_str(), "session:test");
}

#[test]
fn principal_ids_and_kind_are_nominal_types() {
    let principal = api::ServerWhoamiResponsePrincipal::new("uid 501", PrincipalKind::Peer, "unix")
        .with_uid(Uid::new(501))
        .with_gid(Gid::new(20))
        .with_pid(Pid::new(123));

    assert_eq!(principal.kind, PrincipalKind::Peer);
    assert_eq!(principal.uid, Field::Present(Some(Uid::new(501))));
    assert_eq!(principal.gid, Field::Present(Some(Gid::new(20))));
    assert_eq!(principal.pid, Field::Present(Some(Pid::new(123))));
}

#[test]
fn client_kind_is_distinct_from_principal_kind() {
    let client = api::ClientInspectResponseClientInfo::new().with_kind(ClientKind::Agent);
    assert_eq!(client.kind, Field::Present(ClientKind::Agent));
}

#[test]
fn terminal_flavor_options_are_typed() {
    let options = api::RexShellOptions::new()
        .with_shell("none")
        .with_login(false)
        .with_command(Some(vec!["/usr/bin/true".into()]));

    assert_eq!(options.shell, Field::Present("none".into()));
    assert_eq!(options.login, Field::Present(Some(false)));
}

#[test]
fn terminal_environment_values_round_trip_without_accepting_true() {
    use api::RexShellOptionsEnvExtra;
    use rex_native_client::False;
    use serde_json::json;

    for (wire, typed) in [
        (
            json!("hello"),
            RexShellOptionsEnvExtra::Variant0("hello".into()),
        ),
        (json!(1.5), RexShellOptionsEnvExtra::Variant1(1.5)),
        (json!(null), RexShellOptionsEnvExtra::Variant2(())),
        (json!(false), RexShellOptionsEnvExtra::Variant3(False)),
    ] {
        let wire = json!({"env": {"TEST": wire}});
        let options: api::RexShellOptions = serde_json::from_value(wire.clone()).unwrap();
        let Field::Present(ref env) = options.env else {
            panic!("expected env")
        };
        assert_eq!(env.additional_fields["TEST"], typed);
        assert_eq!(serde_json::to_value(options).unwrap(), wire);
    }
    assert!(
        serde_json::from_value::<api::RexShellOptions>(json!({"env": {"TEST": true}})).is_err()
    );
}

#[test]
fn recursive_layout_children_accept_null_but_must_be_present() {
    use serde_json::json;

    let wire = json!({
        "split_id": null, "direction": "horizontal", "ratio": 0.5,
        "before": null, "after": {"rect": [0.5, 0.0, 0.5, 1.0]}
    });
    let split: api::SessionViewResponseWindowsItemLayersItemLayoutSplit =
        serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(split).unwrap(), wire);

    let mut missing = wire;
    missing.as_object_mut().unwrap().remove("before");
    assert!(
        serde_json::from_value::<api::SessionViewResponseWindowsItemLayersItemLayoutSplit>(missing)
            .is_err()
    );
}

#[test]
fn terminal_format_is_an_enum_and_text_input_is_typed() {
    let args = api::RexFormatRequestArgs::new()
        .with_format(TerminalFormat::Vt)
        .with_trim(true);
    assert_eq!(args.format, Field::Present(TerminalFormat::Vt));
    let request = api::RexFormatRequest::new(
        args,
        BlockId::parse("block:test").unwrap(),
        SessionId::parse("session:test").unwrap(),
    );
    let wire = serde_json::to_value(&request).unwrap();
    assert_eq!(wire["args"]["format"], "vt");
    assert_eq!(wire["args"]["trim"], true);

    let write = api::RexWriteRequest::new(
        api::RexWriteRequestArgs::new("echo hi\n"),
        BlockId::parse("block:test").unwrap(),
        SessionId::parse("session:test").unwrap(),
    );
    assert_eq!(
        serde_json::to_value(&write).unwrap()["args"]["data"],
        "echo hi\n"
    );
}
