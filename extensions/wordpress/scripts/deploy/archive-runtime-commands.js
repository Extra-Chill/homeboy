#!/usr/bin/env node
'use strict';

// Builds the WordPress archive_install runtime commands from fpm-fastcgi.php,
// the single source for the FastCGI-to-PHP-FPM client:
//
//   direct_install_probe_command         Studio site without FPM
//   after_switch_command                 inline opcache refresh (best-effort)
//   release_layout.precondition_command  opcache.revalidate_path check (fails closed)
//
// `node archive-runtime-commands.js --write` rewrites wordpress.json in place;
// `--check` exits non-zero when wordpress.json has drifted from the source.

/**
 * External dependencies
 */
const fs = require('node:fs');
const path = require('node:path');

const MANIFEST = path.resolve(__dirname, '..', '..', 'wordpress.json');
const SOURCE = path.resolve(__dirname, 'fpm-fastcgi.php');
const DELIMITER = 'HOMEBOY_OPCACHE_PHP';
// Share discovery with the FastCGI client, but do not require PHP CLI to
// recognize Studio: Studio ships its own PHP runtime.
const FPM_SOCKET_PATTERNS = [
	'/run/php/*.sock', '/var/run/php/*.sock',
	'/run/php-fpm/*.sock', '/var/run/php-fpm/*.sock',
	'/run/php*-fpm.sock', '/var/run/php*-fpm.sock',
];

function phpSource() {
	const source = fs.readFileSync(SOURCE, 'utf8').replace(/\n+$/, '');
	if (source.split('\n').includes(DELIMITER)) {
		throw new Error(`${SOURCE} must not contain a line equal to the heredoc delimiter`);
	}
	return source.replace('/* HOMEBOY_FPM_SOCKET_PATTERNS */', FPM_SOCKET_PATTERNS.map((pattern) => `'${pattern}'`).join(', '));
}

function afterSwitchCommand(source = phpSource()) {
	return `if command -v php >/dev/null 2>&1; then HOMEBOY_OPCACHE_TARGET='{{targetDir}}' php <<'${DELIMITER}' || true\n${source}\n${DELIMITER}\nelse echo 'opcache: php CLI not found; skipped'; fi`;
}

function preconditionCommand(source = phpSource()) {
	return `if ! command -v php >/dev/null 2>&1; then echo 'release precondition: php CLI not found; failing closed'; exit 1; fi\nHOMEBOY_FPM_MODE=release-precondition HOMEBOY_OPCACHE_TARGET='{{targetDir}}' php <<'${DELIMITER}'\n${source}\n${DELIMITER}`;
}

function directInstallProbeCommand() {
	const socketDirs = [...new Set(FPM_SOCKET_PATTERNS.map((pattern) => path.posix.dirname(pattern)))];
	return `[ "\${HOMEBOY_PHP_FPM_SOCKET+x}" != x ] || exit 1
# Inspect the target path, not a resolved release symlink.
content=$(dirname "$(dirname "$target")")
[ "\${content##*/}" = wp-content ] && [ -f "$content/mu-plugins/99-studio-loader.php" ] || exit 1
for dir in ${socketDirs.join(' ')}; do
  if [ -d "$dir" ] && { [ ! -r "$dir" ] || [ ! -x "$dir" ]; }; then exit 1; fi
done
for socket in ${FPM_SOCKET_PATTERNS.join(' ')}; do
  if [ -S "$socket" ]; then exit 1; fi
done
exit 0`;
}

function releaseLayout(source = phpSource()) {
	return {
		release_root_dir: '.homeboy-releases',
		keep_previous: 2,
		keep_recent_minutes: 15,
		precondition_command: preconditionCommand(source),
	};
}

// wordpress.json is hand formatted; rewrite only the generated values.
function render(text) {
	const source = phpSource();
	const afterSwitch = `"after_switch_command": ${JSON.stringify(afterSwitchCommand(source))}`;
	const layout = `"release_layout": ${JSON.stringify(releaseLayout(source))}`;
	const probe = `"direct_install_probe_command": ${JSON.stringify(directInstallProbeCommand())}`;
	let next = text.replace(
		/^(\s*)(?:"direct_install_probe_command": "(?:[^"\\]|\\.)*",\n\s*)?"after_switch_command": "(?:[^"\\]|\\.)*"/gm,
		(_, indent) => `${indent}${probe},\n${indent}${afterSwitch}`
	);
	next = next.replace(/"release_layout": \{"release_root_dir"(?:[^"}]|"(?:[^"\\]|\\.)*")*\}/g, layout);
	// Insert release_layout after the plugins policy's after_switch_command
	// when it lacks one. Themes stay in place: WordPress core and themes
	// include theme files through the unresolved get_template_directory()
	// path, so PHP's per-path realpath cache could resolve different theme
	// files to different releases for up to realpath_cache_ttl after a flip.
	// Plugins are included once through WP_PLUGIN_DIR and then via the
	// resolved __DIR__, so a request stays on one release.
	next = next
		.split(/(?="path_pattern": )/)
		.map((chunk) =>
			chunk.startsWith('"path_pattern": "/wp-content/plugins/"')
				? chunk.replace(
					/^(\s*)("after_switch_command": "(?:[^"\\]|\\.)*",)\n(?!\s*"release_layout")/m,
					(_, indent, line) => `${indent}${line}\n${indent}${layout},\n`
				)
				: chunk
		)
		.join('');
	return next;
}

module.exports = { afterSwitchCommand, preconditionCommand, releaseLayout, render, MANIFEST };

if (require.main === module) {
	const current = fs.readFileSync(MANIFEST, 'utf8');
	const next = render(current);
	if (process.argv.includes('--write')) {
		fs.writeFileSync(MANIFEST, next);
		process.stdout.write(next === current ? 'wordpress.json already current\n' : 'wordpress.json updated\n');
	} else if (next !== current) {
		process.stderr.write('wordpress.json archive_install commands drifted from scripts/deploy/fpm-fastcgi.php; run node scripts/deploy/archive-runtime-commands.js --write\n');
		process.exit(1);
	} else {
		process.stdout.write('wordpress.json archive_install commands are current\n');
	}
}
