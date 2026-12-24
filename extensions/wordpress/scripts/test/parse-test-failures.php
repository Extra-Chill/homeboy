<?php
/**
 * Parse PHPUnit output into structured failure data for homeboy review test --analyze.
 *
 * Orchestrator that delegates to format-specific parsers (standard, testdox)
 * and uses shared error classification. Each parser returns raw blocks with
 * 'header' and 'body_lines' keys. This file converts them into TestFailure
 * structures matching homeboy's TestAnalysisInput schema.
 *
 * Output fields per failure preserve the legacy Homeboy analysis keys and add
 * normalized sidecar keys consumed by cross-runner tooling:
 * - test_name/test_id: fully qualified test method name
 * - test_file: component-relative test file (the inventory unit; see
 *   resolve_component_test_file())
 * - error_type/failure_type: exception/error class name
 * - message: error message
 * - source_file/source_line: deepest non-test frame source location
 * - suite: test framework/suite label
 * - file/line: normalized primary failure location
 * - fingerprint: stable hash for grouping equivalent failures
 * - stdout_excerpt/stderr_excerpt: bounded captured output excerpts
 *
 * Usage: php parse-test-failures.php <phpunit_output_file|wp-codebox-artifact-dir|wp-codebox-test-results.json> [component_path]
 */

require_once __DIR__ . '/parsers/classify-error.php';
require_once __DIR__ . '/parsers/standard.php';
require_once __DIR__ . '/parsers/testdox.php';

if ( $argc < 2 ) {
	fwrite( STDERR, "Usage: php parse-test-failures.php <phpunit_output_file> [component_path]\n" );
	exit( 1 );
}

$output_file    = $argv[1];
$component_path = $argc >= 3 ? rtrim( $argv[2], '/' ) . '/' : '';

if ( is_dir( $output_file ) && file_exists( $output_file . '/files/test-results.json' ) ) {
	$output_file = $output_file . '/files/test-results.json';
}

if ( ! file_exists( $output_file ) ) {
	fwrite( STDERR, "File not found: $output_file\n" );
	exit( 1 );
}

$raw   = file_get_contents( $output_file );
$lines = explode( "\n", $raw );

$wp_codebox_payload = json_decode( $raw, true );
if ( is_array( $wp_codebox_payload ) && ( $wp_codebox_payload['schema'] ?? '' ) === 'wp-codebox/test-results/v1' ) {
	echo json_encode(
		normalize_failure_test_files( parse_wp_codebox_test_results( $wp_codebox_payload, $output_file, $component_path ), $component_path ),
		JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES
	) . "\n";
	exit( 0 );
}

if ( preg_match( '/^HOST_SMOKE_FAIL:/m', $raw ) ) {
	echo json_encode(
		normalize_failure_test_files( parse_host_smoke_test_results( $raw ), $component_path ),
		JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES
	) . "\n";
	exit( 0 );
}

// ============================================================================
// Phase 1: Extract test counts from summary line
// ============================================================================

$total  = 0;
$passed = 0;

// Success: "OK (N tests, N assertions)"
if ( preg_match( '/OK \((\d+) tests?/', $raw, $m ) ) {
	$total  = (int) $m[1];
	$passed = $total;
}
// Failure: "Tests: N, Assertions: N, Errors: N, Failures: N, Skipped: N."
elseif ( preg_match( '/^Tests:\s*(\d+)/m', $raw, $m ) ) {
	$total        = (int) $m[1];
	$errors       = 0;
	$failed_count = 0;
	$skipped      = 0;
	if ( preg_match( '/Errors:\s*(\d+)/', $raw, $em ) ) {
		$errors = (int) $em[1];
	}
	if ( preg_match( '/Failures:\s*(\d+)/', $raw, $fm ) ) {
		$failed_count = (int) $fm[1];
	}
	if ( preg_match( '/Skipped:\s*(\d+)/', $raw, $sm ) ) {
		$skipped = (int) $sm[1];
	}
	$passed = max( 0, $total - $errors - $failed_count - $skipped );
}

// ============================================================================
// Phase 2: Parse failure blocks — try each parser until one produces results
// ============================================================================

$blocks = parse_standard_blocks( $lines );

if ( empty( $blocks ) ) {
	$blocks = parse_testdox_blocks( $lines );
}

