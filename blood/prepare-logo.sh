#!/bin/sh
# Embed the same Pearl + Mist frames as Ratatui without a runtime asset path.
set -eu
cd "$(dirname "$0")"
export LC_ALL=C
tmp=$(mktemp ./pearl_data.XXXXXX)
trap 'rm -f "$tmp"' EXIT

sheet() {
    awk -v name="$1" -v width="$2" -v height="$3" '
        BEGIN { printf "const PEARL_%s: str = \"", toupper(name) }
        NF == 0 { next }
        # Each Braille cell is three UTF-8 bytes. Only embed validated literals.
        NF != 3 || length($1) != 3*width || length($3) != 3*width ||
        length($2) != width || $2 !~ /^[.0-9a-x]+$/ ||
        $1 !~ /^(\342[\240-\243][\200-\277])+$/ ||
        $3 !~ /^(\342[\240-\243][\200-\277])+$/ { exit 1 }
        { printf "%s%s%s", $1, $2, $3; rows++ }
        END { if (rows != 17*height) exit 1; print "\"" }
    ' "../rust/wisp-tui/src/startup_logo/pearl_$1.txt" || {
        echo "Invalid Pearl artwork: $1" >&2
        exit 1
    }
}

{
    echo 'namespace wisp'
    sheet mini 8 5
    sheet normal 20 10
    sheet full 34 16
} > "$tmp"
mv "$tmp" pearl_data.blood
