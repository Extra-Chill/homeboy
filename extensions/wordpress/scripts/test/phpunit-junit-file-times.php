<?php
// PHPUnit's class-level suites carry the test class file and include all
// data-provider cases in their time. Do not also count individual test cases.
libxml_use_internal_errors(true);
$document = new DOMDocument();
if (!$document->loadXML(stream_get_contents(STDIN), LIBXML_NONET) || $document->doctype
    || $document->documentElement->tagName !== 'testsuites') {
    exit(1);
}
$xpath = new DOMXPath($document);
$times = [];
foreach ($xpath->query('//testsuite[@file and @time and not(ancestor::testsuite[@file])]') as $suite) {
    $time = $suite->getAttribute('time');
    if (is_numeric($time) && is_finite((float) $time) && (float) $time > 0) {
        $times[] = [$suite->getAttribute('file'), (float) $time];
    }
}
echo json_encode($times, JSON_THROW_ON_ERROR);
