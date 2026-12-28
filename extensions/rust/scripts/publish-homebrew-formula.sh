#!/usr/bin/env bash
set -euo pipefail

if [[ "$#" -lt 3 ]]; then
  echo "Usage: $0 <owner/tap> <version> <formula.rb>..." >&2
  exit 1
fi
tap="$1"
version="$2"
shift 2

work_dir="$(mktemp -d)"
trap 'rm -rf "${work_dir}"' EXIT
trap 'echo "Error publishing ${version} to Homebrew tap ${tap}." >&2' ERR

configure_git_push_auth() {
  local token="${HOMEBREW_TAP_TOKEN:-${GH_TOKEN:-}}"
  if [[ -z "${token}" ]] && command -v gh &>/dev/null; then
    token="$(gh auth token 2>/dev/null || true)"
  fi

  if [[ -z "${token}" ]]; then
    echo "Homebrew tap publishing requires HOMEBREW_TAP_TOKEN, GH_TOKEN, or an authenticated gh CLI." >&2
    return 1
  fi

  export HOMEBREW_TAP_AUTH_TOKEN="${token}"
  export GIT_ASKPASS="${work_dir}/askpass"
  export GIT_TERMINAL_PROMPT=0
  cat > "${GIT_ASKPASS}" <<'SH'
#!/usr/bin/env bash
case "$1" in
  *Username*) printf '%s\n' 'x-access-token' ;;
  *Password*) printf '%s\n' "${HOMEBREW_TAP_AUTH_TOKEN}" ;;
  *) printf '\n' ;;
esac
SH
  chmod 700 "${GIT_ASKPASS}"
}

# Read literal formula versions without evaluating Ruby. Compare SemVer precedence
# (build metadata does not affect ordering).
newer_tap_version() {
  python3 - "$version" "$1" "$2" <<'PY'
import re
import sys
from pathlib import Path

number = r"0|[1-9][0-9]*"
identifier = r"[0-9A-Za-z-]+"
semver = re.compile(
    rf"({number})\.({number})\.({number})"
    rf"(?:-({identifier}(?:\.{identifier})*))?"
    rf"(?:\+{identifier}(?:\.{identifier})*)?"
)


def precedence(version):
    match = semver.fullmatch(version)
    if not match:
        raise ValueError(f"not a SemVer version: {version!r}")
    prerelease = match[4]
    identifiers = []
    for part in prerelease.split(".") if prerelease else []:
        if part.isdigit():
            if not re.fullmatch(number, part):
                raise ValueError(f"invalid numeric prerelease in {version!r}")
            identifiers.append((0, len(part), part))
        else:
            identifiers.append((1, part))
    core = tuple((len(part), part) for part in match.group(1, 2, 3))
    return core, prerelease is None, identifiers


def formula_version(path):
    declarations = re.findall(r"^[ \t]*version\b[^\r\n]*", path.read_text(), re.MULTILINE)
    if len(declarations) == 1:
        match = re.fullmatch(r'''[ \t]*version[ \t]+(["'])([^"']+)\1[ \t]*(?:#.*)?''', declarations[0])
        if match:
            try:
                return match[2], precedence(match[2])
            except ValueError as error:
                raise ValueError(f"Cannot read version from {path}: {error}") from error
    raise ValueError(f"Cannot read version from {path}: expected one literal version declaration")


release, source, destination = sys.argv[1:]
source, destination = Path(source), Path(destination)
try:
    source_version, outgoing = formula_version(source)
    if source_version != release:
        raise ValueError(f"{source} declares {source_version}, not release version {release}")
    if destination.is_symlink():
        raise ValueError(f"Cannot read version from {destination}: expected a regular formula file")
    if destination.exists():
        current_version, current = formula_version(destination)
        if current > outgoing:
            print(current_version)
except (OSError, ValueError) as error:
    sys.exit(str(error))
PY
}

configure_git_push_auth
tap_dir="${work_dir}/tap"
git clone "https://github.com/${tap}.git" "${tap_dir}"
branch="$(git -C "${tap_dir}" symbolic-ref HEAD)"
git -C "${tap_dir}" config user.name "${HOMEBREW_GIT_USER:-Extra Chill Bot}"
git -C "${tap_dir}" config user.email "${HOMEBREW_GIT_EMAIL:-bot@extrachill.com}"

for attempt in 1 2 3; do
  mkdir -p "${tap_dir}/Formula"
  for formula in "$@"; do
    name="$(basename "${formula}")"
    destination="${tap_dir}/Formula/${name}"
    newer="$(newer_tap_version "${formula}" "${destination}")"
    if [[ -n "${newer}" ]]; then
      echo "Leaving ${tap} ${name} at newer version ${newer} (release ${version})."
      continue
    fi

    cp "${formula}" "${destination}"
    if [[ "${HOMEBOY_HOMEBREW_SKIP_STYLE:-false}" != "true" ]] && command -v brew &>/dev/null; then
      brew style --except-cops FormulaAudit/Homepage,FormulaAudit/Desc,FormulaAuditStrict --fix "${destination}" || true
    fi
    git -C "${tap_dir}" add -- "Formula/${name}"
  done

  if git -C "${tap_dir}" diff --cached --quiet; then
    echo "Homebrew tap ${tap} needs no update for ${version}."
    exit 0
  fi

  git -C "${tap_dir}" commit -m "$(basename "$1" .rb) ${version}"
  if output="$(LC_ALL=C git -C "${tap_dir}" push --porcelain origin "HEAD:${branch}" 2>&1)"; then
    printf '%s\n' "${output}"
    exit 0
  fi
  printf '%s\n' "${output}" >&2
  # Match Git's porcelain status, not the server's free-form messages.
  moved=$'^!\t[^\t]+\t(\\[rejected\\] \\((fetch first|non-fast-forward)\\)|\\[remote rejected\\] \\(failed to update ref\\))$'
  if [[ "${attempt}" -eq 3 ]] || ! grep -Eq "${moved}" <<< "${output}"; then
    echo "Error pushing ${version} to Homebrew tap ${tap}." >&2
    exit 1
  fi

  # A server can also lose the race while updating the ref after negotiation.
  git -C "${tap_dir}" fetch origin "${branch}"
  if [[ "$(git -C "${tap_dir}" rev-parse FETCH_HEAD)" == "$(git -C "${tap_dir}" rev-parse HEAD^)" ]]; then
    echo "Error pushing ${version} to Homebrew tap ${tap}: rejected without a new tip." >&2
    exit 1
  fi
  echo "Homebrew tap ${tap} moved while publishing ${version}; rechecking formula versions."
  git -C "${tap_dir}" reset --hard FETCH_HEAD
done
