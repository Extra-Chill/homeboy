#!/usr/bin/env bash

# Select the lockfile-preserving install flag at the dependency root.
homeboy_yarn_is_berry() {
    local root="$1"
    [ -f "$root/.yarnrc.yml" ] || node -e '
        const fs = require("fs");
        try {
            const spec = JSON.parse(fs.readFileSync(process.argv[1], "utf8")).packageManager;
            const major = typeof spec === "string" && /^yarn@(\d+)/.exec(spec);
            process.exit(major && Number(major[1]) >= 2 ? 0 : 1);
        } catch { process.exit(1); }
    ' "$root/package.json"
}
