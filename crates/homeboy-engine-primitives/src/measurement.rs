//! [`Measurement`] — the shared precondition for rendering a green verdict
//! (#10685).
//!
//! # The invariant
//!
//! **Absence of evidence is never evidence of success.** Before any gate reads
//! its verdict, it must be able to point at proof that it measured something.
//! A gate that cannot prove it measured must report `unknown` — never `pass`.
//!
//! # Why this is shared
//!
//! Several places in this repository had independently grown a local version of
//! this rule, and they disagreed with one another about what to do when the
//! instrument came back empty:
//!
//! * `homeboy-core/src/extension/test/run.rs::test_run_status` had the best of them
//!   — "a zero count or an all-skipped result proves only that the runner
//!   started" — and failed closed to `"failed"`.
//! * `homeboy-core/src/extension/lint/run/workflow.rs` had none, and still renders
//!   an unconditional `passed` when changed-file scoping resolves to zero
//!   runnable scopes — including when the changed set was *not* empty.
//!
//! This module is the one place those answers are reconciled. It is
//! deliberately behaviour-free apart from the classification itself: it decides
//! what a measurement *permits*, and leaves the caller to decide what it wants.
//!
//! # What this module does NOT do
//!
//! It classifies the **presence** of a measurement. It says nothing about
//! whether a measurement that exists was *interpreted* correctly. #10657 —
//! where a differential gate rewrote `current == base == 1` to `pass` — is a
//! comparison-semantics defect with fully accurate counts on both sides, and no
//! measurement-presence predicate can catch it. Do not reach for this module
//! expecting it to.

/// Whether the run that produced a measurement got to finish.
///
/// Checked *before* any count-based branch. A killed child usually never writes
/// its results sidecar, so it arrives with absent or partial counts; reading
/// those counts as a total is how a truncated run gets a verdict it did not
/// earn. #10644 established this ordering for the test phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunCompletion {
    /// The instrument ran to completion and had the opportunity to report
    /// everything it saw.
    Complete,
    /// The run was cut short. Whatever it reported is a prefix, not a total.
    Incomplete(IncompleteReason),
}

/// How a run was cut short. Reported verbatim so an operator can tell a budget
/// exhaustion apart from an OOM kill apart from a lost output stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncompleteReason {
    /// The run exhausted an execution budget.
    TimedOut,
    /// The process was terminated by a signal.
    Killed,
    /// The run's output was cut off, so counts read from it are a prefix.
    Truncated,
    /// The run did not finish and the cause was not established. Still not a
    /// pass: an unexplained early exit is strictly less reliable than an
    /// explained one.
    Unspecified,
}

/// What the instrument reported about the amount of work it observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observed {
    /// Structured counts survived: `units` units of work were observed.
    ///
    /// A "unit" is whatever the gate counts as evidence it did its job: an
    /// executed test, a fingerprinted source file, a linted file, a validated
    /// release asset. Zero is a legal value and is handled explicitly — it is
    /// not the same as [`Observed::Unreported`].
    Units(u64),
    /// The instrument produced no structured counts at all. There is nothing to
    /// read, which is materially different from reading a zero.
    Unreported,
}

/// A single gate's claim about what it measured.
///
/// Build with [`Measurement::units`], [`Measurement::unreported`] or
/// [`Measurement::advisory`], refine with [`Measurement::incomplete`], then call [`Measurement::assess`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measurement {
    observed: Observed,
    completion: RunCompletion,
    advisory: bool,
}

impl Measurement {
    /// The instrument reported `units` units of observed work.
    pub fn units(units: u64) -> Self {
        Self {
            observed: Observed::Units(units),
            completion: RunCompletion::Complete,
            advisory: false,
        }
    }

    /// The instrument produced no structured counts at all.
    pub fn unreported() -> Self {
        Self {
            observed: Observed::Unreported,
            completion: RunCompletion::Complete,
            advisory: false,
        }
    }

    /// An **advisory** measurement: informative, and permitted to move a verdict
    /// in neither direction.
    ///
    /// This exists because the opposite mistake is just as damaging as a false
    /// green. `bounded_directory_size` shells out to `du -sk`; when that failed
    /// the size came back `None`, liveness degraded to `"unknown"`, and prune
    /// became a silent no-op — an advisory instrument silently disabling a real
    /// operation. #10662 set the discipline: a failed advisory measurement
    /// changes the verdict in neither direction. [`MeasurementOutcome::Advisory`]
    /// is inert by construction, so a caller cannot accidentally gate on it.
    pub fn advisory() -> Self {
        Self {
            observed: Observed::Unreported,
            completion: RunCompletion::Complete,
            advisory: true,
        }
    }

