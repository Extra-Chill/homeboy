// Shared imports and helpers are visible to every child test module.
use super::*;
use homeboy_core::test_support::HomeGuard;
use std::sync::{Arc, Mutex};

#[path = "tests/environment_and_cache.rs"]
mod environment_and_cache;
#[path = "tests/execution_and_supervision.rs"]
mod execution_and_supervision;
#[path = "tests/failure_and_invocation.rs"]
mod failure_and_invocation;
#[path = "tests/preflight_and_isolation.rs"]
mod preflight_and_isolation;

#[path = "tests/lint_overlap.rs"]
mod lint_overlap;

use failure_and_invocation::*;
