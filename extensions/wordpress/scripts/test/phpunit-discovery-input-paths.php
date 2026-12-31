<?php
// Inspect local XML for cache eligibility and path inputs, not suite membership.
// WP Codebox alone decides which of these inputs are PHPUnit test files.
$xml = stream_get_contents(STDIN);
libxml_use_internal_errors(true);
$document = new DOMDocument();
if (!$document->loadXML($xml, LIBXML_NONET) || $document->doctype
    || $document->documentElement->tagName !== 'phpunit') {
    exit(1);
}
foreach ($document->childNodes as $node) {
    if ($node->nodeType === XML_PI_NODE) {
        exit(1);
    }
}
$xpath = new DOMXPath($document);
if ($xpath->evaluate('boolean(//*[@bootstrap or local-name()="extensions" or local-name()="listeners" or namespace-uri()!=""] | //processing-instruction())')) {
    exit(1);
}
$paths = [];
foreach ($xpath->query('//testsuite/directory | //testsuite/file') as $entry) {
    if ($entry->childElementCount !== 0) {
        exit(1);
    }
    $path = trim($entry->textContent);
    if ($path !== '') {
        $paths[] = [$entry->tagName, $path];
    }
}
echo json_encode($paths, JSON_THROW_ON_ERROR);