// ============================================================================
// Phase 3: Convert raw blocks into TestFailure structures
// ============================================================================

$failures = [];

foreach ( $blocks as $block ) {
	$header = $block['header'];
	$body   = $block['body_lines'];

	// Parse test name from header
	// Format: "Namespace\ClassTest::testMethod" or with " with data set #0"
	$test_name = $header;
	if ( strpos( $test_name, ' with data set' ) !== false ) {
		$test_name = substr( $test_name, 0, strpos( $test_name, ' with data set' ) );
	}

	// Separate message lines from trace lines
	$message_lines = [];
	$trace_lines   = [];
	$in_trace      = false;

	foreach ( $body as $bline ) {
		$trimmed = trim( $bline );

		if ( $trimmed === '' ) {
			continue;
		}

		// Stack trace lines: "/path/to/file.php:42"
		if ( preg_match( '#^(/[^\s:]+\.php):(\d+)$#', $trimmed ) ||
			preg_match( '#^(/[^\s:]+\.php:\d+)$#', $trimmed ) ) {
			$in_trace      = true;
			$trace_lines[] = $trimmed;
			continue;
		}

		// Indented trace: "at /path/to/file.php:42"
		if ( preg_match( '#^\s*at\s+(/[^\s:]+\.php):(\d+)#', $bline ) ) {
			$in_trace      = true;
			$trace_lines[] = $trimmed;
			continue;
		}

		if ( ! $in_trace ) {
			$message_lines[] = $trimmed;
		}
	}

	$message = rtrim( implode( "\n", $message_lines ) );

	// Classify error type using shared logic
	$error_type = classify_error_type( $message );

	// Extract source/test files from trace
	$source_info = extract_source_from_trace( $trace_lines, $component_path );
	$source_file = $source_info['source_file'];
	$source_line = $source_info['source_line'];
	$test_file   = $source_info['test_file'];

	// Fallback: guess test file from test name
	if ( empty( $test_file ) ) {
		$test_file = guess_test_file_from_name( $test_name );
	}

	// Fallback: extract source from message (fatal errors)
	if ( empty( $source_file ) ) {
		$msg_source = extract_source_from_message( $message, $component_path );
		if ( $msg_source ) {
			$source_file = $msg_source['source_file'];
			$source_line = $msg_source['source_line'];
		}
	}

	$file           = $source_file ?: $test_file;
	$line           = $source_line ?: 0;
	$stdout_excerpt = make_output_excerpt( array_merge( [ $header ], $body ) );
	$fingerprint    = make_failure_fingerprint( $test_name, $file, $line, $error_type, $message );

	$failures[] = [
		'test_name'      => $test_name,
		'test_file'      => $test_file,
		'error_type'     => $error_type,
		'message'        => $message,
		'source_file'    => $source_file,
		'source_line'    => $source_line,
		'test_id'        => $test_name,
		'suite'          => 'phpunit',
		'file'           => $file,
		'line'           => $line,
		'failure_type'   => $error_type,
		'fingerprint'    => $fingerprint,
		'stdout_excerpt' => $stdout_excerpt,
		'stderr_excerpt' => '',
		'status'         => $block['status'] ?? 'failure',
		'stack_trace'    => implode( "\n", $trace_lines ),
	];
}

/**
 * Create a stable grouping key from the normalized failure identity.
 */
function make_failure_fingerprint( string $test_name, string $file, int $line, string $error_type, string $message ): string {
	$first_message_line = strtok( $message, "\n" );
	if ( $first_message_line === false ) {
		$first_message_line = '';
	}

	return hash( 'sha256', implode( "\0", [ $test_name, $file, (string) $line, $error_type, $first_message_line ] ) );
}

/**
 * Keep failure excerpts compact enough for sidecar consumers and PR comments.
 *
 * @param array $lines Raw output lines for one failure block.
 */
function make_output_excerpt( array $lines ): string {
	$excerpt = trim( implode( "\n", array_slice( $lines, 0, 40 ) ) );

	if ( strlen( $excerpt ) > 4000 ) {
		$excerpt = substr( $excerpt, 0, 3997 ) . '...';
	}

	return $excerpt;
}

/**
 * Keep the end of a failed script's output, where its fatal and marker are.
 */
