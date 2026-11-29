'use strict';

/**
 * Homeboy core fuzz contract, shared by every extension fuzz runner.
 *
 * `homeboy-fuzz-contract.json` is the serialized `fuzz_core_contract()` from
 * `crates/homeboy-fuzz`; a core test fails when it drifts. Runners import
 * schema IDs and the contract version from here instead of re-declaring
 * `homeboy/fuzz-*` literals, so a core contract bump surfaces in one place.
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
