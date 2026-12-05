//! Shared instance policy for configuration, native login and backend startup.
//! Does not depend on the registry, a runtime, or a terminal implementation.
use liftgate_types::provider::{ProviderDriverKind, ProviderId, ProviderProfileConfig};
use std::path::{Path, PathBuf};

/// Returns the isolated per-instance state directory under `state_root` for `id`.
#[must_use]
pub fn provider_instance_dir(state_root: &Path, id: &ProviderId) -> PathBuf {
    state_root.join("providers").join(id.as_str())
}

/// Start from the driver's defaults, without inheriting another instance's key or CLI arguments.
#[must_use]
pub fn new_instance(id: ProviderId, driver: ProviderDriverKind) -> ProviderProfileConfig {
    let label = driver.default_instance_display_name(&id);
    let mut profile = ProviderProfileConfig::builtin(id, driver);
    profile.display_name = label;
    profile
}

/// The profile starts the gateway's own executable with default arguments in its managed
/// state location, so the gateway may launch it without a person choosing the command.
#[must_use]
pub fn uses_installation_launch(p: &ProviderProfileConfig) -> bool {
    p.command.is_none() && p.command_args.is_empty() && p.explicit_data_dir().is_none()
}

/// Dashboard login accepts only the gateway installation and its managed AGY state location.
/// Custom launch profiles remain available in the interactive CLI.
#[must_use]
pub fn supports_native_login(p: &ProviderProfileConfig) -> bool {
    p.driver == ProviderDriverKind::AgyAcp
        && uses_installation_launch(p)
        && p.proxy.is_none()
        && p.endpoint.is_none()
}

enum DirArg<'a> {
    Next,
    Inline(&'a str),
}

fn dir_arg(arg: &str) -> Option<DirArg<'_>> {
    let (flag, value) = arg
        .split_once('=')
        .map_or((arg, None), |(flag, value)| (flag, Some(value)));
    matches!(flag, "--gemini-dir" | "--gemini_dir")
        .then(|| value.map_or(DirArg::Next, DirArg::Inline))
}

/// Whether the CLI arguments override the login directory, including relative paths.
#[must_use]
pub fn has_agy_state_dir_arg(profile: &ProviderProfileConfig) -> bool {
    profile
        .command_args
        .iter()
        .any(|arg| dir_arg(arg).is_some())
}

/// Absolute state directories explicitly selected in AGY arguments. The working directory
/// for a relative argument belongs to the child and cannot be inferred from the registry.
pub fn absolute_agy_state_dirs(profile: &ProviderProfileConfig) -> impl Iterator<Item = &Path> {
    let mut args = profile.command_args.iter();
    std::iter::from_fn(move || {
        if profile.driver != ProviderDriverKind::AgyAcp {
            return None;
        }
        while let Some(arg) = args.next() {
            let dir = match dir_arg(arg) {
                Some(DirArg::Next) => args.next().map(String::as_str),
                Some(DirArg::Inline(path)) => Some(path),
                None => None,
            };
            if let Some(path) = dir.map(Path::new).filter(|p| p.is_absolute()) {
                return Some(path);
            }
        }
        None
    })
}

/// An explicitly cloned profile can inherit model and transport preferences, but never an
/// Antigravity state directory, including legacy spelling in command arguments.
pub fn detach_state_dir(profile: &mut ProviderProfileConfig) {
    profile.data_dir = None;
    if profile.driver == ProviderDriverKind::AgyAcp {
        let mut args = std::mem::take(&mut profile.command_args).into_iter();
        while let Some(arg) = args.next() {
            match dir_arg(&arg) {
                Some(DirArg::Next) => {
                    let _ = args.next();
                }
                Some(DirArg::Inline(_)) => {}
                None => profile.command_args.push(arg),
            }
        }
    }
}
/// Ensures `dir` exists (and sets `0700` permissions on Unix).
pub fn ensure_instance_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Builds `agy acp` extra CLI arguments, prepending `--gemini-dir <dir>` when `data_dir` is set
/// and not already present in `profile.command_args`.
#[must_use]
pub fn build_agy_extra_args(
    profile: &ProviderProfileConfig,
    data_dir: Option<&Path>,
) -> Vec<String> {
    let mut args = profile.command_args.clone();
    let has_gemini_dir = has_agy_state_dir_arg(profile);
    if let Some(dir) = data_dir
        && !has_gemini_dir
    {
        let mut prefixed = Vec::with_capacity(args.len() + 2);
        prefixed.push("--gemini-dir".to_owned());
        prefixed.push(dir.to_string_lossy().into_owned());
        prefixed.extend(args);
        args = prefixed;
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cloning_detaches_old_state_and_preserves_unrelated_flags() {
        let mut p = new_instance(ProviderId::agy(), ProviderDriverKind::AgyAcp);
        p.command_args = ["--a", "--gemini_dir", "old", "--gemini-dir=other", "--b"]
            .map(str::to_owned)
            .into();
        p.data_dir = Some("old".into());
        assert!(!supports_native_login(&p));
        detach_state_dir(&mut p);
        assert!(p.data_dir.is_none());
        assert_eq!(p.command_args, ["--a", "--b"]);
    }
    #[test]
    fn build_agy_extra_args_preserves_explicit_hyphen_and_underscore_gemini_dir_flags() {
        let base_dir = Path::new("/tmp/isolated");
        let mut profile = ProviderProfileConfig::builtin(
            ProviderId::try_new("agy-2").unwrap(),
            ProviderDriverKind::AgyAcp,
        );

        assert_eq!(
            build_agy_extra_args(&profile, Some(base_dir)),
            vec!["--gemini-dir".to_owned(), "/tmp/isolated".to_owned()]
        );

        for explicit in [
            vec!["--gemini-dir".to_owned(), "/custom".to_owned()],
            vec!["--gemini_dir".to_owned(), "/custom".to_owned()],
            vec!["--gemini-dir=/custom".to_owned()],
            vec!["--gemini_dir=/custom".to_owned()],
        ] {
            profile.command_args = explicit.clone();
            assert_eq!(build_agy_extra_args(&profile, Some(base_dir)), explicit);
        }
    }
}