    /// Record that the run producing this measurement did not finish.
    pub fn incomplete(mut self, reason: IncompleteReason) -> Self {
        self.completion = RunCompletion::Incomplete(reason);
        self
    }

    /// Classify the measurement. This is the predicate.
    ///
    /// Branch order is load-bearing:
    ///
    /// 1. **Advisory** first, so an advisory instrument that timed out still
    ///    moves nothing.
    /// 2. **Incompleteness** before counts, because a truncated run's counts are
    ///    a prefix and reading them as a total is #10644's defect.
    /// 3. **Unreported** before zero, because "nothing to read" and "read a
    ///    zero" are different states with different remedies.
    pub fn assess(&self) -> MeasurementOutcome {
        if self.advisory {
            return MeasurementOutcome::Advisory;
        }
        if let RunCompletion::Incomplete(reason) = self.completion {
            return MeasurementOutcome::Unmeasured(UnmeasuredReason::RunIncomplete(reason));
        }
        let units = match self.observed {
            Observed::Unreported => {
                return MeasurementOutcome::Unmeasured(UnmeasuredReason::NoStructuredCounts);
            }
            Observed::Units(units) => units,
        };
        if units > 0 {
            return MeasurementOutcome::Measured { units };
        }
        MeasurementOutcome::Unmeasured(UnmeasuredReason::ZeroUnits)
    }
}

/// Why a measurement cannot support a `pass`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmeasuredReason {
    /// The instrument produced no structured counts.
    NoStructuredCounts,
    /// The instrument observed zero units and nothing can say whether zero was
    /// the right answer.
    ZeroUnits,
    /// The run did not finish, so its counts are a prefix.
    RunIncomplete(IncompleteReason),
}

/// The classification of a measurement, and the only thing a gate may consult
/// before rendering `pass`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeasurementOutcome {
    /// Positive evidence: a run that finished observed at least one unit.
    Measured { units: u64 },
    /// No usable evidence, and no way to tell an honest zero from a broken
    /// instrument. `unknown` is the honest verdict; `pass` is forbidden.
    Unmeasured(UnmeasuredReason),
    /// Advisory. Constrains nothing, in either direction.
    Advisory,
}

impl MeasurementOutcome {
    /// **The invariant.** `false` means no verdict-producing path may render
    /// `pass` from this measurement.
    pub fn permits_pass(&self) -> bool {
        matches!(
            self,
            MeasurementOutcome::Measured { .. } | MeasurementOutcome::Advisory
        )
    }

    /// Constrain an intended verdict to one the measurement can actually
    /// support.
    ///
    /// The downgrade is `Pass -> Unknown`, deliberately **not** `Pass -> Fail`.
    /// Turning every unmeasured gate into a hard failure makes CI permanently
    /// red, and a permanently red gate is ignored — the same end state as the
    /// bug this predicate exists to prevent. `Unknown` is a first-class verdict
    /// here for the same reason #10561 made it one for `EvidenceManifest`: a
    /// gate that could not measure should say so rather than guess in either
    /// direction.
    pub fn constrain(&self, intended: Verdict) -> Verdict {
        match (self, intended) {
            // A gate may still fail for reasons it *did* establish (a non-zero
            // exit, a parse error); only the green is withheld.
            (MeasurementOutcome::Unmeasured(_), Verdict::Pass) => Verdict::Unknown,
            _ => intended,
        }
    }
}

/// The three verdicts a gate may render.
///
/// `Unknown` is deliberately distinct from `Fail`: "I could not measure" and "I
/// measured a problem" call for different actions from a reader, and collapsing
/// them destroys the only signal that tells an operator whether to fix the code
/// or fix the instrument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Unknown,
    Fail,
}

/// A verdict rendered by comparing a candidate measurement against a baseline.
///
/// The rule the issue states is literal and is implemented literally: **a
/// comparison with no structured counts on either side is never `pass`**. Both
/// sides are instruments, and a comparison inherits the weakest of them.
///
/// Advisory sides are ignored, per the advisory contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComparedMeasurement {
    /// The candidate under test.
    pub current: Measurement,
    /// The baseline it is being compared against.
    pub baseline: Measurement,
}

impl ComparedMeasurement {
    pub fn new(current: Measurement, baseline: Measurement) -> Self {
        Self { current, baseline }
    }

