//! The shared catalogue loads, every redact pattern finds its sample, and
//! assigned values are found whole in every form. Samples are assembled
//! from pieces so this file does not itself trip a secret scanner.

use super::*;

/// What `find` covers, as strings.
fn found(text: &str) -> Vec<&str> {
    find(text).iter().map(|f| &text[f.start..f.end]).collect()
}

#[test]
fn catalogue_loads_with_unique_ids_and_known_uses() {
    let engine = Engine::load(CATALOGUE_JSON).expect("catalogue");
    let mut ids = std::collections::BTreeSet::new();
    for p in &engine.catalogue.token_patterns {
        assert!(ids.insert(p.id.as_str()), "duplicate id {}", p.id);
        assert!(
            !p.uses.is_empty() && p.uses.iter().all(|u| u == "scan" || u == "redact"),
            "{}",
            p.id
        );
    }
    assert!(!engine.catalogue.secret_keys.is_empty());
}

#[test]
fn an_unknown_character_class_is_refused_at_load() {
    let bad = CATALOGUE_JSON.replacen("\"require\": [\"digit\"]", "\"require\": [\"digits\"]", 1);
    assert_ne!(
        bad, CATALOGUE_JSON,
        "the catalogue has a require to corrupt"
    );
    let leaked: &'static str = Box::leak(bad.into_boxed_str());
    assert!(Engine::load(leaked).is_err());
}

/// One sample secret per redact pattern, in context.
fn samples() -> Vec<(&'static str, String, String)> {
    let s = |id: &'static str, secret: String, ctx: &str| {
        (id, secret.clone(), ctx.replace("{}", &secret))
    };
    vec![
        s(
            "AWS_ACCESS_KEY",
            ["AK", "IAIOSFODNN7EXAMPLE"].concat(),
            "key {} here",
        ),
        s(
            "AWS_SECRET",
            ["wJalrXUtnFEMI/K7MDENG/", "bPxRfiCYEXAMPLEKEY"].concat(),
            "aws_secret = \"{}\"",
        ),
        s(
            "GCP_KEY",
            ["AI", "zaSyA0123456789abcdefghijklmnopqrstuv"].concat(),
            "k {} k",
        ),
        s(
            "GCP_OAUTH",
            [
                "1234-",
                "abcdefghijklmnopqrstuvwxyz012345",
                ".apps.googleusercontent.com",
            ]
            .concat(),
            "id {}",
        ),
        s(
            "GITHUB_PAT",
            ["gh", "p_", "0123456789abcdefghijABCDEFGHIJ012345"].concat(),
            "t {} t",
        ),
        s(
            "GITHUB_OAUTH",
            ["gh", "o_", "0123456789abcdefghijABCDEFGHIJ012345"].concat(),
            "t {} t",
        ),
        s(
            "GITHUB_APP_TOKEN",
            ["gh", "s_", "0123456789abcdefghijABCDEFGHIJ012345"].concat(),
            "t {} t",
        ),
        s(
            "GITHUB_FINE_PAT",
            ["github", "_pat_", "11ABCDEFG0123456789_abcdef"].concat(),
            "t {} t",
        ),
        s(
            "ANTHROPIC_KEY",
            ["sk-", "ant-api03-abcdefghijklmnopqrstuvwx"].concat(),
            "k {} k",
        ),
        s(
            "OPENAI_KEY",
            ["sk-", "proj-abcdefghij0123456789XYZ_tail"].concat(),
            "k {} k",
        ),
        s(
            "SLACK_TOKEN",
            ["xo", "xb-1234-5678-abcdefghij"].concat(),
            "t {} t",
        ),
        s(
            "STRIPE_KEY",
            ["sk", "_live_abcdefghijklmnopqrstuvwx"].concat(),
            "k {} k",
        ),
        s(
            "GITLAB_PAT",
            ["gl", "pat-abcdefghij0123456789"].concat(),
            "t {} t",
        ),
        s(
            "CLOUDFLARE_TOKEN",
            ["cf", "at_0123456789abcdefghijklmnop"].concat(),
            "t {} t",
        ),
        s(
            "NPM_TOKEN",
            ["np", "m_0123456789abcdefghijABCDEFGHIJ012345"].concat(),
            "t {} t",
        ),
        s(
            "HUGGINGFACE_TOKEN",
            ["h", "f_0123456789abcdefghijABCDEFGHIJ"].concat(),
            "t {} t",
        ),
        s(
            "PRIVATE_KEY_BLOCK",
            [
                "-----BEGIN OPENSSH ",
                "PRIVATE KEY-----\nb3Bl\n-----END OPENSSH ",
                "PRIVATE KEY-----",
            ]
            .concat(),
            "key:\n{}\nafter",
        ),
        s(
            "JWT",
            ["ey", "JhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abcdefghij"].concat(),
            "jwt {} .",
        ),
        s(
            "URL_CREDENTIALS",
            "s3cr3t-pw".to_owned(),
            "postgres://app:{}@db.internal:5432/x",
        ),
        s(
            "AUTH_HEADER",
            "abc.def.ghi123".to_owned(),
            "Authorization: Bearer {}",
        ),
        s(
            "BEARER_TOKEN",
            "a1b2c3d4e5".to_owned(),
            "curl -H 'x: y' bearer {} done",
        ),
        s(
            "GENERIC_KEY",
            "Zx9Qw3Er5Ty7Ui9Op1As3Df5Gh7Jk9Lz2Xc4".to_owned(),
            "use {} then",
        ),
    ]
}

