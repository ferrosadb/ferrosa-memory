//! The enhanced-security mode installs once (GAP-10). Its own test binary, so
//! this process starts with nothing installed and only this test installs.

use ferrosa_memory_core::enhanced_security::{self, ModeError, Settings, Source};

#[test]
fn install_is_once_and_never_flips() {
    let single = Settings {
        enabled: false,
        source: Source::Default,
    };
    enhanced_security::install(single).expect("first install");
    enhanced_security::install(single).expect("the same value again is not a conflict");

    let error = enhanced_security::install(Settings {
        enabled: true,
        source: Source::Env,
    })
    .expect_err("a second, different value must refuse");
    assert_eq!(
        error,
        ModeError::Conflict {
            running: false,
            asked: true
        }
    );
    assert_eq!(
        enhanced_security::settings(),
        Ok(single),
        "the refused install changed nothing"
    );
}
