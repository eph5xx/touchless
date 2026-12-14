//! Removes artifacts ElevenLabs leaves where the speaker pauses: filler sounds
//! nobody said ("so the agent- Mm-hmm ... can") and cut-off hyphens ("and-").

use std::sync::LazyLock;

use regex::Regex;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid pattern")
}

/// Filler sounds, with what is left once they are gone.
static FILLERS: LazyLock<[(Regex, &str); 4]> = LazyLock::new(|| {
    [
        (regex(r"(?i)(\w)- (?:mm-hmm|uh-huh)\b[ .,]*"), "$1 "),
        // Real words, so only with the dots that mark an interjection.
        (regex(r"(\w)- (?:Yeah|Yes|Okay) \.\.\. ?"), "$1 "),
        (regex(r"(?i)([.!?]) (?:mm-hmm|uh-huh)\b[.,]?"), "$1"),
        (regex(r"(?i)^(?:mm-hmm|uh-huh)[ .,]+(\w)"), "$1"),
    ]
});
/// Spares hyphens that belong there, as in "low- and high-level".
static CUT_OFF: LazyLock<[(Regex, &str); 2]> = LazyLock::new(|| {
    [
        (regex(r"(\w)- (\p{Lu})"), "$1 $2"),
        (regex(r"(\w)-\s*$"), "$1"),
    ]
});

pub fn clean(text: &str, remove_fillers: bool) -> String {
    let fillers = remove_fillers
        .then_some(FILLERS.iter())
        .into_iter()
        .flatten();
    let mut text = text.to_owned();
    for (pattern, replacement) in fillers.chain(CUT_OFF.iter()) {
        text = pattern.replace_all(&text, *replacement).into_owned();
    }
    text.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_phantom_fillers() {
        for (heard, expected) in [
            (
                "so the agent- Mm-hmm ... can read it",
                "so the agent can read it",
            ),
            ("how to make- Mm-hmm ...tickets", "how to make tickets"),
            ("a playground- Uh-huh . It works", "a playground It works"),
            ("why a system- Mm-hmm", "why a system"),
            (
                "stages of the- Yeah ... evaluation",
                "stages of the evaluation",
            ),
            ("Build it later. Mm-hmm.", "Build it later."),
            (
                "No models. Mm-hmm. But they sell",
                "No models. But they sell",
            ),
            ("Uh-huh. Can you build it", "Can you build it"),
        ] {
            assert_eq!(clean(heard, true), expected);
        }
    }

    #[test]
    fn keeps_fillers_when_asked_to() {
        assert_eq!(clean("Done. Mm-hmm.", false), "Done. Mm-hmm.");
    }

    #[test]
    fn removes_cut_off_hyphens() {
        assert_eq!(clean("a funnel like in-", false), "a funnel like in");
        assert_eq!(
            clean("let's plan- Something else", false),
            "let's plan Something else"
        );
    }

    #[test]
    fn keeps_real_text() {
        for text in [
            "Mm-hmm.",
            "low- and high-level design",
            "Yeah, that works. Okay ... maybe",
            "intro\n\n- One\n- Two",
        ] {
            assert_eq!(clean(text, true), text);
        }
    }
}
