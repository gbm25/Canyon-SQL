//! The flags of `#[canyon_sql::main]`: which step the program's arguments ask for.

use crate::planning::conflict::ANSWER_FLAG;

/// The step a `#[canyon_sql::main]` flag asks for. It runs instead of the app's body.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnDemand {
    /// `--canyon-plan`: runs [`plan`](super::plan) and prints it.
    Plan,
    /// `--canyon-run`: [`run`](super::run).
    Run,
    /// `--canyon-interactive`: [`interactive`](super::interactive).
    Interactive,
}

/// The flags of `#[canyon_sql::main]`, and the step each one runs.
const FLAGS: [(&str, OnDemand, &str); 3] = [
    (
        "--canyon-plan",
        OnDemand::Plan,
        "show what would change, change nothing",
    ),
    (
        "--canyon-run",
        OnDemand::Run,
        "apply the changes, then exit",
    ),
    (
        ANSWER_FLAG,
        OnDemand::Interactive,
        "ask about the conflicts, apply, then exit",
    ),
];

/// Every argument that starts with this is Canyon's, so a typo is an error and isn't
/// left to the app.
const FLAG_PREFIX: &str = "--canyon-";

/// The step `args` asks for (the program's arguments without its name). Arguments after
/// `--` belong to the app. Giving the same flag twice is fine.
///
/// # Errors
/// The message to print for an unknown `--canyon-` argument, or for two different flags.
#[doc(hidden)]
pub fn __on_demand_flag<I>(args: I) -> Result<Option<OnDemand>, String>
where
    I: IntoIterator,
    I::Item: AsRef<std::ffi::OsStr>,
{
    let mut found: Option<(&str, OnDemand)> = None;
    for arg in args {
        let raw = arg.as_ref();
        if raw == "--" {
            break;
        }
        if !raw.as_encoded_bytes().starts_with(FLAG_PREFIX.as_bytes()) {
            continue;
        }
        // An argument that isn't UTF-8 can't be a flag, but it has Canyon's prefix, so
        // it's an error like a typo
        let known = (raw.to_str()).and_then(|arg| FLAGS.iter().find(|(flag, ..)| *flag == arg));
        let Some(&(flag, step, _)) = known else {
            return Err(unknown_flag(&raw.to_string_lossy()));
        };
        match found {
            Some((first, other)) if other != step => {
                return Err(format!("Use only one of `{first}` and `{flag}`."));
            }
            _ => found = Some((flag, step)),
        }
    }
    Ok(found.map(|(_, step)| step))
}

/// The message for an unknown `--canyon-` argument: the flag it looks like, or else every
/// flag with what it does.
fn unknown_flag(arg: &str) -> String {
    use std::fmt::Write as _;
    let lower = arg.to_lowercase();
    let close = FLAGS
        .iter()
        .map(|(flag, ..)| (edit_distance(&lower, flag), *flag))
        .min()
        .filter(|(distance, _)| *distance <= 2);
    if let Some((_, flag)) = close {
        return format!("Unknown flag `{arg}`. Did you mean `{flag}`?");
    }
    let width = FLAGS.iter().map(|(flag, ..)| flag.len()).max().unwrap_or(0);
    let mut out = format!("Unknown flag `{arg}`. Canyon's flags:");
    for (flag, _, does) in FLAGS {
        let _ = write!(out, "\n  {flag:width$}  {does}");
    }
    out
}

/// Levenshtein distance, counted in chars. `canyon_entities` has its own copy, for typos
/// in `canyon_column` options. It doesn't depend on any Canyon crate and it's only a
/// dev-dependency here, so neither crate can hold a copy for both.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (above + 1)
                .min(row[j] + 1)
                .min(diagonal + usize::from(ca != *cb));
            diagonal = above;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flag(args: &[&str]) -> Result<Option<OnDemand>, String> {
        __on_demand_flag(args)
    }

    #[test]
    fn each_flag_picks_its_step() {
        assert_eq!(flag(&[]), Ok(None));
        assert_eq!(flag(&["--canyon-plan"]), Ok(Some(OnDemand::Plan)));
        assert_eq!(flag(&["--canyon-run"]), Ok(Some(OnDemand::Run)));
        assert_eq!(
            flag(&["--canyon-interactive"]),
            Ok(Some(OnDemand::Interactive))
        );
    }

    #[test]
    fn the_flag_can_sit_among_the_app_arguments() {
        assert_eq!(
            flag(&["-v", "--canyon-run", "serve", "--port=80"]),
            Ok(Some(OnDemand::Run))
        );
        assert_eq!(
            flag(&["--canyon-plan", "--canyon-plan"]),
            Ok(Some(OnDemand::Plan))
        );
        assert_eq!(flag(&["--canyon", "-canyon-run", "canyon-plan"]), Ok(None));
    }

    #[test]
    fn arguments_after_a_double_dash_are_the_app_ones() {
        assert_eq!(flag(&["--", "--canyon-run"]), Ok(None));
        assert_eq!(flag(&["--", "--canyon-typo"]), Ok(None));
        assert_eq!(
            flag(&["--canyon-plan", "--", "--canyon-run"]),
            Ok(Some(OnDemand::Plan))
        );
    }

    #[test]
    fn a_misspelled_flag_names_the_close_one() {
        for (typo, meant) in [
            ("--canyon-paln", "--canyon-plan"),
            ("--canyon-RUN", "--canyon-run"),
            ("--canyon-interactiv", "--canyon-interactive"),
        ] {
            assert_eq!(
                flag(&[typo]),
                Err(format!("Unknown flag `{typo}`. Did you mean `{meant}`?"))
            );
        }
    }

    #[test]
    fn an_unknown_flag_lists_every_flag() {
        for typo in ["--canyon-plan=yes", "--canyon-", "--canyon-migrate"] {
            assert_eq!(
                flag(&[typo]),
                Err(format!(
                    "Unknown flag `{typo}`. Canyon's flags:\n  \
                     --canyon-plan         show what would change, change nothing\n  \
                     --canyon-run          apply the changes, then exit\n  \
                     --canyon-interactive  ask about the conflicts, apply, then exit"
                ))
            );
        }
    }

    #[test]
    fn edit_distance_counts_single_char_edits() {
        assert_eq!(edit_distance("", ""), 0);
        assert_eq!(edit_distance("plan", "plan"), 0);
        assert_eq!(edit_distance("paln", "plan"), 2);
        assert_eq!(edit_distance("run", "rn"), 1);
        assert_eq!(edit_distance("", "run"), 3);
    }

    #[test]
    fn two_different_flags_are_an_error() {
        assert_eq!(
            flag(&["--canyon-plan", "--canyon-run"]),
            Err("Use only one of `--canyon-plan` and `--canyon-run`.".to_owned())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_canyon_argument_is_an_error() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let args = [
            OsStr::from_bytes(b"--canyon-\xff"),
            OsStr::new("--canyon-run"),
        ];
        let error = __on_demand_flag(args).expect_err("a non-UTF-8 `--canyon-` argument");
        assert!(
            error.starts_with("Unknown flag `--canyon-\u{fffd}`."),
            "{error}"
        );
        // Without the prefix it belongs to the app
        let args = [OsStr::from_bytes(b"\xff"), OsStr::new("--canyon-run")];
        assert_eq!(__on_demand_flag(args), Ok(Some(OnDemand::Run)));
    }
}
