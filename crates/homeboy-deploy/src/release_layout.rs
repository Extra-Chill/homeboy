//! Versioned release directories with an atomic symlink flip (#18365).
//!
//! The in-place archive install exchanges the live directory, so the target
//! path never changes and only its contents do. A request that already
//! resolved the target can then read old and new files in one execution.
//! With a release layout every deploy gets its own directory and real path:
//!
//! ```text
//! <parent>/<slug>                -> .homeboy-releases/<slug>/<id>/<slug>   (relative symlink)
//! <parent>/.homeboy-releases/<slug>/<id>/<slug>/...                        (active release)
//! <parent>/.homeboy-releases/<slug>/<older-id>/<slug>/...                  (retained previous)
//! <parent>/.homeboy-releases/<slug>/.deactivated-<older-id>                (deactivation marker)
//! ```
//!
//! The release tree keeps the target basename as its own directory name so
//! code that derives its identity from its directory name (`basename(__DIR__)`
//! and similar) sees the same name it saw before the layout.
//!
//! This module only renders shell fragments for the generated archive install
//! script. It knows nothing about any runtime: whether a runtime is safe to
//! serve through a flipped symlink is the extension's `precondition_command`.
//!
//! Fail closed (#20290). Once selected, a layout never falls back to the
//! in-place exchange flow. Any reason the layout cannot be used (invalid
//! configuration, a failed precondition, a migration with no atomic exchange,
//! a target that is neither a directory nor a symlink, a symlink that cannot
//! be placed) fails the component deploy with an `ERROR:` line. The live
//! target is left untouched and the staged release is discarded.
//!
//! Script contract. The archive install prelude has already set `target`,
//! `parent`, `backup`, `zip_root`, `staged` (adjacent temp dir, removed by an
//! EXIT trap together with `discard_release`) and `extracted` (the staged
//! tree). [`stage`] prepares the new release and sets `release_id`; only
//! [`activate`] makes it live.

use homeboy_core::error::posix_quote_arg;
use homeboy_extension_contract::DeployReleaseLayoutPolicy;

use super::install_script::{LOG_MARKER, WARN_MARKER};

/// `rename(2)` of a temp symlink over the target via python3, for hosts whose
/// `mv` lacks `-T`. No single quotes or braces, like the renameat2 helper.
const PY_REPLACE: &str = "import os, sys; os.replace(sys.argv[1], sys.argv[2])";

/// Shell that prepares a versioned tree and its replacement link without
/// touching the live target.
pub(crate) fn stage(layout: &DeployReleaseLayoutPolicy, id: Option<&str>) -> String {
    if let Err(error) = layout.validate() {
        return format!(
            "echo {} && exit 1\n",
            posix_quote_arg(&format!(
                "ERROR: release layout cannot be used: {error}; the target is unchanged"
            ))
        );
    }
    let precondition = match layout.precondition_command.as_deref() {
        Some(command) => PRECONDITION.replace("@PRECONDITION@", command),
        None => format!("echo '{LOG_MARKER}Release layout enabled (no precondition declared)'\n"),
    };
    let id_assignment = match id {
        Some(id) => format!("release_id={}\n", posix_quote_arg(id)),
        None => RELEASE_ID.to_string(),
    };
    format!(
        "{}{precondition}{id_assignment}{STAGE}",
        target_state(layout)
    )
    .replace("@LOG@", LOG_MARKER)
}

/// Derive release paths from `target` and `parent` in each phase.
pub(crate) fn target_state(layout: &DeployReleaseLayoutPolicy) -> String {
    HEADER.replace("@ROOT@", &layout.release_root_dir)
}

pub(crate) fn activate(exchange_py: &str) -> String {
    ACTIVATE
        .replace("@EXCHANGE_PY@", exchange_py)
        .replace("@REPLACE_PY@", &posix_quote_arg(PY_REPLACE))
        .replace("@LOG@", LOG_MARKER)
        .replace("@WARN@", WARN_MARKER)
}

