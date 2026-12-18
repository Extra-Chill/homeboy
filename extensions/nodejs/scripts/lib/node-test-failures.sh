#!/usr/bin/env bash
# Configure structured reporting for simple test commands only. Do not append
# runner-specific flags to shell pipelines, wrappers, or unrelated runners.
homeboy_node_configure_failure_report() {
    homeboy_test_failures_enabled || return 0
    local command="$1" package_script="$2"
    local vitest_pattern='^[[:space:]]*((npx|pnpm[[:space:]]+exec|yarn[[:space:]]+exec)[[:space:]]+)?vitest([[:space:]]|$)'
    local node_pattern='^[[:space:]]*node[[:space:]]+((--import|--require|--loader|--experimental-loader|-r)[[:space:]]+[^[:space:]]+[[:space:]]+|-[^[:space:]]+[[:space:]]+)*--test([[:space:]]|$)'
    local shell_operator='[;&|<>`$]' # Conservative: leave shell expressions alone.
    if [ -n "$package_script" ]; then
        command="$(node -p 'require(process.argv[1]).scripts[process.argv[2]]' \
            "$HOMEBOY_PROJECT_SCRIPT_FILE" "$package_script")" || return 0
    fi
    if [[ "$command" =~ $shell_operator || "$command" == *$'\n'* ]]; then
        return 0
    fi

    if [[ "$command" =~ $vitest_pattern ]]; then
        # Vitest cannot combine a scalar --outputFile with --outputFile.json.
        # Leave explicit output destinations alone rather than breaking the run.
        if [[ "$command ${RUNNER_ARGS[*]}" == *--outputFile* ||
            "$command ${RUNNER_ARGS[*]}" == *--output-file* ]]; then
            return 0
        fi
        homeboy_runner_harness_temp STRUCTURED_REPORT homeboy-vitest-report.XXXXXX || return 0
        STRUCTURED_RUNNER=vitest
        if [ -n "$package_script" ] && [ "$PKG_MANAGER" = npm ] && [[ "$TEST_CMD" != *' --' ]]; then
            TEST_CMD+=' --'
        fi
        if [[ "$command ${RUNNER_ARGS[*]}" != *--reporter* ]]; then
            REPORT_ARGS+=(--reporter=default)
        fi
        REPORT_ARGS+=(--reporter=json "--outputFile.json=$STRUCTURED_REPORT")
    elif [[ "$command" =~ $node_pattern && "$command ${RUNNER_ARGS[*]} ${NODE_OPTIONS:-}" != *--test-reporter* ]] &&
        node -e 'process.exit(process.allowedNodeEnvironmentFlags.has("--test-reporter-destination") ? 0 : 1)'; then
        homeboy_runner_harness_temp STRUCTURED_REPORT homeboy-node-test-report.XXXXXX || return 0
        STRUCTURED_RUNNER=node
        # NODE_OPTIONS puts the flags before file arguments, even for package
        # scripts that already list test files. Keep a human-readable TAP stream.
        local reporter="${TEST_SCRIPT_DIR}/node-test-reporter.cjs"
        local options="${NODE_OPTIONS:+$NODE_OPTIONS }--test-reporter=tap --test-reporter-destination=stdout"
        options+=" --test-reporter=\"${reporter}\" --test-reporter-destination=\"${STRUCTURED_REPORT}\""
        TEST_ENV+=("NODE_OPTIONS=$options")
    fi
}

homeboy_node_write_structured_failures() {
    [ -n "$STRUCTURED_RUNNER" ] && [ -s "$STRUCTURED_REPORT" ] || return 1
    local checkout records
    checkout="$(git rev-parse --show-toplevel 2>/dev/null || pwd -P)"
    homeboy_runner_harness_temp records homeboy-node-failures.XXXXXX || return 1
    node "${TEST_SCRIPT_DIR}/normalize-test-failures.mjs" \
        "$STRUCTURED_RUNNER" "$STRUCTURED_REPORT" "$records" "$checkout" "$SHARED_LIB_DIR" || return 1
    # The normalizer leaves the temporary file empty when no test failed.
    homeboy_test_failures_merge_file "$records"
}
