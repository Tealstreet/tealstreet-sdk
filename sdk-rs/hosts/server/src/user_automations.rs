//! Whether a user has a webhook or a price-alert command, as the exchange router says it on every
//! upgrade and when it changes (TEAL-1581). Kept per user, in memory: until the router has spoken
//! since this process began, everybody has one.
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;

/// More users than any box holds; past it a new one is not kept, which means yes.
const MAX_USERS: usize = 65_536;

/// The header's value, and with `userId` the body of `/proof/user-automations`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub struct Told {
    pub present: bool,
    /// Raised by one each time the answer changes. Without it the router could not read the answer.
    #[serde(default)]
    pub revision: Option<u64>,
}

impl Told {
    pub fn parse(header: &str) -> Option<Self> {
        (header.len() <= 256).then(|| serde_json::from_str(header).ok())?
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    pub user_id: String,
    pub present: bool,
    pub revision: u64,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Accepted {
    pub accepted: bool,
    /// The newest revision held for the user.
    pub revision: u64,
}

#[derive(Clone, Copy)]
struct Held {
    revision: u64,
    present: bool,
}

#[derive(Default)]
pub struct UserAutomations(Mutex<HashMap<String, Held>>);

impl UserAutomations {
    /// What an upgrade said. One that said nothing readable means yes until the next answer, and
    /// keeps the revision: an older answer still on its way must not win.
    pub fn heard(&self, user: &str, told: Option<Told>) {
        let mut users = self.0.lock().unwrap();
        match told {
            Some(Told {
                present,
                revision: Some(revision),
            }) => Self::keep(&mut users, user, Held { revision, present }),
            _ => {
                if let Some(held) = users.get_mut(user) {
                    held.present = true;
                }
            }
        }
    }

    pub fn notice(&self, notice: &Notice) -> Accepted {
        let mut users = self.0.lock().unwrap();
        let told = Held {
            revision: notice.revision,
            present: notice.present,
        };
        Self::keep(&mut users, &notice.user_id, told);
        Accepted {
            accepted: true,
            revision: (users.get(&notice.user_id)).map_or(told.revision, |held| held.revision),
        }
    }

    fn keep(users: &mut HashMap<String, Held>, user: &str, told: Held) {
        match users.get_mut(user) {
            Some(held) if told.revision >= held.revision => *held = told,
            Some(_) => {}
            None if users.len() < MAX_USERS => {
                users.insert(user.to_owned(), told);
            }
            None => {}
        }
    }

    /// Unknown counts as yes.
    pub fn present(&self, user: &str) -> bool {
        (self.0.lock())
            .ok()
            .and_then(|users| users.get(user).map(|held| held.present))
            .unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The router's own file: its headers, body and the answer it waits for.
    #[test]
    fn the_routers_messages_are_understood() {
        let file = include_str!("../tests/data/user-automations.json");
        let file: serde_json::Value = serde_json::from_str(file).unwrap();
        let header = |name: &str| Told::parse(file["headers"][name].as_str().unwrap());
        assert_eq!(header("none"), told(false, 0));
        assert_eq!(header("some"), told(true, 3));
        let unreadable = Told {
            present: true,
            revision: None,
        };
        assert_eq!(header("unreadable"), Some(unreadable));
        assert_eq!(file["headerName"], "X-Tealstreet-Automations");
        assert_eq!(file["noticePath"], "/proof/user-automations");
        let notice: Notice = serde_json::from_value(file["notice"].clone()).unwrap();
        let answer = UserAutomations::default().notice(&notice);
        assert_eq!(serde_json::to_value(answer).unwrap(), file["answer"]);
        for (name, steps) in sequences(&file) {
            let users = UserAutomations::default();
            for step in steps {
                if let Some(header) = step.get("header") {
                    users.heard("u", header.as_str().and_then(Told::parse));
                }
                if let Some(notice) = step.get("notice") {
                    let notice: Notice = serde_json::from_value(notice.clone()).unwrap();
                    let answer = users.notice(&notice);
                    assert_eq!(step["answers"], answer.revision, "{name}: {step}");
                }
                assert_eq!(step["present"], users.present("u"), "{name}: {step}");
            }
        }
    }

    fn sequences(file: &serde_json::Value) -> Vec<(&str, &Vec<serde_json::Value>)> {
        let all: Vec<_> = (file["sequences"].as_array().expect("sequences").iter())
            .map(|sequence| {
                let steps = sequence["steps"].as_array().expect("steps");
                (sequence["name"].as_str().expect("a name"), steps)
            })
            .collect();
        assert!(all.len() >= 4);
        all
    }

    fn told(present: bool, revision: u64) -> Option<Told> {
        Some(Told {
            present,
            revision: Some(revision),
        })
    }

    #[test]
    fn the_newest_answer_wins_and_silence_means_yes() {
        let users = UserAutomations::default();
        assert!(users.present("u"), "nothing heard");
        users.heard("u", told(false, 3));
        assert!(!users.present("u"));
        assert!(users.present("v"), "another user");
        // A header read before the change, arriving after its notice.
        let notice = Notice {
            user_id: "u".into(),
            present: true,
            revision: 4,
        };
        let accepted = Accepted {
            accepted: true,
            revision: 4,
        };
        assert_eq!(users.notice(&notice), accepted);
        users.heard("u", told(false, 3));
        assert!(users.present("u"));
        users.heard("u", told(false, 5));
        assert!(!users.present("u"));
        for unreadable in [None, Told::parse(r#"{"present":false}"#), Told::parse("x")] {
            users.heard("u", unreadable);
            assert!(users.present("u"), "{unreadable:?}");
            users.heard("u", told(false, 4));
            assert!(users.present("u"), "an older answer never decides");
            users.heard("u", told(false, 5));
            assert!(!users.present("u"), "the same one again does");
        }
    }
}
