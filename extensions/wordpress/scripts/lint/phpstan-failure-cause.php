<?php

/**
 * Reduce the output of a PHPStan run that never analysed anything to its cause.
 *
 * PHPStan reports a rejected config as a Symfony console exception: an
 * `In <file> line <n>:` header, then the message hard-wrapped inside a
 * two-space margin, then usage text. The wrap can split a path or a word, so
 * the lines are rejoined by stripping only that margin. Any other output
 * (PHP fatals, `[ERROR]` banners) is reduced to its first error line.
 *
 * Reads the output from stdin and prints one line, or nothing when it is blank.
 */

$lines  = preg_split( '/\R/', (string) stream_get_contents( STDIN ) );
$cause  = '';
$inside = false;

foreach ( $lines as $line ) {
	if ( preg_match( '/^In \S+ line \d+:\s*$/', $line ) ) {
		$inside = true;
		continue;
	}
	if ( ! $inside ) {
		continue;
	}
	if ( trim( $line ) === '' ) {
		if ( trim( $cause ) !== '' ) {
			break;
		}
		continue;
	}
	$cause .= preg_replace( '/^ {2}| {2}$/', '', $line );
}

if ( trim( $cause ) === '' ) {
	$candidates = array_values( array_filter( array_map( 'trim', $lines ), 'strlen' ) );
	$errors     = preg_grep( '/error|exception|invalid/i', $candidates );
	$index      = $errors ? array_key_first( $errors ) : 0;
	$cause      = $candidates[ $index ] ?? '';
	// `Invalid configuration:` names the offending key on the next line.
	if ( substr( $cause, -1 ) === ':' ) {
		$cause .= ' ' . ( $candidates[ $index + 1 ] ?? '' );
	}
}

$cause = trim( (string) preg_replace( '/\s+/', ' ', $cause ) );

if ( strlen( $cause ) > 400 ) {
	$cause = rtrim( (string) preg_replace( '/[\x80-\xBF]*$/', '', substr( $cause, 0, 400 ) ), "\xC0..\xFF" ) . '...';
}

echo $cause;
