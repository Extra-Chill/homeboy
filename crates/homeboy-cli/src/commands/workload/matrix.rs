use std::collections::BTreeMap;

use clap::Args;
use serde::Serialize;

use super::WorkloadRunArgs;
use crate::commands::CmdResult;

#[derive(Args)]
pub(crate) struct WorkloadMatrixArgs {
    #[command(flatten)]
    run: WorkloadRunArgs,
    /// Settings axis in the form `key=value[,value...]`. Repeat for more axes.
    #[arg(long, required = true, conflicts_with_all = ["run_id", "baseline", "ratchet"])]
    setting_matrix: Vec<String>,
}

#[derive(Serialize)]
pub struct WorkloadMatrixOutput {
    command: &'static str,
    kind: String,
    cells: Vec<Cell>,
}

#[derive(Serialize)]
struct Cell {
    settings: BTreeMap<String, String>,
    run_id: String,
    status: String,
    metrics: BTreeMap<String, f64>,
}

pub(super) fn run(args: WorkloadMatrixArgs) -> CmdResult<WorkloadMatrixOutput> {
    let invalid = |message| {
        homeboy_core::Error::validation_invalid_argument("setting_matrix", message, None, None)
    };
    let mut axes = BTreeMap::new();
    for axis in &args.setting_matrix {
        let Some((key, values)) = axis.split_once('=') else {
            return Err(invalid(format!(
                "expected key=value[,value...], got `{axis}`"
            )));
        };
        let values = values.split(',').collect::<Vec<_>>();
        if key.is_empty() || values.contains(&"") || axes.insert(key, values).is_some() {
            return Err(invalid(format!("empty or duplicate matrix axis `{axis}`")));
        }
    }
    let mut cells = vec![BTreeMap::new()];
    for (key, values) in axes {
        if cells.len().saturating_mul(values.len()) > 256 {
            return Err(invalid("a workload matrix is limited to 256 cells".into()));
        }
        cells = cells
            .into_iter()
            .flat_map(|cell: BTreeMap<String, String>| {
                values.iter().map(move |value| {
                    let mut cell = cell.clone();
                    cell.insert(key.to_string(), value.to_string());
                    cell
                })
            })
            .collect();
    }
    let mut exit = 0;
    let mut results = Vec::with_capacity(cells.len());
    for settings in cells {
        let mut run = args.run.clone();
        run.target.setting_args.setting.extend(settings.clone());
        let (output, code) = super::run_run(run)?;
        exit = exit.max(code);
        let outcome = output.outcome;
        results.push(Cell {
            settings,
            run_id: outcome.run_id,
            status: outcome.status,
            metrics: outcome
                .result
                .map(|result| result.metrics)
                .unwrap_or_default(),
        });
    }
    Ok((
        WorkloadMatrixOutput {
            command: "workload.matrix",
            kind: args.run.kind,
            cells: results,
        },
        exit,
    ))
}