function make_output_tail( string $output ): string {
	$tail = trim( implode( "\n", array_slice( explode( "\n", $output ), -40 ) ) );

	return strlen( $tail ) > 4000 ? '...' . substr( $tail, -3997 ) : $tail;
}

/**
 * Output of one standalone smoke: everything between its begin and fail markers.
 */
function standalone_smoke_failure_context( string $raw, string $file, int $fail_offset ): string {
	$before = "\n" . substr( $raw, 0, $fail_offset );
	$begin  = "\nPHP_SMOKE_BEGIN:" . $file . "\n";
	$start  = strrpos( $before, $begin );

	return $start === false ? '' : substr( $before, $start + strlen( $begin ) );
}

/**
 * Read the cause the runner selected. It prints that line directly before the
 * fail marker; choosing one again from interleaved output could disagree.
 */
function standalone_smoke_failure_cause( string $context, string $file ): string {
	$lines  = explode( "\n", rtrim( $context, "\n" ) );
	$last   = (string) end( $lines );
	$marker = 'PHP_SMOKE_CAUSE:' . $file . ':';

	return strpos( $last, $marker ) === 0 ? substr( $last, strlen( $marker ) ) : '';
}

/**
 * Normalize host-smoke runner markers into Homeboy's failure sidecar shape.
 */
function parse_host_smoke_test_results( string $raw ): array {
	$lines    = explode( "\n", $raw );
	$passed   = preg_match_all( '/^HOST_SMOKE_OK:/m', $raw );
	$failures = [];

	foreach ( $lines as $index => $line ) {
		if ( ! preg_match( '/^HOST_SMOKE_FAIL:(.+):exit=(\d+)$/', $line, $match ) ) {
			continue;
		}

		$file       = $match[1];
		$exit_code  = (int) $match[2];
		$context    = host_smoke_failure_context_lines( $lines, $index );
		$message    = host_smoke_failure_message( $context, $file, $exit_code );
		$test_name  = 'Host smoke failed: ' . $file;
		$error_type = 'HostSmokeFailure';

		$failures[] = [
			'test_name'      => $test_name,
			'test_file'      => $file,
			'error_type'     => $error_type,
			'message'        => $message,
			'source_file'    => $file,
			'source_line'    => 0,
			'test_id'        => $test_name,
			'suite'          => 'host-smoke',
			'file'           => $file,
			'line'           => 0,
			'failure_type'   => $error_type,
			'fingerprint'    => make_failure_fingerprint( $test_name, $file, 0, $error_type, $message ),
			'stdout_excerpt' => make_output_excerpt( $context ),
			'stderr_excerpt' => '',
			'exit_code'      => $exit_code,
		];
	}

	return [
		'failures' => $failures,
		'total'    => $passed + count( $failures ),
		'passed'   => $passed,
	];
}

/**
 * Keep the failed script output and runner marker together for PR comments.
 *
 * @param array<int,string> $lines Raw runner output lines.
 * @return array<int,string>
 */
function host_smoke_failure_context_lines( array $lines, int $marker_index ): array {
	$start = max( 0, $marker_index - 12 );
	for ( $i = $marker_index - 1; $i >= 0; $i-- ) {
		if ( strpos( $lines[ $i ], 'HOST_SMOKE_BEGIN:' ) === 0 ) {
			$start = $i;
			break;
		}
	}

	$end = min( count( $lines ) - 1, $marker_index + 4 );

	return array_slice( $lines, $start, $end - $start + 1 );
}

/**
 * Prefer assertion text from the smoke script over the runner marker.
 *
 * @param array<int,string> $context Failure-context lines from one smoke file.
 */
function host_smoke_failure_message( array $context, string $file, int $exit_code ): string {
	foreach ( $context as $line ) {
		$trimmed = trim( $line );
		if ( preg_match( '/^\[(FAIL|ERROR)\]\s+(.+)$/', $trimmed ) ) {
			return $trimmed;
		}
	}

	foreach ( $context as $line ) {
		$trimmed = trim( $line );
		if ( $trimmed !== '' && strpos( $trimmed, 'HOST_SMOKE_' ) !== 0 && strpos( $trimmed, 'Host smoke test failed:' ) !== 0 ) {
			return $trimmed;
		}
	}

	return sprintf( 'Host smoke test failed: %s (exit %d)', $file, $exit_code );
}

