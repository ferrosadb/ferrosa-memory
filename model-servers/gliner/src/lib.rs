//! Entities and relations from text, with a GLiNER model on ONNX Runtime.
//!
//! `POST /v1/ner` takes a text, the entity labels to look for and the
//! relations to look for, each with its role names. It answers with byte spans
//! into that text.
//!
//! | module | what it holds |
//! |---|---|
//! | [`files`] | finding the model export and checking its files |
//! | [`runtime`] | finding and loading the ONNX Runtime library |
//! | [`engine`] | the two GLiNER architectures behind one call |
//! | [`extract`] | what the model found, turned into entities and relations |
//! | [`tagger`] | relations from grammar, when the operator adds its weights |
//! | [`service`] | requests, limits and replies |
//! | [`windows`] | what the model reads at once, counted in tokens |

pub mod engine;
pub mod extract;
pub mod files;
pub mod runtime;
pub mod service;
pub mod tagger;
pub mod windows;
