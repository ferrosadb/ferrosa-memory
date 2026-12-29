//! The real program with real weights, on a loopback port of its own.
//!
//! Needs a build with a GPU backend. `QRRANKER_DIR` names the model.

mod needs_model {
    use model_http::testing::{Program, required};
    use serde_json::{Value, json};

    struct Server {
        program: Program,
        client: reqwest::blocking::Client,
    }

    impl Server {
        fn start() -> Self {
            let args = ["--model", &required("QRRANKER_DIR")];
            Self {
                program: Program::start(env!("CARGO_BIN_EXE_ferrosa-qrranker-server"), &args),
                client: reqwest::blocking::Client::new(),
            }
        }

        fn rank(&self, documents: &[&str], top_n: Option<usize>) -> (u16, Value) {
            let mut body = json!({"model": "qrranker", "documents": documents,
                "query": "Where does Zoë live now?", "return_documents": false});
            if let Some(top_n) = top_n {
                body["top_n"] = top_n.into();
            }
            let request = self.client.post(self.program.url("/v1/rerank"));
            let reply = request.json(&body).send().unwrap();
            (reply.status().as_u16(), reply.json().unwrap())
        }
    }

    #[test]
    fn ranks_every_document_and_refuses_what_does_not_fit() {
        let server = Server::start();
        let documents = [
            "The bicycle needs a new chain.",
            "Zoë moved to Kraków in May and lives there now.",
            "",
        ];
        let (status, reply) = server.rank(&documents, None);
        assert_eq!(status, 200, "{reply}");
        let results = reply["results"].as_array().unwrap();
        assert_eq!(results[0]["index"], 1, "{reply}");
        let mut seen: Vec<_> = results.iter().map(|r| r["index"].as_u64()).collect();
        seen.sort_unstable();
        assert_eq!(seen, [Some(0), Some(1), Some(2)]);
        let scores: Vec<_> = results
            .iter()
            .map(|r| r["relevance_score"].as_f64().unwrap())
            .collect();
        assert!(scores.is_sorted_by(|a, b| a >= b), "{reply}");

        let (_, best) = server.rank(&documents, Some(1));
        assert_eq!(best["results"].as_array().unwrap()[..], results[..1]);

        // Within the limit in bytes, over the limit in tokens.
        let long = "rain ".repeat(40_000);
        let (status, long) = server.rank(&[documents[1], &long], None);
        assert_eq!(status, 413, "{long}");
        assert_eq!(long["error"]["code"], "too_large");
    }
}
