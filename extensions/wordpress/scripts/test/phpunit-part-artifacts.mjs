import { mkdir, readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';

export async function mergePhpunitPartArtifacts(root, parts, status, phpunitAggregate) {
  const files = path.join(root, 'files');
  await mkdir(files, { recursive: true });
  const writeJson = (name, value) => writeFile(path.join(files, name), `${JSON.stringify(value, null, 2)}\n`);
  const read = (part, name) => readFile(path.join(part.directory, 'files', name), 'utf8');
  const optional = async (part, name) => {
    try { return JSON.parse(await read(part, name)); } catch (error) {
      if (error.code !== 'ENOENT') throw error;
      return null;
    }
  };
  const summary = { total: 0, passed: 0, failed: 0, skipped: 0, unknown: 0 };
  const suites = [];
  const outputs = [];
  let assertions = 0;
  const diagnoses = [];
  const steps = [];
  const timeouts = [];
  const diagnostics = [];
  for (const part of parts) {
    const { name, files: selected, exitCode, termination, error, directory } = part;
    const identity = { part: name, files: selected, status: part.status, exit_code: exitCode, termination, error };
    if (!directory) {
      diagnoses.push(identity);
      continue;
    }
    const results = JSON.parse(await read(part, 'test-results.json'));
    for (const key of Object.keys(summary)) summary[key] += results.summary[key] || 0;
    // The parts retain the original recipe, runtime artifacts and log paths.
    // The merged stream is the raw-log reference for the published aggregate.
    suites.push(...(results.suites || []).map(({ rawLogReferences, ...suite }) => ({ ...suite, part: name })));
    const output = await read(part, 'phpunit-output.log');
    assertions += results.summary.assertions ?? phpunitAggregate(output)?.assertions ?? 0;
    outputs.push(`=== PHPUnit ${name} ===\n${output}`);
    diagnoses.push({ ...identity, diagnosis: JSON.parse(await read(part, 'phpunit-execution-diagnosis.json')) });
    steps.push({ part: name, ledger: JSON.parse(await read(part, 'recipe-run-steps.json')) });
    const timeout = await optional(part, 'wp-codebox-timeout-diagnostics.json');
    if (timeout) timeouts.push({ part: name, timeout });
    const report = await optional(part, 'diagnostics.json');
    if (report?.schema === 'wp-codebox/artifact-diagnostics/v1' && Array.isArray(report.diagnostics)) diagnostics.push(...report.diagnostics);
  }
  const evidenceReferences = [
    { kind: 'structured-test-results', uri: 'artifact://files/test-results.json' },
    { kind: 'raw-phpunit-output', uri: 'artifact://files/phpunit-output.log' },
    { kind: 'test-execution-diagnosis', uri: 'artifact://files/phpunit-execution-diagnosis.json' },
    { kind: 'recipe-run-steps', uri: 'artifact://files/recipe-run-steps.json' },
  ];
  if (timeouts.length) {
    evidenceReferences.push({ kind: 'wp-codebox-timeout-diagnostics', uri: 'artifact://files/wp-codebox-timeout-diagnostics.json' });
    await writeJson('wp-codebox-timeout-diagnostics.json', { parts: timeouts });
  }
  // The failure parser takes metadata from the last PHPUnit summary line.
  outputs.push(`Tests: ${summary.total}, Assertions: ${assertions}, Skipped: ${summary.skipped}.\n`);
  await Promise.all([
    writeJson('test-results.json', { schema: 'wp-codebox/test-results/v1', status, summary, suites, evidenceReferences,
      rawLogReferences: [{ path: 'files/phpunit-output.log', kind: 'phpunit-output' }] }),
    writeFile(path.join(files, 'phpunit-output.log'), outputs.join('\n')),
    writeJson('phpunit-execution-diagnosis.json', { status, executed_tests: summary.total, parts: diagnoses }),
    writeJson('recipe-run-steps.json', { parts: steps }),
    writeJson('diagnostics.json', { schema: 'wp-codebox/artifact-diagnostics/v1', diagnostics }),
  ]);
}
