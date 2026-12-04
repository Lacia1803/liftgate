//! Translate Liftgate session aliases into native harness arguments.

use std::ffi::OsString;

mod codex;
pub use codex::rewrite_codex_session_aliases;

/// Translate Claude's resume, continue and fork shortcuts.
pub fn rewrite_claude_session_aliases(args: &mut Vec<OsString>) {
    if args.first().is_some_and(|a| a == "fork") {
        let next = args.get(1);
        match next.and_then(|a| a.to_str()) {
            Some("-h" | "--help") => {
                args.remove(0);
            }
            Some("--last") => {
                args.splice(..2, ["--continue".into(), "--fork-session".into()]);
            }
            _ => {
                let has_target = next.is_some_and(|a| !a.as_encoded_bytes().starts_with(b"-"));
                args.splice(..1, ["--resume".into()]);
                args.insert(if has_target { 2 } else { 1 }, "--fork-session".into());
            }
        }
    } else {
        rewrite_resume(args, "--resume", "--resume");
    }
}

/// Translate Oh My Pi's resume and continue shortcuts.
pub fn rewrite_omp_session_aliases(args: &mut Vec<OsString>) {
    rewrite_resume(args, "--resume", "--resume");
}

/// Translate OpenCode's resume and continue shortcuts.
pub fn rewrite_opencode_session_aliases(args: &mut Vec<OsString>) {
    rewrite_resume(args, "--continue", "--session");
}

/// Translate Pi's resume and continue shortcuts.
pub fn rewrite_pi_session_aliases(args: &mut Vec<OsString>) {
    rewrite_resume(args, "--resume", "--session");
}

fn rewrite_resume(args: &mut Vec<OsString>, picker: &str, session: &str) {
    let Some(alias @ ("resume" | "continue")) = args.first().and_then(|a| a.to_str()) else {
        return;
    };
    let next = args.get(1);
    let next_str = next.and_then(|a| a.to_str());
    if matches!(next_str, Some("-h" | "--help")) {
        args.remove(0);
        return;
    }
    let (consumed, flag) = if alias == "continue" {
        (1, "--continue")
    } else if next_str == Some("--last") {
        (2, "--continue")
    } else if next.is_some_and(|a| !a.as_encoded_bytes().starts_with(b"-")) {
        (1, session)
    } else {
        (1, picker)
    };
    args.splice(..consumed, [OsString::from(flag)]);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt as _;

    #[test]
    fn resume_preserves_non_utf8_target_and_following_arguments() {
        let path = OsString::from_vec(vec![0xff]);
        for (rewrite, flag) in [
            (
                rewrite_pi_session_aliases as fn(&mut Vec<OsString>),
                "--session",
            ),
            (rewrite_opencode_session_aliases, "--session"),
            (rewrite_omp_session_aliases, "--resume"),
        ] {
            let mut args = vec!["resume".into(), path.clone(), "--verbose".into()];
            rewrite(&mut args);
            assert_eq!(
                args,
                [OsString::from(flag), path.clone(), "--verbose".into()]
            );
        }
    }
}
