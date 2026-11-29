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
