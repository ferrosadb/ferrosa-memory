//! Kev's scores against those of Kev's own MLX server, which ran on the same
//! export. `KEV_DIR` names the export's directory.
//!
//! `mlx_rounding` in the fixture is that server as published, `trained_rounding`
//! the same server with the model's training order, and `cuda` this crate on an
//! Ampere GPU. The cases are synthetic.
use anyhow::{Context, Result, ensure};
use model_engine::{
    Error,
    kev::{Kev, Options},
};
use serde_json::Value;
use std::path::PathBuf;

/// How closely scores must follow the fixture.
#[derive(Clone, Copy, PartialEq)]
enum Tolerance {
    /// The same arithmetic on the same kind of device.
    Exact,
    /// Another device, whose sums round differently.
    Close,
}

#[test]
fn scores_follow_the_reference() -> Result<()> {
    let dir = PathBuf::from(std::env::var_os("KEV_DIR").context("set KEV_DIR")?);
    let gpu = if cfg!(target_os = "macos") {
        ("metal", Tolerance::Exact)
    } else {
        ("cuda", Tolerance::Close)
    };
    // One after the other: each run needs the memory of a whole model.
    for (cpu, mlx_rounding, (backend, tolerance)) in [
        (false, false, gpu),
        (false, true, gpu),
        (true, false, ("cpu", Tolerance::Close)),
    ] {
        let mut kev = Kev::load(&dir, Options { cpu, mlx_rounding })?;
        assert_eq!(kev.backend(), backend);
        compare(&mut kev, mlx_rounding, tolerance)?;
        limits(&mut kev)?;
    }
    Ok(())
}

fn compare(kev: &mut Kev, mlx_rounding: bool, tolerance: Tolerance) -> Result<()> {
    let key = if mlx_rounding {
        "mlx_rounding"
    } else {
        "trained_rounding"
    };
    let (mut worst, mut total, mut count) = (0_f64, 0_f64, 0);
    for line in include_str!("kev_oracle.jsonl").lines() {
        let case: Value = serde_json::from_str(line)?;
        let questions = case["questions"].as_object().context("questions")?;
        let texts: Vec<_> = questions.values().collect();
        let scores = kev.decide(&case["state"], &texts)?.probabilities;
        assert_eq!(scores.len(), questions.len());
        for (id, actual) in questions.keys().zip(scores) {
            let expected = |key: &str| case[key][id].as_f64().context("a fixture score");
            let target = expected(key)?;
            assert!((0.0..=1.0).contains(&actual));
            worst = worst.max((actual - target).abs());
            total += (actual - target).abs();
            count += 1;
            if tolerance == Tolerance::Exact {
                assert_eq!(actual, target, "{id}");
            }
            let mut decision = target;
            if kev.backend() == "cuda" && !mlx_rounding {
                decision = expected("cuda")?;
                assert!((actual - decision).abs() < 0.001, "{id} drifted");
            }
            if kev.backend() != "cpu" {
                for threshold in [0.10, 0.50, 0.90] {
                    let (now, then) = (actual >= threshold, decision >= threshold);
                    assert_eq!(now, then, "{id} at {threshold}");
                }
            }
        }
    }
    ensure!(count > 0, "the fixture is empty");
    let mean = total / f64::from(count);
    eprintln!(
        "{} {key}: {count} scores, largest difference {worst:.4}, mean {mean:.4}",
        kev.backend()
    );
    assert!(worst < 0.05 && mean < 0.01);
    Ok(())
}

/// Impossible requests are refused, and do not disturb the next one.
fn limits(kev: &mut Kev) -> Result<()> {
    let (state, question) = (Value::from("It rains."), Value::from("Is it raining?"));
    let before = kev.decide(&state, &[&question])?;
    assert!(matches!(kev.decide(&state, &[]), Err(Error::Invalid(_))));
    let many = vec![&question; Kev::MAX_QUESTIONS + 1];
    assert!(matches!(kev.decide(&state, &many), Err(Error::Invalid(_))));
    let long = Value::from("rain ".repeat(kev.max_tokens()));
    let limit = kev.max_tokens();
    match kev.decide(&long, &[&question]) {
        Err(Error::TooLong {
            tokens, limit: l, ..
        }) => assert!(tokens > limit && l == limit),
        other => anyhow::bail!("a long state gave {other:?}"),
    }
    assert_eq!(kev.decide(&state, &[&question])?, before);
    Ok(())
}
