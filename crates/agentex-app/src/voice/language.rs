//! Decide once per final transcript. Never change the words sent to the chat.
use agentex_core::{agent::ReplyLanguage as Language, config::VoiceLanguage as Mode};

pub(super) fn resolve(mode: Mode, text: &str, previous: Language) -> Language {
    match mode {
        Mode::Spanish => Language::Spanish,
        Mode::English => Language::English,
        Mode::Auto => detect(text).unwrap_or(previous),
    }
}

fn detect(text: &str) -> Option<Language> {
    // These are common in either language, particularly in short commands.
    let lower = text.to_lowercase();
    let words: Vec<_> = lower
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| {
            !matches!(
                *w,
                "" | "api"
                    | "git"
                    | "github"
                    | "actions"
                    | "stack"
                    | "trace"
                    | "merge"
                    | "commit"
                    | "push"
                    | "pull"
                    | "request"
                    | "branch"
                    | "build"
                    | "test"
                    | "tests"
                    | "deploy"
                    | "debug"
                    | "login"
                    | "backend"
                    | "frontend"
                    | "server"
                    | "rust"
                    | "python"
                    | "issue"
                    | "issues"
                    | "pr"
                    | "ci"
                    | "code"
                    | "bug"
                    | "fix"
                    | "main"
                    | "ok"
                    | "no"
            )
        })
        .collect();
    let cleaned = words.join(" ");
    match cleaned.as_str() {
        "" => None,
        "sí" | "si" | "hola" | "gracias" | "sigue" | "continúa" | "para" | "revisa" | "listo"
        | "dale" | "espera" | "haz" | "ejecuta" | "corre" | "muestra" | "explica" | "detente" => {
            Some(Language::Spanish)
        }
        "yes" | "hello" | "thanks" | "continue" | "stop" | "check" | "run" | "wait" | "please" => {
            Some(Language::English)
        }
        _ => native(&cleaned),
    }
}

#[cfg(target_os = "macos")]
fn native(text: &str) -> Option<Language> {
    use objc2_foundation::{NSArray, NSString};
    use objc2_natural_language::NLLanguageRecognizer;
    let languages =
        NSArray::from_retained_slice(&[NSString::from_str("es"), NSString::from_str("en")]);
    // SAFETY: the recognizer is used only here on its creating thread, with
    // valid NSString language identifiers and input retained through the call.
    let language = unsafe {
        let recognizer = NLLanguageRecognizer::new();
        recognizer.setLanguageConstraints(&languages);
        recognizer.processString(&NSString::from_str(text));
        recognizer.dominantLanguage()?
    };
    match language.to_string().as_str() {
        "es" => Some(Language::Spanish),
        "en" => Some(Language::English),
        _ => None,
    }
}

#[cfg(not(target_os = "macos"))]
fn native(_: &str) -> Option<Language> {
    None
}

#[test]
#[cfg(target_os = "macos")]
fn follows_the_sentence_and_keeps_ambiguous_turns_in_context() {
    use Language::{English, Spanish};
    let mut current = English;
    for (text, expected) in [
        ("Revisa el build y haz merge del pull request.", Spanish),
        ("GitHub Actions", Spanish),
        ("Haz merge.", Spanish),
        ("Please check the build before you deploy.", English),
        ("API, GitHub, merge.", English),
        ("Can you explain qué pasó with the last commit?", English),
        (
            "Ahora explícame por qué fallan los tests del backend.",
            Spanish,
        ),
        ("Muéstrame el stack trace del build.", Spanish),
        ("Run the tests.", English),
        ("Gracias.", Spanish),
    ] {
        current = resolve(Mode::Auto, text, current);
        assert_eq!(current, expected, "{text}");
    }
}
