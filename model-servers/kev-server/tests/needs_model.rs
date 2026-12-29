//! The real program with real weights, on a loopback port of its own.
//!
//! `KEV_DIR` names the 4-bit export. A build without a GPU backend runs on the
//! CPU, which takes minutes.

mod needs_model {
    use model_http::testing::{Program, required};
    use serde_json::{Value, json};

    const GPU: bool = cfg!(any(feature = "metal", feature = "cuda"));

    struct Server {
        program: Program,
        client: reqwest::blocking::Client,
    }

    impl Server {
        fn start() -> Self {
            let model = required("KEV_DIR");
            let mut args = vec!["--model", model.as_str()];
            if !GPU {
                args.push("--cpu");
            }
            Self {
                program: Program::start(env!("CARGO_BIN_EXE_ferrosa-kev-server"), &args),
                client: reqwest::blocking::Client::builder()
                    .timeout(None)
                    .build()
                    .unwrap(),
            }
        }

        fn ask(&self, state: &Value, questions: &[&str]) -> (u16, Value) {
            let question = |text: &&str| json!({"type": "noul", "instructions": text});
            let questions: serde_json::Map<_, _> = questions
                .iter()
                .enumerate()
                .map(|(i, text)| (format!("q{i}"), question(text)))
                .collect();
            let body = json!({"model": "kev-9b", "state": state, "questions": questions});
            let request = self.client.post(self.program.url("/v1/systemone"));
            let reply = request.json(&body).send().unwrap();
            (reply.status().as_u16(), reply.json().unwrap())
        }
    }

    #[test]
    fn answers_every_question_and_refuses_what_does_not_fit() {
        let server = Server::start();
        let state = json!("Zoë moved to Kraków in May and sold her bicycle.");
        let questions = ["Did Zoë move to Kraków?", "Did Zoë buy a car?"];
        let (status, reply) = server.ask(&state, &questions);
        assert_eq!(status, 200, "{reply}");
        let noul = |key: &str| {
            assert_eq!(reply["answers"][key]["type"], "noul");
            reply["answers"][key]["noul"].as_f64().unwrap()
        };
        assert!(noul("q0") > 0.5 && noul("q1") < 0.5, "{reply}");
        assert!(reply["usage"]["input_tokens"].as_u64().unwrap() > 10);

        // Within the limit in bytes, over the limit in tokens.
        let (status, long) = server.ask(&json!("rain ".repeat(9000)), &questions);
        assert_eq!(status, 413, "{long}");
        assert_eq!(long["error"]["code"], "too_large");
        let (_, again) = server.ask(&state, &questions);
        assert_eq!(again["answers"], reply["answers"]);
    }
}