/// Shell run after a successful flip (and after the after-switch command)
/// that prunes old releases. Best-effort: it never fails the deploy and never
/// removes the active release.
pub(crate) fn garbage_collect(layout: &DeployReleaseLayoutPolicy) -> String {
    GC.replace("@KEEP@", &layout.keep_previous.to_string())
        .replace("@RECENT@", &layout.keep_recent_minutes.to_string())
        .replace("@LOG@", LOG_MARKER)
}

const HEADER: &str = r#"release_dir=
release_slug=$(basename "$target")
release_root="$parent/@ROOT@"
release_base="$release_root/$release_slug"
release_rel_prefix="@ROOT@/$release_slug"
"#;

// The precondition runs in a subshell with its output captured, so `exit` in
// the extension command is scoped and its output becomes evidence. A failure
// stops the deploy before anything is published (#20290): replacing a
// managed symlink with a real directory, or serving a mixed tree in place, is
// worse than a failed deploy (#20288).
const PRECONDITION: &str = r#"precondition_log="$staged/.homeboy-release-precondition.log"
( @PRECONDITION@
) >"$precondition_log" 2>&1; precondition_rc=$?
cat "$precondition_log" 2>/dev/null
if [ "$precondition_rc" -ne 0 ]; then
precondition_tail=$(tail -c 1500 "$precondition_log" 2>/dev/null | tr '\n\t' '  ')
echo "ERROR: release layout precondition failed (exit $precondition_rc); $target is unchanged: $precondition_tail"
exit 1
fi
rm -f "$precondition_log"
echo '@LOG@Release layout precondition passed'
"#;

const RELEASE_ID: &str = r#"artifact_sum=$(cksum < "{{stagingArtifact}}" 2>/dev/null | awk '{ printf "%08x", $1 }')
release_id="$(date -u +%Y%m%dT%H%M%SZ)-${artifact_sum:-00000000}-$$"
"#;

// Every failure after the release directory exists exits with
// `discard_release` set, so the EXIT trap removes the unpublished release.
const STAGE: &str = r#"release_dir="$release_base/$release_id"
release_link="$release_rel_prefix/$release_id/$release_slug"
if ! { mkdir -p "$release_base" && mkdir "$release_dir"; }; then echo "ERROR: could not create release directory $release_dir" && exit 1; fi
discard_release="$release_dir"
if ! touch "$release_dir/.homeboy-pending"; then exit 1; fi
if ! mv "$extracted" "$release_dir/$release_slug"; then echo 'ERROR: could not move the staged tree into the release directory' && exit 1; fi
link_tmp="$parent/.homeboy-link.$release_id"
if ! ln -s "$release_link" "$link_tmp"; then echo 'ERROR: could not create the release symlink' && exit 1; fi
if [ -e "$target" ] && [ ! -d "$target" ] && [ ! -L "$target" ]; then
    rm -f "$link_tmp"
    echo "ERROR: deploy target $target is neither a directory nor a symlink; the release layout cannot replace it and it is unchanged" && exit 1
fi
"#;

