//! Frame pacing shared by the native window host.
//!
//! MyGo reads `MYGO_UNCAPPED` once (`internal/pacing/pacing.go`) and lets a
//! window that animates ask for its next frame as soon as the last was
//! presented. The renderer side disables display sync; the host must stop
//! sleeping until the animation deadline too.

use std::sync::OnceLock;

pub(crate) fn uncapped() -> bool {
    static UNCAPPED: OnceLock<bool> = OnceLock::new();
    *UNCAPPED.get_or_init(|| uncapped_from_env(std::env::var("MYRUST_UNCAPPED").ok().as_deref()))
}

fn uncapped_from_env(value: Option<&str>) -> bool {
    match value {
        None => false,
        Some(value) => match value.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "false" | "off" | "no" => false,
            "1" | "true" | "on" | "yes" => true,
            _ => {
                eprintln!(
                    "myrust: MYRUST_UNCAPPED={value:?} is neither 1 nor 0: frames stay paced by the display"
                );
                false
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncapped_setting_matches_mygo_pacing() {
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("off"),
            Some("no"),
        ] {
            assert!(!uncapped_from_env(value));
        }
        for value in [
            Some("1"),
            Some("true"),
            Some("on"),
            Some("yes"),
            Some(" TRUE "),
        ] {
            assert!(uncapped_from_env(value));
        }
        assert!(!uncapped_from_env(Some("2")));
    }
}
