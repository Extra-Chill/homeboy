'use strict';

/**
 * Schema identifiers for extension-owned fuzz payloads. The workload engine
 * validates the generic result envelope, not these payload formats.
 */
const HOMEBOY_FUZZ_CORE_CONTRACT = Object.freeze(require('./homeboy-fuzz-contract.json'));

const HOMEBOY_FUZZ_SCHEMAS = Object.freeze({ ...HOMEBOY_FUZZ_CORE_CONTRACT.schemas });
const HOMEBOY_FUZZ_CONTRACT_VERSION = HOMEBOY_FUZZ_CORE_CONTRACT.version;
const HOMEBOY_FUZZ_CAMPAIGN_SCHEMA = HOMEBOY_FUZZ_SCHEMAS.campaign;
const HOMEBOY_FUZZ_FINDING_SCHEMA = HOMEBOY_FUZZ_SCHEMAS.finding;

module.exports = {
	HOMEBOY_FUZZ_CORE_CONTRACT,
	HOMEBOY_FUZZ_SCHEMAS,
	HOMEBOY_FUZZ_CONTRACT_VERSION,
	HOMEBOY_FUZZ_CAMPAIGN_SCHEMA,
	HOMEBOY_FUZZ_FINDING_SCHEMA,
};