// ============================================================================
// Output
// ============================================================================

// The outer runner's standalone scripts can fail alongside PHPUnit. Keep
// their inventory identity, and append rather than replacing backend evidence.
$smoke_passed = preg_match_all( '/^PHP_SMOKE_OK:.+$/m', $raw );
$smoke_failed = preg_match_all( '/^PHP_SMOKE_FAIL:(.+):exit=(\d+)$/m', $raw, $smoke_matches, PREG_SET_ORDER | PREG_OFFSET_CAPTURE );
foreach ( $smoke_matches as $match ) {
	$file    = $match[1][0];
	$context = standalone_smoke_failure_context( $raw, $file, $match[0][1] );
	$cause   = standalone_smoke_failure_cause( $context, $file );
	$message = 'standalone PHP smoke exited ' . $match[2][0] . ( $cause === '' ? '' : ': ' . $cause );
	$failures[] = [
		'test_name' => $file,
		'test_id' => $file,
		'test_file' => $file,
		'file' => $file,
		'line' => 0,
		'suite' => 'standalone-php',
		'message' => $message,
		'error_type' => 'test_failure',
		'failure_type' => 'test_failure',
		// The runner's own record of this failure, so both group together:
		// namespace, test ID, suite, file, line, message, failure type.
		'fingerprint' => hash( 'sha256', implode( "\0", [ 'standalone-php', $file, '', $file, '', $message, 'test_failure' ] ) ),
		'stdout_excerpt' => make_output_tail( $context . $match[0][0] ),
		'stderr_excerpt' => '',
	];
}
$total += $smoke_passed + $smoke_failed;
$passed += $smoke_passed;

$output = [
	'failures' => $failures,
	'total'    => $total,
	'passed'   => $passed,
	'metadata' => phpunit_failure_metadata( $failures, $raw ),
];

// Smoke output may hold any bytes, and one invalid sequence would otherwise
// make json_encode() drop every record.
echo json_encode( normalize_failure_test_files( $output, $component_path ), JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES | JSON_INVALID_UTF8_SUBSTITUTE ) . "\n";

/**
 * Normalize WP Codebox test artifacts into Homeboy's WordPress failure sidecar.
 */
function parse_wp_codebox_test_results( array $payload, string $test_results_path, string $component_path ): array {
	$summary = is_array( $payload['summary'] ?? null ) ? $payload['summary'] : [];
	$total   = (int) ( $summary['total'] ?? 0 );
	$passed  = (int) ( $summary['passed'] ?? 0 );

	$artifact_root = dirname( dirname( $test_results_path ) );
	$raw_excerpt   = make_wp_codebox_raw_log_excerpt( $payload, $artifact_root );
	$failures      = [];
	$suites        = is_array( $payload['suites'] ?? null ) ? $payload['suites'] : [];

	foreach ( $suites as $suite ) {
		if ( ! is_array( $suite ) ) {
			continue;
		}

		$suite_name = (string) ( $suite['name'] ?? 'wp-codebox' );
		foreach ( wp_codebox_failure_entries( $suite ) as $entry ) {
			if ( ! is_array( $entry ) ) {
				continue;
			}

			$failures[] = normalize_wp_codebox_failure_entry( $entry, $suite_name, $component_path, $raw_excerpt );
		}
	}

	$raw_output = wp_codebox_raw_phpunit_output( $payload, $artifact_root );
	if ( $raw_output !== '' && count( $failures ) < (int) ( $summary['failed'] ?? 0 ) ) {
		$existing_test_ids = array_column( $failures, 'test_id' );
		foreach ( parse_wp_codebox_phpunit_text( $raw_output, $component_path ) as $text_failure ) {
			if ( ! in_array( $text_failure['test_id'], $existing_test_ids, true ) ) {
				$failures[]         = $text_failure;
				$existing_test_ids[] = $text_failure['test_id'];
			}
		}
	}
	$failures = array_merge( $failures, wp_codebox_diagnostic_failures( $artifact_root, $component_path, $raw_excerpt ) );

	return [
		'failures' => $failures,
		'total'    => $total,
		'passed'   => $passed,
		'metadata' => phpunit_failure_metadata( $failures, $raw_output ),
	];
}

/**
 * Parse PHPUnit 9's numbered textual failure and error sections.
 */
