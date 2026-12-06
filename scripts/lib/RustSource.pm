# Shared helpers of the CI guard scripts (scripts/check-*.sh): a minimal
# lexer that separates Rust code from comments and literals, and a balanced
# bracket matcher. Not a parser: it is good enough for source-level guards.
package RustSource;

use strict;
use warnings;
use Exporter qw(import);

our @EXPORT_OK = qw(read_file split_code line_of line_start match_close attributes);

# Reads a whole file. Dies with a message on I/O errors.
sub read_file {
    my ($file) = @_;
    open(my $fh, "<", $file) or die "cannot read $file: $!\n";
    local $/;
    my $src = <$fh>;
    close($fh);
    return defined $src ? $src : "";
}

# Replaces the contents of string and char literals and comments with spaces,
# keeping offsets and newlines, so that brackets, `?` and identifiers inside
# them do not confuse the scanners. Returns (code_only, strings_only).
sub split_code {
    my ($src) = @_;
    my $code = $src;
    my $strs = " " x length($src);
    my $len = length($src);
    my $i = 0;
    while ($i < $len) {
        my $c = substr($src, $i, 1);
        my $n = $i + 1 < $len ? substr($src, $i + 1, 1) : "";
        if ($c eq "/" && $n eq "/") {
            my $end = index($src, "\n", $i);
            $end = $len if $end < 0;
            substr($code, $i, $end - $i) = " " x ($end - $i);
            $i = $end;
        } elsif ($c eq "/" && $n eq "*") {
            my $end = index($src, "*/", $i + 2);
            $end = $end < 0 ? $len : $end + 2;
            my $chunk = substr($src, $i, $end - $i);
            $chunk =~ s/[^\n]/ /g;
            substr($code, $i, $end - $i) = $chunk;
            $i = $end;
        } elsif ($c eq "r" && substr($src, $i) =~ /^r(#*)"/ && ($i == 0 || substr($src, $i - 1, 1) !~ /[A-Za-z0-9_]/)) {
            my $hashes = $1;
            my $open = 2 + length($hashes);
            my $close = "\"" . $hashes;
            my $end = index($src, $close, $i + $open);
            $end = $end < 0 ? $len : $end + length($close);
            my $body = substr($src, $i, $end - $i);
            substr($strs, $i, $end - $i) = $body;
            $body =~ s/[^\n]/ /g;
            substr($code, $i, $end - $i) = $body;
            $i = $end;
        } elsif ($c eq "\"") {
            my $j = $i + 1;
            while ($j < $len) {
                my $d = substr($src, $j, 1);
                if ($d eq "\\") { $j += 2; next; }
                last if $d eq "\"";
                $j++;
            }
            my $end = $j < $len ? $j + 1 : $len;
            my $body = substr($src, $i, $end - $i);
            substr($strs, $i, $end - $i) = $body;
            $body =~ s/[^\n]/ /g;
            substr($code, $i, $end - $i) = $body;
            $i = $end;
        } elsif ($c eq "\x27" && substr($src, $i) =~ /^\x27(?:\\.[^\x27]*|[^\\\x27\n])\x27/) {
            my $l = length($&);
            substr($code, $i, $l) = " " x $l;
            $i += $l;
        } else {
            $i++;
        }
    }
    return ($code, $strs);
}

# 1-based line number of a byte offset.
sub line_of {
    my ($src, $pos) = @_;
    return 1 + (substr($src, 0, $pos) =~ tr/\n//);
}

# Offset of the first character of the line that holds `$pos`.
sub line_start {
    my ($src, $pos) = @_;
    my $nl = rindex($src, "\n", $pos > 0 ? $pos - 1 : 0);
    return $pos == 0 ? 0 : $nl + 1;
}

# Given the offset of an opening bracket in code-only text, returns the offset
# just past its matching closing bracket (or the text length when unbalanced).
sub match_close {
    my ($code, $open_pos) = @_;
    my $depth = 0;
    my $len = length($code);
    for (my $k = $open_pos; $k < $len; $k++) {
        my $ch = substr($code, $k, 1);
        if ($ch eq "(" || $ch eq "[" || $ch eq "{") { $depth++; }
        elsif ($ch eq ")" || $ch eq "]" || $ch eq "}") {
            $depth--;
            return $k + 1 if $depth == 0;
        }
    }
    return $len;
}

# Lists the attributes of code-only text as hashes
# { start, end, inner (bool), body (text between the brackets) }.
sub attributes {
    my ($code) = @_;
    my @attrs;
    while ($code =~ /#\s*(!?)\s*\[/g) {
        my $start = $-[0];
        my $inner = $1 eq "!" ? 1 : 0;
        my $open = $+[0] - 1;
        my $end = match_close($code, $open);
        my $body_len = $end - $open - 2;
        my $body = $body_len > 0 ? substr($code, $open + 1, $body_len) : "";
        push @attrs, { start => $start, end => $end, inner => $inner, body => $body };
        pos($code) = $end;
    }
    return @attrs;
}

1;
