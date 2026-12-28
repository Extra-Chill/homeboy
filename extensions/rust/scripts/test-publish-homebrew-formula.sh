#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

REAL_GIT="$(command -v git)"
export REAL_GIT HOMEBREW_TAP_TOKEN=fixture-token HOMEBOY_HOMEBREW_SKIP_STYLE=true
mkdir -p "${TMP_DIR}/bin"
cat > "${TMP_DIR}/bin/git" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
if [[ "${3:-}" == push ]]; then
  printf 'push\n' >> "${PUSH_LOG}"
  if [[ -n "${RACE_VERSION}" ]] && { [[ "${RACE_EVERY_PUSH}" == true ]] || [[ ! -f "${PUSH_LOG}.raced" ]]; }; then
    touch "${PUSH_LOG}.raced"
    printf 'class Homeboy < Formula\n  version "%s"\nend\n' "${RACE_VERSION}" > "${RACER}/Formula/homeboy.rb"
    "${REAL_GIT}" -C "${RACER}" commit --allow-empty -am 'Concurrent release' >&2
    "${REAL_GIT}" -C "${RACER}" push origin main >&2
  fi
fi
exec "${REAL_GIT}" "$@"
SH
chmod +x "${TMP_DIR}/bin/git"

write_formula() {
  printf 'class Homeboy < Formula\n  version "%s"\nend\n' "$2" > "$1"
}

setup_tap() {
  local scenario="$1" old_version="$2" fixture
  fixture="${TMP_DIR}/${scenario}"
  export RACER="${fixture}/racer" PUSH_LOG="${fixture}/push.log"
  export RACE_VERSION='' RACE_EVERY_PUSH=false
  remote="${fixture}/tap.git"
  formula="${fixture}/homeboy.rb"
  output="${fixture}/output"
  mkdir -p "${RACER}/Formula"
  git init -q --initial-branch=main "${RACER}"
  git -C "${RACER}" config user.name Fixture
  git -C "${RACER}" config user.email fixture@example.com
  if [[ -n "${old_version}" ]]; then
    write_formula "${RACER}/Formula/homeboy.rb" "${old_version}"
  fi
  git -C "${RACER}" add Formula
  git -C "${RACER}" commit -qm Initial --allow-empty
  git clone -q --bare "${RACER}" "${remote}"
  git -C "${RACER}" remote add origin "${remote}"
  initial_tip="$(git -C "${remote}" rev-parse HEAD)"
  : > "${PUSH_LOG}"
}

publish() {
  write_formula "${formula}" "$1"
  PATH="${TMP_DIR}/bin:${PATH}" \
    GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0="url.${remote}.insteadOf" \
    GIT_CONFIG_VALUE_0=https://github.com/Extra-Chill/homebrew-tap.git \
    "${SCRIPT_DIR}/publish-homebrew-formula.sh" Extra-Chill/homebrew-tap "$1" "${formula}" > "${output}" 2>&1
}

assert_formula() {
  diff -u <(printf 'class Homeboy < Formula\n  version "%s"\nend\n' "$1") \
    <(git -C "${remote}" show HEAD:Formula/homeboy.rb)
}

setup_tap update 0.574.9
publish 0.574.10 || { cat "${output}" >&2; exit 1; }
assert_formula 0.574.10

setup_tap first ''
publish 0.574.9 || { cat "${output}" >&2; exit 1; }
assert_formula 0.574.9

setup_tap newer 0.574.10
publish 0.574.9 || { cat "${output}" >&2; exit 1; }
grep -q 'newer version 0.574.10' "${output}"
[[ "$(git -C "${remote}" rev-parse HEAD)" == "${initial_tip}" && ! -s "${PUSH_LOG}" ]]

setup_tap prerelease 0.574.9-rc.10+tap
publish 0.574.9-rc.9 || { cat "${output}" >&2; exit 1; }
[[ ! -s "${PUSH_LOG}" ]]
publish 0.574.9 || { cat "${output}" >&2; exit 1; }
assert_formula 0.574.9

setup_tap unreadable not-semver
if publish 0.574.9; then
  echo 'Accepted an unreadable tap version' >&2
  exit 1
fi
grep -q 'Cannot read version' "${output}"
[[ "$(git -C "${remote}" rev-parse HEAD)" == "${initial_tip}" && ! -s "${PUSH_LOG}" ]]

setup_tap retry 0.574.7
RACE_VERSION=0.574.8
publish 0.574.9 || { cat "${output}" >&2; exit 1; }
assert_formula 0.574.9
[[ "$(grep -cx push "${PUSH_LOG}")" == 2 ]]
[[ "$(git -C "${remote}" log -1 --format=%s HEAD^)" == 'Concurrent release' ]]

setup_tap retry_newer 0.574.7
RACE_VERSION=0.574.10
publish 0.574.9 || { cat "${output}" >&2; exit 1; }
assert_formula 0.574.10
[[ "$(grep -cx push "${PUSH_LOG}")" == 1 ]]
grep -q 'newer version 0.574.10' "${output}"

setup_tap exhausted 0.574.7
RACE_VERSION=0.574.8 RACE_EVERY_PUSH=true
if publish 0.574.9; then
  echo 'Expected publication to fail after three races' >&2
  exit 1
fi
assert_formula 0.574.8
[[ "$(grep -cx push "${PUSH_LOG}")" == 3 ]]

setup_tap refused 0.574.8
printf '#!/usr/bin/env bash\nexit 1\n' > "${remote}/hooks/pre-receive"
chmod +x "${remote}/hooks/pre-receive"
if publish 0.574.9; then
  echo 'Permanent push failure unexpectedly succeeded' >&2
  exit 1
fi
grep -q 'Error pushing 0.574.9 to Homebrew tap Extra-Chill/homebrew-tap' "${output}"
[[ "$(git -C "${remote}" rev-parse HEAD)" == "${initial_tip}" ]]
[[ "$(grep -cx push "${PUSH_LOG}")" == 1 ]]

printf 'publish-homebrew-formula test passed\n'
