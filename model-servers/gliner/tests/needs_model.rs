//! The real program with real weights, on a loopback port of its own.
//!
//! `cargo nextest run --profile needs_model` with `GLINER_MODEL_DIR` naming an
//! FP16 export and `ORT_DYLIB_PATH` naming an ONNX Runtime library. The profile
//! `needs_tagger` also needs `RELATION_TAGGER`, a file for `--tagger`.

mod server {
    use model_http::testing::{Program, required};
    use serde_json::{Value, json};
    use std::process::Command;

    pub const PROGRAM: &str = env!("CARGO_BIN_EXE_ferrosa-gliner-server");

    pub struct Server {
        program: Program,
        client: reqwest::blocking::Client,
    }

    impl Server {
        /// With `options` besides the ones every test needs.
        pub fn start(options: &[&str]) -> Self {
            Self::run(Command::new(PROGRAM).args(options))
        }

        pub fn run(program: &mut Command) -> Self {
            program
                .args(["--model-name", "gliner"])
                .args(["--model", &required("GLINER_MODEL_DIR")])
                .args(["--onnxruntime", &required("ORT_DYLIB_PATH")]);
            Self {
                program: Program::run(program),
                client: reqwest::blocking::Client::new(),
            }
        }

        pub fn revision(&self) -> String {
            let reply = self.client.get(self.program.url("/healthz")).send();
            let reply: Value = reply.unwrap().json().unwrap();
            reply["revision"].as_str().unwrap().to_owned()
        }

        pub fn send(&self, text: &str, labels: &[&str], relations: Value) -> (u16, Value) {
            let body = json!({"model": "gliner", "text": text, "labels": labels,
                "relations": relations});
            let request = self.client.post(self.program.url("/v1/ner"));
            let reply = request.json(&body).send().unwrap();
            (reply.status().as_u16(), reply.json().unwrap())
        }

        pub fn ask(
            &self,
            text: &str,
            labels: &[&str],
            relations: Value,
        ) -> (Vec<Value>, Vec<Value>) {
            let (status, reply) = self.send(text, labels, relations);
            assert_eq!(status, 200);
            let list = |name: &str| reply[name].as_array().expect("always a list").clone();
            let (entities, relations) = (list("entities"), list("relations"));
            for span in entities.iter().chain(&relations) {
                let at = |name: &str| usize::try_from(span[name].as_u64().unwrap()).unwrap();
                assert_eq!(text.get(at("start")..at("end")), span["text"].as_str());
            }
            (entities, relations)
        }
    }
}

mod needs_model {
    use crate::server::{PROGRAM, Server};
    use model_http::testing::required;
    use serde_json::{Value, json};
    use std::process::Command;

    /// The fillers as `role=text`, in role order.
    fn filled(relations: &[Value], roles: &[&str]) -> Vec<String> {
        let role = |role: &&str| {
            let mut found = relations.iter().filter(|r| r["role"] == *role);
            let text = found.next().map(|r| r["text"].as_str().unwrap());
            assert!(found.next().is_none(), "{role} is filled twice");
            text.map(|text| format!("{role}={text}"))
        };
        roles.iter().filter_map(role).collect()
    }

    #[test]
    fn finds_entities_pairs_and_three_role_relations() {
        let server = Server::start(&[]);
        let pair = ["head", "tail"];
        let works = json!([{"name": "works for", "roles": pair}]);

        // Offsets count bytes: "ë", "Ł", "ó" and "é" take two each.
        let text = "Zoë Łukasiewicz works for Café Müller in Kraków.";
        let labels = ["person", "organization", "location"];
        let (entities, relations) = server.ask(text, &labels, works.clone());
        let found = |label: &str, name: &str| {
            let mut entities = entities.iter();
            entities.any(|e| e["label"] == label && e["text"] == name)
        };
        assert!(found("person", "Zoë Łukasiewicz"), "{entities:?}");
        assert!(found("location", "Kraków"), "{entities:?}");
        assert_eq!(
            filled(&relations, &pair),
            ["head=Zoë Łukasiewicz", "tail=Café Müller"]
        );
        assert!(relations.iter().all(|r| r["source"] == "gliner"));

        // Three roles, no labels: the entity list is there and empty.
        let roles = ["agent", "action", "object"];
        let event = json!([{"name": "event", "roles": roles}]);
        let (entities, relations) = server.ask("Maria repaired the old bicycle.", &[], event);
        assert!(entities.is_empty());
        let filled = filled(&relations, &roles);
        assert_eq!(filled.len(), 3, "{relations:?}");
        assert_eq!(filled[..2], ["agent=Maria", "action=repaired"]);
        assert!(filled[2].ends_with("bicycle"));

        // Labels only: the relation list is there and empty.
        let (entities, relations) = server.ask("Kim lives in Oslo.", &["person"], json!([]));
        assert_eq!(entities[0]["text"], "Kim");
        assert!(relations.is_empty());
    }

