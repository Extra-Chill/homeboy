#!/usr/bin/env node
'use strict';

/**
 * External dependencies
 */
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

/**
 * Internal dependencies
 */
const {
	buildWordPressFuzzRunnerResult,
	dispatchWordPressFuzzRunnerResult,
	readWordPressFuzzRunnerEnv,
	writeHomeboyFuzzArtifactFiles,
	writeHomeboyFuzzResultsFile,
} = require('../../lib/wordpress-fuzz-runner');

if (require.main === module) {
	main().catch((error) => {
		process.stderr.write(`${error.message}\n`);
		process.exit(1);
	});
}

async function main() {
	const env = readWordPressFuzzRunnerEnv();
	const result = await buildRunnerResult(env);
	writeHomeboyFuzzResultsFile(env.resultsFile, result.homeboy_fuzz_campaign);
	writeHomeboyFuzzArtifactFiles(env.artifactRoot, result);
	process.stdout.write(`${JSON.stringify(fuzzRunnerStdoutSummary(result), null, 2)}\n`);
	if (!result.succeeded) {
		process.exitCode = 1;
	}
}

function fuzzRunnerStdoutSummary(result = {}) {
	return {
		schema: result.schema,
		run_id: result.run_id,
		status: result.status,
		succeeded: result.succeeded,
		result_schema: result.result_schema,
		wp_codebox_input: result.wp_codebox_input ? {
			schema: result.wp_codebox_input.schema,
			metadata: result.wp_codebox_input.metadata,
		} : undefined,
		wp_codebox_execution_request: result.wp_codebox_execution_request ? {
			schema: result.wp_codebox_execution_request.schema,
			ability: result.wp_codebox_execution_request.ability,
			input: {
				schema: result.wp_codebox_execution_request.input?.schema,
			},
		} : undefined,
		wp_codebox_result: result.wp_codebox_result ? {
			request_id: result.wp_codebox_result.request_id,
			status: result.wp_codebox_result.status,
			result_schema: result.wp_codebox_result.result_schema,
			summary: result.wp_codebox_result.summary,
			wordpress_fuzz_result: result.wp_codebox_result.wordpress_fuzz_result ? {
				schema: result.wp_codebox_result.wordpress_fuzz_result.schema,
			} : undefined,
		} : undefined,
		homeboy_fuzz_campaign: result.homeboy_fuzz_campaign ? {
			schema: result.homeboy_fuzz_campaign.schema,
			id: result.homeboy_fuzz_campaign.id,
			artifacts: result.homeboy_fuzz_campaign.artifacts,
			metadata: {
				status: result.homeboy_fuzz_campaign.metadata?.status,
				success: result.homeboy_fuzz_campaign.metadata?.success,
				wp_codebox_result_schema: result.homeboy_fuzz_campaign.metadata?.wp_codebox_result_schema,
				artifact_refs: result.homeboy_fuzz_campaign.metadata?.artifact_refs,
			},
		} : undefined,
	};
}

async function buildRunnerResult(env) {
	if (process.env.HOMEBOY_WP_CODEBOX_FUZZ_DISPATCH === '0') {
		return buildWordPressFuzzRunnerResult({ env });
	}

	return dispatchWordPressFuzzRunnerResult({ env });
}

function resolveWpCodeboxRuntimePath(options = {}) {
	const env = options.env || process.env;
	const candidates = [];
	if (env.HOMEBOY_EXTENSION_PATH) {
		candidates.push(path.resolve(env.HOMEBOY_EXTENSION_PATH, 'wp-codebox-runtime'));
	}
	candidates.push(path.resolve(__dirname, '..', '..', 'wp-codebox-runtime'));

	for (const candidate of candidates) {
		if (fs.existsSync(path.join(candidate, 'index.js'))) {
			return candidate;
		}
	}

	return candidates[0];
}

function wpCodeboxRuntimeEnv(env) {
	const nextEnv = { ...env };
	const manifestDefaults = installedExtensionSettingDefaults(nextEnv);
	if (!nextEnv.HOMEBOY_SETTINGS_WP_CODEBOX_BIN) {
		const settings = parseJsonObject(nextEnv.HOMEBOY_SETTINGS_JSON);
		nextEnv.HOMEBOY_SETTINGS_WP_CODEBOX_BIN = settings?.wp_codebox_bin || manifestDefaults.wp_codebox_bin || '';
	}
	if (!nextEnv.HOMEBOY_WP_CODEBOX_CORE_MODULE) {
		const settings = parseJsonObject(nextEnv.HOMEBOY_SETTINGS_JSON);
		if (settings?.wp_codebox_core_module) {
			nextEnv.HOMEBOY_WP_CODEBOX_CORE_MODULE = String(settings.wp_codebox_core_module);
		}
	}
	if (!nextEnv.HOMEBOY_WP_CODEBOX_CORE_MODULE && nextEnv.HOMEBOY_SETTINGS_WP_CODEBOX_CORE_MODULE) {
		nextEnv.HOMEBOY_WP_CODEBOX_CORE_MODULE = String(nextEnv.HOMEBOY_SETTINGS_WP_CODEBOX_CORE_MODULE);
	}
	if (!nextEnv.HOMEBOY_WP_CODEBOX_CORE_MODULE && manifestDefaults.wp_codebox_core_module) {
		nextEnv.HOMEBOY_WP_CODEBOX_CORE_MODULE = String(manifestDefaults.wp_codebox_core_module);
	}
	if (!nextEnv.HOMEBOY_WP_CODEBOX_CORE_MODULE) {
		const discoveredCoreModule = discoverWpCodeboxCoreModule(nextEnv);
		if (discoveredCoreModule) {
			nextEnv.HOMEBOY_WP_CODEBOX_CORE_MODULE = discoveredCoreModule;
		}
	}
	return nextEnv;
}

