#!/bin/sh
# Static fixture for process_tests.blood. Each read gates the next write so
# the parent sees a split UTF-8 character regardless of pipe buffering.
set -eu
printf '%1048576s' '' >&2
printf '{"text":"\347'
read -r ack
test "$ack" = next
printf '\225\214"}\n'
printf '%1048576s' ''
printf '{"id":2}\n{"id":'
printf 'done\n' >&2
read -r ack && exit 1
exit 7
