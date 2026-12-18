import crypto from 'node:crypto';
import { readFile } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';
import { boundTextUtf8, redactText } from './redaction.mjs';

export function testFailureRecord({
    namespace, testId, testName = testId, suite, file, line, message, failureType,
    stdoutExcerpt = '', stderrExcerpt = '',
}) {
    const fingerprintInput = [namespace, testId, suite, file, line, message, failureType].join('\0');
    const sourceLine = line === '' ? null : Number(line || 0);
    const sanitizeExcerpt = (value) => boundTextUtf8(redactText(value));

    return {
        test_id: testId,
        test_name: testName,
        suite: suite || null,
        file: file || null,
        test_file: file || null,
        line: sourceLine,
        message,
        failure_type: failureType || 'test_failure',
        error_type: failureType || 'test_failure',
        fingerprint: crypto.createHash('sha256').update(fingerprintInput).digest('hex'),
        stdout_excerpt: sanitizeExcerpt(stdoutExcerpt),
        stderr_excerpt: sanitizeExcerpt(stderrExcerpt),
        source_file: file || null,
        source_line: sourceLine,
    };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
    const [namespace, testId, suite, file, line, message, failureType, inputFile] = process.argv.slice(2);
    const [stdoutExcerpt, stderrExcerpt] = (await readFile(inputFile, 'utf8')).split('\0');
    console.log(JSON.stringify(testFailureRecord({
        namespace, testId, suite, file, line, message, failureType, stdoutExcerpt, stderrExcerpt,
    })));
}
