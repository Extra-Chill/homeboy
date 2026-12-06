//! Bounded pack settings for every Homeboy-issued pack-producing Git command.
//!
//! Git's defaults size `pack-objects` to the host: `pack.threads` equals the
//! CPU count and the delta window has no memory bound. On a shared controller
//! several concurrent `git bundle create` calls then burst hundreds of MB each
//! (#20319). Every Homeboy `git bundle create` (candidate, workspace, recovery
//! and gate candidate bundles) runs with these settings instead.

/// `-c` overrides that bound `pack-objects` threads and memory.
const BOUNDED_PACK_CONFIG: [&str; 6] = [
    "-c",
    "pack.threads=1",
    "-c",
    "pack.windowMemory=64m",
    "-c",
    "core.packedGitLimit=128m",
];

/// Prefix a Git argument list with [`BOUNDED_PACK_CONFIG`].
pub fn bounded_pack_args<'a, S: From<&'a str>>(args: impl IntoIterator<Item = S>) -> Vec<S> {
    BOUNDED_PACK_CONFIG
        .iter()
        .map(|arg| S::from(arg))
        .chain(args)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_pack_args_prefix_bounded_config_before_the_subcommand() {
        let args = bounded_pack_args(["bundle", "create", "out.bundle", "HEAD"]);
        assert_eq!(
            args,
            [
                "-c",
                "pack.threads=1",
                "-c",
                "pack.windowMemory=64m",
                "-c",
                "core.packedGitLimit=128m",
                "bundle",
                "create",
                "out.bundle",
                "HEAD",
            ]
        );
    }
}
