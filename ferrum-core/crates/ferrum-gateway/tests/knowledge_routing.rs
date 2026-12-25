//! Open knowledge questions are cloud candidates; nothing else about the policy changes.

use ferrum_gateway::{routing::assess_turn, types::Message};

fn complex(text: &str) -> bool {
    assess_turn(&[Message { role: "user".to_string(), content: text.to_string() }]).complex
}

#[test]
fn knowledge_questions_need_depth_and_smalltalk_does_not() {
    for text in ["Wer war Ada Lovelace?", "Erzähl mir was über Rust.", "Kennst du The Last Caretaker?"] {
        assert!(complex(text), "{text}");
    }
    for text in ["Hallo, wie geht es dir?", "Meine Grafikkarte ist laut.", "Ich kenne das Spiel."] {
        assert!(!complex(text), "{text}");
    }
}
