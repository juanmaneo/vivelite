//! The opt-in gate for crash cases.
//!
//! Hang cases run with the watchdog as their only safety net. Crash cases
//! deliberately issue invalid GPU work and can wedge or reset the device, so
//! they additionally require the operator to set [`ALLOW_CRASH_ENV`] to `1`
//! in the environment. Both `cargo xtask gpu-stress` and `hcf-runner` consult
//! [`check`] before any Vulkan object is created.
//!
//! The decision is a pure function so every branch is unit-tested on a
//! machine with no GPU; reading the environment stays at the call sites.

use std::fmt;

use crate::case::{Case, CaseKind};

/// The environment variable that confirms a crash case may run. Must be
/// exactly `1`; any other value (including `true`) is refused.
pub const ALLOW_CRASH_ENV: &str = "VIVELITE_HCF_ALLOW_CRASH";

/// A crash case was requested without the explicit opt-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrashRefused {
    /// The crash case that was refused.
    pub case: &'static str,
}

impl fmt::Display for CrashRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "refusing to run crash case {}: it deliberately triggers invalid GPU behavior \
             and must only run on an isolated device with a recovery path; \
             set {ALLOW_CRASH_ENV}=1 to confirm",
            self.case
        )
    }
}

impl std::error::Error for CrashRefused {}

/// Decides whether `case` may run, given the value of [`ALLOW_CRASH_ENV`]
/// (`None` when unset).
///
/// # Errors
///
/// [`CrashRefused`] for a crash case unless `allow_crash` is exactly `"1"`.
pub fn check(case: &Case, allow_crash: Option<&str>) -> Result<(), CrashRefused> {
    match case.kind {
        CaseKind::Hang => Ok(()),
        CaseKind::Crash if allow_crash == Some("1") => Ok(()),
        CaseKind::Crash => Err(CrashRefused { case: case.name }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::case::{case, BufferInit, Recipe};

    #[test]
    fn hang_cases_never_need_the_opt_in() {
        let hang = case("hang_host_event").unwrap();
        assert_eq!(check(hang, None), Ok(()));
        assert_eq!(check(hang, Some("0")), Ok(()));
    }

    #[test]
    fn crash_cases_are_refused_without_the_opt_in() {
        let crash = case("crash_copy").unwrap();
        assert_eq!(check(crash, None), Err(CrashRefused { case: "crash_copy" }));
    }

    #[test]
    fn crash_cases_are_refused_for_any_value_but_exactly_one() {
        let crash = case("crash_shader").unwrap();
        for value in ["", "0", "true", "yes", " 1", "1 ", "01"] {
            assert_eq!(
                check(crash, Some(value)),
                Err(CrashRefused {
                    case: "crash_shader"
                }),
                "value {value:?}"
            );
        }
    }

    #[test]
    fn crash_cases_run_when_the_opt_in_is_exactly_one() {
        let crash = case("invalid_local_array_access").unwrap();
        assert_eq!(check(crash, Some("1")), Ok(()));
    }

    #[test]
    fn the_guard_decides_by_kind_not_by_name() {
        let fixture = Case {
            name: "crash_looking_hang",
            summary: "test fixture",
            kind: CaseKind::Hang,
            shader: None,
            init: BufferInit::Default,
            recipe: Recipe::InfiniteLoop,
        };
        assert_eq!(check(&fixture, None), Ok(()));
        let fixture = Case {
            kind: CaseKind::Crash,
            name: "hang_looking_crash",
            ..fixture
        };
        assert_eq!(
            check(&fixture, None),
            Err(CrashRefused {
                case: "hang_looking_crash"
            })
        );
    }

    #[test]
    fn refusal_message_names_the_case_the_isolation_and_the_variable() {
        let text = CrashRefused { case: "crash_copy" }.to_string();
        assert!(text.contains("crash_copy"), "{text}");
        assert!(text.contains("isolated device"), "{text}");
        assert!(text.contains("VIVELITE_HCF_ALLOW_CRASH=1"), "{text}");
        assert_eq!(ALLOW_CRASH_ENV, "VIVELITE_HCF_ALLOW_CRASH");
    }
}