function discoverWpCodeboxCoreModule(env) {
	const installRoot = env.HOMEBOY_WP_CODEBOX_INSTALL_DIR || path.join(os.homedir(), '.cache', 'homeboy', 'wp-codebox');
	for (const candidate of [
		path.join(installRoot, 'source', 'node_modules', '@automattic', 'wp-codebox-core', 'dist', 'contracts.js'),
		path.join(installRoot, 'source', 'node_modules', '@automattic', 'wp-codebox-core', 'dist', 'index.js'),
		path.join(installRoot, 'release', 'wp-codebox-cli', 'node_modules', '@automattic', 'wp-codebox-core', 'dist', 'contracts.js'),
		path.join(installRoot, 'release', 'wp-codebox-cli', 'node_modules', '@automattic', 'wp-codebox-core', 'dist', 'index.js'),
	]) {
		if (fs.existsSync(candidate)) {
			return candidate;
		}
	}
	return '';
}

function wpCodeboxRuntimeCommand(env) {
	const {
		preflightWpCodeboxCommand,
		preflightWpCodeboxRuntime,
		wpCodeboxCommand,
	} = require('../../lib/wp-codebox-runtime-selection.js');
	const runtimePreflight = preflightWpCodeboxRuntime({ env });
	if (!runtimePreflight.ready) {
		throw wpCodeboxPreflightError(runtimePreflight);
	}
	const invocation = wpCodeboxCommand(runtimePreflight.selected.path);
	const command = [invocation.command, ...invocation.args];
	const preflight = preflightWpCodeboxCommand(command, { env });
	if (!preflight.ready) {
		throw wpCodeboxPreflightError(preflight);
	}
	return command;
}

function wpCodeboxPreflightError(preflight) {
	return new Error(`WP Codebox ${preflight.reason}: required >=${preflight.required_version}, observed ${preflight.selected.version || 'unavailable'} at ${preflight.selected.path || 'no executable'}. Run ${preflight.remediation}.`);
}

function installedExtensionSettingDefaults(env) {
	const manifest = readInstalledExtensionManifest(env);
	const settings = manifest?.settings;
	const defaults = {};
	if (Array.isArray(settings)) {
		for (const setting of settings) {
			if (!setting || typeof setting !== 'object' || typeof setting.id !== 'string' || setting.default === undefined || setting.default === '') {
				continue;
			}
			defaults[setting.id] = setting.default;
		}
	} else if (settings && typeof settings === 'object') {
		for (const [id, setting] of Object.entries(settings)) {
			const value = setting && typeof setting === 'object' && Object.hasOwn(setting, 'default') ? setting.default : undefined;
			if (value !== undefined && value !== '') {
				defaults[id] = value;
			}
		}
	}
	// Machine-scoped overrides persisted by setup into the untracked cache
	// install root (not the tracked manifest) carry the same precedence the
	// manifest default used to provide.
	for (const [id, value] of Object.entries(readMachineOverrides(env))) {
		if (value) {
			defaults[id] = value;
		}
	}
	return defaults;
}

function readMachineOverrides(env) {
	const installRoot = env.HOMEBOY_WP_CODEBOX_INSTALL_DIR || path.join(os.homedir(), '.cache', 'homeboy', 'wp-codebox');
	const overrideFile = path.join(installRoot, 'wp-codebox-overrides.json');
	try {
		const parsed = JSON.parse(fs.readFileSync(overrideFile, 'utf8'));
		if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
			return {
				wp_codebox_bin: typeof parsed.wp_codebox_bin === 'string' ? parsed.wp_codebox_bin : '',
				wp_codebox_core_module: typeof parsed.wp_codebox_core_module === 'string' ? parsed.wp_codebox_core_module : '',
			};
		}
	} catch {
		// Missing or malformed machine override files contribute nothing.
	}
	return {};
}

function readInstalledExtensionManifest(env) {
	const candidates = [
		env.HOMEBOY_EXTENSION_MANIFEST_PATH,
		env.HOMEBOY_EXTENSION_PATH && path.resolve(env.HOMEBOY_EXTENSION_PATH, 'wordpress.json'),
		path.resolve(__dirname, '..', '..', 'wordpress.json'),
	];
	for (const candidate of candidates.filter(Boolean)) {
		try {
			const parsed = JSON.parse(fs.readFileSync(path.resolve(candidate), 'utf8'));
			if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
				return parsed;
			}
		} catch {
			// Missing or invalid manifests do not contribute defaults.
		}
	}
	return {};
}

function parseJsonObject(value) {
	if (!value) {
		return null;
	}
	try {
		const parsed = JSON.parse(value);
		return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null;
	} catch {
		return null;
	}
}

module.exports = {
	resolveWpCodeboxRuntimePath,
	wpCodeboxRuntimeEnv,
	wpCodeboxRuntimeCommand,
	installedExtensionSettingDefaults,
};