function parse_wp_codebox_phpunit_text( string $raw, string $component_path ): array {
	$records = [];
	foreach ( parse_standard_blocks( explode( "\n", $raw ) ) as $block ) {
		$test_name    = preg_replace( '/ with data set.*$/', '', $block['header'] );
		$message_lines = [];
		$trace_lines   = [];
		$in_trace      = false;
		foreach ( $block['body_lines'] as $line ) {
			$trimmed = trim( $line );
			if ( $trimmed === '' ) {
				continue;
			}
			if ( preg_match( '#^(/[^\s:]+\.php):\d+$#', $trimmed ) || preg_match( '#^\s*at\s+(/[^\s:]+\.php):\d+#', $line ) ) {
				$in_trace      = true;
				$trace_lines[] = preg_replace( '/^at\s+/', '', $trimmed );
				continue;
			}
			if ( ! $in_trace ) {
				$message_lines[] = $trimmed;
			}
		}
		$message     = implode( "\n", $message_lines );
		$error_type = classify_error_type( $message );
		$source      = extract_source_from_trace( $trace_lines, $component_path );
		$test_file   = $source['test_file'] ?: guess_test_file_from_name( $test_name );
		$file        = $source['source_file'] ?: $test_file;
		$line        = $source['source_line'];
		$records[]   = [
			'test_name'      => $test_name,
			'test_file'      => $test_file,
			'error_type'     => $error_type,
			'message'        => $message,
			'source_file'    => $source['source_file'],
			'source_line'    => $line,
			'test_id'        => $test_name,
			'suite'          => 'phpunit',
			'file'           => $file,
			'line'           => $line,
			'failure_type'   => $error_type,
			'fingerprint'    => make_failure_fingerprint( $test_name, $file, $line, $error_type, $message ),
			'stdout_excerpt' => make_output_excerpt( array_merge( [ $block['header'] ], $block['body_lines'] ) ),
			'stderr_excerpt' => '',
			'status'         => $block['status'] ?? 'failure',
			'stack_trace'    => implode( "\n", $trace_lines ),
		];
	}
	return $records;
}

/**
 * Load the complete PHPUnit stream referenced by WP Codebox.
 */
function wp_codebox_raw_phpunit_output( array $payload, string $artifact_root ): string {
	foreach ( (array) ( $payload['rawLogReferences'] ?? [] ) as $reference ) {
		if ( ! is_array( $reference ) || ( $reference['kind'] ?? '' ) !== 'phpunit-output' || empty( $reference['path'] ) ) {
			continue;
		}
		$path = substr( $reference['path'], 0, 1 ) === '/' ? $reference['path'] : $artifact_root . '/' . $reference['path'];
		if ( is_file( $path ) ) {
			return (string) file_get_contents( $path );
		}
	}
	return '';
}

/**
 * Keep aggregate failure/error/assertion metadata aligned with parsed records.
 */
function phpunit_failure_metadata( array $failures, string $raw ): array {
	$phpunit_failures = array_filter( $failures, static fn( $failure ) => strtolower( (string) ( $failure['suite'] ?? 'phpunit' ) ) === 'phpunit' );
	$errors = count( array_filter( $phpunit_failures, static fn( $failure ) => ( $failure['status'] ?? '' ) === 'error' ) );
	$assertion_failures = count( array_filter( $phpunit_failures, static fn( $failure ) => ( $failure['status'] ?? 'failure' ) === 'failure' ) );
	$assertions = 0;
	$skipped = 0;
	if ( preg_match_all( '/^Tests:\s*\d+.*$/m', $raw, $summary_lines ) && ! empty( $summary_lines[0] ) ) {
		$summary = end( $summary_lines[0] );
		preg_match( '/Assertions:\s*(\d+)/', $summary, $assertion_match );
		preg_match( '/Skipped:\s*(\d+)/', $summary, $skipped_match );
		$assertions = (int) ( $assertion_match[1] ?? 0 );
		$skipped = (int) ( $skipped_match[1] ?? 0 );
	}
	return [
		'assertions' => $assertions,
		'failures'   => $assertion_failures,
		'errors'     => $errors,
		'skipped'    => $skipped,
	];
}

/**
 * Convert generic WP Codebox artifact diagnostics into Homeboy failure entries.
 */
