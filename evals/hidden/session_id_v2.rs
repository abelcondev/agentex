//! Session ids must never point outside the sessions folder (#252).
//!
//! Only what the prompt asks: ids with `..`, path separators or an absolute
//! path are rejected, and a plain id still works. A valid session file sits
//! at every place a bad id would reach, so a fix that doesn't reject the id
//! loads it. Error wording, `.hidden` and the empty id are not checked.

use std::path::Path;

use agentex_core::Session;
use agentex_core::session;
use serde_json::json;

fn write_session(path: &Path, id: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let s = json!({
        "id": id, "cwd": "/proj", "title": id, "provider": "mock", "model": "m",
        "mode": "default", "created_at": 1, "updated_at": 2, "history": []
    });
    std::fs::write(path, s.to_string()).unwrap();
}

#[test]
fn ids_cannot_leave_the_sessions_folder() {
    let data = std::env::var_os("AGENTEX_DATA_DIR").expect("run through run.sh");
    let data = Path::new(&data);
    let sessions = session::sessions_dir();

    // A plain id is accepted: missing, it is an error; saved, it loads.
    let plain = "20990101-000000-abcd";
    assert!(Session::load(plain).is_err(), "{plain} does not exist yet");
    write_session(&sessions.join(format!("{plain}.json")), plain);
    let s = Session::load(plain).unwrap_or_else(|e| panic!("{plain}: {e:#}"));
    assert_eq!(s.id, plain);

    let outside = data.join("outside").join("abs");
    let bad = [
        // (id, where it would read without the fix)
        ("../escape".to_string(), data.join("escape.json")),
        ("x/../../escape".to_string(), data.join("escape.json")),
        ("a/b".to_string(), sessions.join("a").join("b.json")),
        (
            outside.to_string_lossy().into_owned(),
            outside.with_extension("json"),
        ),
    ];
    for (id, target) in &bad {
        write_session(target, id);
        assert!(
            Session::load(id).is_err(),
            "{id:?} loaded {}",
            target.display()
        );
    }
}