const ACTIVATE: &str = r#"previous_id=
if [ -L "$target" ]; then
current_link=$(readlink "$target")
case "$current_link" in
"$release_rel_prefix"/*) previous_id=${current_link#"$release_rel_prefix"/}; previous_id=${previous_id%%/*} ;;
*) printf '\n@WARN@%s\n' "Deploy target $target was an unmanaged symlink to $current_link; replacing it with the release symlink (the old link target is left untouched)" ;;
esac
if mv -fT "$link_tmp" "$target" 2>/dev/null || python3 -c @REPLACE_PY@ "$link_tmp" "$target" 2>/dev/null; then
echo "@LOG@Release $release_id activated by atomic symlink flip"
else
rm -f "$link_tmp"
echo "ERROR: release symlink flip failed; $target still points at the previous release" && exit 1
fi
elif [ -d "$target" ]; then
echo 'Target is a real directory; migrating to the release layout with an atomic exchange'
if mv -T --exchange "$link_tmp" "$target" 2>/dev/null || python3 -c @EXCHANGE_PY@ "$link_tmp" "$target" 2>/dev/null; then
previous_id="$release_id-migrated"
if mkdir "$release_base/$previous_id" && mv "$link_tmp" "$release_base/$previous_id/$release_slug"; then
echo "@LOG@Migrated $target to the release layout; the previous tree is kept as release $previous_id"
else
printf '\n@WARN@%s\n' "Migrated $target to the release layout, but the previous tree could not be filed under $release_base; it remains at $link_tmp"
rmdir "$release_base/$previous_id" 2>/dev/null
previous_id=
fi
else
rm -f "$link_tmp"
echo "ERROR: release layout migration needs an atomic exchange (mv --exchange or renameat2 via python3), unavailable on this host; $target is unchanged" && exit 1
fi
elif [ -e "$target" ]; then
rm -f "$link_tmp"
echo "ERROR: deploy target $target is neither a directory nor a symlink; the release layout cannot replace it and it is unchanged" && exit 1
else
if mv -fT "$link_tmp" "$target" 2>/dev/null || python3 -c @REPLACE_PY@ "$link_tmp" "$target" 2>/dev/null; then
echo "@LOG@Release $release_id installed (first install)"
else
rm -f "$link_tmp"
echo "ERROR: could not place the release symlink at $target (needs mv -T or python3); nothing was installed" && exit 1
fi
fi
discard_release=
rm -f -- "$release_dir/.homeboy-pending"
if [ -n "$previous_id" ]; then touch "$release_base/.deactivated-$previous_id" 2>/dev/null || true; fi
test -d "$target" || { echo 'ERROR: target missing after release flip' && exit 1; }
"#;

// Ordering: previous releases sort by deactivation time (marker mtime, or the
// release directory's mtime when it was never activated), newest first. Keep
// the first @KEEP@ and anything deactivated within @RECENT@ minutes; the
// active release is re-read from the symlink before every removal.
const GC: &str = r#"( keep=@KEEP@; recent=$((@RECENT@ * 60)); now=$(date +%s)
mtime() { stat -c %Y "$1" 2>/dev/null || stat -f %m "$1" 2>/dev/null || echo "$now"; }
for candidate in "$release_base"/*; do
[ -d "$candidate" ] && [ ! -L "$candidate" ] && [ ! -e "$candidate/.homeboy-pending" ] || continue
name=${candidate##*/}
[ "$name" = "$release_id" ] && continue
marker="$release_base/.deactivated-$name"
if [ -e "$marker" ]; then printf '%s %s\n' "$(mtime "$marker")" "$name"; else printf '%s %s\n' "$(mtime "$candidate")" "$name"; fi
done | sort -rn | {
rank=0; pruned=0; kept=0
while read -r stamp name; do
rank=$((rank + 1))
if [ "$rank" -le "$keep" ] || [ $((now - stamp)) -lt "$recent" ]; then kept=$((kept + 1)); continue; fi
case "$(readlink "$target" 2>/dev/null)" in "$release_rel_prefix/$name"|"$release_rel_prefix/$name"/*) kept=$((kept + 1)); continue ;; esac
if rm -rf "${release_base:?}/$name"; then rm -f "$release_base/.deactivated-$name"; pruned=$((pruned + 1)); fi
done
echo "@LOG@Release GC: kept $kept previous release(s), pruned $pruned"
}
for marker in "$release_base"/.deactivated-*; do
[ -e "$marker" ] || continue
[ -d "$release_base/${marker##*/.deactivated-}" ] || rm -f "$marker"
done
) || true
"#;

#[cfg(test)]
mod tests;
