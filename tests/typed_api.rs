use rex_native_client::{BlockId, ClientKind, Field, Gid, Pid, PrincipalKind, SessionId, Uid, api};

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
    let request = api::ComSuperlogicalTerminalPortsRequest {
        session_id: SessionId::parse("session:test").unwrap(),
        block_id: BlockId::parse("block:test").unwrap(),
        args: api::ComSuperlogicalTerminalPortsRequestArgs::new(),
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
    let options = api::ComSuperlogicalTerminalShellOptions::new()
        .with_shell("none")
        .with_login(false)
        .with_command(Some(vec!["/usr/bin/true".into()]));

    assert_eq!(options.shell, Field::Present("none".into()));
    assert_eq!(options.login, Field::Present(Some(false)));
}