/// Every pattern the scrub redacts with has a sample here (a new pattern
/// without one fails this), and each sample is found exactly.
#[test]
fn every_redact_pattern_finds_its_sample() {
    let redact: std::collections::BTreeSet<&str> = token_patterns()
        .filter(|p| p.uses.iter().any(|u| u == "redact"))
        .map(|p| p.id.as_str())
        .collect();
    let sampled: std::collections::BTreeSet<&str> =
        samples().iter().map(|(id, _, _)| *id).collect();
    assert_eq!(redact, sampled, "every redact pattern needs a sample");
    for (id, secret, text) in samples() {
        // Found by its own pattern, not merely covered by another one.
        let own = token_spans(&text)
            .into_iter()
            .any(|f| f.id == id && text[f.start..f.end].contains(secret.as_str()));
        assert!(own, "{id} did not find its sample in {text:?}");
        let got = find(&text);
        assert!(
            got.iter()
                .any(|f| text[f.start..f.end].contains(secret.as_str())),
            "{id} sample not redacted in {text:?}: {:?}",
            found(&text)
        );
    }
}

/// Multi-word values are found whole, in every form.
#[test]
fn assigned_values_are_found_whole_in_every_form() {
    let v = "correct horse battery staple";
    for (text, want) in [
        (format!("password={v}"), v),
        (format!("password=\"{v}\""), v),
        (format!("password='{v}'"), v),
        (format!("{{\"password\": \"{v}\", \"user\": \"bob\"}}"), v),
        (format!("db:\n  password: {v}\n  user: bob"), v),
        (format!("passphrase: \"{v}\""), v),
        (format!("secret: '{v}'"), v),
        (format!("export DB_PASSWORD=\"{v}\""), v),
        (format!("export DB_PASSWORD='{v}'"), v),
        (format!("export DB_PASSWORD={v}"), v),
        (format!("mysql --password \"{v}\" -h db"), v),
        (format!("tool --passphrase '{v}'"), v),
        (format!("tool --secret={v}"), v),
        (format!("tool --password {v}"), v),
        (format!("ALTER ROLE app WITH PASSWORD = '{v}'"), v),
        (format!("\"clientSecret\":\"{v}\""), v),
    ] {
        assert_eq!(found(&text), vec![want], "{text:?}");
    }
}

