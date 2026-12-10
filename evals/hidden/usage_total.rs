use agentex_core::message::Usage;

#[test]
fn total_tokens_adds_every_kind() {
    let u = Usage {
        input_tokens: 100,
        output_tokens: 20,
        cache_read_tokens: 300,
    };
    assert_eq!(u.total_tokens(), 420);
    assert_eq!(Usage::default().total_tokens(), 0);
}
