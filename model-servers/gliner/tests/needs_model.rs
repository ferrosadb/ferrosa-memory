//! The real program with real weights, on a loopback port of its own.
//!
//! `cargo nextest run --profile needs_model` with `GLINER_MODEL_DIR` naming an
//! FP16 export and `ORT_DYLIB_PATH` naming an ONNX Runtime library.

mod needs_model {
    use model_http::testing::{Program, required};
    use serde_json::{Value, json};
    use std::process::Command;

    const PROGRAM: &str = env!("CARGO_BIN_EXE_ferrosa-gliner-server");

    struct Server {
        program: Program,
        client: reqwest::blocking::Client,
    }

    impl Server {
        fn start() -> Self {
            Self::run(&mut Command::new(PROGRAM))
        }

        fn run(program: &mut Command) -> Self {
            program
                .args(["--model-name", "gliner"])
                .args(["--model", &required("GLINER_MODEL_DIR")])
                .args(["--onnxruntime", &required("ORT_DYLIB_PATH")]);
            Self {
                program: Program::run(program),
                client: reqwest::blocking::Client::new(),
            }
        }

        fn ask(&self, text: &str, labels: &[&str], relations: Value) -> (Vec<Value>, Vec<Value>) {
            let body = json!({"model": "gliner", "text": text, "labels": labels,
                "relations": relations});
            let request = self.client.post(self.program.url("/v1/ner"));
            let reply = request.json(&body).send().unwrap();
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
