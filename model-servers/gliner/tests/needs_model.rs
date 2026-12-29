//! The real program with real weights, on a loopback port of its own.
//!
//! `cargo nextest run --profile needs_model` with `GLINER_MODEL_DIR` naming an
//! FP16 export and `ORT_DYLIB_PATH` naming an ONNX Runtime library.

mod needs_model {
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};

    struct Server {
        process: Child,
        url: String,
        client: reqwest::blocking::Client,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            if self.process.try_wait().expect("child status").is_none() {
                self.process.kill().expect("stop the server");
                self.process.wait().expect("reap the server");
            }
        }
    }

    fn required(variable: &str) -> String {
        std::env::var(variable).unwrap_or_else(|_| panic!("{variable} is not set"))
    }

    impl Server {
        /// Start the server and read its log until the model is loaded.
        fn start() -> Self {
            let mut process = Command::new(env!("CARGO_BIN_EXE_ferrosa-gliner-server"))
                .args(["--listen", "127.0.0.1:0", "--model-name", "gliner"])
                .args(["--model", &required("GLINER_MODEL_DIR")])
                .args(["--onnxruntime", &required("ORT_DYLIB_PATH")])
                .stderr(Stdio::piped())
                .spawn()
                .expect("start the server");
            let mut url = None;
            let log = BufReader::new(process.stderr.take().expect("the log"));
            for line in log.lines() {
                let line = line.expect("a line of the log");
                if let Some((_, rest)) = line.split_once("listening on ") {
                    url = rest.split(' ').next().map(str::to_owned);
                }
                if line.contains("model loaded") {
                    break;
                }
            }
            Self {
                process,
                url: url.expect("the server gave up before listening"),
                client: reqwest::blocking::Client::new(),
            }
        }

        fn ask(&self, text: &str, labels: &[&str], relations: Value) -> (Vec<Value>, Vec<Value>) {
            let body = json!({"model": "gliner", "text": text, "labels": labels,
                "relations": relations});
            let url = format!("{}/v1/ner", self.url);
            let reply = self.client.post(url).json(&body).send().unwrap();
            assert_eq!(reply.status(), 200);
            let reply: Value = reply.json().unwrap();
            let list = |name: &str| reply[name].as_array().expect("always a list").clone();
            let (entities, relations) = (list("entities"), list("relations"));
            for span in entities.iter().chain(&relations) {
                let at = |name: &str| usize::try_from(span[name].as_u64().unwrap()).unwrap();
                assert_eq!(text.get(at("start")..at("end")), span["text"].as_str());
            }
            (entities, relations)
        }
    }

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
        let server = Server::start();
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
}