function wp_codebox_diagnostic_failures( string $artifact_root, string $component_path, string $raw_excerpt ): array {
	$diagnostics_path = $artifact_root . '/files/diagnostics.json';
	if ( ! is_file( $diagnostics_path ) ) {
		return [];
	}

	$payload = json_decode( (string) file_get_contents( $diagnostics_path ), true );
	if ( ! is_array( $payload ) || ( $payload['schema'] ?? '' ) !== 'wp-codebox/artifact-diagnostics/v1' ) {
		return [];
	}

	$entries     = [];
	$diagnostics = is_array( $payload['diagnostics'] ?? null ) ? $payload['diagnostics'] : [];
	foreach ( $diagnostics as $diagnostic ) {
		if ( ! is_array( $diagnostic ) ) {
			continue;
		}

		$severity = strtolower( (string) ( $diagnostic['severity'] ?? 'warning' ) );
		if ( ! in_array( $severity, [ 'error', 'warning' ], true ) ) {
			continue;
		}

		$diagnostic_id = (string) ( $diagnostic['id'] ?? $diagnostic['type'] ?? 'wp-codebox diagnostic' );
		$message       = (string) ( $diagnostic['message'] ?? $diagnostic['type'] ?? $diagnostic_id );
		$file          = wp_codebox_normalize_component_path( (string) ( $diagnostic['path'] ?? '' ), $component_path );
		$error_type    = 'WPCodebox' . ucfirst( $severity ) . 'Diagnostic';

		$entries[] = [
			'test_name'      => $diagnostic_id,
			'test_file'      => '',
			'error_type'     => $error_type,
			'message'        => $message,
			'source_file'    => $file,
			'source_line'    => 0,
			'test_id'        => $diagnostic_id,
			'suite'          => 'wp-codebox-diagnostics',
			'file'           => $file,
			'line'           => 0,
			'failure_type'   => $error_type,
			'fingerprint'    => make_failure_fingerprint( $diagnostic_id, $file, 0, $error_type, $message ),
			'stdout_excerpt' => make_output_excerpt( explode( "\n", $raw_excerpt ) ),
			'stderr_excerpt' => '',
			'diagnostic'     => $diagnostic,
		];
	}

	return $entries;
}

/**
 * Extract failed test entries from the flexible WP Codebox suite shape.
 */
function wp_codebox_failure_entries( array $suite ): array {
	$entries = [];

	foreach ( [ 'failures' => 'failure', 'errors' => 'error' ] as $key => $status ) {
		if ( is_array( $suite[ $key ] ?? null ) ) {
			foreach ( $suite[ $key ] as $entry ) {
				if ( is_array( $entry ) && empty( $entry['status'] ) ) {
					$entry['status'] = $status;
				}
				$entries[] = $entry;
			}
		}
	}

	$test_entries = [];
	foreach ( [ 'testCases', 'cases', 'tests' ] as $key ) {
		if ( is_array( $suite[ $key ] ?? null ) ) {
			$test_entries = $suite[ $key ];
			break;
		}
	}

	foreach ( $test_entries as $test ) {
		if ( is_array( $test ) && in_array( $test['status'] ?? '', [ 'failed', 'error' ], true ) ) {
			if ( $test['status'] === 'failed' ) {
				$test['status'] = 'failure';
			}
			$entries[] = $test;
		}
	}

	return $entries;
}

/**
 * Convert one WP Codebox failure entry into the existing TestFailure shape.
 */
