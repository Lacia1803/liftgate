use std::ffi::OsString;

pub fn rewrite_codex_session_aliases(child_args: &mut Vec<OsString>) {
    const ROOT_VALUE_OPTS: &[&str] = &[
        "-c",
        "--config",
        "--enable",
        "--disable",
        "--remote",
        "--remote-auth-token-env",
        "-i",
        "--image",
        "--local-provider",
        "-p",
        "--profile",
        "-s",
        "--sandbox",
        "-C",
        "--cd",
        "--add-dir",
        "-a",
        "--ask-for-approval",
    ];

    let mut idx = 0usize;
    while let Some(tok) = child_args.get(idx) {
        let Some(s) = tok.to_str() else {
            return;
        };
        if s == "--" {
            return;
        }
        if matches!(s, "-r" | "--resume") {
            if let Some(slot) = child_args.get_mut(idx) {
                *slot = OsString::from("resume");
            }
            return;
        }
        if let Some(target) = s
            .strip_prefix("--resume=")
            .or_else(|| s.strip_prefix("-r="))
        {
            let target_owned = target.to_owned();
            if let Some(slot) = child_args.get_mut(idx) {
                *slot = OsString::from("resume");
            }
            if !target_owned.is_empty() {
                child_args.insert(idx + 1, OsString::from(target_owned));
            }
            return;
        }
        if s == "--continue" {
            if let Some(slot) = child_args.get_mut(idx) {
                *slot = OsString::from("resume");
            }
            child_args.insert(idx + 1, OsString::from("--last"));
            return;
        }
        if !s.starts_with('-') {
            return;
        }
        if ROOT_VALUE_OPTS.contains(&s) {
            idx += 2;
            continue;
        }
        idx += 1;
    }
}
