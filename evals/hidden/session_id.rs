use agentex_core::Session;

#[test]
fn ids_cannot_leave_the_sessions_folder() {
    for id in ["../escape", "a/b", "a\\b", ".hidden", ""] {
        let err = Session::load(id).unwrap_err().to_string();
        assert!(err.contains("invalid session id"), "{id:?}: {err}");
    }
    // A plain id is accepted (and simply not found).
    let err = Session::load("20990101-000000-abcd").unwrap_err().to_string();
    assert!(!err.contains("invalid session id"), "{err}");
}