    /// The weaker of the two sides' outcomes.
    ///
    /// Severity order, worst first: `Unmeasured`, `Measured`, `Advisory`.
    pub fn assess(&self) -> MeasurementOutcome {
        let current = self.current.assess();
        let baseline = self.baseline.assess();
        for outcome in [current, baseline] {
            if matches!(outcome, MeasurementOutcome::Unmeasured(_)) {
                return outcome;
            }
        }
        // Both sides permit a pass. Report the candidate's own outcome, so a
        // caller that wants the unit count gets the candidate's.
        match current {
            MeasurementOutcome::Advisory => baseline,
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── The four clauses of the invariant, stated in #10685 ──

    #[test]
    fn a_comparison_with_no_counts_on_either_side_is_never_a_pass() {
        let measured = Measurement::units(7);
        for compared in [
            ComparedMeasurement::new(Measurement::unreported(), measured),
            ComparedMeasurement::new(measured, Measurement::unreported()),
            ComparedMeasurement::new(Measurement::unreported(), Measurement::unreported()),
        ] {
            assert!(
                !compared.assess().permits_pass(),
                "a comparison is only as strong as its weaker side"
            );
        }
        assert!(ComparedMeasurement::new(measured, measured)
            .assess()
            .permits_pass());
    }

    #[test]
    fn an_incomplete_run_is_never_a_pass_however_healthy_its_partial_counts() {
        for reason in [
            IncompleteReason::TimedOut,
            IncompleteReason::Killed,
            IncompleteReason::Truncated,
            IncompleteReason::Unspecified,
        ] {
            let outcome = Measurement::units(410).incomplete(reason).assess();
            assert_eq!(
                outcome,
                MeasurementOutcome::Unmeasured(UnmeasuredReason::RunIncomplete(reason)),
                "410 passing tests before a kill is a prefix, not a total"
            );
            assert!(!outcome.permits_pass());
        }
        // #10639/#10644: a child killed at its budget before writing its
        // results sidecar has absent counts and still cannot render green.
        let killed = Measurement::unreported()
            .incomplete(IncompleteReason::TimedOut)
            .assess();
        assert_eq!(killed.constrain(Verdict::Pass), Verdict::Unknown);
    }

    // ── The distinctions the invariant depends on ──

    #[test]
    fn no_counts_at_all_is_distinct_from_a_counted_zero() {
        assert_eq!(
            Measurement::unreported().assess(),
            MeasurementOutcome::Unmeasured(UnmeasuredReason::NoStructuredCounts)
        );
        assert_eq!(
            Measurement::units(0).assess(),
            MeasurementOutcome::Unmeasured(UnmeasuredReason::ZeroUnits)
        );
    }

    #[test]
    fn unknown_is_the_downgrade_not_fail() {
        let outcome = Measurement::units(0).assess();
        assert_eq!(outcome.constrain(Verdict::Pass), Verdict::Unknown);
        // A gate that established a failure by other means keeps it.
        assert_eq!(outcome.constrain(Verdict::Fail), Verdict::Fail);
        assert_eq!(outcome.constrain(Verdict::Unknown), Verdict::Unknown);
    }

    #[test]
    fn a_measured_gate_may_render_whatever_it_concluded() {
        let outcome = Measurement::units(1819).assess();
        assert_eq!(outcome, MeasurementOutcome::Measured { units: 1819 });
        for intended in [Verdict::Pass, Verdict::Unknown, Verdict::Fail] {
            assert_eq!(outcome.constrain(intended), intended);
        }
    }

    // ── Advisory measurements move verdicts in neither direction ──

    #[test]
    fn an_advisory_measurement_constrains_nothing_even_when_it_fails() {
        // The `du -sk` shape: an advisory instrument that itself died must not
        // degrade the verdict it was decorating.
        for measurement in [
            Measurement::advisory(),
            Measurement::advisory().incomplete(IncompleteReason::Killed),
        ] {
            let outcome = measurement.assess();
            assert_eq!(outcome, MeasurementOutcome::Advisory);
            for intended in [Verdict::Pass, Verdict::Unknown, Verdict::Fail] {
                assert_eq!(
                    outcome.constrain(intended),
                    intended,
                    "an advisory instrument must not move a verdict in either direction"
                );
            }
        }
    }

    #[test]
    fn an_advisory_side_does_not_weaken_a_comparison() {
        let compared = ComparedMeasurement::new(Measurement::units(3), Measurement::advisory());
        assert!(compared.assess().permits_pass());
        assert_eq!(compared.assess(), MeasurementOutcome::Measured { units: 3 });
    }

    #[test]
    fn a_comparison_reports_the_worst_side_not_the_first() {
        let compared = ComparedMeasurement::new(Measurement::units(3), Measurement::units(0));
        assert_eq!(
            compared.assess(),
            MeasurementOutcome::Unmeasured(UnmeasuredReason::ZeroUnits)
        );
    }
}
