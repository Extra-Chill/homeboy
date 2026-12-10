//! Give Cook shells a small default search root without changing the controller's HOME.
//! This is not filesystem sandboxing: explicit absolute paths still work.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub(super) fn isolate(attempt: &Path, env: &mut Vec<(String, String)>) -> io::Result<()> {
    let home = attempt.join("provider-home");
    let tmp = attempt.join("provider-tmp");
    private_dir(&home)?;
    private_dir(&tmp)?;

    let lookup = |name: &str| {
        env.iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| PathBuf::from(value))
            .or_else(|| std::env::var_os(name).map(PathBuf::from))
            .filter(|path| !path.as_os_str().is_empty())
    };
    let real_home = lookup("HOME").or_else(|| std::env::home_dir());
    let real_config =
        lookup("XDG_CONFIG_HOME").or_else(|| real_home.as_ref().map(|root| root.join(".config")));
    let mut overrides = Vec::new();
    let mut set = |key: &str, path: PathBuf| {
        overrides.push((key.to_string(), path.to_string_lossy().into_owned()));
    };

    // PATH is inherited by the launcher. Rustup and cargo also need their
    // normal install/cache roots even when found through that PATH.
    for (name, fallback) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        if let Some(path) =
            lookup(name).or_else(|| real_home.as_ref().map(|root| root.join(fallback)))
        {
            set(name, path);
        }
    }
    if let Some(path) = lookup("GH_CONFIG_DIR").or_else(|| {
        real_config
            .as_ref()
            .map(|root| root.join("gh"))
            .filter(|path| path.is_dir())
    }) {
        set("GH_CONFIG_DIR", path);
    }
    // Homeboy resolves its config and data roots from HOME, so the repointed
    // HOME below would hide installed extensions and local state from the
    // provider's own `homeboy` calls. Pin both to the real roots; the
    // artifact root defaults beneath the data root (or the config's
    // `artifact_root`), so it only needs forwarding when set explicitly.
    for name in homeboy_core::paths::HOMEBOY_ROOT_ENV_VARS {
        let default = || match *name {
            homeboy_core::paths::HOMEBOY_ARTIFACT_ROOT_ENV => None,
            homeboy_core::paths::HOMEBOY_DATA_DIR_ENV => lookup("XDG_DATA_HOME")
                .map(|root| {
                    root.join(homeboy_core::product_identity::PRODUCT_IDENTITY.data_dirname)
                })
                .or_else(|| {
                    real_home.as_ref().and_then(|root| {
                        homeboy_core::paths::homeboy_root_env_default_under_home(name, root)
                    })
                }),
            _ => real_home.as_ref().and_then(|root| {
                homeboy_core::paths::homeboy_root_env_default_under_home(name, root)
            }),
        };
        if let Some(path) = lookup(name).or_else(default) {
            set(name, path);
        }
    }
    if let Some(path) = lookup("GIT_CONFIG_GLOBAL") {
        set("GIT_CONFIG_GLOBAL", path);
    } else {
        let config = home.join(".gitconfig");
        // Git reads the XDG file before ~/.gitconfig. Include, rather than
        // copy, so Git still resolves relative includes at their source.
        let mut contents = String::new();
        for path in real_config
            .iter()
            .map(|root| root.join("git/config"))
            .chain(real_home.iter().map(|root| root.join(".gitconfig")))
            .filter(|path| path.is_file())
        {
            let path = path
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\t', "\\t");
            contents.push_str(&format!("[include]\n\tpath = \"{path}\"\n"));
        }
        if !contents.is_empty() {
            fs::write(&config, contents)?;
        }
    }

    for (name, path) in [
        ("HOME", home.clone()),
        ("TMPDIR", tmp.clone()),
        ("TMP", tmp.clone()),
        ("TEMP", tmp),
        ("XDG_CONFIG_HOME", home.join(".config")),
        ("XDG_CACHE_HOME", home.join(".cache")),
        ("XDG_DATA_HOME", home.join(".local/share")),
        ("XDG_STATE_HOME", home.join(".local/state")),
    ] {
        set(name, path);
    }
    env.retain(|(name, _)| !overrides.iter().any(|(key, _)| key == name));
    env.extend(overrides);
    Ok(())
}

fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(path)?.is_dir() =>
        {
            Ok(())
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::isolate;

    fn value<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
        env.iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// An empty entry shadows the controller's own value, so each case is
    /// independent of whatever the test process inherited.
    fn base_env(home: &std::path::Path) -> Vec<(String, String)> {
        let mut env = vec![("HOME".to_string(), home.display().to_string())];
        for name in homeboy_core::paths::HOMEBOY_ROOT_ENV_VARS
            .iter()
            .chain(&["XDG_DATA_HOME", "XDG_CONFIG_HOME"])
        {
            env.push((name.to_string(), String::new()));
        }
        env
    }

    #[test]
    fn provider_shell_keeps_real_homeboy_roots_while_home_moves() {
        let real_home = tempfile::tempdir().expect("real home");
        let attempt = tempfile::tempdir().expect("attempt");
        let mut env = base_env(real_home.path());

        isolate(attempt.path(), &mut env).expect("isolate");

        let identity = &homeboy_core::product_identity::PRODUCT_IDENTITY;
        let provider_home = attempt.path().join("provider-home");
        assert_eq!(
            value(&env, "HOME"),
            Some(provider_home.to_str().unwrap()),
            "HOME stays isolated"
        );
        assert_eq!(
            value(&env, "HOMEBOY_CONFIG_ROOT"),
            Some(
                real_home
                    .path()
                    .join(".config")
                    .join(identity.config_dirname)
                    .to_str()
                    .unwrap()
            )
        );
        assert_eq!(
            value(&env, "HOMEBOY_DATA_DIR"),
            Some(
                real_home
                    .path()
                    .join(".local/share")
                    .join(identity.data_dirname)
                    .to_str()
                    .unwrap()
            )
        );
        assert_eq!(
            value(&env, "HOMEBOY_ARTIFACT_ROOT"),
            Some(""),
            "artifact root keeps defaulting beneath the forwarded data root"
        );
    }

    #[test]
    fn provider_shell_preserves_explicit_homeboy_roots() {
        let real_home = tempfile::tempdir().expect("real home");
        let attempt = tempfile::tempdir().expect("attempt");
        let mut env = base_env(real_home.path());
        env.push(("HOMEBOY_CONFIG_ROOT".into(), "/srv/homeboy-config".into()));
        env.push(("HOMEBOY_DATA_DIR".into(), "/srv/homeboy-data".into()));
        env.push((
            "HOMEBOY_ARTIFACT_ROOT".into(),
            "/srv/homeboy-artifacts".into(),
        ));

        isolate(attempt.path(), &mut env).expect("isolate");

        assert_eq!(
            value(&env, "HOMEBOY_CONFIG_ROOT"),
            Some("/srv/homeboy-config")
        );
        assert_eq!(value(&env, "HOMEBOY_DATA_DIR"), Some("/srv/homeboy-data"));
        assert_eq!(
            value(&env, "HOMEBOY_ARTIFACT_ROOT"),
            Some("/srv/homeboy-artifacts")
        );
        assert_eq!(
            value(&env, "HOME"),
            Some(attempt.path().join("provider-home").to_str().unwrap())
        );
    }
}
