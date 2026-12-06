#!/usr/bin/env bash
# Source-level guards that clippy cannot express (run in CI).
# Comments and string literals are ignored: only code is checked.
#
#   1. No `is_chat` in src/: authorization is an exhaustive match on
#      ChatKind, so a new chat kind cannot silently get another's rights.
#   2. Outside src/telegram/ no raw Bot API calls, `.parse_mode(` /
#      `.caption(` or raw requester imports: outgoing texts must go through
#      the escaping HTML builder of the TelegramApi trait.
#   3. No `allow`/`expect` of dead_code, `unused`, `warnings` or the
#      panic-related clippy lints in production code; only `#[cfg(test)]`
#      items are exempt.
#
# Usage: scripts/check-forbidden-patterns.sh [CRATE_ROOT]   (default: .)
# Exit codes: 0 — clean, 1 — violations found, 2 — usage error.

set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="${1:-.}"
src="$root/src"
if [ ! -d "$src" ]; then
    echo "check-forbidden-patterns: no src/ directory under $root" >&2
    exit 2
fi

files=()
while IFS= read -r -d '' file; do
    files+=("$file")
done < <(find "$src" -type f -name '*.rs' -print0 | sort -z)

if [ "${#files[@]}" -eq 0 ]; then
    echo "check-forbidden-patterns: ok"
    exit 0
fi

perl -I"$here/lib" -MRustSource=read_file,split_code,line_of,match_close,attributes -e '
use strict;
use warnings;

my $telegram_dir = shift @ARGV;
my %count;

my $raw_method_re = qr{
    (?<![A-Za-z0-9_])
    (?:send_message|edit_message_text|edit_message_caption|edit_message_media
      |send_photo|answer_callback_query|copy_message|forward_message|SendMessage)
    (?![A-Za-z0-9_])
}x;
my $raw_setter_re = qr{\.\s*(?:parse_mode|caption)\s*\(};
my $raw_path_re = qr{
    teloxide\s*::\s*(?:prelude|payloads|requests\s*::\s*Requester)(?![A-Za-z0-9_])
}x;

my %banned_lint = map { $_ => 1 } qw(
    dead_code unused warnings
    clippy::all clippy::restriction clippy::unwrap_used clippy::expect_used
    clippy::indexing_slicing clippy::panic clippy::todo clippy::unimplemented
    clippy::unreachable clippy::exit clippy::dbg_macro
);

sub report {
    my ($kind, $file, $src, $pos, $what) = @_;
    $count{$kind}++;
    printf STDERR "%s:%d: %s\n", $file, line_of($src, $pos), $what;
}

# Offsets [from, to) of items marked #[cfg(test)] (attribute group plus item)
# and of files/blocks with an inner #![cfg(test)].
sub test_ranges {
    my ($code, @attrs) = @_;
    my @ranges;
    my $i = 0;
    while ($i < @attrs) {
        my $j = $i;
        while ($j + 1 < @attrs && !$attrs[$j]{inner} && !$attrs[$j + 1]{inner}
            && substr($code, $attrs[$j]{end}, $attrs[$j + 1]{start} - $attrs[$j]{end}) =~ /^\s*$/) {
            $j++;
        }
        my @group = @attrs[$i .. $j];
        if (grep { $_->{body} =~ /^\s*cfg\s*\(\s*test\s*\)\s*$/ } @group) {
            my $from = $group[0]{start};
            if ($group[0]{inner}) {
                # #![cfg(test)]: the enclosing file or block is test-only.
                my $depth = 0;
                my $k = $from;
                my $to = length($code);
                for (; $k < length($code); $k++) {
                    my $ch = substr($code, $k, 1);
                    if ($ch eq "{") { $depth++; }
                    elsif ($ch eq "}") { if ($depth == 0) { $to = $k; last; } $depth--; }
                }
                push @ranges, [0, $to] if $to == length($code);
                push @ranges, [$from, $to] if $to != length($code);
            } else {
                my $k = $group[-1]{end};
                my $to = length($code);
                while ($k < length($code)) {
                    my $ch = substr($code, $k, 1);
                    if ($ch eq ";") { $to = $k + 1; last; }
                    if ($ch eq "{") { $to = match_close($code, $k); last; }
                    if ($ch eq "(" || $ch eq "[") { $k = match_close($code, $k); next; }
                    $k++;
                }
                push @ranges, [$from, $to];
            }
        }
        $i = $j + 1;
    }
    return @ranges;
}

for my $file (@ARGV) {
    my $src = read_file($file);
    my ($code) = split_code($src);

    while ($code =~ /(?<![A-Za-z0-9_])is_chat(?![A-Za-z0-9_])/g) {
        report("is_chat", $file, $src, $-[0], "is_chat");
    }

    if (index($file, $telegram_dir) != 0) {
        while ($code =~ /$raw_method_re/g) {
            report("raw", $file, $src, $-[0], "raw Bot API method `$&`");
        }
        while ($code =~ /$raw_setter_re/g) {
            (my $m = $&) =~ s/\s+//g;
            report("raw", $file, $src, $-[0], "raw request setter `$m`");
        }
        while ($code =~ /$raw_path_re/g) {
            (my $m = $&) =~ s/\s+//g;
            report("raw", $file, $src, $-[0], "raw requester path `$m`");
        }
        # Grouped imports: use teloxide::{prelude::*, ...}, use teloxide::requests::{Requester, ...}.
        while ($code =~ /(?<![A-Za-z0-9_])use\s+(?:::\s*)?teloxide\b([^;]*);/g) {
            my ($tree, $at) = ($1, $-[0]);
            (my $flat = $tree) =~ s/\s+//g;
            next if "teloxide$flat" =~ $raw_path_re;
            if ($flat =~ /(?<![A-Za-z0-9_])(prelude|payloads|Requester)(?![A-Za-z0-9_])/) {
                report("raw", $file, $src, $at, "raw requester import `$1`");
            }
        }
    }

    my @attrs = attributes($code);
    my @ranges = test_ranges($code, @attrs);
    for my $attr (@attrs) {
        next if grep { $attr->{start} >= $_->[0] && $attr->{start} < $_->[1] } @ranges;
        my $body = $attr->{body};
        while ($body =~ /(?<![A-Za-z0-9_])(allow|expect)\s*\(/g) {
            my $kind = $1;
            my $open = $+[0] - 1;
            my $close = match_close($body, $open);
            my $args = substr($body, $open + 1, $close - $open - 2);
            for my $lint (split /,/, $args) {
                $lint =~ s/\s+//g;
                if ($banned_lint{$lint}) {
                    my $form = $attr->{inner} ? "#![...]" : "#[...]";
                    report("allow", $file, $src, $attr->{start}, "$form $kind($lint)");
                }
            }
            pos($body) = $close;
        }
    }
}

my %title = (
    is_chat => "is_chat helper is forbidden; match on ChatKind instead",
    raw => "raw Bot API calls outside $telegram_dir bypass the HTML builder",
    allow => "allow/expect of dead_code, unused/warnings or panic lints in production code is forbidden",
);
my $failed = 0;
for my $kind (qw(is_chat raw allow)) {
    next unless $count{$kind};
    print STDERR "check-forbidden-patterns: $title{$kind}: $count{$kind} occurrence(s)\n";
    $failed = 1;
}
exit 1 if $failed;
print "check-forbidden-patterns: ok\n";
' "$src/telegram/" "${files[@]}"
