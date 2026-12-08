//! Live check against a real llama.cpp server.
//!
//! Requires `FERROSA_TEST_EMBED_URL` pointing at a running `llama-server` with
//! an embedding model loaded:
//!
//! ```text
//! llama-server -m nomic-embed-text-v2-moe.Q4_K_M.gguf --embeddings --port 11435
//! FERROSA_TEST_EMBED_URL=http://127.0.0.1:11435 \
//!   cargo nextest run --profile needs_embed_server -p ferrosa-memory-core --test llamacpp_live
//! ```
//!
//! The `needs_embed_server` module keeps it out of the default run and out of
//! the cluster profiles: those provision a Cassandra-compatible cluster, not a
//! model server. Run under its own profile without the variable, it fails
//! naming the variable rather than passing without asking anything.
//!
//! It exists because every other test in this area uses a hand-written fixture,
//! and a fixture only proves the client matches what its AUTHOR believed the
//! server does. This one asks the server.

mod needs_embed_server {
    use ferrosa_memory_core::config::EmbeddingConfig;
    use ferrosa_memory_core::embedding::{EmbeddingClient, EmbeddingTask};

    #[tokio::test]
    async fn llamacpp_serves_embeddings_through_the_openai_contract() {
        let base_url = std::env::var("FERROSA_TEST_EMBED_URL").unwrap_or_else(|_| {
            panic!(
                "FERROSA_TEST_EMBED_URL is not set: this test needs a running llama-server \
                 with nomic-embed-text-v2-moe loaded (see the module docs); it runs under \
                 `cargo nextest run --profile needs_embed_server`"
            )
        });

        let config = EmbeddingConfig {
            provider: "llamacpp".into(),
            base_url,
            model: "nomic-embed-text-v2-moe".into(),
            dimensions: 768,
            ..EmbeddingConfig::default()
        };
        let client = EmbeddingClient::new(&config);

        client
            .health_check()
            .await
            .expect("llama.cpp health check must pass against /v1/models");

        let embedding = client
            .embed("deferred work task board", EmbeddingTask::Document)
            .await
            .expect("llama.cpp must return an embedding");

        assert_eq!(embedding.len(), 768, "nomic-embed-text-v2-moe is 768-dim");
        assert!(
            embedding.iter().any(|v| *v != 0.0),
            "embedding must not be all zeros"
        );
    }
}
