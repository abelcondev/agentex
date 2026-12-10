use agentex_core::model_name::format_model_id;

#[test]
fn date_stamps_are_dropped() {
    assert_eq!(format_model_id("claude-haiku-4-5-20251001"), "Claude Haiku 4.5");
    assert_eq!(format_model_id("claude-sonnet-4-20250514"), "Claude Sonnet 4");
    assert_eq!(format_model_id("claude-opus-5-5"), "Claude Opus 5.5");
    assert_eq!(format_model_id("gpt-4o-mini"), "GPT-4o Mini");
    assert_eq!(format_model_id("glm-4.6"), "GLM 4.6");
}
