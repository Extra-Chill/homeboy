#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPT="${ROOT_DIR}/scripts/release/publish.sh"
TMP_DIR="$(mktemp -d -t homeboy-release-publish-retry.XXXXXX)"
trap 'rm -rf "${TMP_DIR}"' EXIT

BIN_DIR="${TMP_DIR}/bin"
WORK_DIR="${TMP_DIR}/work"
mkdir -p "${BIN_DIR}" "${WORK_DIR}/build"

cat > "${BIN_DIR}/gh" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
case "$1 $2" in
  'release upload')
    echo upload >> "${GH_LOG}"
    if [[ "${GH_FAIL_UPLOADS}" == always || "$(grep -c '^upload$' "${GH_LOG}")" == 1 ]]; then
      echo 'HTTP 502: Server Error' >&2
      exit 1
    fi
    echo uploaded >> "${GH_LOG}"
    size="$(wc -c < "$4")"
    if [[ "${GH_WRONG_SIZE}" == 1 ]]; then
      size=$((size + 1))
    fi
    jq -cn --arg name "${4##*/}" --argjson size "${size//[[:space:]]/}" \
      '{assets: [{name: $name, size: $size}]}' > "${GH_LOG}.assets"
    ;;
  'release view')
    echo view >> "${GH_LOG}"
    cat "${GH_LOG}.assets"
    ;;
  *) exit 1 ;;
esac
SH
chmod +x "${BIN_DIR}/gh"

python3 - "${WORK_DIR}/build/demo-plugin.zip" <<'PY'
import sys
import zipfile
with zipfile.ZipFile(sys.argv[1], 'w') as z:
    z.writestr('demo-plugin/demo-plugin.php', '<?php\n/**\n * Plugin Name: Demo Plugin\n * Version: 1.2.3\n */')
PY

export PATH="${BIN_DIR}:${PATH}"
export GH_TOKEN=stub-token GITHUB_REPOSITORY=owner/demo-plugin
export HOMEBOY_RELEASE_UPLOAD_RETRY_DELAY=0
export HOMEBOY_SETTINGS_JSON='{"release":{"tag":"v1.2.3","component_id":"demo-plugin"}}'
cd "${WORK_DIR}"

OUTPUT="$(GH_LOG="${TMP_DIR}/retry.log" GH_FAIL_UPLOADS=once GH_WRONG_SIZE=0 bash "${SCRIPT}" 2>"${TMP_DIR}/retry.err")"
jq -e '.success == true' <<< "${OUTPUT}" >/dev/null
grep -q 'HTTP 502: Server Error' "${TMP_DIR}/retry.err"
printf '%s\n' upload upload uploaded view | diff -u - "${TMP_DIR}/retry.log"

if GH_LOG="${TMP_DIR}/exhausted.log" GH_FAIL_UPLOADS=always GH_WRONG_SIZE=0 bash "${SCRIPT}" >"${TMP_DIR}/exhausted.out" 2>"${TMP_DIR}/exhausted.err"; then
  echo 'FAIL: publish succeeded after all uploads failed' >&2
  exit 1
fi
printf '%s\n' upload upload upload upload | diff -u - "${TMP_DIR}/exhausted.log"
test ! -s "${TMP_DIR}/exhausted.out"

if GH_LOG="${TMP_DIR}/mismatch.log" GH_FAIL_UPLOADS=once GH_WRONG_SIZE=1 bash "${SCRIPT}" >"${TMP_DIR}/mismatch.out" 2>"${TMP_DIR}/mismatch.err"; then
  echo 'FAIL: publish succeeded with an asset of the wrong size' >&2
  exit 1
fi
printf '%s\n' upload upload uploaded view | diff -u - "${TMP_DIR}/mismatch.log"
grep -q 'missing asset demo-plugin.zip with expected size' "${TMP_DIR}/mismatch.err"
test ! -s "${TMP_DIR}/mismatch.out"

printf 'release.publish upload retry smoke passed\n'
