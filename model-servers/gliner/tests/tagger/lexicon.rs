//! A weights file for a handful of words, in the format the tagger reads.
//!
//! Real weights are learned. These say which class each word has, that a name,
//! noun or pronoun in front of a verb is its subject, and that the nearest noun
//! behind it is its object, unless a name follows a preposition.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Write;
use tempfile::NamedTempFile;

const NAME: usize = 1;
const VERB: usize = 2;
const NOUN: usize = 3;
const PRONOUN: usize = 4;
const ADJECTIVE: usize = 5;
const PREPOSITION: usize = 6;
const AUXILIARY: usize = 7;
const ADVERB: usize = 8;
const DETERMINER: usize = 9;
const PUNCTUATION: usize = 10;

const WORDS: &[(usize, &str)] = &[
    (NAME, "zoë kim kim's lee kraków"),
    (
        VERB,
        "repaired repairs calibrated owns own signed bought enjoy making give offered managed moved read",
    ),
    (
        NOUN,
        "pump sensors bike class tickets pottery lecture job boxes parts coffee tea days this",
    ),
    (PRONOUN, "i it them she"),
    (ADJECTIVE, "old spare ready"),
    (PREPOSITION, "for to of by in up"),
    (AUXILIARY, "was 've 'm is has"),
    (ADVERB, "often ago back"),
    (DETERMINER, "a the her two"),
    (PUNCTUATION, ". !"),
];

fn feature(name: &str) -> String {
    let hash = name.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    hash.to_string()
}

fn row(length: usize, answer: usize, weight: i16) -> Value {
    let row: Vec<_> = (0..length)
        .map(|i| if i == answer { weight } else { 0 })
        .collect();
    json!(row)
}

/// The weights and the base forms of a few verbs, as JSON.
pub fn weights() -> Value {
    let mut pos = json!({feature("bias"): row(12, 0, 1)});
    for (class, words) in WORDS {
        for word in words.split(' ') {
            pos[feature(&format!("w{word}"))] = row(12, *class, 50);
        }
    }
    let mut arcs = json!({feature("bias"): row(5, 0, 1)});
    for class in [NAME, NOUN, PRONOUN] {
        arcs[feature(&format!("ttrue:{class}"))] = row(5, 1, 50);
        arcs[feature(&format!("tfalse:{class}"))] = row(5, 2, 50);
    }
    // "making" in "I enjoy making pottery", which has no subject of its own.
    arcs[feature(&format!("tfalse:{VERB}"))] = row(5, 3, 100);
    arcs[feature("vtrue:making")] = row(5, 0, 100);
    // The nearest subject wins as well.
    arcs[feature("offset-1")] = row(5, 1, 20);
    for distance in 1..=9_i16 {
        arcs[feature(&format!("offset{distance}"))] = row(5, 2, 20 - distance);
    }
    // "Kraków" in "bought tickets to Kraków".
    arcs[feature(&format!("pfalse:{PREPOSITION}:{NAME}"))] = row(5, 2, 20);
    json!({"pos": pos, "arcs": arcs, "forms": {
        "repaired": ["repair"], "repairs": ["repair"], "calibrated": ["calibrate"], "owns": ["own"], "own": ["own"],
        "signed": ["sign"], "bought": ["buy"], "moved": ["move"], "read": ["read"],
        "coffee": ["coffee"], "offered": ["offer"], "managed": ["manage"],
    }})
}

/// `weights` as a file and its checksum.
pub fn file(weights: &Value) -> (NamedTempFile, String) {
    let json = weights.to_string();
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(json.as_bytes()).unwrap();
    let sha256 = Sha256::digest(json.as_bytes());
    let sha256 = sha256.iter().map(|byte| format!("{byte:02x}")).collect();
    (file, sha256)
}
