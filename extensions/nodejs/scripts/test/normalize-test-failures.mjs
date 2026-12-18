import { readFileSync, realpathSync, writeFileSync } from 'node:fs';
import { isAbsolute, relative, resolve, sep } from 'node:path';
import { pathToFileURL } from 'node:url';

function* vitestFailures(report) {
    for (const file of JSON.parse(report).testResults) {
        for (const test of file.assertionResults) {
            if (test.status !== 'failed') continue;
            yield {
                file: file.name,
                name: test.fullName,
                suite: test.ancestorTitles?.join(' > '),
                line: test.location?.line,
                message: test.failureMessages?.[0]?.split('\n')[0],
                errorType: 'vitest_failure',
            };
        }
    }
}

function* nodeFailures(report) {
    for (const line of report.split('\n')) {
        if (line) yield JSON.parse(line);
    }
}

const [runner, reportPath, outputPath, checkout, sharedLib] = process.argv.slice(2);
const sharedUrl = pathToFileURL(`${sharedLib}/`);
const { boundTextUtf8, redactText } = await import(new URL('redaction.mjs', sharedUrl));
const { testFailureRecord } = await import(new URL('test-failure-record.mjs', sharedUrl));
const root = realpathSync(checkout);
const report = readFileSync(reportPath, 'utf8');
const failures = runner === 'vitest' ? vitestFailures(report) : nodeFailures(report);
const records = [];
for (const failure of failures) {
    if (!failure.file || !failure.name) continue;
    const file = relative(root, resolve(failure.file));
    if (!file || isAbsolute(file) || file === '..' || file.startsWith(`..${sep}`)) continue;
    const testId = `${file}::${failure.name}`;
    records.push(testFailureRecord({
        namespace: 'nodejs',
        testId,
        testName: failure.name,
        suite: failure.suite,
        file,
        line: failure.line ?? 0,
        message: boundTextUtf8(redactText(failure.message || 'Test failed')),
        failureType: failure.errorType,
    }));
}
if (records.length) writeFileSync(outputPath, JSON.stringify(records));