function normalize_wp_codebox_failure_entry( array $entry, string $suite_name, string $component_path, string $raw_excerpt ): array {
	$test_name = (string) ( $entry['test_name'] ?? $entry['testName'] ?? $entry['test_id'] ?? $entry['id'] ?? $entry['name'] ?? 'wp-codebox failure' );
	$message   = (string) ( $entry['message'] ?? $entry['failureMessage'] ?? $entry['error'] ?? '' );

	if ( $message === '' && is_array( $entry['failure'] ?? null ) ) {
		$message = (string) ( $entry['failure']['message'] ?? $entry['failure']['error'] ?? '' );
	}

	$error_type = (string) ( $entry['error_type'] ?? $entry['errorType'] ?? $entry['failure_type'] ?? '' );
	if ( $error_type === '' && is_array( $entry['failure'] ?? null ) ) {
		$error_type = (string) ( $entry['failure']['type'] ?? $entry['failure']['errorType'] ?? '' );
	}
	if ( $error_type === '' ) {
		$error_type = classify_error_type( $message );
	}

	$test_file   = wp_codebox_normalize_component_path( (string) ( $entry['test_file'] ?? $entry['testFile'] ?? '' ), $component_path );
	$source_file = wp_codebox_normalize_component_path( (string) ( $entry['source_file'] ?? $entry['sourceFile'] ?? $entry['file'] ?? '' ), $component_path );
	$source_line = (int) ( $entry['source_line'] ?? $entry['sourceLine'] ?? $entry['line'] ?? 0 );

	if ( $test_file === '' && $source_file !== '' && ( strpos( $source_file, '/tests/' ) !== false || strpos( $source_file, 'Test.php' ) !== false ) ) {
		$test_file   = $source_file;
		$source_file = '';
		$source_line = 0;
	}

	if ( $test_file === '' ) {
		$test_file = guess_test_file_from_name( $test_name );
	}

	$file           = $source_file ?: $test_file;
	$line           = $source_line;
	$stdout_excerpt = (string) ( $entry['stdout_excerpt'] ?? $entry['stdout'] ?? $entry['output'] ?? '' );
	$stderr_excerpt = (string) ( $entry['stderr_excerpt'] ?? $entry['stderr'] ?? '' );
	$stack_trace    = (string) ( $entry['stack_trace'] ?? $entry['stackTrace'] ?? $entry['trace'] ?? '' );

	if ( $stdout_excerpt === '' ) {
		$stdout_excerpt = $raw_excerpt;
	}

	$fingerprint = (string) ( $entry['fingerprint'] ?? '' );
	if ( $fingerprint === '' ) {
		$fingerprint = make_failure_fingerprint( $test_name, $file, $line, $error_type, $message );
	}

	return [
		'test_name'      => $test_name,
		'test_file'      => $test_file,
		'error_type'     => $error_type,
		'message'        => $message,
		'source_file'    => $source_file,
		'source_line'    => $source_line,
		'test_id'        => $test_name,
		'suite'          => $suite_name ?: 'wp-codebox',
		'file'           => $file,
		'line'           => $line,
		'failure_type'   => $error_type,
		'fingerprint'    => $fingerprint,
		'stdout_excerpt' => make_output_excerpt( explode( "\n", $stdout_excerpt ) ),
		'stderr_excerpt' => make_output_excerpt( explode( "\n", $stderr_excerpt ) ),
		'status'         => in_array( $entry['status'] ?? '', [ 'error', 'failure' ], true ) ? $entry['status'] : 'failure',
		'stack_trace'    => $stack_trace,
	];
}

/**
 * Make artifact paths relative to the tested component when possible.
 */
function wp_codebox_normalize_component_path( string $file, string $component_path ): string {
	if ( $file === '' ) {
		return '';
	}

	if ( $component_path && strpos( $file, $component_path ) === 0 ) {
		return substr( $file, strlen( $component_path ) );
	}

	return $file;
}

/**
 * Preserve nearby command/runtime logs for debugging artifact-only failures.
 */
function make_wp_codebox_raw_log_excerpt( array $payload, string $artifact_root ): string {
	$references = is_array( $payload['rawLogReferences'] ?? null ) ? $payload['rawLogReferences'] : [];
	$chunks     = [];

	foreach ( $references as $reference ) {
		if ( ! is_array( $reference ) || empty( $reference['path'] ) ) {
			continue;
		}

		$path = (string) $reference['path'];
		if ( substr( $path, 0, 1 ) === '/' ) {
			$log_path = $path;
		} else {
			$log_path = $artifact_root . '/' . $path;
		}

		if ( ! is_file( $log_path ) ) {
			continue;
		}

		$contents = trim( (string) file_get_contents( $log_path ) );
		if ( $contents === '' ) {
			continue;
		}

		$chunks[] = $path . "\n" . $contents;
	}

	return make_output_excerpt( explode( "\n", implode( "\n\n", $chunks ) ) );
}

/**
 * Bind every failure to the component-relative test file that contains it.
 *
 * The WordPress test inventory plans component-relative test files
 * (`tests/unit/FooTest.php`), while PHPUnit reports `Class::method`. Homeboy
 * binds each method failure to its planned file through `test_file`, so that
 * field must name the same component file the inventory lists
 * (Extra-Chill/homeboy#18425).
 *
 * @param array  $output         Parser output with a `failures` list.
 * @param string $component_path Host component root (with trailing slash).
 * @return array
 */
