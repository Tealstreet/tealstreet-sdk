//! TEAL-615: auto stop loss places the stop itself, so no message of its own asks the trader for one.

use safe_cex_enforced_risk::host::messages::RUNTIME_MESSAGES;

#[test]
fn no_auto_stop_message_asks_the_trader_for_a_stop() {
    for (key, english) in RUNTIME_MESSAGES {
        for sentence in english.to_lowercase().split(['.', ';', ':']) {
            let words: Vec<&str> = sentence
                .split(|c: char| !c.is_alphanumeric())
                .filter(|word| !word.is_empty())
                .collect();
            let asks = words
                .iter()
                .position(|word| ["add", "place", "set"].contains(word))
                .is_some_and(|at| words[at..].contains(&"stop"));
            assert!(!asks, "{key}: {english}");
        }
    }
}
