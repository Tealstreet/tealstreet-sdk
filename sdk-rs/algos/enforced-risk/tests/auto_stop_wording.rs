//! TEAL-615: auto stop loss places the stop itself, so no message of its own asks the trader for one.

use safe_cex_enforced_risk::host::messages::RUNTIME_MESSAGES;

fn asks_for_a_stop(message: &str) -> bool {
    message
        .to_lowercase()
        .split(['.', ';', ':'])
        .any(|sentence| {
            let words: Vec<&str> = sentence
                .split(|c: char| !c.is_alphanumeric())
                .filter(|word| !word.is_empty())
                .collect();
            // "could not place a new stop" (#4911) reports a failure, so a verb right after "not" asks nothing.
            words.iter().enumerate().any(|(at, word)| {
                ["add", "place", "set"].contains(word)
                    && !(at > 0 && words[at - 1] == "not")
                    && words[at..].contains(&"stop")
            })
        })
}

#[test]
fn no_auto_stop_message_asks_the_trader_for_a_stop() {
    for (key, english) in RUNTIME_MESSAGES {
        assert!(!asks_for_a_stop(english), "{key}: {english}");
    }
}

#[test]
fn only_a_verb_right_after_not_is_no_ask() {
    assert!(!asks_for_a_stop(
        "Auto stop loss could not place a new stop at 1."
    ));
    for ask in [
        "Place a stop",
        "Could not place it. Set a stop yourself",
        "Could not place it, set a stop yourself",
        "Not protected: place a stop",
        "It could not be moved, so add a stop",
    ] {
        assert!(asks_for_a_stop(ask), "{ask}");
    }
}