function normalize_failure_test_files( array $output, string $component_path ): array {
	if ( empty( $output['failures'] ) || ! is_array( $output['failures'] ) ) {
		return $output;
	}
	$class_files = null;
	foreach ( $output['failures'] as $index => $failure ) {
		if ( ! is_array( $failure ) ) {
			continue;
		}
		$output['failures'][ $index ]['test_file'] = resolve_component_test_file(
			(string) ( $failure['test_file'] ?? '' ),
			(string) ( $failure['test_name'] ?? '' ),
			$component_path,
			$class_files
		);
	}
	return $output;
}

/**
 * Resolve a reported test file to the component-relative file it names.
 *
 * Runtimes such as WP Codebox execute the component from a mount
 * (`/wordpress/wp-content/plugins/<slug>/tests/...`), so trace paths carry the
 * sandbox prefix rather than the host component path: keep the longest path
 * suffix that exists in the component. When the trace held no test frame (an
 * assertion raised inside the WordPress test library) the name was guessed
 * from the class; resolve it from the file that declares the test class.
 * Unresolvable paths are returned unchanged.
 *
 * @param string     $test_file      Reported test file.
 * @param string     $test_name      `Class::method` test name.
 * @param string     $component_path Host component root (with trailing slash).
 * @param array|null $class_files    Lazily built class => [files] index.
 */
function resolve_component_test_file( string $test_file, string $test_name, string $component_path, ?array &$class_files ): string {
	$root = rtrim( $component_path, '/' );
	if ( $root === '' || ! is_dir( $root ) ) {
		return $test_file;
	}
	$file = ltrim( str_replace( '\\', '/', $test_file ), '/' );
	if ( $file !== '' && strpos( $test_file, $root . '/' ) === 0 ) {
		$file = substr( $test_file, strlen( $root ) + 1 );
	}
	if ( $file !== '' && is_file( $root . '/' . $file ) ) {
		return $file;
	}
	if ( $file !== '' && strpos( $test_file, '/' ) === 0 ) {
		$segments = explode( '/', $file );
		for ( $start = 1; $start < count( $segments ); $start++ ) {
			$candidate = implode( '/', array_slice( $segments, $start ) );
			if ( is_file( $root . '/' . $candidate ) ) {
				return $candidate;
			}
		}
	}

	if ( ! preg_match( '/^(.+?)::/', $test_name, $match ) ) {
		return $test_file;
	}
	$class_parts = explode( '\\', ltrim( $match[1], '\\' ) );
	$short_class = strtolower( (string) end( $class_parts ) );
	if ( $class_files === null ) {
		$class_files = component_test_class_files( $root );
	}
	$declaring = $class_files[ $short_class ] ?? [];
	return count( $declaring ) === 1 ? $declaring[0] : $test_file;
}

/**
 * Index the test classes declared under the component's tests directory.
 *
 * @return array<string, string[]> Lower-cased short class name => relative files.
 */
function component_test_class_files( string $root ): array {
	$index = [];
	$tests = $root . '/tests';
	if ( ! is_dir( $tests ) ) {
		return $index;
	}
	$iterator = new RecursiveIteratorIterator(
		new RecursiveDirectoryIterator( $tests, FilesystemIterator::SKIP_DOTS )
	);
	foreach ( $iterator as $entry ) {
		if ( ! $entry->isFile() || strtolower( $entry->getExtension() ) !== 'php' ) {
			continue;
		}
		$source = file_get_contents( $entry->getPathname() );
		if ( $source === false || ! preg_match_all( '/^\s*(?:(?:abstract|final|readonly)\s+)*class\s+([A-Za-z_][A-Za-z0-9_]*)/mi', $source, $matches ) ) {
			continue;
		}
		$relative = substr( $entry->getPathname(), strlen( $root ) + 1 );
		foreach ( $matches[1] as $class ) {
			$index[ strtolower( $class ) ][] = $relative;
		}
	}
	foreach ( $index as $class => $files ) {
		$index[ $class ] = array_values( array_unique( $files ) );
	}
	return $index;
}