    /// Few words and many tokens: without a limit in tokens each of these took
    /// several gigabytes. GLiNER2.5 reads them in windows, GLiNER2 refuses them.
    #[test]
    fn dense_text_is_read_in_windows_or_refused() {
        let windows = std::path::Path::new(&required("GLINER_MODEL_DIR"))
            .join("boundary_manifest.json")
            .exists();
        let server = Server::start(&[]);
        let labels = ["person", "location"];
        let data = |size: usize| -> String {
            let mut state = 7_u32;
            let mut next = || {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                char::from(b'a' + u8::try_from((state >> 16) % 26).unwrap())
            };
            (0..size).map(|_| next()).collect()
        };
        let words: Vec<_> = (0..90).map(|at| data(80 + at % 3)).collect();
        let words = format!("Kim lives in Oslo. {}", words.join(" "));
        let run = data(4000);
        let unread = format!("Kim {run}");
        if !windows {
            let short_words = "q ".repeat(1600);
            for text in [&words, &unread, &short_words] {
                assert_eq!(server.send(text, &labels, json!([])).0, 413);
            }
            return;
        }
        let (entities, _) = server.ask(&words, &labels, json!([]));
        assert!(entities.iter().any(|e| e["text"] == "Oslo"));

        // One run of 7000 tokens, which is no word in this script.
        let chinese =
            "今天天气很好我和朋友一起去了北京的公园散步然后在一家小餐馆吃了午饭".repeat(300);
        let (entities, _) = server.ask(&chinese, &labels, json!([]));
        assert!(entities.iter().any(|e| e["text"] == "北京"));

        // No model could find a name in this, and the reply says so.
        let (status, reply) = server.send(&unread, &labels, json!([]));
        assert_eq!(status, 200);
        let range = json!([{"start": 4, "end": 4 + run.len()}]);
        assert_eq!(reply["unread"], range);
    }

    /// With telemetry on, ONNX Runtime writes a device id, a queue of events
    /// and a web cache below the home directory. The environment is cleared
    /// because the library is silent by itself on a CI machine.
    #[test]
    fn onnx_runtime_leaves_nothing_in_the_home_directory() {
        let home = tempfile::tempdir().unwrap();
        let mut program = Command::new(PROGRAM);
        program
            .env_clear()
            .env("HOME", home.path())
            .env("CFFIXED_USER_HOME", home.path()) // What macOS frameworks use.
            .env("ORT_DISABLE_TELEMETRY", "0");
        let server = Server::run(&mut program);
        let (entities, _) = server.ask("Kim lives in Oslo.", &["person"], json!([]));
        assert_eq!(entities.len(), 1);
        drop(server);
        let left: Vec<_> = std::fs::read_dir(home.path()).unwrap().collect();
        assert!(left.is_empty(), "{left:?}");
    }
}

mod needs_tagger {
    use crate::server::Server;
    use gliner_server::tagger::ACTION;
    use model_http::testing::required;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    /// Role, text and score of what the tagger found for `name`.
    fn tagged(relations: &[Value], name: &str) -> Vec<Value> {
        let own = relations.iter().filter(|r| r["source"] == "tagger");
        let named = own.filter(|r| r["name"] == name);
        named
            .map(|r| json!([r["role"], r["text"], r["score"]]))
            .collect()
    }

    #[test]
    fn adds_what_the_grammar_says() {
        let file = required("RELATION_TAGGER");
        let sha256 = Sha256::digest(std::fs::read(&file).unwrap());
        let sha256: String = sha256.iter().map(|byte| format!("{byte:02x}")).collect();
        let server = Server::start(&["--tagger", &file, "--tagger-sha256", &sha256]);
        assert!(server.revision().ends_with(&format!("+{sha256}")));

        let pair = ["head", "tail"];
        let asked = json!([
            {"name": "signed up for", "roles": pair},
            {"name": "works for", "roles": pair},
            {"name": "action", "roles": ACTION},
        ]);
        let text = "Zoë: I signed up for a pottery class.";
        let (_, relations) = server.ask(text, &["person"], asked.clone());
        assert_eq!(
            tagged(&relations, "action"),
            [
                json!([ACTION[0], "I", 1.0]),
                json!([ACTION[1], "signed up for", 1.0]),
                json!([ACTION[2], "a pottery class", 1.0]),
            ]
        );
        assert_eq!(
            tagged(&relations, "signed up for"),
            [
                json!(["head", "I", 1.0]),
                json!(["tail", "a pottery class", 1.0])
            ]
        );
        assert!(tagged(&relations, "works for").is_empty());

        let denied = "Zoë: I never signed up for a pottery class.";
        let (_, relations) = server.ask(denied, &["person"], asked);
        assert!(relations.iter().all(|r| r["source"] == "gliner"));
    }
}
