// A secondary node:test reporter: emit only per-test failures as JSON lines.
module.exports = async function* (events) {
    const names = [];
    for await (const { type, data } of events) {
        // Start/final result events follow report order, unlike enqueue and
        // completion events, which may interleave across concurrent tests.
        if (type === 'test:start') {
            names.length = data.nesting;
            names.push(data.name);
        }
        if (type !== 'test:fail' || data.todo || data.skip) continue;
        const error = data.details?.error;
        // Do not count a failed suite/parent again, or mistake a test file
        // that failed to load for a named test.
        if (data.details?.type === 'suite' || error?.failureType === 'subtestsFailed' ||
            data.name === data.file) continue;
        const ancestors = names.slice(0, data.nesting);
        yield JSON.stringify({
            file: data.file,
            line: data.line,
            suite: ancestors.join(' > '),
            name: [...ancestors, data.name].join(' > '),
            message: error?.message,
            errorType: error?.cause?.name || error?.failureType,
        }) + '\n';
    }
};
