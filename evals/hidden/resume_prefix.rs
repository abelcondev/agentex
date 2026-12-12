//! Sessions resume by a unique prefix of their id.

use std::path::Path;

use agentex_core::session::{self, resolve_id};
use agentex_core::slash::{self, ResumeTarget};
use serde_json::json;

fn save(id: &str, cwd: &str) {
    let dir = session::sessions_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let s = json!({
        "id": id, "cwd": cwd, "title": id, "provider": "mock", "model": "m",
        "mode": "default", "created_at": 1, "updated_at": 2, "history": []
    });
    std::fs::write(dir.join(format!("{id}.json")), s.to_string()).unwrap();
}

fn err(arg: &str) -> String {
    match resolve_id(arg) {
        Ok(id) => panic!("{arg:?} resolved to {id}"),
        Err(e) => format!("{e:#}"),
    }
}

#[test]
fn ids_resolve_from_unique_prefixes() {
    assert!(
        std::env::var_os("AGENTEX_DATA_DIR").is_some(),
        "run through run.sh"
    );
    save("20990101-000000-aaaa", "/proj/a");
    save("20990101-000000-aaab", "/proj/b");
    save("20990102-120000-beef", "/proj/b");
    save("abc", "/proj/a");
    save("abcd", "/proj/a");
    // Not a session: a temp file left by an interrupted save.
    std::fs::write(
        session::sessions_dir().join("20990103-000000-cafe.json.1-0.tmp"),
        "{}",
    )
    .unwrap();

    // Exact ids, and unique prefixes from any folder.
    assert_eq!(
        resolve_id("20990101-000000-aaab").unwrap(),
        "20990101-000000-aaab"
    );
    assert_eq!(resolve_id("20990102").unwrap(), "20990102-120000-beef");
    // An exact id wins over the longer ids it prefixes.
    assert_eq!(resolve_id("abc").unwrap(), "abc");
    assert_eq!(resolve_id("abcd").unwrap(), "abcd");

    let e = err("20990101-000000-aa");
    assert!(e.contains("ambiguous"), "{e}");
    assert!(
        e.contains("20990101-000000-aaaa") && e.contains("20990101-000000-aaab"),
        "{e}"
    );
    for missing in ["2098", "20990103", "zzz"] {
        let e = err(missing);
        assert!(e.contains("no session"), "{missing}: {e}");
    }
    for bad in ["", "../20990102", "/20990102", ".hidden"] {
        assert!(resolve_id(bad).is_err(), "{bad:?}");
    }

    // /resume in the CLI and the app.
    let cwd = Path::new("/proj/a");
    assert_eq!(
        slash::resume("resume", "20990102", cwd, "abc"),
        Ok(ResumeTarget::Id("20990102-120000-beef".into()))
    );
    let e = slash::resume("resume", "20990101-000000-aa", cwd, "abc").unwrap_err();
    assert!(e.contains("ambiguous"), "{e}");
    let e = slash::resume("resume", "zzz", cwd, "abc").unwrap_err();
    assert!(e.contains("no session"), "{e}");
    // A prefix of the session already open is that session.
    let e = slash::resume("resume", "20990102-12", cwd, "20990102-120000-beef").unwrap_err();
    assert!(e.contains("Already in session"), "{e}");
    // What /resume did before still works.
    assert_eq!(
        slash::resume("resume", "", cwd, "abc"),
        Ok(ResumeTarget::Pick)
    );
    assert_eq!(
        slash::resume("continue", "", cwd, "abc"),
        Ok(ResumeTarget::Id("abcd".into()))
    );
}
