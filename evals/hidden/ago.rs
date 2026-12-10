use agentex_core::session::{ago, now_ms};

#[test]
fn ago_keeps_its_units() {
    let now = now_ms();
    assert_eq!(ago(now - 30_000), "just now");
    assert_eq!(ago(now - 10 * 60_000), "10m ago");
    assert_eq!(ago(now - 59 * 60_000), "59m ago");
    assert_eq!(ago(now - 2 * 3_600_000), "2h ago");
    assert_eq!(ago(now - 3 * 86_400_000), "3d ago");
    assert!(ago(now - 30 * 86_400_000).contains('-'));
}
