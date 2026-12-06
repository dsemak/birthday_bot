#!/usr/bin/env bash
# Fails when a logging macro may print personal data.
#
# Rejects logging and print macros that format anything with Debug (`{:?}`,
# `?field`, `debug(x)`): Debug of teloxide and domain types can hold names,
# dates and texts. `#[instrument]` is rejected without `skip_all`/`skip(...)`.
#
# A deliberate exception is marked with `// pii-ok: <reason>` in the call, at
# the end of its last line, or alone on the line above it.
#
# Usage: scripts/check-pii-logging.sh [DIR_OR_FILE...]   (default: src)
# Exit codes: 0 — clean, 1 — violations found, 2 — usage error.

set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"

if [ "$#" -eq 0 ]; then
    set -- src
fi

for target in "$@"; do
    if [ ! -e "$target" ]; then
        echo "check-pii-logging: no such file or directory: $target" >&2
        exit 2
    fi
done

files=()
while IFS= read -r -d '' file; do
    files+=("$file")
done < <(find "$@" -type f -name '*.rs' -print0 | sort -z)

if [ "${#files[@]}" -eq 0 ]; then
    echo "check-pii-logging: no Rust files found"
    exit 0
fi

perl -I"$here/lib" -MRustSource=read_file,split_code,line_of,line_start,match_close -e '
use strict;
use warnings;

my $violations = 0;
my $macro_re = qr{
    (?<![A-Za-z0-9_])
    (?:(?:tracing|log|std)::)?
    (?:trace|debug|info|warn|error|event|span|trace_span|debug_span|info_span|warn_span|error_span
      |println|print|eprintln|eprint)
    !\s*[\(\[\{]
}x;
my $instrument_re = qr{\#\s*\[\s*(?:tracing\s*::\s*)?instrument(?![A-Za-z0-9_])}x;

for my $file (@ARGV) {
    my $src = read_file($file);
    my ($code, $strs) = split_code($src);
    my @lines = split(/\n/, $src, -1);

    # True when the region [start, end) carries a `// pii-ok: <reason>` mark:
    # after `start` on its first line, on any following line of the region,
    # or on the line above when that line is only this comment.
    my $exempt = sub {
        my ($start, $end) = @_;
        my $first = line_of($src, $start);
        my $last = line_of($src, $end > 0 ? $end - 1 : 0);
        my $mark = qr{//\s*pii-ok:\s*\S};
        if ($first > 1 && ($lines[$first - 2] // "") =~ m{^\s*$mark}) {
            return 1;
        }
        my $first_line = $lines[$first - 1] // "";
        my $col = $start - line_start($src, $start);
        return 1 if substr($first_line, $col) =~ $mark;
        for my $ln ($first + 1 .. $last) {
            return 1 if ($lines[$ln - 1] // "") =~ $mark;
        }
        return 0;
    };

    my $flag = sub {
        my ($start, $end, @reasons) = @_;
        return if $exempt->($start, $end);
        $violations++;
        my $first = line_of($src, $start);
        my $snippet = $lines[$first - 1] // "";
        $snippet =~ s/^\s+//;
        printf "%s:%d: %s: %s\n", $file, $first, join("; ", @reasons), $snippet;
    };

    while ($code =~ /$macro_re/g) {
        my $start = $-[0];
        my $open_pos = $+[0] - 1;
        my $end = match_close($code, $open_pos);
        my $call_code = substr($code, $open_pos, $end - $open_pos);
        my $call_strs = substr($strs, $open_pos, $end - $open_pos);

        my @reasons;
        push @reasons, "Debug placeholder {:?} in format string"
            if $call_strs =~ /(?<!\{)\{[^{}"]*:[^{}"]*\?\}/;
        push @reasons, "Debug field sigil `?value`"
            if $call_code =~ /(?:^|[\s,(\[{=])\?\s*[&*]*\s*[A-Za-z_(]/;
        push @reasons, "explicit Debug wrapper `debug(...)`"
            if $call_code =~ /(?<![A-Za-z0-9_!.])(?:tracing\s*::\s*)?(?:field\s*::\s*)?debug\s*\(/;
        $flag->($start, $end, @reasons) if @reasons;
    }

    while ($code =~ /$instrument_re/g) {
        my $start = $-[0];
        my $open_pos = index($code, "[", $start);
        my $end = match_close($code, $open_pos);
        my $attr = substr($code, $open_pos, $end - $open_pos);
        next if $attr =~ /(?<![A-Za-z0-9_])(?:skip_all(?![A-Za-z0-9_])|skip\s*\()/;
        $flag->($start, $end, "#[instrument] without skip_all/skip(...) records arguments with Debug");
    }
}

if ($violations > 0) {
    print STDERR "check-pii-logging: $violations logging call(s) may print personal data; "
        . "log explicit fields or mark a reviewed exception with // pii-ok: <reason>\n";
    exit 1;
}
print "check-pii-logging: ok\n";
exit 0;
' "${files[@]}"
