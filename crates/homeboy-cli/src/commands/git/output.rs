use serde::{Serialize, Serializer};

use homeboy::core::git::subtree::SubtreePublicationEvidence;
use homeboy::core::git::{
    BaselineRunOutput, GitOutput, GithubFindOutput, GithubIssueOutput, GithubPrFleetOutput,
    GithubPrOutput, GithubPrReadinessOutput, PatchPreservationEvidence, PrLandOutput,
    PrMergeabilityReconcileOutput, PrPolicyDecision, PrRefreshOutput,
};
use homeboy::core::BulkResult;

pub enum GitCommandOutput {
    Single(GitOutput),
    Bulk(BulkResult<GitOutput>),
    Issue(GithubIssueOutput),
    Pr(GithubPrOutput),
    PrRefresh(PrRefreshOutput),
    PrReadiness(GithubPrReadinessOutput),
    MergeWhenGreen(homeboy::core::git::MergeWhenGreenOutput),
    Find(GithubFindOutput),
    ReconcileMergeability(PrMergeabilityReconcileOutput),
    Policy(PrPolicyDecision),
    Fleet(GithubPrFleetOutput),
    Land(PrLandOutput),
    Patch(PatchPreservationEvidence),
    Baseline(BaselineRunOutput),
    Subtree(Vec<SubtreePublicationEvidence>),
}

impl Serialize for GitCommandOutput {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let (variant, payload) = match self {
            GitCommandOutput::Single(output) => ("single", serde_json::to_value(output)),
            GitCommandOutput::Bulk(output) => ("bulk", serde_json::to_value(output)),
            GitCommandOutput::Issue(output) => ("issue", serde_json::to_value(output)),
            GitCommandOutput::Pr(output) => ("pr", serde_json::to_value(output)),
            GitCommandOutput::PrRefresh(output) => ("pr_refresh", serde_json::to_value(output)),
            GitCommandOutput::PrReadiness(output) => ("pr_readiness", serde_json::to_value(output)),
            GitCommandOutput::MergeWhenGreen(output) => {
                ("merge_when_green", serde_json::to_value(output))
            }
            GitCommandOutput::Find(output) => ("find", serde_json::to_value(output)),
            GitCommandOutput::ReconcileMergeability(output) => {
                ("reconcile_mergeability", serde_json::to_value(output))
            }
            GitCommandOutput::Policy(output) => ("policy", serde_json::to_value(output)),
            GitCommandOutput::Fleet(output) => ("fleet", serde_json::to_value(output)),
            GitCommandOutput::Land(output) => ("land", serde_json::to_value(output)),
            GitCommandOutput::Patch(output) => ("patch", serde_json::to_value(output)),
            GitCommandOutput::Baseline(output) => ("baseline", serde_json::to_value(output)),
            // Serialize inside an object: this serializer tags every variant by
            // inserting `variant`, which a bare sequence cannot carry. A `Vec`
            // payload serialized to a JSON array and failed every invocation,
            // preview included, with "payload must serialize as an object".
            GitCommandOutput::Subtree(output) => (
                "subtree",
                serde_json::to_value(serde_json::json!({ "publications": output })),
            ),
        };

        let mut payload = payload.map_err(serde::ser::Error::custom)?;
        let Some(object) = payload.as_object_mut() else {
            return Err(serde::ser::Error::custom(
                "git command output payload must serialize as an object",
            ));
        };
        object.insert(
            "variant".to_string(),
            serde_json::Value::String(variant.into()),
        );
        payload.serialize(serializer)
    }
}