#[test]
fn quoted_values_honour_escapes_and_unterminated_ends_with_its_line() {
    assert_eq!(
        found(r#"{"password": "a \"b\" c", "x": 1}"#),
        vec![r#"a \"b\" c"#]
    );
    assert_eq!(found("PASSWORD = 'it''s mine' rest"), vec!["it''s mine"]);
    assert_eq!(
        found("password: \"open ended\nnext line"),
        vec!["open ended"]
    );
    assert_eq!(found("password: \"two\nlines\" x"), vec!["two\nlines"]);
    for quotes in ["\"\"\"", "'''"] {
        let text = format!("password = {quotes}a \"b\"\n\nc{quotes}\nnext");
        assert_eq!(found(&text), vec!["a \"b\"\n\nc"], "{text}");
        let text = format!("password = {quotes}open\nnext");
        assert_eq!(found(&text), vec!["open"], "{text}");
    }
    assert_eq!(
        found("PASSWORD = $$dollar quoted$$ x"),
        vec!["dollar quoted"]
    );
}

/// After a quoted (JSON) key an unquoted value ends at the next `,` `}` or
/// `]`, not the end of the line, so the next field is kept.
#[test]
fn an_unquoted_json_value_ends_at_the_next_field() {
    assert_eq!(
        found(r#"{"password": hunter two, "user": "bob"}"#),
        vec!["hunter two"]
    );
}

#[test]
fn a_key_in_emphasis_is_a_key() {
    for text in [
        "**Password**: hunter two",
        "**Password:** hunter two",
        "`password`: hunter two",
    ] {
        assert!(found(text)[0].ends_with("hunter two"), "{text}");
    }
}

/// Paths, addresses and long names have the shape of a mixed-case key.
#[test]
fn names_are_no_keys_and_a_key_among_names_is() {
    for text in [
        "in /Volumes/Archive/Projects2026/Harbor/plans/crane",
        "https://example.com/wiki/Projects2026/HarborCranePlansOverview",
        "call handleIncomingWebSocketConnectionV2Retry first",
        "2026-12-29-Meeting-Notes-Harbor-Project-v2",
        "tests/snapshots/T2_x86_64_unknown_linux_gnu_Archive",
        "https://github.com/example/utf8_iter/blob/master/COPYRIGHT-2026-Final",
        "https://example.org/advisories/RUSTSEC-2024-0375-Unmaintained-Crate",
        "/usr/share/doc/Python3.12/Documentation/HowTo2/Regex",
        "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256_Then_More",
        "ECDHE-ECDSA-AES256-GCM-SHA384-Preferred",
        "aws_lc_0_32_0_EVP_PKEY_CTX_set_rsa_keygen_bits",
    ] {
        assert_eq!(found(text), Vec::<&str>::new(), "{text}");
    }
    let key = "Zx9Qw3Er5Ty7Ui9Op1As3Df5Gh7Jk9Lz2Xc4";
    let text = format!("/Volumes/Archive/Projects/Harbor/plans/documents/crane/lifting/{key}");
    assert!(found(&text).iter().any(|found| found.ends_with(key)));
    assert!(
        found(&format!(
            "x {}/K7MDENG/{}",
            "wJalrXUtnFEMI", "bPxRfiCYEXAMPLEKEY"
        ))
        .len()
            == 1
    );
}

/// Keys of letters and digits, made with a fixed sequence of numbers.
#[test]
fn random_keys_seldom_pass_for_names() {
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut state = 1_u64;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        char::from(alphabet[(state >> 33) as usize % alphabet.len()])
    };
    let classes = ["upper", "lower", "digit"].map(String::from);
    let keys: Vec<String> = (0..5_000)
        .map(|_| (0..32).map(|_| next()).collect::<String>())
        .filter(|key| has_classes(key, &classes))
        .collect();
    assert!(keys.len() > 4_900, "nearly all have a digit");
    let missed = keys.iter().filter(|key| find(key).is_empty()).count();
    assert!(missed <= 50, "{missed} of {}", keys.len());
}

/// The text of one long line is not read again for every name in it.
#[test]
fn what_is_read_for_one_name_is_bounded() {
    let text = "Password: ask the desk for it. ".repeat(10_000);
    let (names, most) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
    let found = find_judged(&text, |found| {
        names.set(names.get() + 1);
        most.set(most.get().max(found.value.len()));
        None
    });
    assert_eq!((names.get(), found.len()), (10_000, 0));
    assert!(most.get() <= 8 * 1024, "{}", most.get());
}

#[test]
fn a_mention_of_a_key_block_does_not_take_the_rest() {
    let first = ["-----BEGIN RSA ", "PRIVATE KEY-----"].concat();
    let text = format!("A file with\n{first}\nis a key.\n\nMore text.\n");
    assert_eq!(found(&text), vec![first.as_str()]);
    let body = "MIIEpAIBAAKCAQEAabcd";
    let text = format!("{first}\nProc-Type: 4,ENCRYPTED\n\n{body}\n{body}\nMore text.\n");
    let want = text.replace("\nMore text.\n", "");
    assert_eq!(found(&text), vec![want.as_str()]);
}

/// A caller may drop or narrow a value. What is in the rest is still found.
#[test]
fn a_judged_value_hides_nothing_behind_it() {
    let text = "token: see password: hunter two, then postgres://app:pw12345@db/x";
    let first = text.find("see").unwrap();
    let got = find_judged(text, |found| {
        (found.value.start != first).then(|| found.value.clone())
    });
    let got: Vec<&str> = got.iter().map(|f| &text[f.start..f.end]).collect();
    assert_eq!(got, ["hunter two, then postgres://app:pw12345@db/x"]);
    let got = find_judged(text, |_| None);
    assert_eq!(got.len(), 1);
    assert_eq!(&text[got[0].start..got[0].end], "pw12345");
}

/// A pattern that marks its secret (`s`) leaves the context readable.
#[test]
fn only_the_marked_secret_is_found_not_its_context() {
    assert_eq!(found("postgres://app:pw12345@db/x"), vec!["pw12345"]);
    assert_eq!(
        found("Authorization: Bearer abc.def.ghi123"),
        vec!["abc.def.ghi123"]
    );
}

#[test]
fn a_yaml_block_scalar_is_found_whole() {
    let text = "db:\n  password: |\n    line one\n    line two\n  user: bob\n";
    assert_eq!(found(text), vec!["    line one\n    line two"]);
}

#[test]
fn key_names_match_by_segment_or_substring() {
    for name in [
        "password",
        "DB_PASSWORD",
        "dbpassword",
        "passphrase",
        "client_secret",
        "clientSecret",
        "accessToken",
        "x-auth-token",
        "api_key",
        "apiKey",
        "API-KEY",
        "apikey",
        "aws_secret_access_key",
        "private_key",
        "credentials",
    ] {
        assert!(is_secret_key(name), "{name}");
    }
    for name in [
        "tokens",
        "output_tokens",
        "max_tokens",
        "tokenizer",
        "secretary",
        "keyboard",
        "user",
        "pwd",
    ] {
        assert!(!is_secret_key(name), "{name}");
    }
}

#[test]
fn ordinary_content_has_no_findings() {
    for text in [
        "commit 3f2a9c1e8b7d6a5f4e3d2c1b0a9f8e7d6c5b4a39 fixed it",
        "session 019dd226-447b-76c8-9c0e-2073c8dfab3f in /home/user/work/demo",
        "\"output_tokens\": 1234, \"input_tokens\": 99",
        "the token bucket refills; password reset flow",
        "cargo test -p ferrosa-memory-core --lib agent_",
        "let s = Secret::new(x); if password == other { }",
        "{\"token\": null, \"secret\": false, \"password\": {\"min\": 8}}",
        "task-0123456789abcdefghijklmnop is a slug",
        "password:",
        "",
    ] {
        assert_eq!(found(text), Vec::<&str>::new(), "{text:?}");
    }
}

#[test]
fn placeholders_are_never_found_again() {
    for text in [
        "password=[redacted]",
        "Authorization: Bearer [redacted]",
        "\"secret\": \"[redacted]\"",
        "key:\n[redacted private key]\nafter",
    ] {
        assert_eq!(found(text), Vec::<&str>::new(), "{text:?}");
    }
}

#[test]
fn overlapping_findings_merge_and_a_key_block_keeps_its_id() {
    let key = [
        "-----BEGIN RSA ",
        "PRIVATE KEY-----\nMIIE\n-----END RSA ",
        "PRIVATE KEY-----",
    ]
    .concat();
    // The assigned value starts before the key block, so the merged
    // finding starts as the assignment and must take the key block's id.
    let text = format!("private_key: \"pem {key}\"");
    let got = find(&text);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].id, PRIVATE_KEY_BLOCK);
}
